//! Disk cache of scene-load results, one store for every kind of result
//! (decision `perf/scene-disk-cache`).
//!
//! The results come from untrusted content, so the rules here are the same for
//! every consumer:
//!
//! - **Place.** `<cache>/wallarium/scene-cache/<kind>/` (`<cache>` from
//!   [`user_dirs::base_dir`], opened as the system resolves it, so it may be a
//!   symlink), the directories below it 0700 and opened without symlinks
//!   ([`user_dirs::open_private_dir`]), entries 0600. The file name is the
//!   hex of the key and nothing else: content never chooses a path. Without
//!   an absolute home the cache is off.
//! - **Key.** SHA-256 over a domain tag, [`FORMAT_VERSION`], the kind, the
//!   engine identity the consumer passes and the exact input bytes.
//! - **Entry.** A fixed header (magic, format version, kind, key, body length,
//!   SHA-256 of the body) and the body. A read returns the body only when every
//!   field matches; any mismatch removes the entry (a directory under the name
//!   is left in place) and answers
//!   [`Lookup::Rejected`] with the reason, which the consumer journals before it
//!   loads the usual way. A hit is still untrusted input to the consumer, except
//!   [`CacheKind::GpuPipelines`]: the driver parses that body unchecked, so its
//!   consumer relies on the body hash, and on a key that names the device and
//!   the driver version.
//! - **Write.** A unique temporary file, then a rename over the entry: a reader
//!   sees the old or the new complete file, concurrent writers of one key each
//!   rename a complete file and the last one wins. No fsync: a lost entry is a
//!   miss. [`DiskCache::put`] blocks; the consumer calls it off the first-frame
//!   path.
//! - **Size.** A per-entry cap checked before anything is allocated, and a cap
//!   on total bytes and on entries per kind. After each write the least recently
//!   used entries (oldest modification time; a hit refreshes it) are removed
//!   until the kind fits. Where the time cannot be refreshed (read-only media)
//!   the hit is still served and eviction falls back to write order.
//!   Concurrent writers may overshoot briefly by at most one entry each.
//!
//! The cache defends against corrupt and stale files, not against another
//! process of the same UID, which controls the user's processes anyway.
//!
//! Per OS: Unix (Linux, macOS) as above; elsewhere [`DiskCache::open_at`]
//! answers [`SysError::Unsupported`].

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};

use crate::{SysError, user_dirs};

/// Version of the key derivation and the entry layout. An entry of another
/// version is rejected and removed.
pub const FORMAT_VERSION: u32 = 1;

/// Domain tag hashed first into every key.
const KEY_DOMAIN: &[u8] = b"wlr-scene-cache";
/// First bytes of every entry.
const MAGIC: [u8; 4] = *b"WLRC";
/// Header: magic, version (u32 LE), kind, key, body length (u64 LE), body hash.
const HEADER_BYTES: usize = 4 + 4 + 1 + 32 + 8 + 32;
/// Suffix of entry files.
const ENTRY_SUFFIX: &str = ".e";

/// What a cache directory holds. Each kind has its own directory and caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheKind {
    /// Answers of the shader worker for one compile request.
    ShaderResults,
    /// Compiled GPU pipelines, an entry per shader pair.
    GpuPipelines,
    /// Decoded RGBA pixels of one embedded PNG or JPEG.
    DecodedTextures,
}

impl CacheKind {
    /// Directory name under `scene-cache`; diagnostics name the kind by it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ShaderResults => "shader-results",
            Self::GpuPipelines => "gpu-pipelines",
            Self::DecodedTextures => "decoded-textures",
        }
    }

    fn tag(self) -> u8 {
        match self {
            Self::ShaderResults => 1,
            Self::GpuPipelines => 2,
            Self::DecodedTextures => 3,
        }
    }

    fn caps(self) -> Caps {
        match self {
            // An entry is one worker answer, which the IPC frame bounds at 8 MiB.
            Self::ShaderResults => Caps {
                entry_bytes: 8 << 20,
                total_bytes: 64 << 20,
                entries: 4096,
            },
            // An entry is tens of KiB: measured up to 100 KiB on NVIDIA.
            Self::GpuPipelines => Caps {
                entry_bytes: 8 << 20,
                total_bytes: 64 << 20,
                entries: 4096,
            },
            // An entry is one image, which the content limits bound at 128 MiB;
            // the total holds fifteen 3840x2160 images.
            Self::DecodedTextures => Caps {
                entry_bytes: 128 << 20,
                total_bytes: 512 << 20,
                entries: 1024,
            },
        }
    }
}

/// Limits of one kind.
#[derive(Debug, Clone, Copy)]
struct Caps {
    /// Largest body accepted by `put` and read by `get`.
    entry_bytes: u64,
    /// Total size of entry files kept after a write.
    total_bytes: u64,
    /// Number of entry files kept after a write.
    entries: usize,
}

/// SHA-256 key of one entry ([`DiskCache::key`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey([u8; 32]);

impl CacheKey {
    /// Lowercase hex of the key: the only variable part of the file name.
    #[must_use]
    pub fn hex(&self) -> String {
        use std::fmt::Write as _;
        self.0
            .iter()
            .fold(String::with_capacity(64), |mut text, byte| {
                write!(text, "{byte:02x}").expect("writing to a String does not fail");
                text
            })
    }

