//! The identity of the current kernel boot.
//!
//! Per OS:
//! - Linux: reads the boot UUID from procfs and validates its format.
//! - Elsewhere: returns [`SysError::Unsupported`].

use crate::SysError;

#[cfg(target_os = "linux")]
#[path = "boot/linux.rs"]
mod imp;
#[cfg(not(target_os = "linux"))]
#[path = "boot/unsupported.rs"]
mod imp;

/// Returns the current kernel boot ID as a 36-character lowercase UUID without a newline.
///
/// # Errors
/// Returns [`SysError::Unsupported`] outside Linux. On Linux, returns an error
/// if the file cannot be read, is not a regular file, exceeds the size limit,
/// or contains anything other than a boot UUID followed by exactly one newline.
pub fn boot_id() -> Result<String, SysError> {
    imp::boot_id()
}

/// Checks for a non-nil UUID with lowercase ASCII hex digits and standard hyphens.
#[must_use]
pub fn is_boot_id(text: &str) -> bool {
    text.len() == 36
        && text != "00000000-0000-0000-0000-000000000000"
        && text
            .bytes()
            .enumerate()
            .all(|(position, byte)| match position {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
            })
}

#[cfg(test)]
#[path = "boot/unsupported.rs"]
mod unsupported;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_current_boot_id() {
        let id = boot_id().expect("Linux exposes the boot UUID in procfs");
        assert_eq!(id.len(), 36);
        assert!(is_boot_id(&id), "invalid boot ID: {id:?}");
        assert!(!id.contains('\n'), "boot ID contains a newline: {id:?}");
    }

    #[test]
    fn accepts_only_lowercase_non_nil_boot_uuids() {
        let valid = "12345678-1234-5678-9abc-0123456789ab";
        assert!(is_boot_id(valid));

        for invalid in [
            "",
            "12345678-1234-5678-9abc-0123456789ab\n",
            "12345678-1234-5678-9Abc-0123456789ab",
            "12345678_1234-5678-9abc-0123456789ab",
            "12345678-1234-5678-9abc-0123456789a",
            "12345678-1234-5678-9abc-0123456789abc",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert!(
                !is_boot_id(invalid),
                "accepted invalid boot ID: {invalid:?}"
            );
        }
    }

    #[test]
    fn unsupported_os_answers_unsupported() {
        assert!(matches!(
            unsupported::boot_id(),
            Err(SysError::Unsupported(_))
        ));
    }
}
