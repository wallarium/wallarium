//! The kernel boot UUID on Linux.

use std::io::ErrorKind;
use std::path::Path;

use crate::{SysError, kernel_file};

/// The size limit for a 36-byte UUID and its terminating newline.
const MAX_BOOT_ID_BYTES: u64 = 64;

/// Reads and validates the boot UUID exported by Linux.
///
/// # Errors
/// Returns an error if the procfs file fails the read or format checks.
pub(super) fn boot_id() -> Result<String, SysError> {
    let path = Path::new("/proc/sys/kernel/random/boot_id");
    let invalid_uuid = || SysError::Untrusted {
        path: path.to_owned(),
        reason: "not a kernel boot UUID",
    };
    let mut text =
        kernel_file::read_text(path, MAX_BOOT_ID_BYTES).map_err(|error| match error {
            SysError::Io { ref source, .. } if source.kind() == ErrorKind::InvalidData => {
                invalid_uuid()
            }
            error => error,
        })?;

    let Some(id) = text.strip_suffix('\n').filter(|id| super::is_boot_id(id)) else {
        return Err(invalid_uuid());
    };
    text.truncate(id.len());
    Ok(text)
}