    fn file_name(&self) -> String {
        format!("{}{ENTRY_SUFFIX}", self.hex())
    }
}

impl std::fmt::Debug for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CacheKey({})", self.hex())
    }
}

/// Answer of [`DiskCache::get`].
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// The body stored under the key, its length and hash verified.
    Hit(Vec<u8>),
    /// No entry under the key.
    Miss,
    /// An entry existed but failed a check. It has been removed, unless it is
    /// a directory, which the store leaves in place.
    Rejected(Rejection),
}

/// Why an entry was rejected and removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
    /// The name is not a regular file (a symlink, a directory, a FIFO).
    #[error("not a regular file")]
    NotRegular,
    /// The file is larger than the kind's per-entry cap allows.
    #[error("{bytes} bytes exceed the entry cap")]
    TooLarge {
        /// File size.
        bytes: u64,
    },
    /// The file is shorter than its header or than the body it declares.
    #[error("truncated")]
    Truncated,
    /// The file does not start with the entry magic.
    #[error("not a cache entry")]
    Magic,
    /// The entry has another format version.
    #[error("format version {found}, expected {FORMAT_VERSION}")]
    Version {
        /// Version in the header.
        found: u32,
    },
    /// The entry belongs to another kind.
    #[error("entry of another kind")]
    Kind,
    /// The key in the header is not the key of the file name.
    #[error("key does not match the file name")]
    Key,
    /// The file is longer than the body it declares.
    #[error("length does not match the header")]
    Length,
    /// The body does not hash to the hash in the header.
    #[error("body hash mismatch")]
    BodyHash,
}

/// Why a cache operation failed. The cache is optional: a consumer journals
/// the error and loads without it.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// The cache directory cannot be opened or is not private.
    #[error("scene cache directory: {0}")]
    Dir(#[from] SysError),
    /// A body larger than the kind's per-entry cap.
    #[error("scene cache entry of {bytes} bytes exceeds the cap of {cap}")]
    EntryTooLarge {
        /// Body length.
        bytes: u64,
        /// Per-entry cap of the kind.
        cap: u64,
    },
    /// A file operation in the cache directory failed.
    #[error("scene cache {operation} {path}: {source}")]
    Io {
        /// What was being done.
        operation: &'static str,
        /// The file concerned.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
}

/// The opened directory of one [`CacheKind`].
#[derive(Debug)]
pub struct DiskCache {
    kind: CacheKind,
    path: PathBuf,
    dir: std::fs::File,
}

impl DiskCache {
    /// Opens the kind's directory under the user's cache root,
    /// `<cache>/wallarium/scene-cache/<kind>`, with environment variables read
    /// through `var`. `Ok(None)` when there is no absolute cache root: the
    /// cache is off and nothing is written relative to the working directory.
    ///
    /// # Errors
    /// As [`Self::open_at`].
    pub fn open_user(
        kind: CacheKind,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Option<Self>, CacheError> {
        let Some(base) = user_dirs::base_dir(user_dirs::Os::CURRENT, user_dirs::Kind::Cache, var)
        else {
            return Ok(None);
        };
        Self::open_at(&base, kind).map(Some)
    }

    /// Opens (creating if missing) `wallarium/scene-cache/<kind>` under the
    /// cache base `base`.
    ///
    /// # Errors
    /// [`CacheError::Dir`] when the directory cannot be opened privately
    /// ([`user_dirs::open_private_dir`]); [`SysError::Unsupported`] inside it
    /// outside Unix.
    pub fn open_at(base: &Path, kind: CacheKind) -> Result<Self, CacheError> {
        let below = Path::new(user_dirs::APP_DIR)
            .join("scene-cache")
            .join(kind.name());
        let dir = imp::open_dir(base, &below)?;
        Ok(Self {
            kind,
            path: base.join(below),
            dir,
        })
    }

    /// What the directory holds.
    #[must_use]
    pub fn kind(&self) -> CacheKind {
        self.kind
    }

    /// The key of `input` computed by the engine identified by `engine` (for
    /// example the hash of the pinned worker binary). Every byte that changes
    /// the result belongs in one of the two.
    #[must_use]
    pub fn key(&self, engine: &[u8], input: &[u8]) -> CacheKey {
        let mut hash = Sha256::new();
        hash.update(KEY_DOMAIN);
        hash.update(FORMAT_VERSION.to_le_bytes());
        hash.update([self.kind.tag()]);
        hash.update((engine.len() as u64).to_le_bytes());
        hash.update(engine);
        hash.update(input);
        CacheKey(hash.finalize().into())
    }

    /// The body stored under `key`, verified against the header. A rejected
    /// entry is removed before this returns.
    ///
    /// # Errors
    /// [`CacheError::Io`] when the file system refuses a read or removal.
    pub fn get(&self, key: &CacheKey) -> Result<Lookup, CacheError> {
        let name = key.file_name();
        let lookup = imp::open(&self.dir, &name, self.kind.caps().entry_bytes)
            .map_err(|source| self.io("reading", &name, source))?;
        let rejection = match lookup {
            Opened::Missing => return Ok(Lookup::Miss),
            Opened::Refused(rejection) => rejection,
            Opened::Entry { file, bytes } => match read_body(&file, bytes, self.kind, key)
                .map_err(|source| self.io("reading", &name, source))?
            {
                Ok(body) => {
                    // Least recently used is judged by modification time. On
                    // media that refuse the update (read-only, EPERM) the
                    // verified body is still served; eviction then follows
                    // write order.
                    let _ = file.set_modified(SystemTime::now());
                    return Ok(Lookup::Hit(body));
                }
                Err(rejection) => rejection,
            },
        };
        imp::remove(&self.dir, &name).map_err(|source| self.io("removing", &name, source))?;
        Ok(Lookup::Rejected(rejection))
    }

    /// Stores `body` under `key`, then removes the least recently used
    /// entries beyond the kind's caps. Blocks on the file system: call it off
    /// the first-frame path.
    ///
    /// # Errors
    /// [`CacheError::EntryTooLarge`] above the per-entry cap; [`CacheError::Io`]
    /// when writing, renaming or listing fails (no partial entry remains).
    pub fn put(&self, key: &CacheKey, body: &[u8]) -> Result<(), CacheError> {
        let caps = self.kind.caps();
        let bytes = body.len() as u64;
        if bytes > caps.entry_bytes {
            return Err(CacheError::EntryTooLarge {
                bytes,
                cap: caps.entry_bytes,
            });
        }
        let name = key.file_name();
        imp::write(&self.dir, &name, &header(self.kind, key, body), body)
            .map_err(|source| self.io("writing", &name, source))?;
        let listed = imp::list(&self.dir).map_err(|source| self.io("listing", "", source))?;
        for name in to_remove(listed, caps, SystemTime::now()) {
            imp::remove(&self.dir, &name).map_err(|source| self.io("removing", &name, source))?;
        }
        Ok(())
    }

    fn io(&self, operation: &'static str, name: &str, source: std::io::Error) -> CacheError {
        CacheError::Io {
            operation,
            path: self.path.join(name),
            source,
        }
    }
}

/// A temporary file this old belongs to a writer that died.
const STALE_TEMPORARY: Duration = Duration::from_secs(10 * 60);

/// What a listed file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only Unix opens a cache directory")
)]
enum FileKind {
    Entry,
    Temporary,
}

