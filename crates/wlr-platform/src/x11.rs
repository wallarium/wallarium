//! X11 display access shared by the presentation loop, output enumeration and
//! the compositor probe: the libxcb connection, RandR outputs, the global
//! scale and the EWMH properties of the background window (decisions `platform/x11-wayland-one-binary-runtime-choice`, `platform/x11rb-direct-dependency`, `platform/x11-frame-pacing-randr-refresh`, `platform/x11-pointer-click-through`).
//!
//! The protocol facts are interpreted by pure functions (refresh from a RandR
//! mode, transform from a RandR rotation, `Xft.dpi` from `RESOURCE_MANAGER`,
//! the background window's EWMH hints), tested without an X server.

use std::{num::NonZeroU32, os::unix::net::UnixStream, sync::Arc, time::Duration};

use x11rb::{
    connection::Connection as _,
    errors::{ConnectError, ConnectionError, LibxcbLoadError, ReplyError, ReplyOrIdError},
    protocol::{
        Event,
        randr::{self, ConnectionExt as _},
        shape::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _},
    },
    reexports::x11rb_protocol::xauth::get_auth,
    rust_connection::{DefaultStream, RustConnection},
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};

use crate::{
    OutputTransform, PhysicalSize, PlatformError, SurfaceSize, display_session::Lost,
    platform::physical_size,
};

/// Instance and class in `WM_CLASS`.
pub(crate) const APPLICATION: &str = "wallarium";
/// Title of the preview window, as the Wayland xdg window has.
pub(crate) const PREVIEW_TITLE: &str = "Wallarium preview";
/// `_NET_WM_DESKTOP` value meaning "all desktops" (EWMH 1.5 §5).
pub(crate) const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;
/// Upper bound of RandR outputs considered, as `snapshot::MAX_OUTPUTS` in wlr-app.
pub(crate) const MAX_OUTPUTS: usize = 32;
/// Upper bound of the `RESOURCE_MANAGER` read, in 4-byte units (64 KiB); the
/// server truncates longer values, so nothing larger is ever transferred.
const RESOURCE_MANAGER_LONGS: u32 = 16 * 1024;
/// RandR 1.3: `GetScreenResourcesCurrent`.
const RANDR_VERSION: (u32, u32) = (1, 3);
/// SHAPE 1.1: the input shape kind.
const SHAPE_VERSION: (u16, u16) = (1, 1);
/// Xft.dpi of an unscaled X screen.
const BASE_DPI: f64 = 96.0;

x11rb::atom_manager! {
    pub(crate) Atoms: AtomsCookie {
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_STATE,
        _NET_WM_STATE_STICKY,
        _NET_WM_STATE_BELOW,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_CLIENT_LIST_STACKING,
        _NET_SUPPORTING_WM_CHECK,
        _NET_SUPPORTED,
        _NET_RESTACK_WINDOW,
        _MOTIF_WM_HINTS,
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        UTF8_STRING,
    }
}

/// Why an X11 operation failed, with the failing stage.
#[derive(Debug, thiserror::Error)]
pub(crate) enum X11Error {
    /// The X server is not reachable (no libxcb, bad `DISPLAY`, refused, auth).
    #[error("X11 {stage}: {message}")]
    Unreachable {
        stage: &'static str,
        message: String,
    },
    /// The server is reachable but a request or the connection failed.
    #[error("X11 {stage}: {message}")]
    Failed {
        stage: &'static str,
        message: String,
    },
}

impl X11Error {
    pub(crate) fn failed(stage: &'static str, error: impl std::fmt::Display) -> Self {
        Self::Failed {
            stage,
            message: error.to_string(),
        }
    }

    pub(crate) fn stage(&self) -> &'static str {
        match self {
            Self::Unreachable { stage, .. } | Self::Failed { stage, .. } => stage,
        }
    }

    /// Whether the window system itself is unavailable (`no-display` for hosts).
    pub(crate) fn is_unreachable(&self) -> bool {
        matches!(self, Self::Unreachable { .. })
    }
}

impl From<X11Error> for PlatformError {
    fn from(error: X11Error) -> Self {
        let stage = error.stage();
        let message = match error {
            X11Error::Unreachable { message, .. } | X11Error::Failed { message, .. } => message,
        };
        PlatformError::X11 { stage, message }
    }
}

/// Classifies a failed libxcb load: no libxcb means no X display for us.
fn load_error(error: &LibxcbLoadError) -> X11Error {
    X11Error::Unreachable {
        stage: "libxcb",
        message: error.to_string(),
    }
}

/// Classifies a failed connect: every connect failure (display name, socket,
/// authentication, setup) means the window system is unavailable.
fn connect_error(error: &ConnectError) -> X11Error {
    let message = match error {
        // libxcb tells neither which of the two it was nor the server's words.
        ConnectError::UnknownError => {
            "the X server does not answer or refuses this client (see DISPLAY and XAUTHORITY)"
                .into()
        }
        error => error.to_string(),
    };
    X11Error::Unreachable {
        stage: "connect",
        message,
    }
}

/// Classifies a failure after the connection was set up.
pub(crate) fn request_error(stage: &'static str, error: impl Into<RequestFailure>) -> X11Error {
    match error.into() {
        RequestFailure::Connection(error) => X11Error::failed(stage, error),
        RequestFailure::Reply(error) => X11Error::failed(stage, error),
        RequestFailure::Id(error) => X11Error::failed(stage, error),
    }
}

