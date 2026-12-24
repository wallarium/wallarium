//! Opening files other programs and people put in place (Workshop, user
//! libraries, the settings file) so that a FIFO, socket or device in place of a file cannot block the reader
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn a_fifo_and_a_directory_are_refused_without_blocking() {
        let dir = tempfile::tempdir().expect("temp dir");
        let fifo = dir.path().join("project.json");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .expect("mkfifo");
        // Would block forever if opened without O_NONBLOCK.
        for path in [&fifo, dir.path()] as [&Path; 2] {
            let error = open_regular(path).expect_err("not a regular file");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn a_regular_file_reads_normally() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("a.json");
        std::fs::write(&path, b"{}").expect("write");
        let mut text = String::new();
        open_regular(&path)
            .expect("open")
            .read_to_string(&mut text)
            .expect("read");
        assert_eq!(text, "{}");
    }
}
