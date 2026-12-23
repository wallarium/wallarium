//! Commands of the picker that need no window refuse options that contradict
//! each other instead of ignoring one of them.

use std::process::Command;

#[test]
fn contradicting_monitor_options_are_refused() {
    for (args, reason) in [
        (
            &["--list", "--output", "DP-1"][..],
            "--list takes no monitors",
        ),
        (&["--list", "--all-monitors"], "--list takes no monitors"),
        (
            &["--put", "/w", "--output", "DP-1", "--all-monitors"],
            "--put needs either",
        ),
        (&["--put", "/w"], "--put needs either"),
        (&["--output", "DP-1"], "only valid with --put"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_wallarium-picker"))
            .args(args)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}");
        assert!(error.contains(reason), "{args:?}: {error}");
    }
}