/// The error kinds of x11rb requests, folded into one classifier input.
pub(crate) enum RequestFailure {
    Connection(ConnectionError),
    Reply(ReplyError),
    Id(ReplyOrIdError),
}
impl From<ConnectionError> for RequestFailure {
    fn from(error: ConnectionError) -> Self {
        Self::Connection(error)
    }
}
impl From<ReplyError> for RequestFailure {
    fn from(error: ReplyError) -> Self {
        Self::Reply(error)
    }
}
impl From<ReplyOrIdError> for RequestFailure {
    fn from(error: ReplyOrIdError) -> Self {
        Self::Id(error)
    }
}

/// One connected X screen with the extensions the background needs.
pub(crate) struct Display {
    pub(crate) connection: Arc<XCBConnection>,
    pub(crate) screen: usize,
    pub(crate) root: xproto::Window,
    pub(crate) root_visual: xproto::Visualid,
    pub(crate) root_depth: u8,
    pub(crate) atoms: Atoms,
}

impl Display {
    /// Opens libxcb (at run time) and connects to `DISPLAY`; checks RandR 1.3
    /// and SHAPE 1.1, which every X server the product targets has.
    pub(crate) fn connect() -> Result<Self, X11Error> {
        // Without this x11rb panics on the first call when libxcb is missing.
        x11rb::xcb_ffi::load_libxcb().map_err(|error| load_error(&error))?;
        let (connection, screen) =
            XCBConnection::connect(None).map_err(|error| connect_error(&error))?;
        let setup = connection.setup();
        let root_screen = setup.roots.get(screen).ok_or(X11Error::Unreachable {
            stage: "connect",
            message: format!("screen {screen} is not on the display"),
        })?;
        let (root, root_visual, root_depth) = (
            root_screen.root,
            root_screen.root_visual,
            root_screen.root_depth,
        );
        let atoms = Atoms::new(&connection)
            .map_err(|error| request_error("atoms", error))?
            .reply()
            .map_err(|error| request_error("atoms", error))?;
        require_randr(&connection)?;
        Ok(Self {
            connection: Arc::new(connection),
            screen,
            root,
            root_visual,
            root_depth,
            atoms,
        })
    }

    /// Requires SHAPE 1.1 (input shapes); without it the window could not be
    /// made click-through, so the run fails instead of capturing the pointer.
    pub(crate) fn require_input_shape(&self) -> Result<(), X11Error> {
        let version = self
            .connection
            .shape_query_version()
            .map_err(|error| request_error("SHAPE", error))?
            .reply()
            .map_err(|error| request_error("SHAPE", error))?;
        if (version.major_version, version.minor_version) < SHAPE_VERSION {
            return Err(X11Error::failed(
                "SHAPE",
                format!(
                    "version {}.{} has no input shape (1.1 required)",
                    version.major_version, version.minor_version
                ),
            ));
        }
        Ok(())
    }

    /// [`watch_root`] on this display.
    pub(crate) fn watch_root(&self) -> Result<(), X11Error> {
        watch_root(&*self.connection, self.root)
    }

    /// [`outputs`] of this display.
    pub(crate) fn outputs(&self) -> Result<Vec<RandrOutput>, X11Error> {
        outputs(&*self.connection, self.root)
    }

    /// [`scale120`] of this display.
    pub(crate) fn scale120(&self) -> Result<u32, X11Error> {
        scale120(&*self.connection, self.root)
    }

    /// Creates, decorates and maps the background or preview window. The
    /// window is click-through (empty input shape): pointer input on X11 is
    /// not implemented (decision `platform/x11-pointer-click-through`).
    pub(crate) fn create_window(
        &self,
        role: WindowRole,
        geometry: CrtcGeometry,
    ) -> Result<NonZeroU32, X11Error> {
        let stage = "create window";
        let connection = &self.connection;
        let window = connection
            .generate_id()
            .map_err(|error| request_error(stage, error))?;
        connection
            .create_window(
                self.root_depth,
                window,
                self.root,
                geometry.x,
                geometry.y,
                geometry.width,
                geometry.height,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                self.root_visual,
                &xproto::CreateWindowAux::new()
                    .background_pixel(0)
                    .border_pixel(0)
                    .event_mask(xproto::EventMask::STRUCTURE_NOTIFY),
            )
            .map_err(|error| request_error(stage, error))?
            .check()
            .map_err(|error| request_error(stage, error))?;
        let id = NonZeroU32::new(window).ok_or(X11Error::failed(stage, "server gave XID 0"))?;
        if let Err(error) = self.decorate(window, role, geometry) {
            let _ = connection.destroy_window(window);
            return Err(error);
        }
        Ok(id)
    }

