//! The kernel boot ID outside Linux.

use crate::SysError;

/// Refuses to read a kernel boot ID on this operating system.
///
/// # Errors
/// Always returns [`SysError::Unsupported`].
pub(super) fn boot_id() -> Result<String, SysError> {
    Err(SysError::Unsupported("kernel boot id"))
}
