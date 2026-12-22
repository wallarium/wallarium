//! The factory side of the desktop signals seam (decision
//! `platform/desktop-signals-seam`): what this process can reach on its
//! desktop ([`Environment`], read once at startup) and which adapter starts
//! each source. [`Signals`](super::Signals) only asks it to start a source
//! and sees the running source through [`wlr_platform::desktop::LayoutSource`]
//! (layout) or the adapter's snapshot (idle, lock, battery).
//!
//! The only OS split is [`Environment::detect`]: Linux reads the session
//! variables and system paths; every other OS gets
//! [`Environment::unsupported`], in which no source is reachable and each
//! reports `Unavailable` (no reason, full rate).
use std::{path::PathBuf, time::Duration};

use serde_json::{Value, json};
use wlr_platform::{
    dbus,
    desktop::{Adapter, IdleSource, LayoutEndpoint, PlasmaEndpoint, valid_display},
};

/// An X11 session first (no `WAYLAND_DISPLAY`/`WAYLAND_SOCKET`, a
/// `DISPLAY`: the background is an X11 window, decision `platform/x11-wayland-one-binary-runtime-choice`, so a stale
/// compositor socket in the environment does not count, and Plasma on
/// X11 is read over EWMH too). Otherwise `NIRI_SOCKET`, then `SWAYSOCK`,
/// then `HYPRLAND_INSTANCE_SIGNATURE` (under `$XDG_RUNTIME_DIR/hypr`),
/// then a KDE session (`KDE` in `XDG_CURRENT_DESKTOP`, or
/// `KDE_SESSION_VERSION`) with a session bus; `None` when none is set or
/// valid. Whether KWin is on that bus (or an EWMH window manager on the
/// display) is the adapter's business: until it is, the layout stays
/// unknown.
pub(crate) fn layout_from_vars(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<LayoutEndpoint> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY").is_none()
        && set("WAYLAND_SOCKET").is_none()
        && let Some(display) = set("DISPLAY")
    {
        return display
            .into_string()
            .ok()
            .filter(|display| valid_display(display))
            .map(|display| LayoutEndpoint::Snapshot(Adapter::X11(display)));
    }
    if let Some(socket) = set("NIRI_SOCKET") {
        return Some(LayoutEndpoint::Niri(PathBuf::from(socket)));
    }
    if let Some(socket) = set("SWAYSOCK") {
        return Some(LayoutEndpoint::Snapshot(Adapter::Sway(PathBuf::from(
            socket,
        ))));
    }
    if set("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return hyprland(&set);
    }
    kwin(&set)
}