    fn decorate(
        &self,
        window: xproto::Window,
        role: WindowRole,
        geometry: CrtcGeometry,
    ) -> Result<(), X11Error> {
        let stage = "window properties";
        let connection = &self.connection;
        let atoms = &self.atoms;
        let fail = |error: ConnectionError| request_error(stage, error);
        let hints = WindowHints::new(role, geometry);
        let title = match role {
            WindowRole::Desktop => "Wallarium",
            WindowRole::Preview => PREVIEW_TITLE,
        };
        let atom = |name: EwmhAtom| atoms.get(name);
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                window,
                atoms._NET_WM_WINDOW_TYPE,
                xproto::AtomEnum::ATOM,
                &[atom(hints.window_type)],
            )
            .map_err(fail)?;
        let states: Vec<u32> = hints.states.iter().map(|state| atom(*state)).collect();
        if !states.is_empty() {
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    window,
                    atoms._NET_WM_STATE,
                    xproto::AtomEnum::ATOM,
                    &states,
                )
                .map_err(fail)?;
        }
        if let Some(desktop) = hints.desktop {
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    window,
                    atoms._NET_WM_DESKTOP,
                    xproto::AtomEnum::CARDINAL,
                    &[desktop],
                )
                .map_err(fail)?;
        }
        if let Some(motif) = hints.motif {
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    window,
                    atoms._MOTIF_WM_HINTS,
                    atoms._MOTIF_WM_HINTS,
                    &motif,
                )
                .map_err(fail)?;
        }
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_HINTS,
                xproto::AtomEnum::WM_HINTS,
                &hints.wm_hints,
            )
            .map_err(fail)?;
        connection
            .change_property32(
                xproto::PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_NORMAL_HINTS,
                xproto::AtomEnum::WM_SIZE_HINTS,
                &hints.normal_hints,
            )
            .map_err(fail)?;
        connection
            .change_property8(
                xproto::PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_CLASS,
                xproto::AtomEnum::STRING,
                &wm_class(),
            )
            .map_err(fail)?;
        connection
            .change_property8(
                xproto::PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_NAME,
                xproto::AtomEnum::STRING,
                title.as_bytes(),
            )
            .map_err(fail)?;
        connection
            .change_property8(
                xproto::PropMode::REPLACE,
                window,
                atoms._NET_WM_NAME,
                atoms.UTF8_STRING,
                title.as_bytes(),
            )
            .map_err(fail)?;
        // EWMH: _NET_WM_PID requires WM_CLIENT_MACHINE.
        if let Some(host) = hostname() {
            connection
                .change_property8(
                    xproto::PropMode::REPLACE,
                    window,
                    xproto::AtomEnum::WM_CLIENT_MACHINE,
                    xproto::AtomEnum::STRING,
                    host.as_bytes(),
                )
                .map_err(fail)?;
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    window,
                    atoms._NET_WM_PID,
                    xproto::AtomEnum::CARDINAL,
                    &[std::process::id()],
                )
                .map_err(fail)?;
        }
        if role == WindowRole::Preview {
            connection
                .change_property32(
                    xproto::PropMode::REPLACE,
                    window,
                    atoms.WM_PROTOCOLS,
                    xproto::AtomEnum::ATOM,
                    &[atoms.WM_DELETE_WINDOW],
                )
                .map_err(fail)?;
        }
        // Empty input shape: the pointer passes through to whatever is below.
        connection
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                xproto::ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )
            .map_err(|error| request_error("input shape", error))?
            .check()
            .map_err(|error| request_error("input shape", error))?;
        connection
            .map_window(window)
            .map_err(|error| request_error("map window", error))?
            .check()
            .map_err(|error| request_error("map window", error))
    }

    /// Moves and resizes the window to follow its output's CRTC.
    pub(crate) fn place(
        &self,
        window: xproto::Window,
        geometry: CrtcGeometry,
    ) -> Result<(), X11Error> {
        let hints = WindowHints::new(WindowRole::Desktop, geometry);
        self.connection
            .change_property32(
                xproto::PropMode::REPLACE,
                window,
                xproto::AtomEnum::WM_NORMAL_HINTS,
                xproto::AtomEnum::WM_SIZE_HINTS,
                &hints.normal_hints,
            )
            .map_err(|error| request_error("move window", error))?;
        self.connection
            .configure_window(
                window,
                &xproto::ConfigureWindowAux::new()
                    .x(i32::from(geometry.x))
                    .y(i32::from(geometry.y))
                    .width(u32::from(geometry.width))
                    .height(u32::from(geometry.height)),
            )
            .map_err(|error| request_error("move window", error))?;
        Ok(())
    }

    pub(crate) fn flush(&self) -> Result<(), X11Error> {
        self.connection
            .flush()
            .map_err(|error| request_error("flush", error))
    }
}

impl Atoms {
    fn get(&self, name: EwmhAtom) -> xproto::Atom {
        match name {
            EwmhAtom::WindowTypeDesktop => self._NET_WM_WINDOW_TYPE_DESKTOP,
            EwmhAtom::WindowTypeNormal => self._NET_WM_WINDOW_TYPE_NORMAL,
            EwmhAtom::StateSticky => self._NET_WM_STATE_STICKY,
            EwmhAtom::StateBelow => self._NET_WM_STATE_BELOW,
            EwmhAtom::StateSkipTaskbar => self._NET_WM_STATE_SKIP_TASKBAR,
            EwmhAtom::StateSkipPager => self._NET_WM_STATE_SKIP_PAGER,
        }
    }
}

/// Which window the loop shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowRole {
    /// `_NET_WM_WINDOW_TYPE_DESKTOP` on one output: the background.
    Desktop,
    /// An ordinary managed window.
    Preview,
}

/// Position and size of a CRTC (after rotation), in root pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CrtcGeometry {
    pub(crate) x: i16,
    pub(crate) y: i16,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

/// One connected RandR output that drives a CRTC.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RandrOutput {
    /// RandR output name (`eDP-1`, `XWAYLAND0`).
    pub(crate) name: String,
    /// CRTC rectangle in root coordinates (rotation applied).
    pub(crate) geometry: CrtcGeometry,
    /// Current mode size, untransformed.
    pub(crate) mode_size: Option<(u16, u16)>,
    /// Current mode refresh in mHz.
    pub(crate) refresh_mhz: Option<u32>,
    /// CRTC rotation and reflection.
    pub(crate) transform: OutputTransform,
}

/// EWMH atoms of the window hints, by meaning (testable without a server).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EwmhAtom {
    WindowTypeDesktop,
    WindowTypeNormal,
    StateSticky,
    StateBelow,
    StateSkipTaskbar,
    StateSkipPager,
}

