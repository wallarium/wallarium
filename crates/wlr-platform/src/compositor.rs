//! Compositor profile: the few behaviours that differ between compositors and
//! that the background surface has to follow.
//!
//! On Wayland the profile comes from the registry of the connection that
//! creates the surface. `XDG_CURRENT_DESKTOP` is only a fallback for a reader
//! that has no registry (the manager's status when its probe fails); it never
//! decides the namespace of a surface. In an X11 session (`crate::backend`) the
//! profile is `X11`: there is no layer shell and so no namespace.

use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
use smithay_client_toolkit::reexports::{
    calloop::EventLoop, calloop_wayland_source::WaylandSource,
};
#[cfg(target_os = "linux")]
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    backend::protocol::ProtocolError,
    protocol::{wl_callback, wl_registry},
};

/// Global that KWin advertises to every client and no other known compositor
/// does: KWin v6.8.3 `wayland_server.cpp` creates `PlasmaShellInterface`
/// unconditionally and does not list it in `restrictedInterfaces` (so even
/// sandboxed clients see it). `org_kde_kwin_*` is not a marker: niri, for
/// one, advertises `org_kde_kwin_server_decoration_manager`.
const KWIN_MARKER: &str = "org_kde_plasma_shell";

/// Global of Mutter (GNOME) for GTK. Mutter is the compositor that has it and
/// no layer shell.
const MUTTER_MARKER: &str = "gtk_shell1";
const LAYER_SHELL: &str = "zwlr_layer_shell_v1";

/// Global of `wlr-foreign-toplevel-management`; version 2 adds the
/// fullscreen state the desktop layout adapter needs (decision
/// `platform/wlr-foreign-toplevel-layout`).
#[cfg(target_os = "linux")]
const FOREIGN_TOPLEVEL: &str = "zwlr_foreign_toplevel_manager_v1";

/// Global of `xdg-toplevel-tag`, in Mutter since 49.
#[cfg(target_os = "linux")]
const WINDOW_TAGS: &str = "xdg_toplevel_tag_manager_v1";

/// Protocol global that announces the session lock (decision
/// `platform/hyprland-lock-notify`).
#[cfg(target_os = "linux")]
const LOCK_NOTIFY: &str = "hyprland_lock_notifier_v1";

/// Namespace of the background surface outside KWin. User layer rules (niri
/// `layer-rule`, for example) match on it, so it does not change.
pub(crate) const DEFAULT_NAMESPACE: &str = "wallarium";

/// Dedicated input layer, outside exact-match rules for the visible background.
#[cfg(any(target_os = "linux", test))]
pub(crate) const INPUT_NAMESPACE: &str = "wallarium-input";

/// Compositor behaviour the background surface depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositorProfile {
    /// KWin (KDE Plasma). It derives the window type of a layer surface from
    /// its namespace (`layershellv1window.cpp`, `scopeToType`): any namespace
    /// other than the listed ones is a Normal window, which "show desktop"
    /// hides. The namespace `desktop` makes the surface the desktop.
    KWin,
    /// Every other layer-shell compositor.
    Generic,
    /// Mutter (GNOME). It has no layer shell: the background is an xdg window
    /// that the engine's GNOME Shell extension keeps on the desktop (decision
    /// `platform/gnome-desktop-window-and-extension`).
    Mutter,
    /// An X11 session: the background is a `_NET_WM_WINDOW_TYPE_DESKTOP`
    /// window, no layer shell and no namespace (decisions `manager/layer-surface-namespace-profile`, `platform/x11-wayland-one-binary-runtime-choice`).
    X11,
}

/// Where a profile came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileSource {
    /// The Wayland registry of the connection.
    Registry,
    /// `XDG_CURRENT_DESKTOP`, used only without a registry.
    CurrentDesktop,
    /// The process talks to an X server (`DISPLAY` without a Wayland display).
    X11Display,
}

