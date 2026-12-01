//! How FFmpeg tools read the retained local file: the OS adapter of `wlr-video`
//! (decisions `video/ffmpeg-input-own-description`, `platform/os-logic-behind-adapters`).
//!
//! Every spawn gets the file as stdin through its **own open file description**
//! ([`independent`]) and opens it again by the fixed path [`stdin_path`]. A
//! description carries the file offset, so two readers of one description (ffprobe
//! then ffmpeg, or the video and audio decoders of one wallpaper) would move each
//! other's position. On Linux the child's `/proc/self/fd/0` already reopens the
//! file, but on macOS `/dev/fd/0` is a dup of the description (fd(4)), so the
//! independence has to come from the parent.
//!
//! The choice per OS is the pure [`strategy_for`] over `std::env::consts::OS`, so
//! the macOS mapping is checked by tests on Linux; only the system calls that exist
//! on one OS sit behind `cfg`. Other OSes are `Unsupported` (fail closed).

use std::fs::File;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};

#[cfg(unix)]
use rustix::fs::{Mode, OFlags};

use crate::VideoError;

/// How an OS gives one spawn its own description of the retained file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Strategy {
    /// Linux: the `/proc/self/fd/N` magic link reopens the very inode, even
    /// unlinked; the child reopens `/proc/self/fd/0` the same way.
    ProcSelfFd,
    /// macOS: `fcntl(F_GETPATH)` names the file, `open(O_NOFOLLOW)` reopens it and
    /// dev/ino must match the original; the child dups it through `/dev/fd/0`.
    KernelPath,
}

impl Strategy {
    /// The path by which FFmpeg opens its standard input.
    pub(crate) fn stdin_path(self) -> &'static str {
        match self {
            Self::ProcSelfFd => "/proc/self/fd/0",
            Self::KernelPath => "/dev/fd/0",
        }
    }
}

/// The strategy for an OS named as in `std::env::consts::OS`.
///
/// The BSDs have `/dev/fd`, but no `F_GETPATH` (FreeBSD has `F_KINFO`, not
/// implemented here), so they refuse like any other OS rather than share one
/// description between readers.
pub(crate) fn strategy_for(os: &str) -> Result<Strategy, VideoError> {
    match os {
        "linux" => Ok(Strategy::ProcSelfFd),
        "macos" => Ok(Strategy::KernelPath),
        _ => Err(VideoError::Unsupported(
            "FFmpeg input with its own file description on this OS",
        )),
    }
}

fn current() -> Result<Strategy, VideoError> {
    strategy_for(std::env::consts::OS)
}

/// The path by which FFmpeg reopens its standard input on this OS.
pub(crate) fn stdin_path() -> Result<&'static str, VideoError> {
    current().map(Strategy::stdin_path)
}

/// A new open file description of the same file as `file`, with its own offset
/// (at the start), for the stdin of one spawn.
///
/// # Errors
/// `Unsupported` off Linux and macOS; I/O errors of the reopen; a reopened object
/// that is not the original file (dev/ino differ) is refused.
pub(crate) fn independent(file: &File) -> Result<File, VideoError> {
    match current()? {
        Strategy::ProcSelfFd => reopen_proc_self_fd(file),
        Strategy::KernelPath => reopen_kernel_path(file),
    }
}

#[cfg(unix)]
fn reopen_proc_self_fd(file: &File) -> Result<File, VideoError> {
    // The magic link is not a name lookup: following it is the point, so no
    // O_NOFOLLOW (which would make it fail with ELOOP).
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    open_same_file(file, path.as_str(), OFlags::empty())
}

/// F_GETPATH exists only on Apple systems; elsewhere this strategy is never chosen.
#[cfg(target_os = "macos")]
fn reopen_kernel_path(file: &File) -> Result<File, VideoError> {
    // [не проверено на Mac] F_GETPATH returns the vnode's current path from the
    // name cache (renames followed; an unlinked file has no usable path and the
    // open below fails). Apple fcntl(2): "F_GETPATH Get the path of the file
    // descriptor"; rustix 1.1.6 `fs::getpath`.
    let path = rustix::fs::getpath(file).map_err(io::Error::from)?;
    open_same_file(file, path.as_c_str(), OFlags::NOFOLLOW)
}

#[cfg(not(target_os = "macos"))]
fn reopen_kernel_path(_file: &File) -> Result<File, VideoError> {
    Err(VideoError::Unsupported("F_GETPATH on this OS"))
}

#[cfg(not(unix))]
fn reopen_proc_self_fd(_file: &File) -> Result<File, VideoError> {
    Err(VideoError::Unsupported("/proc/self/fd on this OS"))
}