impl EwmhAtom {
    /// The atom name as the server interns it.
    #[cfg(test)]
    fn name(self) -> &'static str {
        match self {
            Self::WindowTypeDesktop => "_NET_WM_WINDOW_TYPE_DESKTOP",
            Self::WindowTypeNormal => "_NET_WM_WINDOW_TYPE_NORMAL",
            Self::StateSticky => "_NET_WM_STATE_STICKY",
            Self::StateBelow => "_NET_WM_STATE_BELOW",
            Self::StateSkipTaskbar => "_NET_WM_STATE_SKIP_TASKBAR",
            Self::StateSkipPager => "_NET_WM_STATE_SKIP_PAGER",
        }
    }
}

/// ICCCM `WM_HINTS.flags` bit: the `input` field is set.
const WM_HINTS_INPUT: u32 = 1;
/// ICCCM `WM_SIZE_HINTS.flags` bits.
const US_POSITION: u32 = 1;
const US_SIZE: u32 = 1 << 1;
const P_POSITION: u32 = 1 << 2;
const P_SIZE: u32 = 1 << 3;
/// Motif hints: the decorations field is set; decorations 0 means none.
const MOTIF_DECORATIONS: u32 = 1 << 1;

/// Every property value of a window, decided without a server.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WindowHints {
    pub(crate) window_type: EwmhAtom,
    /// Initial `_NET_WM_STATE` (set before map, as EWMH requires).
    pub(crate) states: &'static [EwmhAtom],
    pub(crate) desktop: Option<u32>,
    /// `WM_HINTS`: 9 CARD32 (flags, input, initial state, ...).
    pub(crate) wm_hints: [u32; 9],
    /// `WM_NORMAL_HINTS`: 18 CARD32 (flags, x, y, width, height, ...).
    pub(crate) normal_hints: [u32; 18],
    /// `_MOTIF_WM_HINTS`: flags, functions, decorations, input mode, status.
    pub(crate) motif: Option<[u32; 5]>,
}

impl WindowHints {
    pub(crate) fn new(role: WindowRole, geometry: CrtcGeometry) -> Self {
        let mut normal_hints = [0; 18];
        match role {
            WindowRole::Desktop => {
                // User-specified position and size: the WM keeps the CRTC rectangle.
                normal_hints[0] = US_POSITION | US_SIZE | P_POSITION | P_SIZE;
                normal_hints[1] = geometry.x as i32 as u32;
                normal_hints[2] = geometry.y as i32 as u32;
                normal_hints[3] = u32::from(geometry.width);
                normal_hints[4] = u32::from(geometry.height);
                Self {
                    window_type: EwmhAtom::WindowTypeDesktop,
                    states: &[
                        EwmhAtom::StateSticky,
                        EwmhAtom::StateBelow,
                        EwmhAtom::StateSkipTaskbar,
                        EwmhAtom::StateSkipPager,
                    ],
                    desktop: Some(ALL_DESKTOPS),
                    // input = False: the WM never focuses the background.
                    wm_hints: [WM_HINTS_INPUT, 0, 0, 0, 0, 0, 0, 0, 0],
                    normal_hints,
                    motif: Some([MOTIF_DECORATIONS, 0, 0, 0, 0]),
                }
            }
            WindowRole::Preview => {
                normal_hints[0] = P_SIZE;
                normal_hints[3] = u32::from(geometry.width);
                normal_hints[4] = u32::from(geometry.height);
                Self {
                    window_type: EwmhAtom::WindowTypeNormal,
                    states: &[],
                    desktop: None,
                    wm_hints: [WM_HINTS_INPUT, 0, 0, 0, 0, 0, 0, 0, 0],
                    normal_hints,
                    motif: None,
                }
            }
        }
    }
}

/// `WM_CLASS`: instance and class, each NUL-terminated.
fn wm_class() -> Vec<u8> {
    let mut value = Vec::with_capacity(2 * (APPLICATION.len() + 1));
    for _ in 0..2 {
        value.extend_from_slice(APPLICATION.as_bytes());
        value.push(0);
    }
    value
}

