//! Opening files from untrusted folders (Workshop, user libraries) so that a
//! FIFO, socket or device in place of a file cannot block the reader
//! (decision `gui/untrusted-files-open-nonblocking`).
//!
//! On Unix the file is opened with `O_NONBLOCK` (opening a FIFO for reading
//! then returns at once instead of waiting for a writer) and refused unless
//! the opened descriptor is a regular file; the check is on the descriptor, so
//! it has no window between a check and the open. Reading a regular file is
//! not affected by `O_NONBLOCK`. Elsewhere the path is checked before opening.
//!
//! A hung file system can still block `open` itself; callers keep such reads
//! off the UI thread.

use std::{fs::File, io, path::Path};

/// Opens `path` for reading if it is a regular file (symlinks followed).
///
/// # Errors
///
/// The open error, or [`io::ErrorKind::InvalidInput`] when the path is not a
/// regular file.
pub fn open_regular(path: &Path) -> io::Result<File> {
    let file = open_nonblocking(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ))
    }
}

#[cfg(unix)]
fn open_nonblocking(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(File::from(fd))
}

#[cfg(not(unix))]
fn open_nonblocking(path: &Path) -> io::Result<File> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    File::open(path)
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use std::{io::Read, path::Path, sync::mpsc, time::Duration};

    use super::*;
    use crate::test_support::TempDir;

    /// Makes a FIFO at `path`.
    pub(crate) fn mkfifo(path: &Path) {
        rustix::fs::mknodat(
            rustix::fs::CWD,
            path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .expect("mkfifo");
    }

    /// Runs `read` on a thread and fails if it does not return within 5 s
    /// (a blocked `open` of a FIFO never returns).
    pub(crate) fn returns_in_time<T: Send + 'static>(
        read: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the read blocked on a FIFO")
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let dir = TempDir::new();
        let path = dir.path().join("project.json");
        mkfifo(&path);
        let result = returns_in_time(move || open_regular(&path).map(drop));
        let error = result.expect_err("a FIFO is not a regular file");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_regular_file_reads_normally() {
        let dir = TempDir::new();
        let path = dir.path().join("a.json");
        std::fs::write(&path, b"{}").expect("write");
        let mut text = String::new();
        open_regular(&path)
            .expect("open")
            .read_to_string(&mut text)
            .expect("read");
        assert_eq!(text, "{}");
        assert!(open_regular(dir.path()).is_err(), "a directory");
    }
}
