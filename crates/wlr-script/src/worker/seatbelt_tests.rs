//! The macOS profile of script children, checked as text on every OS.
use std::fmt::Write as _;

use wlr_process::seatbelt::{SYSCTL_NAMES, SYSCTL_PREFIXES};

use super::{ZONE_DATA, script_profile};

#[test]
fn script_profile_adds_only_time_zone_reads_to_the_named_sysctl_baseline() {
    let text = script_profile()
        .expect("constant paths are representable")
        .text()
        .to_owned();
    let allows: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("(allow"))
        .collect();
    let mut sysctl = String::from("(allow sysctl-read");
    for name in SYSCTL_NAMES {
        write!(sysctl, " (sysctl-name \"{name}\")").expect("writing to a String cannot fail");
    }
    for prefix in SYSCTL_PREFIXES {
        write!(sysctl, " (sysctl-name-prefix \"{prefix}\")")
            .expect("writing to a String cannot fail");
    }
    sysctl.push(')');
    let mut expected = vec!["(allow signal (target self))", sysctl.as_str()];
    let zone: Vec<String> = ZONE_DATA
        .iter()
        .map(|path| format!("(allow file-read* (subpath \"{path}\"))"))
        .collect();
    expected.extend(zone.iter().map(String::as_str));
    assert_eq!(allows, expected);
    assert!(text.contains("(deny default)"));
    assert!(!text.contains("file-write"), "{text}");
    assert!(!text.contains("network"), "{text}");
}
