//! The desktop's light/dark preference on Windows and macOS (decision
//! `gui/system-theme-windows-macos`); Linux reads the XDG portal in
//! [`crate::a11y`].
//!
//! The OS call is one small adapter per platform behind `#[cfg]`; what its raw
//! answer means is decided here by plain functions, tested on every OS.
//! Neither Windows nor macOS is asked to push changes: a thread re-reads the
//! preference every [`POLL`] and reports it only when it changed, so "System"
//! follows the desktop while the window is open.

use std::time::Duration;

use crate::a11y::Scheme;

/// How often the preference is re-read on Windows and macOS.
pub const POLL: Duration = Duration::from_secs(2);

/// The preference from the Windows registry value
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`
/// (`None`: the value is missing or could not be read). 0 means dark apps,
/// any other number light ones, as Windows itself treats it.
pub fn scheme_of_apps_use_light_theme(value: Option<u32>) -> Option<Scheme> {
    value.map(|v| if v == 0 { Scheme::Dark } else { Scheme::Light })
}

/// The preference from the macOS global default `AppleInterfaceStyle`
/// (`None`: the default is not set). "Dark" means dark; a missing default is
/// how macOS says light, so it is light, as is any other value.
pub fn scheme_of_interface_style(value: Option<&str>) -> Scheme {
    match value {
        Some(style) if style.trim() == "Dark" => Scheme::Dark,
        _ => Scheme::Light,
    }
}

/// Remembers the last reported preference so a poll reports only changes.
#[derive(Debug, Default)]
pub struct Follow {
    last: Option<Option<Scheme>>,
}

impl Follow {
    /// Whether `now` must be reported: the first reading always is, later ones
    /// only when they differ from the previous one.
    pub fn changed(&mut self, now: Option<Scheme>) -> bool {
        let changed = self.last != Some(now);
        self.last = Some(now);
        changed
    }
}

/// Calls `changed` with the current preference and again whenever it
/// changes, from a thread of its own that re-reads it every [`POLL`].
#[cfg(any(windows, target_os = "macos"))]
pub fn watch(changed: impl Fn(Option<Scheme>) + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("wlr-gui-appearance".into())
        .spawn(move || {
            let mut follow = Follow::default();
            loop {
                let now = read();
                if follow.changed(now) {
                    changed(now);
                }
                std::thread::sleep(POLL);
            }
        });
    if let Err(error) = spawned {
        eprintln!("wallarium-picker: system colour scheme not watched: {error}");
    }
}

/// The current preference from the registry.
#[cfg(windows)]
fn read() -> Option<Scheme> {
    scheme_of_apps_use_light_theme(windows::apps_use_light_theme())
}

/// The current preference from the user defaults.
#[cfg(target_os = "macos")]
fn read() -> Option<Scheme> {
    macos::interface_style().map(|style| scheme_of_interface_style(style.as_deref()))
}

#[cfg(windows)]
#[allow(unsafe_code)] // One registry read, `// SAFETY:` below.
mod windows {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};

    /// NUL-terminated UTF-16 of `text`, for a `PCWSTR` argument.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// `AppsUseLightTheme` of the current user, `None` when it is missing,
    /// not a DWORD or unreadable.
    pub(super) fn apps_use_light_theme() -> Option<u32> {
        let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let value = wide("AppsUseLightTheme");
        let mut data: u32 = 0;
        let mut size: u32 = 4; // size_of::<u32>()
        // SAFETY: both names are NUL-terminated UTF-16 buffers alive for the
        // call; `RRF_RT_REG_DWORD` makes the call fail rather than write more
        // than a DWORD, and `data`/`size` are a writable u32 and its size in
        // bytes; the type out-pointer may be null (documented as optional).
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut data).cast(),
                &raw mut size,
            )
        };
        (status == ERROR_SUCCESS).then_some(data)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::process::{Command, Stdio};

    /// `defaults read -g AppleInterfaceStyle`: `Some(Some(style))` when set,
    /// `Some(None)` when `defaults` ran and the default is not set (it exits
    /// non-zero), `None` when `defaults` could not run.
    pub(super) fn interface_style() -> Option<Option<String>> {
        let output = Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        Some(
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a11y::ThemeChoice;

    #[test]
    fn windows_registry_value_maps_to_a_scheme() {
        assert_eq!(scheme_of_apps_use_light_theme(Some(0)), Some(Scheme::Dark));
        assert_eq!(scheme_of_apps_use_light_theme(Some(1)), Some(Scheme::Light));
        assert_eq!(
            scheme_of_apps_use_light_theme(Some(7)),
            Some(Scheme::Light),
            "Windows treats any non-zero value as light"
        );
        assert_eq!(scheme_of_apps_use_light_theme(None), None);
    }

    #[test]
    fn macos_interface_style_maps_to_a_scheme() {
        assert_eq!(scheme_of_interface_style(Some("Dark")), Scheme::Dark);
        assert_eq!(
            scheme_of_interface_style(Some("Dark\n")),
            Scheme::Dark,
            "`defaults` ends its answer with a newline"
        );
        assert_eq!(
            scheme_of_interface_style(None),
            Scheme::Light,
            "a missing default is macOS light mode"
        );
        assert_eq!(scheme_of_interface_style(Some("Light")), Scheme::Light);
    }

    #[test]
    fn system_choice_follows_windows_and_macos_preference() {
        let light_windows = scheme_of_apps_use_light_theme(Some(1));
        assert_eq!(ThemeChoice::System.resolve(light_windows), Scheme::Light);
        let dark_windows = scheme_of_apps_use_light_theme(Some(0));
        assert_eq!(ThemeChoice::System.resolve(dark_windows), Scheme::Dark);
        let light_mac = Some(scheme_of_interface_style(None));
        assert_eq!(ThemeChoice::System.resolve(light_mac), Scheme::Light);
        let dark_mac = Some(scheme_of_interface_style(Some("Dark")));
        assert_eq!(ThemeChoice::System.resolve(dark_mac), Scheme::Dark);
        assert_eq!(
            ThemeChoice::Dark.resolve(light_windows),
            Scheme::Dark,
            "an explicit choice ignores the desktop"
        );
    }

    #[test]
    fn poll_reports_the_first_reading_and_then_only_changes() {
        let mut follow = Follow::default();
        assert!(follow.changed(None), "the first reading is reported");
        assert!(!follow.changed(None));
        assert!(follow.changed(Some(Scheme::Light)));
        assert!(!follow.changed(Some(Scheme::Light)));
        assert!(follow.changed(Some(Scheme::Dark)));
        assert!(
            follow.changed(None),
            "losing the preference is a change too"
        );
    }
}