/// This machine's name for `WM_CLIENT_MACHINE` (Linux procfs; bounded read).
fn hostname() -> Option<String> {
    use std::io::Read as _;
    let mut name = String::new();
    std::fs::File::open("/proc/sys/kernel/hostname")
        .ok()?
        .take(256)
        .read_to_string(&mut name)
        .ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Refresh of a RandR mode in mHz: `dot_clock / (htotal · vtotal)`, with the
/// vertical total doubled for double scan and halved for interlace (two
/// fields per frame). `None` for a zero total or clock (virtual outputs).
pub(crate) fn refresh_mhz(dot_clock: u32, htotal: u16, vtotal: u16, flags: u32) -> Option<u32> {
    let mut vtotal = f64::from(vtotal);
    if flags & u32::from(randr::ModeFlag::DOUBLE_SCAN) != 0 {
        vtotal *= 2.0;
    }
    if flags & u32::from(randr::ModeFlag::INTERLACE) != 0 {
        vtotal /= 2.0;
    }
    let total = f64::from(htotal) * vtotal;
    if dot_clock == 0 || total <= 0.0 {
        return None;
    }
    let mhz = (f64::from(dot_clock) * 1000.0 / total).round();
    (mhz >= 1.0 && mhz <= f64::from(u32::MAX)).then_some(mhz as u32)
}

/// RandR rotation (counter-clockwise, like `wl_output.transform`) and
/// reflection to the platform transform. Reflect X is the flip around the
/// vertical axis (`Flipped`); reflect Y equals that flip plus 180 degrees.
pub(crate) fn transform(rotation: u16) -> OutputTransform {
    let degrees: u32 = if rotation & u16::from(randr::Rotation::ROTATE90) != 0 {
        90
    } else if rotation & u16::from(randr::Rotation::ROTATE180) != 0 {
        180
    } else if rotation & u16::from(randr::Rotation::ROTATE270) != 0 {
        270
    } else {
        0
    };
    let reflect_x = rotation & u16::from(randr::Rotation::REFLECT_X) != 0;
    let reflect_y = rotation & u16::from(randr::Rotation::REFLECT_Y) != 0;
    let (flipped, degrees) = match (reflect_x, reflect_y) {
        (false, false) => (false, degrees),
        (true, false) => (true, degrees),
        (false, true) => (true, (degrees + 180) % 360),
        (true, true) => (false, (degrees + 180) % 360),
    };
    match (flipped, degrees) {
        (false, 90) => OutputTransform::Rotate90,
        (false, 180) => OutputTransform::Rotate180,
        (false, 270) => OutputTransform::Rotate270,
        (false, _) => OutputTransform::Normal,
        (true, 90) => OutputTransform::Flipped90,
        (true, 180) => OutputTransform::Flipped180,
        (true, 270) => OutputTransform::Flipped270,
        (true, _) => OutputTransform::Flipped,
    }
}

/// `Xft.dpi` from a `RESOURCE_MANAGER` value (X resource lines `name:\tvalue`).
/// The last valid entry wins, as in Xrm; non-finite or non-positive values are
/// ignored.
pub(crate) fn xft_dpi(resources: &[u8]) -> Option<f64> {
    resources
        .split(|byte| *byte == b'\n')
        .rev()
        .find_map(|line| {
            let line = std::str::from_utf8(line).ok()?;
            let (name, value) = line.split_once(':')?;
            (name.trim() == "Xft.dpi").then_some(())?;
            let dpi: f64 = value.trim().parse().ok()?;
            (dpi.is_finite() && dpi > 0.0).then_some(dpi)
        })
}

/// Scale in 1/120 units for a DPI (96 is 1.0), limited to 0.5..=8.
pub(crate) fn scale120_from_dpi(dpi: f64) -> u32 {
    ((dpi / BASE_DPI * 120.0).round() as u32).clamp(60, 960)
}

/// Surface size of a window: the physical size is the window in pixels (the
/// swapchain must match it exactly); the logical size is it divided by the
/// global scale, rounded.
pub(crate) fn surface_size(
    physical: (u32, u32),
    scale120: u32,
) -> Result<SurfaceSize, PlatformError> {
    let logical = |pixels: u32| {
        (u64::from(pixels) * 120 + u64::from(scale120) / 2) / u64::from(scale120.max(1))
    };
    let extent = 1..=16384;
    if !extent.contains(&physical.0) || !extent.contains(&physical.1) {
        return Err(PlatformError::Geometry);
    }
    let css = [logical(physical.0), logical(physical.1)];
    let css = [
        u32::try_from(css[0])
            .map_err(|_| PlatformError::Geometry)?
            .max(1),
        u32::try_from(css[1])
            .map_err(|_| PlatformError::Geometry)?
            .max(1),
    ];
    Ok(SurfaceSize {
        physical: PhysicalSize {
            width: physical.0,
            height: physical.1,
        },
        css_size: css,
        scale120,
    })
}

/// Window size of a preview with a logical size, at the global scale.
pub(crate) fn preview_pixels(
    logical: (u32, u32),
    scale120: u32,
) -> Result<CrtcGeometry, PlatformError> {
    let physical = physical_size(logical, scale120)?;
    Ok(CrtcGeometry {
        x: 0,
        y: 0,
        width: u16::try_from(physical.width).map_err(|_| PlatformError::Geometry)?,
        height: u16::try_from(physical.height).map_err(|_| PlatformError::Geometry)?,
    })
}

/// Requires RandR 1.3, which every X server the product targets has.
pub(crate) fn require_randr(
    connection: &impl x11rb::connection::Connection,
) -> Result<(), X11Error> {
    let randr = connection
        .randr_query_version(RANDR_VERSION.0, RANDR_VERSION.1)
        .map_err(|error| request_error("RandR", error))?
        .reply()
        .map_err(|error| request_error("RandR", error))?;
    if (randr.major_version, randr.minor_version) < RANDR_VERSION {
        return Err(X11Error::failed(
            "RandR",
            format!(
                "version {}.{} is older than the required 1.3",
                randr.major_version, randr.minor_version
            ),
        ));
    }
    Ok(())
}

/// Subscribes the root window to output changes and `RESOURCE_MANAGER`.
pub(crate) fn watch_root(
    connection: &impl x11rb::connection::Connection,
    root: xproto::Window,
) -> Result<(), X11Error> {
    connection
        .randr_select_input(
            root,
            randr::NotifyMask::SCREEN_CHANGE
                | randr::NotifyMask::CRTC_CHANGE
                | randr::NotifyMask::OUTPUT_CHANGE,
        )
        .map_err(|error| request_error("RandR events", error))?
        .check()
        .map_err(|error| request_error("RandR events", error))?;
    connection
        .change_window_attributes(
            root,
            &xproto::ChangeWindowAttributesAux::new()
                .event_mask(xproto::EventMask::PROPERTY_CHANGE),
        )
        .map_err(|error| request_error("root events", error))?
        .check()
        .map_err(|error| request_error("root events", error))
}

/// The connected outputs with a CRTC, in RandR order, at most [`MAX_OUTPUTS`].
pub(crate) fn outputs(
    connection: &impl x11rb::connection::Connection,
    root: xproto::Window,
) -> Result<Vec<RandrOutput>, X11Error> {
    let stage = "RandR outputs";
    let resources = connection
        .randr_get_screen_resources_current(root)
        .map_err(|error| request_error(stage, error))?
        .reply()
        .map_err(|error| request_error(stage, error))?;
    let timestamp = resources.config_timestamp;
    // Pipeline every output request, then every CRTC request: two round trips.
    let infos = resources
        .outputs
        .iter()
        .take(MAX_OUTPUTS)
        .map(|output| connection.randr_get_output_info(*output, timestamp))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| request_error(stage, error))?
        .into_iter()
        .map(|cookie| cookie.reply())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| request_error(stage, error))?;
    let active: Vec<_> = infos
        .into_iter()
        .filter(|info| info.connection == randr::Connection::CONNECTED && info.crtc != 0)
        .collect();
    let crtcs = active
        .iter()
        .map(|info| connection.randr_get_crtc_info(info.crtc, timestamp))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| request_error(stage, error))?
        .into_iter()
        .map(|cookie| cookie.reply())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| request_error(stage, error))?;
    Ok(active
        .into_iter()
        .zip(crtcs)
        .filter(|(_, crtc)| crtc.mode != 0 && crtc.width > 0 && crtc.height > 0)
        .map(|(info, crtc)| {
            let mode = resources.modes.iter().find(|mode| mode.id == crtc.mode);
            RandrOutput {
                name: String::from_utf8_lossy(&info.name).into_owned(),
                geometry: CrtcGeometry {
                    x: crtc.x,
                    y: crtc.y,
                    width: crtc.width,
                    height: crtc.height,
                },
                mode_size: mode.map(|mode| (mode.width, mode.height)),
                refresh_mhz: mode.and_then(|mode| {
                    refresh_mhz(
                        mode.dot_clock,
                        mode.htotal,
                        mode.vtotal,
                        u32::from(mode.mode_flags),
                    )
                }),
                transform: transform(u16::from(crtc.rotation)),
            }
        })
        .collect())
}

