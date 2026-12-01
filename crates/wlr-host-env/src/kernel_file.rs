//! Bounded reads of kernel files on Linux.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use rustix::fs::{Mode, OFlags};

use crate::SysError;

/// Reads a regular file opened without following a final symlink, refusing
/// it past `limit` bytes. At most `limit + 1` bytes are read.
///
/// # Errors
/// Returns an error if opening or reading the file fails, or if the file is
/// not regular, exceeds the limit, or contains invalid UTF-8.
pub(crate) fn read_text(path: &Path, limit: u64) -> Result<String, SysError> {
    let io = |error: std::io::Error| SysError::io(path, error);
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map_err(|errno| io(errno.into()))?;
    let file = File::from(fd);
    if !file.metadata().map_err(io)?.is_file() {
        return Err(SysError::Untrusted {
            path: path.to_owned(),
            reason: "not a regular file",
        });
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text).map_err(io)?;
    if text.len() as u64 > limit {
        return Err(SysError::Untrusted {
            path: path.to_owned(),
            reason: "larger than its size limit",
        });
    }
    Ok(text)
}
