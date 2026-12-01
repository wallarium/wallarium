//! The tray on systems without an implementation (Windows): refuses.
//!
//! A Windows notification-area icon (`Shell_NotifyIcon`) is in the backlog.
//! Until then [`run`] fails with the reason; nothing runs in the background
//! without a visible icon.

/// Why the tray does not start on this OS.
const REASON: &str = "the tray icon is implemented only for Linux (StatusNotifierItem over D-Bus) \
     and macOS (menu bar); on this OS start wallarium-picker directly";

/// Always fails with [`REASON`], after `--help` and `--version` are answered.
///
/// # Errors
///
/// Always, unless only help or the version was asked for.
pub fn run() -> anyhow::Result<std::process::ExitCode> {
    match std::env::args().nth(1).as_deref() {
        Some("--version") => {
            println!("wallarium-tray {}", env!("CARGO_PKG_VERSION"));
            Ok(std::process::ExitCode::SUCCESS)
        }
        Some("-h" | "--help") => {
            println!("usage: wallarium-tray\n\n{REASON}");
            Ok(std::process::ExitCode::SUCCESS)
        }
        _ => anyhow::bail!("unsupported on {}: {REASON}", std::env::consts::OS),
    }
}