/// One file of a kind's directory, as listed after a write.
struct Listed {
    file: FileKind,
    name: String,
    modified: SystemTime,
    bytes: u64,
}

/// Names to remove after a write: temporary files older than
/// [`STALE_TEMPORARY`] at `now`, then the least recently used entries (oldest
/// modification time, then name) until the rest fit `caps`.
fn to_remove(listed: Vec<Listed>, caps: Caps, now: SystemTime) -> Vec<String> {
    let (mut entries, temporary): (Vec<Listed>, Vec<Listed>) = listed
        .into_iter()
        .partition(|listed| listed.file == FileKind::Entry);
    let mut remove: Vec<String> = temporary
        .into_iter()
        .filter(|file| {
            now.duration_since(file.modified)
                .is_ok_and(|age| age > STALE_TEMPORARY)
        })
        .map(|file| file.name)
        .collect();
    entries.sort_by(|a, b| (a.modified, &a.name).cmp(&(b.modified, &b.name)));
    let mut total: u64 = entries.iter().map(|entry| entry.bytes).sum();
    let mut count = entries.len();
    for entry in entries {
        if total <= caps.total_bytes && count <= caps.entries {
            break;
        }
        total -= entry.bytes;
        count -= 1;
        remove.push(entry.name);
    }
    remove
}

/// What is under an entry name before the header is checked.
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only Unix opens a cache directory")
)]
enum Opened {
    Missing,
    Refused(Rejection),
    /// A regular file of `bytes` within the entry cap.
    Entry {
        file: std::fs::File,
        bytes: u64,
    },
}

fn header(kind: CacheKind, key: &CacheKey, body: &[u8]) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    let fields: [&[u8]; 6] = [
        &MAGIC,
        &FORMAT_VERSION.to_le_bytes(),
        &[kind.tag()],
        &key.0,
        &(body.len() as u64).to_le_bytes(),
        &Sha256::digest(body),
    ];
    let mut at = 0;
    for field in fields {
        header[at..at + field.len()].copy_from_slice(field);
        at += field.len();
    }
    header
}

/// Read size of a body: each piece is hashed while it is still in the CPU cache.
const READ_CHUNK: usize = 128 << 10;
/// A body this large is hashed on a thread of its own while it is read: both take
/// about as long, and a scene waits for the images it reads.
const PARALLEL_BYTES: usize = 1 << 20;