impl CompositorProfile {
    /// Profile of the compositor that advertises `interfaces`.
    pub fn from_globals<'a>(interfaces: impl IntoIterator<Item = &'a str>) -> Self {
        let (mut kwin, mut mutter, mut layer_shell) = (false, false, false);
        for name in interfaces {
            kwin |= name == KWIN_MARKER;
            mutter |= name == MUTTER_MARKER;
            layer_shell |= name == LAYER_SHELL;
        }
        if kwin {
            Self::KWin
        } else if mutter && !layer_shell {
            Self::Mutter
        } else {
            Self::Generic
        }
    }

    /// Fallback profile from `XDG_CURRENT_DESKTOP` (a `:`-separated list):
    /// KWin when it lists `KDE`, Mutter when it lists `GNOME`. Only for a
    /// reader without a registry.
    pub fn from_current_desktop(value: &str) -> Self {
        let lists = |name| value.split(':').any(|desktop| desktop == name);
        if lists("KDE") {
            Self::KWin
        } else if lists("GNOME") {
            Self::Mutter
        } else {
            Self::Generic
        }
    }

    /// Stable name for status and logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::KWin => "kwin",
            Self::Generic => "generic",
            Self::Mutter => "mutter",
            Self::X11 => "x11",
        }
    }

    /// Layer-shell namespace of the background surface; `None` on Mutter and
    /// X11, which have no layer shell.
    pub fn layer_namespace(self) -> Option<&'static str> {
        match self {
            Self::KWin => Some("desktop"),
            Self::Generic => Some(DEFAULT_NAMESPACE),
            Self::Mutter | Self::X11 => None,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn input_layer_namespace(self) -> Option<&'static str> {
        match self {
            Self::Generic => Some(INPUT_NAMESPACE),
            Self::KWin | Self::Mutter | Self::X11 => None,
        }
    }
}

impl ProfileSource {
    /// Stable name for status.
    pub fn name(self) -> &'static str {
        match self {
            Self::Registry => "registry",
            Self::CurrentDesktop => "xdg-current-desktop",
            Self::X11Display => "x11-display",
        }
    }
}

/// A profile with its source, for status.
#[derive(Debug)]
pub struct CompositorDetection {
    /// Detected profile.
    pub profile: CompositorProfile,
    /// Where it came from.
    pub source: ProfileSource,
    /// Why the registry was not read, when the fallback was used.
    pub probe_error: Option<ProbeError>,
    /// The registry advertised `zwlr_foreign_toplevel_manager_v1` version 2
    /// or later (false when it was not read).
    pub foreign_toplevel: bool,
    /// The registry advertised `xdg_toplevel_tag_manager_v1`, which the
    /// background needs on GNOME; `None` when it was not read.
    pub window_tags: Option<bool>,
    /// The registry advertised `hyprland_lock_notifier_v1` (false when it was
    /// not read).
    pub lock_notify: bool,
}

/// Whether a background could be shown now on a desktop with this profile and
/// [`CompositorDetection::window_tags`]. Only GNOME can refuse: it needs
/// version 49 and the engine's extension, which is looked up on the session
/// bus. A registry that was not read refuses nothing.
///
/// # Errors
/// [`crate::PlatformError`] naming what is missing.
#[cfg_attr(
    not(target_os = "linux"),
    allow(unused_variables, reason = "only a Linux desktop can refuse")
)]
pub fn check_background(
    profile: CompositorProfile,
    window_tags: Option<bool>,
) -> Result<(), crate::PlatformError> {
    #[cfg(target_os = "linux")]
    if profile == CompositorProfile::Mutter
        && let Some(window_tags) = window_tags
    {
        crate::gnome::check(window_tags)?;
    }
    Ok(())
}

/// Profile of the compositor for a reader without its own connection: the
/// registry over a short-lived connection ([`probe_compositor`]); only when
/// that fails, `XDG_CURRENT_DESKTOP`. In an X11 session the profile is `X11`
/// whether or not the display answered; a failed probe is reported with it.
pub fn detect_compositor(timeout: Duration) -> CompositorDetection {
    #[cfg(target_os = "linux")]
    if crate::backend::Backend::from_env() == crate::backend::Backend::X11 {
        return x11_detection(probe_compositor(timeout));
    }
    let probe = probe_registry(timeout);
    let foreign_toplevel = probe
        .as_ref()
        .is_ok_and(|registry| registry.foreign_toplevel);
    let lock_notify = probe.as_ref().is_ok_and(|registry| registry.lock_notify);
    let window_tags = probe.as_ref().ok().map(|registry| registry.window_tags);
    let probe = probe.map(|registry| registry.profile);
    let current_desktop = probe
        .is_err()
        .then(|| std::env::var("XDG_CURRENT_DESKTOP").ok())
        .flatten();
    CompositorDetection {
        foreign_toplevel,
        window_tags,
        lock_notify,
        ..resolve(probe, current_desktop.as_deref())
    }
}

