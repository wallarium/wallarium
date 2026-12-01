//! Bounded encoded Scene audio snapshots owned by the preparation worker.
//!
//! These unlinked files provide an application ownership boundary, not a seal
//! against another process running as the same UID. Disk files may still use the
//! page cache; rejecting tmpfs/ramfs does not guarantee physical disk residency.

#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::{
    fs::{File, Metadata},
    io::{ErrorKind, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{AtFlags, Mode, OFlags},
    io::Errno,
    process::{Resource, getrlimit, getuid},
};
use wlr_content::OwnedAudioRange;
use wlr_video::PrepareCancel;

const SOURCE_BYTES: u64 = 128 << 20;
const BATCH_BYTES: u64 = 256 << 20;
const MAX_SOURCES: usize = 8;
const CHUNK_BYTES: usize = 64 << 10;
static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

/// One pre-admitted batch and its pinned private spool directory.
///
/// Keep this value inside the existing preparation worker until that worker
/// finishes. Returned files independently own their unlinked snapshot inodes.
#[derive(Debug)]
pub(crate) struct AudioSnapshotBatch {
    directory: File,
    lengths: [u64; MAX_SOURCES],
    count: usize,
    next: Option<usize>,
}

impl AudioSnapshotBatch {
    /// Reserve the complete logical batch before any snapshot file is created.
    /// No available-space preflight substitutes for checked writes and cleanup.
    pub(crate) fn open(lengths: &[u64], control: &PrepareCancel) -> Result<Self> {
        control.check()?;
        let reservation = reserve(lengths, getrlimit(Resource::Fsize).current)?;
        let directory = open_spool(&default_spool_path()?)?;
        control.check()?;
        Ok(Self {
            directory,
            lengths: reservation,
            count: lengths.len(),
            next: Some(0),
        })
    }

    /// Copy exactly the next reserved source using the caller's existing budget.
    /// Error poisons the batch; callers must fail the preparation batch.
    pub(crate) fn snapshot(
        &mut self,
        source: &OwnedAudioRange,
        control: &PrepareCancel,
    ) -> Result<File> {
        self.snapshot_inner(source, control, |_| Ok(()))
    }

    fn snapshot_inner(
        &mut self,
        source: &OwnedAudioRange,
        control: &PrepareCancel,
        after_chunk: impl FnMut(u64) -> Result<()>,
    ) -> Result<File> {
        let next = self
            .next
            .take()
            .context("audio snapshot batch already failed")?;
        control.check()?;
        ensure!(
            next < self.count,
            "audio snapshot batch reservation exhausted"
        );
        let length = self.lengths[next];
        ensure!(
            source.len() == length,
            "audio snapshot reservation length changed"
        );
        check_fsize(length, getrlimit(Resource::Fsize).current)?;
        source.verify_unchanged()?;
        control.check()?;
        let mut snapshot = anonymous_file(&self.directory)?;
        control.check()?;
        copy_range(source, snapshot.writable_mut(), control, after_chunk)?;
        source.verify_unchanged()?;
        control.check()?;
        let readonly = snapshot.into_readonly(length)?;
        control.check()?;
        self.next = Some(next + 1);
        Ok(readonly)
    }
}

fn reserve(lengths: &[u64], soft_fsize: Option<u64>) -> Result<[u64; MAX_SOURCES]> {
    ensure!(
        lengths.len() <= MAX_SOURCES,
        "audio snapshot batch exceeds eight sources"
    );
    let mut total = 0u64;
    let mut reserved = [0; MAX_SOURCES];
    for (index, &length) in lengths.iter().enumerate() {
        ensure!(
            length <= SOURCE_BYTES,
            "audio snapshot source exceeds 128 MiB"
        );
        check_fsize(length, soft_fsize)?;
        total = total
            .checked_add(length)
            .context("audio snapshot batch length overflow")?;
        ensure!(total <= BATCH_BYTES, "audio snapshot batch exceeds 256 MiB");
        reserved[index] = length;
    }
    Ok(reserved)
}

fn check_fsize(length: u64, soft_fsize: Option<u64>) -> Result<()> {
    if let Some(soft) = soft_fsize {
        ensure!(
            length <= soft,
            "audio snapshot exceeds inherited RLIMIT_FSIZE soft limit"
        );
    }
    Ok(())
}

