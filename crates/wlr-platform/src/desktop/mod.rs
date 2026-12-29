//! Desktop layout and idle adapters.

use std::{
    borrow::Cow, collections::BTreeMap, io, num::TryFromIntError, path::PathBuf, task::Waker,
};

use serde_json::Value;
#[cfg(target_os = "linux")]
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};

#[cfg(target_os = "linux")]
mod coverage;
#[cfg(target_os = "linux")]
mod gnome;
#[cfg(target_os = "linux")]
mod hyprland;
#[cfg(target_os = "linux")]
mod idle_watch;
#[cfg(not(target_os = "linux"))]
#[path = "idle_watch_unsupported.rs"]
mod idle_watch;
#[cfg(target_os = "linux")]
mod ipc;
#[cfg(target_os = "linux")]
mod kwin;
#[cfg(target_os = "linux")]
mod kwin_script;
#[cfg(target_os = "linux")]
pub(crate) mod layers;
#[cfg(target_os = "linux")]
mod mutter_idle;
#[cfg(target_os = "linux")]
mod niri;
#[cfg(target_os = "linux")]
mod plasma;
#[cfg(not(target_os = "linux"))]
#[path = "plasma_unsupported.rs"]
mod plasma;
#[cfg(target_os = "linux")]
pub(crate) mod reconnect;
#[cfg(target_os = "linux")]
mod shell_feed;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
mod sway;
#[cfg(target_os = "linux")]
mod window_snapshot;
#[cfg(target_os = "linux")]
mod wlr;
#[cfg(target_os = "linux")]
pub(crate) mod x11;
#[cfg(target_os = "linux")]
mod x11_idle;

pub use idle_watch::IdleWatch;
pub use plasma::PlasmaDesktop;

/// Wallpaper visibility of one output as a layout source classifies it.
/// `Unknown` never sets a reason: the wallpaper counts as open and runs at
/// its full rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    /// The wallpaper is visible.
    Open,
    /// Windows cover enough of the output to hide the wallpaper.
    Occluded,
    /// A fullscreen window covers the output.
    Fullscreen,
    /// The source cannot classify this output.
    Unknown,
}

impl Visibility {
    /// Whether the wallpaper is occluded or covered by a fullscreen window.
    pub fn is_hidden(self) -> bool {
        matches!(self, Self::Occluded | Self::Fullscreen)
    }

    /// The classification name shown in status.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Occluded => "occluded",
            Self::Fullscreen => "fullscreen",
            Self::Unknown => "unknown",
        }
    }
}

/// Logical output size, equal to the wallpaper layer-surface size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    /// Logical width.
    pub width: f64,
    /// Logical height.
    pub height: f64,
}

/// One classification of a layout source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layout {
    /// Grows per connection.
    pub epoch: u64,
    /// Grows per published change of the classification.
    pub revision: u64,
    /// `None` while the source has no layout (connecting, lost).
    pub visibility: Option<BTreeMap<String, Visibility>>,
}

/// Per-output layout of a compositor adapter. The niri and the snapshot
/// (sway, Hyprland) adapters implement it; tests substitute a settable
/// source. `epoch` grows per connection,
/// `revision` per published change of the classification.
pub trait LayoutSource: Send {
    /// The latest classification when its `(epoch, revision)` differs from
    /// `seen`; otherwise `None`, at the cost of one lock and no allocation.
    fn changed_since(&self, seen: Option<(u64, u64)>) -> Option<Layout>;
    /// Bounded diagnostic shown in status.
    fn status(&self) -> Value;
    /// The watched outputs and their logical sizes (`None` while the worker
    /// has not bound a surface: that output stays `Unknown`). Outputs absent
    /// from `outputs` stop being watched.
    fn set_outputs(&self, outputs: &BTreeMap<String, Option<Size>>);
}

/// The compositor layout adapter this desktop offers, chosen by which IPC
/// socket or desktop the session environment names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutEndpoint {
    /// niri IPC socket (`NIRI_SOCKET`).
    Niri(PathBuf),
    /// A compositor that reports layout through snapshots.
    Snapshot(Adapter),
}

impl LayoutEndpoint {
    /// Starts the adapter's reader thread and returns its layout source.
    ///
    /// # Errors
    /// Returns an error if the stop socket or reader thread could not be created.
    #[cfg(target_os = "linux")]
    pub fn start(&self, waker: Waker) -> Result<Box<dyn LayoutSource>, DesktopError> {
        Ok(match self {
            Self::Niri(socket) => Box::new(niri::Monitor::start(socket.clone(), waker)?),
            Self::Snapshot(adapter) => Box::new(snapshot::Monitor::start(adapter.clone(), waker)?),
        })
    }