/// What the registry probe saw (off Linux there is no registry to see).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Registry {
    profile: CompositorProfile,
    foreign_toplevel: bool,
    window_tags: bool,
    lock_notify: bool,
}

/// An X11 session is X11 whatever the probe said; the probe only explains a
/// failure (an unreachable display is not a different desktop).
#[cfg(target_os = "linux")]
fn x11_detection(probe: Result<CompositorProfile, ProbeError>) -> CompositorDetection {
    CompositorDetection {
        profile: CompositorProfile::X11,
        source: ProfileSource::X11Display,
        probe_error: probe.err(),
        foreign_toplevel: false,
        window_tags: None,
        lock_notify: false,
    }
}

/// The registry decides when it was read; `current_desktop` only otherwise.
fn resolve(
    probe: Result<CompositorProfile, ProbeError>,
    current_desktop: Option<&str>,
) -> CompositorDetection {
    match probe {
        Ok(profile) => CompositorDetection {
            profile,
            source: ProfileSource::Registry,
            probe_error: None,
            foreign_toplevel: false,
            window_tags: None,
            lock_notify: false,
        },
        Err(error) => CompositorDetection {
            profile: CompositorProfile::from_current_desktop(current_desktop.unwrap_or_default()),
            source: ProfileSource::CurrentDesktop,
            probe_error: Some(error),
            foreign_toplevel: false,
            window_tags: None,
            lock_notify: false,
        },
    }
}

/// Why [`probe_compositor`] failed.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// No Wayland display is reachable.
    #[cfg(target_os = "linux")]
    #[error("no Wayland display")]
    NoDisplay(#[source] wayland_client::ConnectError),
    /// The registry did not arrive before the deadline.
    #[error("Wayland registry did not arrive within {0:?}")]
    Timeout(Duration),
    /// The X display did not answer, or not before the deadline.
    #[cfg(target_os = "linux")]
    #[error("X11 display: {0}")]
    X11(String),
    /// The compositor reported a protocol error.
    #[cfg(target_os = "linux")]
    #[error("Wayland protocol error while reading the registry")]
    Protocol(#[source] ProtocolError),
    /// The connection or the local event loop failed.
    #[error("Wayland I/O failed while reading the registry")]
    Io(#[source] std::io::Error),
    /// No compositor registry to read on this OS (decision `platform/cfg-module-boundary`).
    #[cfg(not(target_os = "linux"))]
    #[error("no compositor registry on this OS")]
    Unsupported,
}

/// Reads the registry over a short-lived connection (no binds) and returns
/// the profile, waiting at most `timeout` after connecting. In an X11 session
/// (`DISPLAY` without a Wayland display) it connects to the X server instead,
/// within `timeout` in total, and answers `X11`.
///
/// # Errors
///
/// [`ProbeError`] when no display is reachable, the registry is late or the
/// connection fails.
pub fn probe_compositor(timeout: Duration) -> Result<CompositorProfile, ProbeError> {
    probe_registry(timeout).map(|registry| registry.profile)
}

/// [`probe_compositor`] with the globals the desktop signals look for.
#[cfg(target_os = "linux")]
fn probe_registry(timeout: Duration) -> Result<Registry, ProbeError> {
    if crate::backend::Backend::from_env() == crate::backend::Backend::X11 {
        return probe_x11(timeout).map(|profile| Registry {
            profile,
            foreign_toplevel: false,
            window_tags: false,
            lock_notify: false,
        });
    }
    let deadline = Instant::now() + timeout;
    let connection = Connection::connect_to_env().map_err(ProbeError::NoDisplay)?;
    let queue = connection.new_event_queue::<Probe>();
    let qh = queue.handle();
    let display = connection.display();
    let _registry = display.get_registry(&qh, ());
    display.sync(&qh, ());
    let mut events = EventLoop::<Probe>::try_new().map_err(|e| ProbeError::Io(e.into()))?;
    WaylandSource::new(connection.clone(), queue)
        .insert(events.handle())
        .map_err(|e| ProbeError::Io(e.error.into()))?;
    let mut state = Probe::default();
    while !state.complete {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProbeError::Timeout(timeout));
        }
        events.dispatch(Some(remaining), &mut state).map_err(|e| {
            connection
                .protocol_error()
                .map_or_else(|| ProbeError::Io(e.into()), ProbeError::Protocol)
        })?;
    }
    Ok(Registry {
        profile: CompositorProfile::from_globals(state.globals.iter().map(|(name, _)| &**name)),
        foreign_toplevel: state
            .globals
            .iter()
            .any(|(name, version)| name == FOREIGN_TOPLEVEL && *version >= 2),
        window_tags: state.globals.iter().any(|(name, _)| name == WINDOW_TAGS),
        lock_notify: state.globals.iter().any(|(name, _)| name == LOCK_NOTIFY),
    })
}

