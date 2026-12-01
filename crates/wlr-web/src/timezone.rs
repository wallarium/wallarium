//! The one rule for a browser timezone, shared by [`crate::CefConfig`] and the
//! application's host-zone default (decision `platform/local-timezone-adapter`).

use wlr_host_env::timezone::{is_zone_name, zone_installed};

use crate::WebError;

/// Accepts `zone` as the browser `TZ`: IANA name syntax
/// ([`wlr_host_env::timezone::is_zone_name`]: length, characters, no traversal)
/// and a zone file installed in a system zoneinfo directory.
///
/// # Errors
/// [`WebError::IsolationUnavailable`] naming the violated rule; the zone itself
/// is quoted only after the syntax check passed.
pub fn validate_timezone(zone: &str) -> Result<(), WebError> {
    if !is_zone_name(zone) {
        return Err(WebError::IsolationUnavailable(
            "browser timezone is not an IANA zone name".into(),
        ));
    }
    if !zone_installed(zone) {
        return Err(WebError::IsolationUnavailable(format!(
            "browser timezone {zone} is not installed in the system zoneinfo"
        )));
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::validate_timezone;

    #[test]
    fn browser_timezone_needs_syntax_and_an_installed_zone() {
        assert!(validate_timezone("UTC").is_ok(), "host tzdata has UTC");
        for zone in [
            "",
            "../etc/passwd",
            "/etc/localtime",
            "UTC\n",
            "Nowhere/Zone_X",
        ] {
            assert!(validate_timezone(zone).is_err(), "{zone:?}");
        }
    }
}
