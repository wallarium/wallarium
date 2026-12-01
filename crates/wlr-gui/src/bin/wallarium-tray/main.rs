//! `wallarium-tray`: a small resident tray icon for the wallpapers.
//!
//! No UI toolkit, only the OS tray API: the menu opens
//! the picker (`wallarium-picker`, started on demand), pauses or resumes and
//! stops all wallpapers through the manager control protocol, and the tooltip
//! follows the manager status from a subscription.
//!
//! One `platform::run` per OS: the StatusNotifierItem on Linux, the menu-bar
//! item (`NSStatusItem`) on macOS; elsewhere (Windows) the tray is not
//! implemented and `run` fails with the reason, so the binary exits with a
//! message instead of pretending to sit in a tray.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

// AppKit through objc2: the module's `unsafe` blocks each carry a `// SAFETY:`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use unsupported as platform;

// What the macOS menu bar shows, without AppKit: compiled and tested on every
// OS, used only by `macos`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod menu_bar;

/// Exit codes: 0 done, 1 error, 3 (Linux) no StatusNotifierWatcher in the
/// session — `wlr_gui::tray_host::NO_HOST_EXIT`, not a crash, not to be restarted.
fn main() -> anyhow::Result<std::process::ExitCode> {
    platform::run()
}