fn hyprland(set: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<LayoutEndpoint> {
    let signature = set("HYPRLAND_INSTANCE_SIGNATURE")?;
    let runtime = PathBuf::from(set("XDG_RUNTIME_DIR")?);
    // The signature is one path component chosen by Hyprland.
    let valid = signature.to_str().is_some_and(|signature| {
        signature.len() <= 128
            && signature != "."
            && signature != ".."
            && signature
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    });
    (valid && runtime.is_absolute())
        .then(|| LayoutEndpoint::Snapshot(Adapter::Hyprland(runtime.join("hypr").join(signature))))
}

/// KWin in a KDE session: the session bus from
/// `DBUS_SESSION_BUS_ADDRESS` (a `unix:path=` entry), else
/// `$XDG_RUNTIME_DIR/bus`; the script goes to the private runtime
/// directory under `$XDG_RUNTIME_DIR`.
fn kwin(set: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<LayoutEndpoint> {
    let kde = set("XDG_CURRENT_DESKTOP").is_some_and(|desktops| {
        desktops.to_str().is_some_and(|desktops| {
            desktops
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("KDE"))
        })
    }) || set("KDE_SESSION_VERSION").is_some();
    if !kde {
        return None;
    }
    let PlasmaEndpoint { bus, runtime } = kwin_scripts(set)?;
    Some(LayoutEndpoint::Snapshot(Adapter::KWin { bus, runtime }))
}

/// What a script in KWin needs: the session bus and the private directory
/// for the script file.
fn kwin_scripts(set: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<PlasmaEndpoint> {
    let runtime = PathBuf::from(set("XDG_RUNTIME_DIR")?);
    if !runtime.is_absolute() {
        return None;
    }
    Some(PlasmaEndpoint {
        bus: dbus::session_bus(set)?,
        runtime: runtime.join(wlr_control::discovery::RUNTIME_DIR_NAME),
    })
}

/// KWin's scripting for the wallpaper's place next to Plasma's desktop: by
/// the compositor `profile`, which also types the wallpaper's surface, never
/// by the session variables, which may be left over from another session.
pub(crate) fn plasma(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    profile: Option<wlr_platform::CompositorProfile>,
) -> Option<PlasmaEndpoint> {
    if profile != Some(wlr_platform::CompositorProfile::KWin) {
        return None;
    }
    kwin_scripts(&|name: &str| var(name).filter(|value| !value.is_empty()))
}

/// [`layout_from_vars`], else, on a Wayland display whose compositor
/// advertises `zwlr_foreign_toplevel_manager_v1` version 2
/// (`foreign_toplevel`, from the startup registry probe), the
/// foreign-toplevel adapter (fullscreen only, decision
/// `platform/wlr-foreign-toplevel-layout`). A compositor IPC always wins:
/// it also reports occlusion.
pub(crate) fn select_layout(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    foreign_toplevel: bool,
) -> Option<LayoutEndpoint> {
    let wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|name| var(name).is_some_and(|value| !value.is_empty()));
    layout_from_vars(&var).or_else(|| {
        (wayland && foreign_toplevel).then_some(LayoutEndpoint::Snapshot(Adapter::ForeignToplevel))
    })
}

/// An X11 session (no Wayland display, a valid `DISPLAY`, the rule of
/// decision `platform/x11-wayland-one-binary-runtime-choice`): its display and session bus socket.
pub(crate) fn x11_session(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<(String, Option<PathBuf>)> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY").is_some() || set("WAYLAND_SOCKET").is_some() {
        return None;
    }
    let display = set("DISPLAY")?
        .into_string()
        .ok()
        .filter(|display| valid_display(display))?;
    Some((display, dbus::session_bus(set)))
}

/// Where idle comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdleEndpoint {
    /// `ext-idle-notify` on the Wayland display.
    Wayland,
    /// A source of the desktop itself.
    Desktop(IdleSource),
}

/// What this process can reach on the desktop it runs in, read once at
/// startup ([`Environment::detect`]). Tests substitute [`Environment::none`]
/// so that no unit test reaches the live compositor, display or system bus.
#[derive(Debug, Clone)]
pub(crate) struct Environment {
    /// Compositor layout adapter.
    pub(crate) layout: Option<LayoutEndpoint>,
    /// KWin's scripting, when the compositor is KWin.
    pub(crate) plasma: Option<PlasmaEndpoint>,
    /// A Wayland display to ask for `ext-idle-notify`.
    pub(crate) wayland: bool,
    /// The X display of an X11 session, for the XSync idle counter.
    pub(crate) x11: Option<String>,
    /// The system bus socket and the session whose `LockedHint` is watched.
    pub(crate) system_bus: Option<(PathBuf, String)>,
    /// The session bus socket of an X11 session, where its screensaver
    /// announces the lock (decision `platform/x11-lock-logind-or-screensaver`).
    pub(crate) session_bus: Option<PathBuf>,
    /// sysfs `power_supply` class (`None`: no battery source on this OS)
    /// and whether kernel uevents trigger re-reads.
    pub(crate) power_supply: Option<PathBuf>,
    pub(crate) uevents: bool,
    /// Whether the platform provides the other-audio watcher.
    pub(crate) other_audio: bool,
    /// The compositor profile wlr-platform detected at startup (Wayland or
    /// X11 session); the workers
    /// detect it again on their own connections (same registry, same answer).
    pub(crate) compositor: Option<Compositor>,
}