/// Opens `path` read-only and accepts it only if it is the file of `original`.
///
/// `O_NONBLOCK` keeps a substituted FIFO or device from blocking the open; it is
/// cleared once dev/ino prove the object is the original. `O_NOCTTY` keeps a
/// substituted terminal from becoming the controlling one. The check does not
/// undo side effects of opening a substituted device; a regular file has none.
#[cfg(unix)]
fn open_same_file<P: rustix::path::Arg>(
    original: &File,
    path: P,
    extra: OFlags,
) -> Result<File, VideoError> {
    let opened: OwnedFd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK | extra,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let expected = rustix::fs::fstat(original).map_err(io::Error::from)?;
    let actual = rustix::fs::fstat(&opened).map_err(io::Error::from)?;
    if (actual.st_dev, actual.st_ino) != (expected.st_dev, expected.st_ino) {
        return Err(VideoError::Io(io::Error::other(
            "reopened FFmpeg input is not the retained file (dev/ino differ)",
        )));
    }
    let flags = rustix::fs::fcntl_getfl(&opened).map_err(io::Error::from)?;
    rustix::fs::fcntl_setfl(&opened, flags.difference(OFlags::NONBLOCK))
        .map_err(io::Error::from)?;
    Ok(File::from(opened))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "wlr-video-input-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn file_with(tag: &str, bytes: &[u8]) -> (std::path::PathBuf, File) {
        let path = temp_path(tag);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        let file = File::open(&path).unwrap();
        (path, file)
    }

    /// The OS → (description strategy, FFmpeg stdin path) table, including the
    /// macOS row that only cross-check compiles natively.
    #[test]
    fn strategy_and_stdin_path_per_os() {
        let table = [
            ("linux", Some((Strategy::ProcSelfFd, "/proc/self/fd/0"))),
            ("macos", Some((Strategy::KernelPath, "/dev/fd/0"))),
            ("freebsd", None),
            ("openbsd", None),
            ("ios", None),
            ("windows", None),
            ("", None),
        ];
        for (os, expected) in table {
            let actual = strategy_for(os)
                .ok()
                .map(|strategy| (strategy, strategy.stdin_path()));
            assert_eq!(actual, expected, "{os:?}");
            if expected.is_none() {
                assert!(
                    matches!(strategy_for(os), Err(VideoError::Unsupported(_))),
                    "{os:?} fails closed"
                );
            }
        }
        assert_eq!(
            stdin_path().unwrap(),
            strategy_for(std::env::consts::OS).unwrap().stdin_path()
        );
    }

    /// Two spawns' inputs move independently: reading one leaves the other at
    /// the start, and neither moves the retained file. A dup (`try_clone`)
    /// shares the offset and fails here.
    #[test]
    fn independent_descriptions_have_their_own_offsets() {
        let (path, mut retained) = file_with("offsets", b"0123456789");
        retained.seek(SeekFrom::Start(2)).unwrap();
        let mut first = independent(&retained).unwrap();
        let mut second = independent(&retained).unwrap();
        let mut head = [0; 4];
        first.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"0123");
        let mut whole = Vec::new();
        second.read_to_end(&mut whole).unwrap();
        assert_eq!(whole, b"0123456789");
        assert_eq!(retained.stream_position().unwrap(), 2);
        let flags = rustix::fs::fcntl_getfl(&first).unwrap();
        assert!(!flags.contains(OFlags::NONBLOCK), "{flags:?}");
        std::fs::remove_file(path).unwrap();
    }

    /// The macOS step after F_GETPATH: a name that now leads to another file,
    /// or to a symlink, is refused; the original name is accepted.
    #[test]
    fn reopen_by_name_refuses_a_substituted_file() {
        let (original_path, original) = file_with("original", b"original");
        let (other_path, _other) = file_with("other", b"substitute");
        let error = open_same_file(&original, other_path.as_path(), OFlags::NOFOLLOW)
            .expect_err("another inode under the name");
        assert!(error.to_string().contains("dev/ino differ"), "{error}");

        let link = temp_path("link");
        std::os::unix::fs::symlink(&original_path, &link).unwrap();
        let error = open_same_file(&original, link.as_path(), OFlags::NOFOLLOW)
            .expect_err("a symlink is not followed");
        assert!(
            matches!(&error, VideoError::Io(io) if io.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())),
            "{error}"
        );

        let mut same = open_same_file(&original, original_path.as_path(), OFlags::NOFOLLOW)
            .expect("the original file under its own name");
        let mut text = String::new();
        same.read_to_string(&mut text).unwrap();
        assert_eq!(text, "original");
        for path in [original_path, other_path, link] {
            std::fs::remove_file(path).unwrap();
        }
    }
}