fn default_spool_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CACHE_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(
            std::env::var_os("HOME").context("audio snapshots require HOME or XDG_CACHE_HOME")?,
        )
        .join(".cache"),
    };
    ensure!(
        base.is_absolute(),
        "audio snapshot cache path must be absolute"
    );
    Ok(base.join("wallarium/audio-snapshots"))
}

fn open_spool(path: &Path) -> Result<File> {
    ensure!(path.is_absolute(), "audio snapshot spool must be absolute");
    // Walk each component through a pinned parent, refusing symlinks anywhere.
    // Missing cache directories are private; existing ancestors are not chmodded.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = File::from(rustix::fs::open("/", flags, Mode::empty())?);
    let mut components = 0;
    for component in path.components() {
        let Component::Normal(name) = component else {
            ensure!(
                component == Component::RootDir,
                "audio snapshot spool contains non-normal components"
            );
            continue;
        };
        components += 1;
        ensure!(components <= 128, "audio snapshot spool path is too deep");
        match rustix::fs::mkdirat(&parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error).context("creating audio snapshot spool directory"),
        }
        parent = File::from(
            rustix::fs::openat(&parent, name, flags, Mode::empty())
                .context("opening audio snapshot spool without symlinks")?,
        );
    }
    ensure!(
        components > 0,
        "audio snapshot spool requires a private directory"
    );
    let metadata = parent.metadata()?;
    ensure!(
        metadata.is_dir() && metadata.uid() == getuid().as_raw(),
        "audio snapshot spool must belong to current UID"
    );
    ensure!(
        metadata.mode() & 0o7777 == 0o700,
        "audio snapshot spool must have mode 0700"
    );
    let filesystem = rustix::fs::fstatfs(&parent)?;
    // Linux filesystem magic is a 32-bit value even when statfs stores a long.
    let magic = filesystem.f_type as u32;
    ensure!(
        magic != 0x0102_1994 && magic != 0x8584_58f6,
        "audio snapshot spool refuses tmpfs and ramfs"
    );
    Ok(parent)
}

#[derive(Debug)]
enum AnonymousFile {
    Unlinked {
        writable: File,
        readonly: File,
    },
    #[cfg(target_os = "linux")]
    Tmpfile(File),
}

impl AnonymousFile {
    fn writable_mut(&mut self) -> &mut File {
        match self {
            Self::Unlinked { writable, .. } => writable,
            #[cfg(target_os = "linux")]
            Self::Tmpfile(writable) => writable,
        }
    }

    fn into_readonly(self, expected_len: u64) -> Result<File> {
        let (writable, readonly) = match self {
            Self::Unlinked { writable, readonly } => (writable, readonly),
            #[cfg(target_os = "linux")]
            Self::Tmpfile(writable) => {
                let readonly = reopen_readonly(&writable)?;
                (writable, readonly)
            }
        };
        let original = writable.metadata()?;
        let handoff = readonly.metadata()?;
        for metadata in [&original, &handoff] {
            ensure!(
                metadata.is_file() && metadata.nlink() == 0 && metadata.len() == expected_len,
                "audio snapshot length or anonymous inode changed"
            );
        }
        ensure_same_inode(&original, &handoff)?;
        ensure!(
            rustix::fs::fcntl_getfl(&readonly)? & OFlags::ACCMODE == OFlags::RDONLY,
            "audio snapshot read-only descriptor retained write access"
        );
        ensure!(
            rustix::fs::tell(&readonly)? == 0,
            "audio snapshot read-only descriptor is not at offset zero"
        );
        drop(writable);
        Ok(readonly)
    }
}