/// The global scale in 1/120 units from `Xft.dpi` in `RESOURCE_MANAGER`;
/// 120 when it is absent or unusable. X11 has no per-output scale.
pub(crate) fn scale120(
    connection: &impl x11rb::connection::Connection,
    root: xproto::Window,
) -> Result<u32, X11Error> {
    let reply = connection
        .get_property(
            false,
            root,
            xproto::AtomEnum::RESOURCE_MANAGER,
            xproto::AtomEnum::STRING,
            0,
            RESOURCE_MANAGER_LONGS,
        )
        .map_err(|error| request_error("RESOURCE_MANAGER", error))?
        .reply()
        .map_err(|error| request_error("RESOURCE_MANAGER", error))?;
    Ok(xft_dpi(&reply.value).map_or(120, scale120_from_dpi))
}

/// How the X server refuses a client it has no room for.
const NO_ROOM: &[u8] = b"Maximum number of clients reached";

/// This process as a client of one X session, over one connection after
/// another.
pub(crate) struct SessionClient {
    display: u16,
    screen: usize,
    /// The name and the data of the authorization the server has accepted.
    accepted: Option<(Vec<u8>, Vec<u8>)>,
}

impl SessionClient {
    pub(crate) fn new(display: u16, screen: usize) -> Self {
        Self {
            display,
            screen,
            accepted: None,
        }
    }

    /// The root window of the session's screen.
    pub(crate) fn root(&self, connection: &RustConnection) -> xproto::Window {
        // The introduction fails for a screen the server does not have.
        connection.setup().roots[self.screen].root
    }

    /// Introduces this process to the server at the other end of `stream`: with
    /// the authorization it has accepted before, else with that of the
    /// environment. A display manager can reset its server instead of ending
    /// it, and gives the next session an authorization of its own.
    ///
    /// # Errors
    /// [`Lost::Replaced`] when the server does not accept any more what it has
    /// accepted before, [`Lost::Refused`] when it did not accept this client in
    /// the first place, [`Lost::Closed`] when it went away meanwhile.
    pub(crate) fn connect(&mut self, stream: UnixStream) -> Result<RustConnection, Lost> {
        let introduce = || {
            let (stream, (family, address)) = DefaultStream::from_unix_stream(stream)?;
            let authorization = self.accepted.clone().unwrap_or_else(|| {
                // As x11rb itself: without a readable one, try without any.
                let found = get_auth(family, &address, self.display);
                found.ok().flatten().unwrap_or_default()
            });
            let (name, data) = authorization.clone();
            RustConnection::connect_to_stream_with_auth_info(stream, self.screen, name, data)
                .map(|connection| (connection, authorization))
        };
        match introduce() {
            Ok((connection, authorization)) => {
                self.accepted = Some(authorization);
                Ok(connection)
            }
            Err(ConnectError::IoError(_)) => Err(Lost::Closed),
            Err(ConnectError::SetupFailed(refusal)) if refusal.reason.starts_with(NO_ROOM) => {
                Err(Lost::Refused)
            }
            Err(ConnectError::SetupFailed(_) | ConnectError::SetupAuthenticate(_))
                if self.accepted.is_some() =>
            {
                Err(Lost::Replaced)
            }
            Err(_) => Err(Lost::Refused),
        }
    }
}

/// Hands every event of `connection` to `event` until `stop` becomes readable.
/// Once the queue is empty, `drained` runs before the thread sleeps; it returns
/// whether it asked the server something, which may have queued events.
///
/// # Errors
/// How the connection was lost.
pub(crate) fn follow_events(
    connection: &RustConnection,
    stop: &UnixStream,
    mut event: impl FnMut(&Event),
    mut drained: impl FnMut() -> Result<bool, X11Error>,
) -> Result<(), Lost> {
    // Whatever fails on a connection its server has closed failed for that.
    let lost = || {
        if crate::wayland_watch::hung_up(connection.stream()) {
            Lost::Closed
        } else {
            Lost::Refused
        }
    };
    loop {
        while let Some(next) = connection.poll_for_event().map_err(|_| lost())? {
            event(&next);
        }
        if drained().map_err(|_| lost())? {
            continue;
        }
        connection.flush().map_err(|_| lost())?;
        if !crate::desktop::x11::wait(stop, connection.stream()).map_err(|_| lost())? {
            return Ok(());
        }
    }
}