/// The body of an entry of `bytes`, when the header matches `kind` and `key`
/// and the body its length and hash. The header is checked before the body is
/// allocated.
fn read_body(
    mut file: &std::fs::File,
    bytes: u64,
    kind: CacheKind,
    key: &CacheKey,
) -> std::io::Result<Result<Vec<u8>, Rejection>> {
    use std::io::Read as _;

    let Some(length) = bytes.checked_sub(HEADER_BYTES as u64) else {
        return Ok(Err(Rejection::Truncated));
    };
    let mut header = [0; HEADER_BYTES];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Ok(Err(Rejection::Truncated));
        }
        Err(error) => return Err(error),
    }
    let hash = match check(&header, length, kind, key) {
        Ok(hash) => hash,
        Err(rejection) => return Ok(Err(rejection)),
    };
    let length = usize::try_from(length).expect("a size within the entry cap fits in usize");
    let mut body = vec![0; length];
    let actual = if length < PARALLEL_BYTES {
        let mut actual = Sha256::new();
        read_chunks(file, &mut body, |chunk| actual.update(chunk))?.then(|| actual.finalize())
    } else {
        read_and_hash(file, &mut body)?
    };
    Ok(match actual {
        // A renamed entry is never written again, but the file shrank.
        None => Err(Rejection::Truncated),
        Some(actual) if actual.as_slice() != hash => Err(Rejection::BodyHash),
        Some(_) => Ok(body),
    })
}

