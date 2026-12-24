//! Run-time choice of the Linux window-system backend (decision `platform/x11-wayland-one-binary-runtime-choice`).
//!
//! Wayland and X11 live in one Linux binary, so the choice cannot be a
//! `#[cfg]`. The rule is one for every entry point (`run`, output enumeration,
//! compositor probe): Wayland when the environment names a Wayland display,
//! otherwise X11 when it names an X display, otherwise Wayland, whose connect
//! then fails exactly as it did before X11 existed. A Wayland session also sets
//! `DISPLAY` (Xwayland), so `DISPLAY` alone never outranks Wayland.

use std::ffi::OsStr;

/// The window system a run, enumeration or probe talks to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Wayland,
    X11,
}

impl Backend {
    /// The window system as error messages name it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Wayland => "Wayland",
            Self::X11 => "X11",
        }
    }

    /// The backend for this process environment.
    pub(crate) fn from_env() -> Self {
        Self::select(|name| std::env::var_os(name))
    }

    /// The rule over an environment lookup; empty values count as unset (as
    /// in wlr-app's `Environment::detect`).
    pub(crate) fn select(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        let set = |name: &str| var(name).is_some_and(|value| !OsStr::is_empty(&value));
        if set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET") {
            Self::Wayland
        } else if set("DISPLAY") {
            Self::X11
        } else {
            Self::Wayland
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Backend;
    use std::ffi::OsString;

    fn select(vars: &[(&str, &str)]) -> Backend {
        Backend::select(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn wayland_display_wins_over_xwayland_display() {
        // A Wayland session also exports DISPLAY for Xwayland.
        assert_eq!(
            select(&[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":0")]),
            Backend::Wayland
        );
        assert_eq!(
            select(&[("WAYLAND_SOCKET", "5"), ("DISPLAY", ":0")]),
            Backend::Wayland
        );
        assert_eq!(
            select(&[("WAYLAND_DISPLAY", "wayland-1")]),
            Backend::Wayland
        );
    }

    #[test]
    fn display_alone_selects_x11() {
        assert_eq!(select(&[("DISPLAY", ":0")]), Backend::X11);
        assert_eq!(select(&[("DISPLAY", "host:10.0")]), Backend::X11);
    }

    #[test]
    fn empty_values_count_as_unset() {
        assert_eq!(
            select(&[("WAYLAND_DISPLAY", ""), ("DISPLAY", ":9")]),
            Backend::X11
        );
        assert_eq!(
            select(&[
                ("WAYLAND_DISPLAY", ""),
                ("WAYLAND_SOCKET", ""),
                ("DISPLAY", ":9")
            ]),
            Backend::X11
        );
        // Nothing usable: Wayland, so the connect error stays the one it was.
        assert_eq!(select(&[("DISPLAY", "")]), Backend::Wayland);
        assert_eq!(select(&[]), Backend::Wayland);
    }
}