/// Runs `connect` on its own thread and waits at most `timeout`: libxcb has no
/// connect or reply timeout, and a stalled server must not block a caller
/// beyond its deadline. A late thread finishes on its own and is detached.
pub(crate) fn bounded<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> Result<T, X11Error> + Send + 'static,
) -> Result<Option<T>, X11Error> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("x11-query".into())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .map_err(|error| X11Error::failed("thread", error))?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result.map(Some),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(X11Error::failed(
            "thread",
            "query thread ended without a result",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_follows_the_mode_timings() {
        // CVT 1920x1080@60 (148.5 MHz, 2200x1125) and a 59.951 Hz laptop panel.
        assert_eq!(refresh_mhz(148_500_000, 2200, 1125, 0), Some(60_000));
        assert_eq!(refresh_mhz(138_500_000, 2080, 1111, 0), Some(59_934));
        // Interlace halves the vertical total, double scan doubles it.
        let interlace = u32::from(randr::ModeFlag::INTERLACE);
        let double = u32::from(randr::ModeFlag::DOUBLE_SCAN);
        assert_eq!(refresh_mhz(74_250_000, 2200, 1125, interlace), Some(60_000));
        assert_eq!(refresh_mhz(148_500_000, 2200, 1125, double), Some(30_000));
        // A virtual output with no timings reports no refresh.
        assert_eq!(refresh_mhz(0, 2200, 1125, 0), None);
        assert_eq!(refresh_mhz(148_500_000, 0, 1125, 0), None);
        assert_eq!(refresh_mhz(148_500_000, 2200, 0, 0), None);
    }

    #[test]
    fn rotation_maps_to_the_counter_clockwise_transform() {
        let r = |bits: randr::Rotation| u16::from(bits);
        assert_eq!(
            transform(r(randr::Rotation::ROTATE0)),
            OutputTransform::Normal
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE90)),
            OutputTransform::Rotate90
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE180)),
            OutputTransform::Rotate180
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE270)),
            OutputTransform::Rotate270
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE0 | randr::Rotation::REFLECT_X)),
            OutputTransform::Flipped
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE90 | randr::Rotation::REFLECT_X)),
            OutputTransform::Flipped90
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE0 | randr::Rotation::REFLECT_Y)),
            OutputTransform::Flipped180
        );
        assert_eq!(
            transform(r(randr::Rotation::ROTATE0
                | randr::Rotation::REFLECT_X
                | randr::Rotation::REFLECT_Y)),
            OutputTransform::Rotate180
        );
        // No rotation bit at all reads as no rotation.
        assert_eq!(transform(0), OutputTransform::Normal);
    }

    #[test]
    fn xft_dpi_is_read_from_resource_lines() {
        assert_eq!(xft_dpi(b"Xft.dpi:\t96\n"), Some(96.0));
        assert_eq!(
            xft_dpi(b"Xcursor.size:\t24\nXft.antialias:\t1\nXft.dpi:\t144\nXft.hinting:\t1\n"),
            Some(144.0)
        );
        assert_eq!(xft_dpi(b"Xft.dpi: 120\nXft.dpi:\t192\n"), Some(192.0));
        for invalid in [
            &b""[..],
            b"Xft.dpi",
            b"Xft.dpi:\tlarge\n",
            b"Xft.dpi:\t-96\n",
            b"Xft.dpi:\tNaN\n",
            b"Xft.dpix:\t96\n",
            b"*dpi:\t96\n",
            b"Xft.dpi:\t\xff\n",
        ] {
            assert_eq!(xft_dpi(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn scale_comes_from_dpi_within_limits() {
        assert_eq!(scale120_from_dpi(96.0), 120);
        assert_eq!(scale120_from_dpi(144.0), 180);
        assert_eq!(scale120_from_dpi(192.0), 240);
        assert_eq!(scale120_from_dpi(1.0), 60);
        assert_eq!(scale120_from_dpi(100_000.0), 960);
    }

    #[test]
    fn surface_keeps_the_window_pixels_exactly() {
        let size = surface_size((1920, 1080), 180).expect("valid");
        assert_eq!(
            size.physical,
            PhysicalSize {
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(size.css_size, [1280, 720]);
        assert_eq!(size.scale120, 180);
        // Rounded, never zero.
        assert_eq!(surface_size((1, 1), 960).expect("valid").css_size, [1, 1]);
        assert_eq!(
            surface_size((1281, 801), 120).expect("valid").css_size,
            [1281, 801]
        );
        assert!(matches!(
            surface_size((0, 10), 120),
            Err(PlatformError::Geometry)
        ));
        assert!(matches!(
            surface_size((16385, 10), 120),
            Err(PlatformError::Geometry)
        ));
    }

    #[test]
    fn desktop_window_hints_follow_ewmh() {
        let geometry = CrtcGeometry {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let hints = WindowHints::new(WindowRole::Desktop, geometry);
        assert_eq!(hints.window_type.name(), "_NET_WM_WINDOW_TYPE_DESKTOP");
        let states: Vec<_> = hints.states.iter().map(|state| state.name()).collect();
        assert_eq!(
            states,
            [
                "_NET_WM_STATE_STICKY",
                "_NET_WM_STATE_BELOW",
                "_NET_WM_STATE_SKIP_TASKBAR",
                "_NET_WM_STATE_SKIP_PAGER"
            ]
        );
        assert_eq!(hints.desktop, Some(0xFFFF_FFFF));
        // WM_HINTS: the input flag is set and input is False.
        assert_eq!(&hints.wm_hints[..2], &[1, 0]);
        // WM_NORMAL_HINTS: user position and size, the CRTC rectangle (x is signed).
        assert_eq!(hints.normal_hints[0], 0b1111);
        assert_eq!(hints.normal_hints[1] as i32, -1920);
        assert_eq!(&hints.normal_hints[2..5], &[0, 1920, 1080]);
        // No decorations.
        assert_eq!(hints.motif, Some([2, 0, 0, 0, 0]));
        assert_eq!(wm_class(), b"wallarium\0wallarium\0");
    }

    #[test]
    fn preview_window_is_an_ordinary_window() {
        let geometry = CrtcGeometry {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        let hints = WindowHints::new(WindowRole::Preview, geometry);
        assert_eq!(hints.window_type.name(), "_NET_WM_WINDOW_TYPE_NORMAL");
        assert!(hints.states.is_empty());
        assert_eq!(hints.desktop, None);
        assert_eq!(hints.motif, None);
        assert_eq!(hints.normal_hints[0], 1 << 3);
        assert_eq!(&hints.normal_hints[3..5], &[800, 600]);
        let geometry = preview_pixels((800, 600), 180).expect("valid");
        assert_eq!((geometry.width, geometry.height), (1200, 900));
    }

    #[test]
    fn connect_failures_mean_no_display_and_later_failures_do_not() {
        let unreachable = connect_error(&ConnectError::UnknownError);
        assert!(unreachable.is_unreachable());
        assert_eq!(unreachable.stage(), "connect");
        let unreachable = load_error(&LibxcbLoadError::OpenLibError(
            "libxcb.so.1".into(),
            "not found".into(),
        ));
        assert!(unreachable.is_unreachable());
        assert_eq!(unreachable.stage(), "libxcb");
        let failed = request_error("RandR outputs", ConnectionError::UnknownError);
        assert!(!failed.is_unreachable());
        let platform = PlatformError::from(failed);
        assert!(
            matches!(
                platform,
                PlatformError::X11 {
                    stage: "RandR outputs",
                    ..
                }
            ),
            "{platform:?}"
        );
        assert!(platform.to_string().starts_with("X11 RandR outputs: "));
    }

    #[test]
    fn bounded_query_returns_none_after_the_deadline() {
        let late = bounded(Duration::from_millis(10), || {
            std::thread::sleep(Duration::from_millis(200));
            Ok(1)
        });
        assert!(matches!(late, Ok(None)));
        assert!(matches!(
            bounded(Duration::from_secs(5), || Ok(7)),
            Ok(Some(7))
        ));
        let failed = bounded::<()>(Duration::from_secs(5), || Err(X11Error::failed("x", "y")));
        assert!(matches!(failed, Err(X11Error::Failed { stage: "x", .. })));
    }

    /// Manual check on a live X server (rootful Xwayland in the report):
    /// `DISPLAY=:N cargo test -p wlr-platform live_inspect -- --ignored --nocapture`.
    /// Prints every top-level window with our `WM_CLASS`: geometry, window
    /// type, state, desktop and the input-shape rectangles (empty means the
    /// pointer passes through).
    #[test]
    #[ignore = "needs a running X server with the background window"]
    fn live_inspect_background_window() {
        use x11rb::protocol::shape::ConnectionExt as _;
        let display = Display::connect().expect("connect");
        let connection = &display.connection;
        let atom_name = |atom: u32| {
            connection
                .get_atom_name(atom)
                .expect("request")
                .reply()
                .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
                .unwrap_or_else(|_| format!("#{atom}"))
        };
        let property = |window: u32, atom: u32| {
            connection
                .get_property(false, window, atom, xproto::AtomEnum::ANY, 0, 64)
                .expect("request")
                .reply()
                .expect("property")
        };
        println!("outputs: {:#?}", display.outputs().expect("outputs"));
        println!("scale120: {}", display.scale120().expect("scale"));
        let tree = connection
            .query_tree(display.root)
            .expect("request")
            .reply()
            .expect("tree");
        let mut found = 0;
        for window in tree.children {
            let class = property(window, u32::from(xproto::AtomEnum::WM_CLASS));
            if !class.value.starts_with(APPLICATION.as_bytes()) {
                continue;
            }
            found += 1;
            let geometry = connection
                .get_geometry(window)
                .expect("request")
                .reply()
                .expect("geometry");
            let attributes = connection
                .get_window_attributes(window)
                .expect("request")
                .reply()
                .expect("attributes");
            let atoms = |atom: u32| -> Vec<String> {
                property(window, atom)
                    .value32()
                    .map(|values| values.map(atom_name).collect())
                    .unwrap_or_default()
            };
            let input = connection
                .shape_get_rectangles(window, shape::SK::INPUT)
                .expect("request")
                .reply()
                .expect("input shape");
            let desktop: Vec<u32> = property(window, display.atoms._NET_WM_DESKTOP)
                .value32()
                .map(Iterator::collect)
                .unwrap_or_default();
            println!(
                "window 0x{window:x}: {}x{}+{}+{} map_state={:?}",
                geometry.width, geometry.height, geometry.x, geometry.y, attributes.map_state
            );
            println!(
                "  _NET_WM_WINDOW_TYPE = {:?}",
                atoms(display.atoms._NET_WM_WINDOW_TYPE)
            );
            println!("  _NET_WM_STATE = {:?}", atoms(display.atoms._NET_WM_STATE));
            println!("  _NET_WM_DESKTOP = {desktop:x?}");
            println!(
                "  input shape: {} rectangles {:?}",
                input.rectangles.len(),
                input.rectangles
            );
        }
        assert!(found > 0, "no window with WM_CLASS {APPLICATION}");
    }
}
