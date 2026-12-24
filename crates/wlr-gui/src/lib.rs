//! Wallpaper picker GUI and tray agent: logic shared by both binaries.
//!
//! Everything here is plain Rust without the UI toolkit, so it is tested
//! without a display: the catalog scanner, property models, monitor layout,
//! assignment building, the status view model, the manager connection threads,
//! single-instance activation and the manager's OS service. The Slint window
//! lives in the `wallarium-picker` binary, the StatusNotifierItem in `wallarium-tray`.

/// Wayland app_id (X11 class) of the picker window. It equals the name of the
/// installed `wallarium-picker.desktop` and its `StartupWMClass`, so the
/// launcher ties the window to its entry and compositor rules can match it
/// (niri: `window-rule { match app-id="^wallarium-picker$" }`).
pub const APP_ID: &str = "wallarium-picker";

pub mod a11y;
pub mod absent;
pub mod activation;
pub mod apply_truth;
pub mod assign;
pub mod capability;
pub mod catalog;
pub mod change;
pub mod desktop_warning;
pub mod errors;
pub mod file_trouble;
pub mod fit;
pub mod frames;
pub mod grid;
pub mod headless;
pub mod i18n;
pub mod inflight;
pub mod instance;
pub mod knobs;
pub mod layout;
pub mod limits;
pub mod link;
pub mod model;
pub mod multi_edit;
pub mod multi_knob;
#[cfg(target_os = "linux")]
pub mod niri;
pub mod onboarding;
pub mod outcome;
pub mod page_note;
pub mod paths;
pub mod plasma;
pub mod playback;
pub mod precondition;
pub mod prefs;
pub mod problem;
pub mod process;
pub mod prop_reset;
pub mod properties;
pub mod refusals;
pub mod rejected;
pub mod safety;
pub mod save_errors;
pub mod service;
pub mod settings_keeper;
pub mod sound;
pub mod system_scheme;
pub mod thumbs;
pub mod toasts;
pub mod tray;
pub mod tray_host;
pub mod wallpaper_audio;
pub mod window_state;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests {
    #[test]
    fn app_id_matches_the_desktop_entry() {
        let entry = include_str!("../data/wallarium-picker.desktop");
        let class = entry
            .lines()
            .find_map(|line| line.strip_prefix("StartupWMClass="))
            .expect("the .desktop file names the window class");
        assert_eq!(class, super::APP_ID);
    }
}