/// Compositor profile for status: name, layer namespace of the background
/// surface and where the profile came from (decision `manager/layer-surface-namespace-profile`).
#[derive(Debug, Clone)]
pub(crate) struct Compositor {
    profile: wlr_platform::CompositorProfile,
    source: wlr_platform::ProfileSource,
    probe_error: Option<String>,
    /// The registry advertised `zwlr_foreign_toplevel_manager_v1` (v2+).
    foreign_toplevel: bool,
}

impl Compositor {
    /// How long the startup registry probe may wait for the compositor.
    const PROBE: Duration = Duration::from_secs(1);

    fn detect() -> Self {
        Self::from(wlr_platform::detect_compositor(Self::PROBE))
    }

    pub(crate) fn status(&self) -> Value {
        json!({"profile":self.profile.name(),"layer_namespace":self.profile.layer_namespace(),
            "source":self.source.name(),"probe_error":self.probe_error})
    }
}

impl From<wlr_platform::CompositorDetection> for Compositor {
    fn from(detection: wlr_platform::CompositorDetection) -> Self {
        Self {
            profile: detection.profile,
            source: detection.source,
            probe_error: detection
                .probe_error
                .map(|error| format!("{:#}", anyhow::Error::from(error))),
            foreign_toplevel: detection.foreign_toplevel,
        }
    }
}

impl Environment {
    /// The desktop of this process on Linux: its environment variables, the
    /// startup registry probe and the standard system paths.
    #[cfg(target_os = "linux")]
    pub(crate) fn detect() -> Self {
        use super::super::{power_supply, session_lock};

        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let wayland = set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET");
        // wlr-platform picks X11 by the same rule (decision `platform/x11-wayland-one-binary-runtime-choice`).
        let x11 = !wayland && set("DISPLAY");
        let (display, session_bus) = x11_session(|name| std::env::var_os(name)).unzip();
        let compositor = (wayland || x11).then(Compositor::detect);
        let foreign_toplevel = compositor
            .as_ref()
            .is_some_and(|compositor| compositor.foreign_toplevel);
        Self {
            plasma: plasma(
                |name| std::env::var_os(name),
                compositor.as_ref().map(|compositor| compositor.profile),
            ),
            layout: select_layout(|name| std::env::var_os(name), foreign_toplevel),
            wayland,
            x11: display,
            system_bus: Some((session_lock::system_bus(), session_lock::session_id())),
            session_bus: session_bus.flatten(),
            power_supply: Some(PathBuf::from(power_supply::SYSFS)),
            uevents: true,
            other_audio: true,
            compositor,
        }
    }

    /// No desktop adapter for this OS: every source is unavailable.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn detect() -> Self {
        Self::unsupported()
    }

    /// Nothing reachable and nothing to read: every source reports
    /// `Unavailable`, status shows no compositor and no power source. The
    /// environment of an OS without desktop adapters.
    #[cfg_attr(
        all(target_os = "linux", not(test)),
        expect(dead_code, reason = "the environment of other OSes and of unit tests")
    )]
    pub(crate) fn unsupported() -> Self {
        Self {
            layout: None,
            plasma: None,
            wayland: false,
            x11: None,
            system_bus: None,
            session_bus: None,
            power_supply: None,
            uevents: false,
            other_audio: false,
            compositor: None,
        }
    }
    /// The environment a manager starts with: [`Self::detect`], except in
    /// unit tests, which never reach the live compositor, display or bus.
    pub(crate) fn for_manager() -> Self {
        #[cfg(not(test))]
        {
            Self::detect()
        }
        #[cfg(test)]
        {
            Self::none()
        }
    }
    /// Nothing reachable but an absent sysfs: every source except the
    /// battery is unavailable, the battery watcher runs and stays unknown.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            power_supply: Some(PathBuf::from("/nonexistent/wlr-test-power-supply")),
            ..Self::unsupported()
        }
    }

    /// The idle source: `ext-idle-notify` on a Wayland display, else the
    /// XSync counter of an X11 session.
    pub(crate) fn idle_endpoint(&self) -> Option<IdleEndpoint> {
        if self.wayland {
            Some(IdleEndpoint::Wayland)
        } else {
            self.x11
                .clone()
                .map(|display| IdleEndpoint::Desktop(IdleSource::X11(display)))
        }
    }
}