/// Fills `body` from `file`, handing over each piece as it is read. `false` when
/// the file ends first.
fn read_chunks<'body>(
    mut file: &std::fs::File,
    body: &'body mut [u8],
    mut each: impl FnMut(&'body [u8]),
) -> std::io::Result<bool> {
    use std::io::Read as _;

    for chunk in body.chunks_mut(READ_CHUNK) {
        match file.read_exact(chunk) {
            Ok(()) => each(chunk),
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

/// Fills `body` from `file` and hashes it meanwhile on another thread; `None`
/// when the file ends first.
fn read_and_hash(
    file: &std::fs::File,
    body: &mut [u8],
) -> std::io::Result<Option<sha2::digest::Output<Sha256>>> {
    std::thread::scope(|scope| {
        let (read, chunks) = std::sync::mpsc::channel::<&[u8]>();
        let hashing = std::thread::Builder::new()
            .name("scene-cache-hash".into())
            .spawn_scoped(scope, move || {
                let mut hash = Sha256::new();
                for chunk in chunks {
                    hash.update(chunk);
                }
                hash.finalize()
            })?;
        let whole = read_chunks(file, body, |chunk| {
            read.send(chunk).expect("the hash thread takes every chunk");
        })?;
        drop(read); // The hash is complete.
        let hash = hashing
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        Ok(whole.then_some(hash))
    })
}

/// The body hash in `header`, when the rest of it matches `kind`, `key` and a
/// body of `actual` bytes.
fn check(
    header: &[u8; HEADER_BYTES],
    actual: u64,
    kind: CacheKind,
    key: &CacheKey,
) -> Result<[u8; 32], Rejection> {
    let (magic, rest) = header.split_first_chunk::<4>().expect("header holds magic");
    let (version, rest) = rest.split_first_chunk::<4>().expect("header holds version");
    let (tag, rest) = rest.split_first_chunk::<1>().expect("header holds kind");
    let (stored_key, rest) = rest.split_first_chunk::<32>().expect("header holds key");
    let (length, hash) = rest.split_first_chunk::<8>().expect("header holds length");
    if *magic != MAGIC {
        return Err(Rejection::Magic);
    }
    let found = u32::from_le_bytes(*version);
    if found != FORMAT_VERSION {
        return Err(Rejection::Version { found });
    }
    if tag[0] != kind.tag() {
        return Err(Rejection::Kind);
    }
    if *stored_key != key.0 {
        return Err(Rejection::Key);
    }
    let declared = u64::from_le_bytes(*length);
    if actual < declared {
        return Err(Rejection::Truncated);
    }
    if actual > declared {
        return Err(Rejection::Length);
    }
    Ok(*hash.first_chunk().expect("header ends with the body hash"))
}

#[cfg(unix)]
mod imp {
    use std::{
        fs::File,
        io::Write as _,
        path::Path,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, SystemTime},
    };

    use rustix::{
        fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat},
        io::Errno,
    };

    use super::{CacheError, ENTRY_SUFFIX, FileKind, HEADER_BYTES, Listed, Opened, Rejection};
    use crate::user_dirs;

    /// Prefix of temporary files; it never ends in the entry suffix.
    const TEMP_PREFIX: &str = ".tmp-";
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    pub(super) fn open_dir(base: &Path, below: &Path) -> Result<File, CacheError> {
        Ok(user_dirs::open_private_dir(base, below)?)
    }

    fn open_entry(dir: &File, name: &str) -> Result<Option<File>, Errno> {
        // NONBLOCK: a FIFO planted under the name must not stall the open.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        match rustix::fs::openat(dir, name, flags, Mode::empty()) {
            Ok(fd) => Ok(Some(File::from(fd))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn open(dir: &File, name: &str, entry_bytes: u64) -> std::io::Result<Opened> {
        let file = match open_entry(dir, name) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(Opened::Missing),
            // A symlink under the name (ELOOP; EMLINK on some BSDs).
            Err(Errno::LOOP | Errno::MLINK) => return Ok(Opened::Refused(Rejection::NotRegular)),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(Opened::Refused(Rejection::NotRegular));
        }
        // The size is checked before anything is allocated.
        let size = metadata.len();
        if size > HEADER_BYTES as u64 + entry_bytes {
            return Ok(Opened::Refused(Rejection::TooLarge { bytes: size }));
        }
        Ok(Opened::Entry { file, bytes: size })
    }

    pub(super) fn remove(dir: &File, name: &str) -> std::io::Result<()> {
        match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
            // A concurrent reader or evictor removed it first. A directory
            // under the name (EISDIR on Linux, EPERM elsewhere) is left in
            // place: it is never an entry, and listing does not count it.
            Ok(()) | Err(Errno::NOENT | Errno::ISDIR | Errno::PERM) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn write(
        dir: &File,
        name: &str,
        header: &[u8; HEADER_BYTES],
        body: &[u8],
    ) -> std::io::Result<()> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        let mut attempts = 0;
        let (temp, mut file) = loop {
            let temp = format!(
                "{TEMP_PREFIX}{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            );
            match rustix::fs::openat(dir, temp.as_str(), flags, mode) {
                Ok(fd) => break (temp, File::from(fd)),
                // A writer of a previous process with the same PID left it.
                Err(Errno::EXIST) if attempts < 32 => attempts += 1,
                Err(error) => return Err(error.into()),
            }
        };
        let written = file
            .write_all(header)
            .and_then(|()| file.write_all(body))
            .and_then(|()| {
                drop(file);
                rustix::fs::renameat(dir, temp.as_str(), dir, name).map_err(Into::into)
            });
        if written.is_err() {
            // The temporary name is ours alone; the error being returned is the one that matters.
            let _ = remove(dir, &temp);
        }
        written
    }

    /// Regular entry and temporary files of the directory with their size and
    /// modification time. Names this store never writes, anything but a
    /// regular file, and a name removed while the listing runs are skipped.
    pub(super) fn list(dir: &File) -> std::io::Result<Vec<Listed>> {
        let mut listed = Vec::new();
        let mut listing = Dir::read_from(dir)?;
        while let Some(item) = listing.read() {
            let item = item?;
            // Every name this store writes is ASCII; anything else is not ours.
            let Ok(name) = std::str::from_utf8(item.file_name().to_bytes()) else {
                continue;
            };
            let file = if name.ends_with(ENTRY_SUFFIX) {
                FileKind::Entry
            } else if name.starts_with(TEMP_PREFIX) {
                FileKind::Temporary
            } else {
                continue;
            };
            let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                continue;
            }
            listed.push(Listed {
                file,
                name: name.to_owned(),
                modified: modified(&stat),
                bytes: u64::try_from(stat.st_size).unwrap_or(0),
            });
        }
        Ok(listed)
    }

    /// Modification time of `stat`; a time before the epoch counts as the
    /// epoch (the oldest).
    fn modified(stat: &Stat) -> SystemTime {
        // Widened first: the field types differ between Linux and macOS.
        let seconds = u64::try_from(i128::from(stat.st_mtime)).unwrap_or(0);
        let nanos = u32::try_from(i128::from(stat.st_mtime_nsec)).unwrap_or(0);
        SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos)
    }
}

#[cfg(not(unix))]
mod imp {
    use std::{fs::File, path::Path};

    use super::{CacheError, HEADER_BYTES, Listed, Opened};
    use crate::SysError;

    const UNSUPPORTED: &str = "the scene disk cache";

    pub(super) fn open_dir(_: &Path, _: &Path) -> Result<File, CacheError> {
        Err(SysError::Unsupported(UNSUPPORTED).into())
    }

    fn unsupported() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::Unsupported, UNSUPPORTED)
    }

    pub(super) fn open(_: &File, _: &str, _: u64) -> std::io::Result<Opened> {
        Err(unsupported())
    }

    pub(super) fn remove(_: &File, _: &str) -> std::io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn write(
        _: &File,
        _: &str,
        _: &[u8; HEADER_BYTES],
        _: &[u8],
    ) -> std::io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn list(_: &File) -> std::io::Result<Vec<Listed>> {
        Err(unsupported())
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{
        fs::File,
        os::unix::fs::PermissionsExt,
        time::{Duration, SystemTime},
    };

    use super::*;

    const ENGINE: &[u8] = b"engine-1";

    fn cache(root: &tempfile::TempDir) -> DiskCache {
        DiskCache::open_at(root.path(), CacheKind::ShaderResults).expect("cache directory")
    }

    fn entry_path(cache: &DiskCache, key: &CacheKey) -> PathBuf {
        cache.path.join(key.file_name())
    }

    fn names(cache: &DiskCache) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&cache.path)
            .expect("listing")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf-8")
            })
            .collect();
        names.sort();
        names
    }

    fn set_modified(path: &Path, seconds: u64) {
        File::options()
            .write(true)
            .open(path)
            .expect("entry")
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
            .expect("set mtime");
    }

    /// Stores `body`, applies `damage` to the file and reads it back.
    fn damaged(damage: impl FnOnce(&mut Vec<u8>)) -> (Lookup, bool) {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let key = cache.key(ENGINE, b"input");
        cache.put(&key, b"shader answer").expect("put");
        let path = entry_path(&cache, &key);
        let mut bytes = std::fs::read(&path).expect("entry");
        damage(&mut bytes);
        std::fs::write(&path, bytes).expect("damaged entry");
        let lookup = cache.get(&key).expect("get");
        (lookup, path.exists())
    }

    #[test]
    fn a_stored_body_is_a_hit_under_a_file_named_by_the_key_alone() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let input = b"../../escape/\0name\n";
        let key = cache.key(ENGINE, input);
        assert_eq!(cache.get(&key).expect("get"), Lookup::Miss);
        cache.put(&key, b"shader answer").expect("put");
        assert_eq!(
            cache.get(&key).expect("get"),
            Lookup::Hit(b"shader answer".to_vec())
        );

        let hex = key.hex();
        assert_eq!(hex.len(), 64);
        assert!(
            hex.bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_eq!(names(&cache), [format!("{hex}.e")]);
        let mode = std::fs::metadata(entry_path(&cache, &key))
            .expect("entry")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        // Every part of the key changes it, and the engine/input boundary counts.
        assert_ne!(cache.key(b"engine-2", input), key);
        assert_ne!(cache.key(ENGINE, b"other"), key);
        assert_ne!(cache.key(b"ab", b"c"), cache.key(b"a", b"bc"));
        assert_eq!(cache.key(ENGINE, input), key);
    }

    #[test]
    fn a_flipped_body_byte_is_rejected_and_the_entry_removed() {
        let (lookup, exists) = damaged(|bytes| *bytes.last_mut().expect("body") ^= 1);
        assert_eq!(lookup, Lookup::Rejected(Rejection::BodyHash));
        assert!(!exists);
    }

    #[test]
    fn another_format_version_kind_or_magic_is_rejected() {
        let (lookup, exists) =
            damaged(|bytes| bytes[4..8].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes()));
        assert_eq!(
            lookup,
            Lookup::Rejected(Rejection::Version {
                found: FORMAT_VERSION + 1
            })
        );
        assert!(!exists);
        let (lookup, exists) = damaged(|bytes| bytes[8] = 0);
        assert_eq!(lookup, Lookup::Rejected(Rejection::Kind));
        assert!(!exists);
        let (lookup, exists) = damaged(|bytes| bytes[0] = b'X');
        assert_eq!(lookup, Lookup::Rejected(Rejection::Magic));
        assert!(!exists);
    }

    #[test]
    fn truncated_or_extended_entries_are_rejected() {
        let (lookup, exists) = damaged(|bytes| {
            bytes.pop();
        });
        assert_eq!(lookup, Lookup::Rejected(Rejection::Truncated));
        assert!(!exists);
        let (lookup, exists) = damaged(|bytes| bytes.truncate(HEADER_BYTES - 1));
        assert_eq!(lookup, Lookup::Rejected(Rejection::Truncated));
        assert!(!exists);
        let (lookup, exists) = damaged(|bytes| bytes.push(0));
        assert_eq!(lookup, Lookup::Rejected(Rejection::Length));
        assert!(!exists);
    }

    #[test]
    fn an_entry_under_another_keys_name_is_rejected() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let stored = cache.key(ENGINE, b"stored");
        let asked = cache.key(ENGINE, b"asked");
        cache.put(&stored, b"answer").expect("put");
        std::fs::rename(entry_path(&cache, &stored), entry_path(&cache, &asked)).expect("rename");
        assert_eq!(
            cache.get(&asked).expect("get"),
            Lookup::Rejected(Rejection::Key)
        );
        assert!(names(&cache).is_empty());
    }

    #[test]
    fn oversized_entries_are_refused_before_allocation() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let key = cache.key(ENGINE, b"huge");
        // A sparse 16 GiB file: reading it into memory would abort the test.
        let huge = 16u64 << 30;
        File::create(entry_path(&cache, &key))
            .expect("entry")
            .set_len(huge)
            .expect("sparse length");
        assert_eq!(
            cache.get(&key).expect("get"),
            Lookup::Rejected(Rejection::TooLarge { bytes: huge })
        );
        assert!(names(&cache).is_empty());

        let cap = CacheKind::ShaderResults.caps().entry_bytes;
        let body = vec![0; usize::try_from(cap + 1).expect("cap fits")];
        assert!(matches!(
            cache.put(&key, &body),
            Err(CacheError::EntryTooLarge { bytes, cap: limit }) if bytes == cap + 1 && limit == cap
        ));
        assert!(names(&cache).is_empty());
    }

    #[test]
    fn a_link_or_directory_under_the_name_is_rejected_without_following_it() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let target = cache.key(ENGINE, b"target");
        cache.put(&target, b"answer").expect("put");
        let linked = cache.key(ENGINE, b"linked");
        std::os::unix::fs::symlink(entry_path(&cache, &target), entry_path(&cache, &linked))
            .expect("symlink");
        assert_eq!(
            cache.get(&linked).expect("get"),
            Lookup::Rejected(Rejection::NotRegular)
        );
        assert_eq!(names(&cache), [target.file_name()]);
        assert_eq!(
            cache.get(&target).expect("get"),
            Lookup::Hit(b"answer".to_vec())
        );
    }

    #[test]
    fn a_directory_under_the_name_is_rejected_left_in_place_and_not_counted() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let key = cache.key(ENGINE, b"directory");
        std::fs::create_dir(entry_path(&cache, &key)).expect("directory under the name");
        for _ in 0..2 {
            assert_eq!(
                cache.get(&key).expect("a directory is not an error"),
                Lookup::Rejected(Rejection::NotRegular)
            );
        }
        let other = cache.key(ENGINE, b"other");
        cache
            .put(&other, b"answer")
            .expect("listing skips the directory");
        assert_eq!(names(&cache).len(), 2);
    }

    #[test]
    fn writing_past_the_cap_evicts_the_least_recently_used_entry() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let caps = CacheKind::ShaderResults.caps();
        // Entries of exactly entry_bytes: the cap holds total_bytes / entry_bytes of them.
        let fit = usize::try_from(caps.total_bytes / caps.entry_bytes).expect("small count");
        let body_len = usize::try_from(caps.entry_bytes).expect("cap fits") - HEADER_BYTES;
        let keys: Vec<CacheKey> = (0..=fit)
            .map(|index| cache.key(ENGINE, &index.to_le_bytes()))
            .collect();
        for (index, key) in keys[..fit].iter().enumerate() {
            cache.put(key, &vec![index as u8; body_len]).expect("put");
            set_modified(&entry_path(&cache, key), 1000 + index as u64);
        }
        assert_eq!(
            names(&cache).len(),
            fit,
            "exactly at the cap nothing is evicted"
        );

        // A hit makes the oldest entry the newest, so the second oldest goes.
        assert!(matches!(cache.get(&keys[0]).expect("get"), Lookup::Hit(_)));
        cache.put(&keys[fit], &vec![0xff; body_len]).expect("put");
        assert_eq!(names(&cache).len(), fit);
        assert_eq!(cache.get(&keys[1]).expect("get"), Lookup::Miss);
        for key in keys.iter().take(1).chain(&keys[2..]) {
            assert!(matches!(cache.get(key).expect("get"), Lookup::Hit(_)));
        }
    }

    #[test]
    fn temporary_files_of_dead_writers_are_removed() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let stale = cache.path.join(".tmp-1-1");
        let live = cache.path.join(".tmp-1-2");
        std::fs::write(&stale, b"partial").expect("stale temp");
        set_modified(&stale, 1000);
        std::fs::write(&live, b"partial").expect("live temp");
        let key = cache.key(ENGINE, b"input");
        cache.put(&key, b"answer").expect("put");
        assert_eq!(names(&cache), [".tmp-1-2".to_owned(), key.file_name()]);
    }

    #[test]
    fn removal_takes_stale_temporaries_then_oldest_entries_until_both_caps_hold() {
        let caps = Caps {
            entry_bytes: 10,
            total_bytes: 25,
            entries: 2,
        };
        let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let listed = |file, name: &str, seconds, bytes| Listed {
            file,
            name: name.to_owned(),
            modified: at(seconds),
            bytes,
        };
        let now = at(10_000);
        let stale = 10_000 - STALE_TEMPORARY.as_secs() - 1;
        let fresh = 10_000 - STALE_TEMPORARY.as_secs();
        // Over the byte cap: the oldest goes, a tie broken by name.
        let removed = to_remove(
            vec![
                listed(FileKind::Entry, "c.e", 5, 10),
                listed(FileKind::Entry, "b.e", 3, 10),
                listed(FileKind::Entry, "a.e", 3, 10),
                listed(FileKind::Temporary, ".tmp-1-1", stale, 1),
                listed(FileKind::Temporary, ".tmp-1-2", fresh, 1),
            ],
            caps,
            now,
        );
        assert_eq!(removed, [".tmp-1-1", "a.e"]);
        // Over the entry-count cap alone.
        let removed = to_remove(
            vec![
                listed(FileKind::Entry, "z.e", 3, 1),
                listed(FileKind::Entry, "x.e", 1, 1),
                listed(FileKind::Entry, "y.e", 2, 1),
            ],
            caps,
            now,
        );
        assert_eq!(removed, ["x.e"]);
    }

    /// Body of writer `writer`: one repeated byte, a length of its own.
    fn writer_body(writer: u8) -> Vec<u8> {
        vec![writer; 64 * 1024 + usize::from(writer) * 1000]
    }

    fn write_many(root: &Path, writer: u8) {
        let cache = DiskCache::open_at(root, CacheKind::ShaderResults).expect("cache directory");
        let key = cache.key(ENGINE, b"shared");
        for _ in 0..200 {
            cache.put(&key, &writer_body(writer)).expect("put");
        }
    }

    #[test]
    fn concurrent_writers_of_one_key_never_expose_a_partial_entry() {
        const CHILD: &str = "WLR_SCENE_CACHE_WRITER_ROOT";
        if let Some(root) = std::env::var_os(CHILD) {
            // This branch runs only in the subprocess started below.
            write_many(Path::new(&root), 3);
            return;
        }
        let root = tempfile::tempdir().expect("temporary directory");
        let cache = cache(&root);
        let key = cache.key(ENGINE, b"shared");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "scene_cache::tests::concurrent_writers_of_one_key_never_expose_a_partial_entry",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("writer subprocess");
        let root_path = root.path();
        let (hits, child_status) = std::thread::scope(|scope| {
            let mut writers: Vec<_> = [1, 2]
                .map(|writer| scope.spawn(move || write_many(root_path, writer)))
                .into_iter()
                .collect();
            let subprocess = scope.spawn(move || child.wait());
            let mut hits = 0;
            while !subprocess.is_finished() || writers.iter().any(|writer| !writer.is_finished()) {
                match cache.get(&key).expect("get") {
                    Lookup::Hit(body) => {
                        assert_eq!(body, writer_body(body[0]), "a mixed or partial body");
                        hits += 1;
                    }
                    Lookup::Miss => {}
                    Lookup::Rejected(rejection) => panic!("a writer exposed {rejection}"),
                }
            }
            for writer in writers.drain(..) {
                writer.join().expect("writer thread");
            }
            let status = subprocess
                .join()
                .expect("subprocess waiter")
                .expect("writer subprocess status");
            (hits, status)
        });
        assert!(child_status.success(), "writer subprocess failed");
        assert!(hits > 0, "the reader never saw an entry");
        assert!(matches!(cache.get(&key).expect("get"), Lookup::Hit(_)));
        assert_eq!(
            names(&cache),
            [key.file_name()],
            "no temporary file remains"
        );
    }

    #[test]
    fn the_user_cache_needs_an_absolute_root() {
        let home = tempfile::tempdir().expect("temporary directory");
        let home_path = home.path().as_os_str().to_owned();
        let none = |_: &str| None;
        assert!(
            DiskCache::open_user(CacheKind::ShaderResults, &none)
                .expect("no root is not an error")
                .is_none()
        );
        let relative_only = |name: &str| (name == "XDG_CACHE_HOME").then(|| OsString::from("rel"));
        assert!(
            DiskCache::open_user(CacheKind::ShaderResults, &relative_only)
                .expect("no root is not an error")
                .is_none()
        );

        let var = |name: &str| match name {
            "HOME" => Some(home_path.clone()),
            "XDG_CACHE_HOME" => Some(OsString::from("rel")),
            _ => None,
        };
        let cache = DiskCache::open_user(CacheKind::ShaderResults, &var)
            .expect("cache directory")
            .expect("an absolute home gives a cache");
        let base = user_dirs::base_dir(user_dirs::Os::CURRENT, user_dirs::Kind::Cache, &var)
            .expect("cache base");
        assert!(
            base.starts_with(home.path()),
            "a relative XDG_CACHE_HOME is ignored"
        );
        assert_eq!(
            cache.path,
            base.join("wallarium/scene-cache/shader-results")
        );
        assert!(cache.path.is_dir());
    }

    #[test]
    fn a_body_of_several_reads_is_whole_and_checked_to_its_last_byte() {
        let root = tempfile::tempdir().expect("temporary directory");
        let cache =
            DiskCache::open_at(root.path(), CacheKind::DecodedTextures).expect("cache directory");
        // Hashed inline, and on a thread of its own.
        for length in [3 * READ_CHUNK + 5, PARALLEL_BYTES + READ_CHUNK + 5] {
            let body: Vec<u8> = (0..length).map(|at| (at % 251) as u8).collect();
            let key = cache.key(ENGINE, b"pixels");
            cache.put(&key, &body).expect("put");
            let Lookup::Hit(read) = cache.get(&key).expect("get") else {
                panic!("the stored body is a hit")
            };
            assert!(read == body);

            let path = entry_path(&cache, &key);
            let mut bytes = std::fs::read(&path).expect("entry");
            *bytes.last_mut().expect("body") ^= 1;
            std::fs::write(&path, bytes).expect("damaged entry");
            assert_eq!(
                cache.get(&key).expect("get"),
                Lookup::Rejected(Rejection::BodyHash)
            );
        }
    }

    #[test]
    fn large_entries_of_one_kind_do_not_evict_another() {
        let root = tempfile::tempdir().expect("temporary directory");
        let answers = cache(&root);
        let answer = answers.key(ENGINE, b"request");
        answers.put(&answer, b"shader answer").expect("put");
        set_modified(&entry_path(&answers, &answer), 1);

        let textures =
            DiskCache::open_at(root.path(), CacheKind::DecodedTextures).expect("cache directory");
        let total = CacheKind::DecodedTextures.caps().total_bytes;
        // Sparse files stand for a full kind without writing it.
        for index in 0..5u8 {
            let key = textures.key(ENGINE, &[index]);
            textures.put(&key, b"pixels").expect("put");
            let path = entry_path(&textures, &key);
            File::options()
                .write(true)
                .open(&path)
                .expect("entry")
                .set_len(total / 4)
                .expect("sparse entry");
            set_modified(&path, 10 + u64::from(index));
        }
        textures
            .put(&textures.key(ENGINE, b"last"), b"pixels")
            .expect("put");
        assert!(names(&textures).len() < 6, "the full kind evicted its own");
        assert_eq!(
            answers.get(&answer).expect("get"),
            Lookup::Hit(b"shader answer".to_vec())
        );
    }
}