#[cfg(target_os = "linux")]
fn probe_x11(timeout: Duration) -> Result<CompositorProfile, ProbeError> {
    match crate::x11::bounded(timeout, || crate::x11::Display::connect().map(drop)) {
        Ok(Some(())) => Ok(CompositorProfile::X11),
        Ok(None) => Err(ProbeError::X11(format!("no answer within {timeout:?}"))),
        Err(error) => Err(ProbeError::X11(error.to_string())),
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Probe {
    /// Interface and version of every advertised global.
    globals: Vec<(String, u32)>,
    complete: bool,
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            interface, version, ..
        } = event
        {
            state.globals.push((interface, version));
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_callback::WlCallback, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.complete = true;
        }
    }
}

/// No compositor registry on this OS: always [`ProbeError::Unsupported`].
#[cfg(not(target_os = "linux"))]
fn probe_registry(_timeout: Duration) -> Result<Registry, ProbeError> {
    Err(ProbeError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::{CompositorProfile, DEFAULT_NAMESPACE, ProbeError, ProfileSource, resolve};
    use std::time::Duration;

    /// Globals a nested KWin v6.8.3 advertised to an ordinary client (subset).
    const KWIN: &[&str] = &[
        "wl_compositor",
        "zwlr_layer_shell_v1",
        "org_kde_kwin_server_decoration_manager",
        "org_kde_plasma_shell",
        "ext_idle_notifier_v1",
    ];
    /// Globals of niri 25.x as `wayland-info` lists them on the author's
    /// machine (subset; it has a KDE decoration global, but no plasma shell).
    const NIRI: &[&str] = &[
        "wl_compositor",
        "zwlr_layer_shell_v1",
        "org_kde_kwin_server_decoration_manager",
        "ext_idle_notifier_v1",
        "ext_workspace_manager_v1",
        "mutter_x11_interop",
    ];

    #[test]
    fn plasma_shell_global_selects_kwin_and_desktop_namespace() {
        let profile = CompositorProfile::from_globals(KWIN.iter().copied());
        assert_eq!(profile, CompositorProfile::KWin);
        assert_eq!(profile.layer_namespace(), Some("desktop"));
        assert_eq!(profile.name(), "kwin");
    }

    #[test]
    fn niri_keeps_the_namespace_its_layer_rules_match() {
        let profile = CompositorProfile::from_globals(NIRI.iter().copied());
        assert_eq!(profile, CompositorProfile::Generic);
        assert_eq!(profile.layer_namespace(), Some("wallarium"));
        assert_eq!(DEFAULT_NAMESPACE, "wallarium");
    }

    /// Globals of Mutter 50.1 (subset), as an ordinary client sees them.
    const MUTTER: &[&str] = &[
        "wl_compositor",
        "xdg_wm_base",
        "gtk_shell1",
        "mutter_x11_interop",
        "xdg_toplevel_tag_manager_v1",
    ];

    #[test]
    fn gtk_shell_without_layer_shell_selects_mutter() {
        let profile = CompositorProfile::from_globals(MUTTER.iter().copied());
        assert_eq!(profile, CompositorProfile::Mutter);
        assert_eq!(profile.name(), "mutter");
        assert_eq!(profile.layer_namespace(), None);
        assert_eq!(profile.input_layer_namespace(), None);
        // A compositor that offers a layer shell gets a layer surface, with or
        // without GTK's shell and wherever the global stands in the registry.
        for globals in [
            ["gtk_shell1", "zwlr_layer_shell_v1"],
            ["zwlr_layer_shell_v1", "gtk_shell1"],
        ] {
            assert_eq!(
                CompositorProfile::from_globals(globals),
                CompositorProfile::Generic
            );
        }
        assert_eq!(
            CompositorProfile::from_current_desktop("ubuntu:GNOME"),
            CompositorProfile::Mutter
        );
    }

    #[test]
    fn only_the_exact_marker_counts() {
        for globals in [
            &[][..],
            &[
                "org_kde_kwin_server_decoration_manager",
                "org_kde_kwin_idle",
            ][..],
            &["org_kde_plasma_shell_surface", "xorg_kde_plasma_shell"][..],
        ] {
            assert_eq!(
                CompositorProfile::from_globals(globals.iter().copied()),
                CompositorProfile::Generic,
                "{globals:?}"
            );
        }
    }

    #[test]
    fn input_layer_namespace_is_outside_the_exact_backdrop_rule() {
        let profile = CompositorProfile::Generic;
        let input = profile.input_layer_namespace();
        assert_eq!(input, Some("wallarium-input"));
        assert_eq!(profile.layer_namespace(), Some("wallarium"));
        assert_ne!(input, profile.layer_namespace());
        assert_eq!(CompositorProfile::KWin.input_layer_namespace(), None);
        assert_eq!(CompositorProfile::X11.input_layer_namespace(), None);
    }

    #[test]
    fn registry_wins_over_current_desktop() {
        // A stale `XDG_CURRENT_DESKTOP=KDE` (left in the systemd user
        // environment by an earlier Plasma session) must not move a niri
        // surface out of its layer rules.
        let detected = resolve(Ok(CompositorProfile::Generic), Some("KDE"));
        assert_eq!(detected.profile, CompositorProfile::Generic);
        assert_eq!(detected.source, ProfileSource::Registry);
        assert!(detected.probe_error.is_none());
        let detected = resolve(Ok(CompositorProfile::KWin), Some("niri"));
        assert_eq!(detected.profile, CompositorProfile::KWin);
        assert_eq!(detected.source, ProfileSource::Registry);
    }

    #[test]
    fn current_desktop_is_the_fallback_without_a_registry() {
        let late = || Err(ProbeError::Timeout(Duration::from_secs(1)));
        let detected = resolve(late(), Some("KDE"));
        assert_eq!(detected.profile, CompositorProfile::KWin);
        assert_eq!(detected.source, ProfileSource::CurrentDesktop);
        assert!(matches!(detected.probe_error, Some(ProbeError::Timeout(_))));
        let detected = resolve(late(), None);
        assert_eq!(detected.profile, CompositorProfile::Generic);
        assert_eq!(detected.source, ProfileSource::CurrentDesktop);
    }

    #[test]
    fn current_desktop_is_only_a_list_match() {
        for (value, expected) in [
            ("KDE", CompositorProfile::KWin),
            ("niri:KDE", CompositorProfile::KWin),
            ("niri", CompositorProfile::Generic),
            ("", CompositorProfile::Generic),
            ("kde", CompositorProfile::Generic),
            ("KDE-like", CompositorProfile::Generic),
        ] {
            assert_eq!(
                CompositorProfile::from_current_desktop(value),
                expected,
                "{value:?}"
            );
        }
    }

    #[test]
    fn x11_profile_has_no_layer_namespace_and_names_its_source() {
        assert_eq!(CompositorProfile::X11.name(), "x11");
        assert_eq!(CompositorProfile::X11.layer_namespace(), None);
        assert_eq!(ProfileSource::X11Display.name(), "x11-display");
        // A registry never yields X11: only the session decides it.
        assert_ne!(
            CompositorProfile::from_globals(NIRI.iter().copied()),
            CompositorProfile::X11
        );
        let detected = super::x11_detection(Ok(CompositorProfile::X11));
        assert_eq!(detected.profile, CompositorProfile::X11);
        assert_eq!(detected.source, ProfileSource::X11Display);
        assert!(detected.probe_error.is_none());
        // An unreachable X display is still an X11 session, with the reason.
        let detected = super::x11_detection(Err(ProbeError::X11("refused".into())));
        assert_eq!(detected.profile, CompositorProfile::X11);
        assert_eq!(detected.source, ProfileSource::X11Display);
        assert_eq!(
            detected.probe_error.map(|error| error.to_string()),
            Some("X11 display: refused".into())
        );
    }
}