fn ensure_same_inode(writable: &Metadata, readonly: &Metadata) -> Result<()> {
    ensure!(
        writable.dev() == readonly.dev() && writable.ino() == readonly.ino(),
        "audio snapshot read-only descriptor identity mismatch"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn anonymous_file(directory: &File) -> Result<AnonymousFile> {
    #[cfg(test)]
    if FORCE_NAMED_SNAPSHOT.get() {
        return exclusive_unlinked_file(directory);
    }

    match rustix::fs::openat(
        directory,
        ".",
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        Ok(fd) => Ok(AnonymousFile::Tmpfile(fd.into())),
        Err(Errno::OPNOTSUPP | Errno::INVAL | Errno::ISDIR) => exclusive_unlinked_file(directory),
        Err(error) => Err(error).context("creating anonymous audio snapshot"),
    }
}

/// No `O_TMPFILE` off Linux: always the exclusive-then-unlinked file that
/// Linux falls back to when the file system refuses `O_TMPFILE`.
#[cfg(not(target_os = "linux"))]
fn anonymous_file(directory: &File) -> Result<AnonymousFile> {
    exclusive_unlinked_file(directory)
}

fn exclusive_unlinked_file(directory: &File) -> Result<AnonymousFile> {
    exclusive_unlinked_with(directory, open_readonly_at, |name| {
        rustix::fs::unlinkat(directory, name, AtFlags::empty())
    })
}

// Open a second descriptor while the name exists. try_clone would preserve
// RDWR access and share the offset with the writer.
fn open_readonly_at(directory: &File, name: &str) -> Result<File> {
    let readonly = rustix::fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("opening exclusive audio snapshot read-only")?;
    Ok(readonly.into())
}

fn exclusive_unlinked_with(
    directory: &File,
    open_readonly: impl FnOnce(&File, &str) -> Result<File>,
    unlink: impl FnOnce(&str) -> rustix::io::Result<()>,
) -> Result<AnonymousFile> {
    for _ in 0..32 {
        let name = format!(
            ".audio-{}-{}",
            std::process::id(),
            NEXT_NAME.fetch_add(1, Ordering::Relaxed)
        );
        let fd = match rustix::fs::openat(
            directory,
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            Err(Errno::EXIST) => continue,
            Err(error) => return Err(error).context("creating exclusive audio snapshot"),
        };
        let writable = File::from(fd);
        let readonly = open_readonly(directory, &name).and_then(|readonly| {
            ensure_same_inode(&writable.metadata()?, &readonly.metadata()?)?;
            unlink(&name).context("unlinking audio snapshot failed")?;
            Ok(readonly)
        });
        return match readonly {
            Ok(readonly) => Ok(AnonymousFile::Unlinked { writable, readonly }),
            Err(error) => {
                // The read-only descriptor has been dropped. Close the writer
                // before trying exact-name cleanup through the pinned directory.
                drop(writable);
                match rustix::fs::unlinkat(directory, name.as_str(), AtFlags::empty()) {
                    Ok(()) | Err(Errno::NOENT) => Err(error),
                    Err(cleanup) => Err(error).with_context(|| {
                        format!("cleaning up audio snapshot {name} failed ({cleanup})")
                    }),
                }
            }
        };
    }
    bail!("audio snapshot exclusive-name attempts exhausted")
}

fn copy_range(
    source: &OwnedAudioRange,
    writable: &mut File,
    control: &PrepareCancel,
    mut after_chunk: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    let mut buffer = [0; CHUNK_BYTES];
    let mut offset = 0u64;
    while offset < source.len() {
        control.check()?;
        let remaining = usize::try_from((source.len() - offset).min(CHUNK_BYTES as u64))?;
        let read = source.read_at(offset, &mut buffer[..remaining])?;
        control.check()?;
        ensure!(
            read > 0 && read <= remaining,
            "audio snapshot source returned unexpected EOF or length"
        );
        let mut written = 0;
        while written < read {
            control.check()?;
            let result = writable.write(&buffer[written..read]);
            control.check()?;
            match result {
                Ok(0) => bail!("audio snapshot write returned zero"),
                Ok(count) => written += count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("writing audio snapshot"),
            }
        }
        offset += u64::try_from(read)?;
        after_chunk(offset)?;
        control.check()?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn reopen_readonly(writable: &File) -> Result<File> {
    #[cfg(test)]
    if PROC_UNAVAILABLE.get() {
        return Err(Errno::NOENT.into());
    }

    // O_TMPFILE has no name to open, so reopen the exact descriptor via procfs.
    let path = format!("/proc/self/fd/{}", writable.as_raw_fd());
    let readonly = rustix::fs::open(
        path.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("reopening anonymous audio snapshot read-only")?;
    Ok(readonly.into())
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static FORCE_NAMED_SNAPSHOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PROC_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
#[path = "audio_snapshot_tests.rs"]
mod tests;