    /// No layout adapter is available on this operating system.
    ///
    /// # Errors
    /// Always returns [`DesktopError::Unsupported`].
    #[cfg(not(target_os = "linux"))]
    pub fn start(&self, _waker: Waker) -> Result<Box<dyn LayoutSource>, DesktopError> {
        Err(DesktopError::Unsupported)
    }
}

/// Which compositor protocol the snapshot monitor speaks, with its socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adapter {
    /// i3-ipc socket (`SWAYSOCK`).
    Sway(PathBuf),
    /// Hyprland instance directory holding `.socket.sock` and `.socket2.sock`.
    Hyprland(PathBuf),
    /// KWin over the D-Bus session bus.
    KWin {
        /// The session bus socket.
        bus: PathBuf,
        /// The private directory for the script file.
        runtime: PathBuf,
    },
    /// GNOME Shell with this engine's extension, over the D-Bus session bus
    /// (the bus socket).
    Gnome(PathBuf),
    /// An X11 display (`DISPLAY`) with an EWMH window manager.
    X11(String),
    /// `zwlr_foreign_toplevel_manager_v1` on the Wayland display of the
    /// process (decision `platform/wlr-foreign-toplevel-layout`).
    ForeignToplevel,
}

/// Where a desktop reports idle time when not through `ext-idle-notify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleSource {
    /// The XSync `IDLETIME` counter of this X display.
    X11(String),
    /// Mutter's idle monitor on the session bus at this socket (GNOME).
    Mutter(PathBuf),
}

/// Connects to the session bus socket of this user.
#[cfg(target_os = "linux")]
pub(crate) fn connect_session_bus(
    bus: &std::path::Path,
) -> Result<std::os::unix::net::UnixStream, DesktopError> {
    ipc::connect_owned(bus, "D-Bus session bus")
}

/// A KWin session whose wallpaper shares the desktop with plasmashell
/// ([`PlasmaDesktop`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlasmaEndpoint {
    /// The session bus socket.
    pub bus: PathBuf,
    /// The private directory for the script file.
    pub runtime: PathBuf,
}

/// Largest `DISPLAY` value accepted from the environment.
const MAX_DISPLAY: usize = 255;

/// Whether `display` can be a `DISPLAY` value for the adapter.
pub fn valid_display(display: &str) -> bool {
    !display.is_empty() && display.len() <= MAX_DISPLAY && !display.chars().any(char::is_control)
}

/// niri layout fixtures and source setup for host tests.
#[cfg(all(feature = "test-support", target_os = "linux"))]
pub mod test_support {
    use super::{LayoutSource, PathBuf, niri};

    pub use niri::layout::{
        Detector,
        fixtures::{HALF, OUT, SIZE, floating, tiled, workspace},
    };

    /// Starts a niri test source on a private socket without a waker.
    ///
    /// # Panics
    /// Panics if the stop socket or reader thread could not be created.
    pub fn niri_source(path: PathBuf) -> Box<dyn LayoutSource> {
        Box::new(niri::Monitor::spawn_at(path, None))
    }
}

/// The fake session bus and helpers for the tests of `crate::gnome`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod fixtures {
    pub(crate) use super::{
        gnome::EXTENSION as GNOME_FEED,
        shell_feed::fake::{Answer, FakeSessionBus},
        sway::tests::{temp_dir, wait_until},
    };
}

/// An adapter could not start or communicate with the desktop session.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DesktopError {
    /// No desktop adapter is available on this operating system.
    #[error("no desktop adapter on this OS")]
    Unsupported,
    /// A filesystem, socket or thread operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A Unix system call failed.
    #[cfg(unix)]
    #[error(transparent)]
    Errno(#[from] rustix::io::Errno),
    /// An IPC message could not be decoded as JSON.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A protocol length or timeout did not fit its destination type.
    #[error(transparent)]
    IntegerConversion(#[from] TryFromIntError),
    /// The X11 display could not be opened.
    #[cfg(target_os = "linux")]
    #[error(transparent)]
    X11Connect(#[from] ConnectError),
    /// The X11 connection failed.
    #[cfg(target_os = "linux")]
    #[error(transparent)]
    X11Connection(#[from] ConnectionError),
    /// An X11 request failed.
    #[cfg(target_os = "linux")]
    #[error(transparent)]
    X11Reply(#[from] ReplyError),
    /// An X11 resource ID could not be allocated.
    #[cfg(target_os = "linux")]
    #[error(transparent)]
    X11ReplyOrId(#[from] ReplyOrIdError),
    /// The foreign-toplevel watcher failed.
    #[error(transparent)]
    Toplevel(#[from] crate::ToplevelError),
    /// The adapter rejected its configuration or a protocol message.
    #[error("{0}")]
    Message(Cow<'static, str>),
    /// What the adapter was doing when the underlying error occurred.
    #[error("{message}")]
    Context {
        /// The operation that failed.
        message: Cow<'static, str>,
        /// The cause of the failure.
        #[source]
        source: Box<Self>,
    },
}
