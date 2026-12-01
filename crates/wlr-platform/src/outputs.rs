//! One-shot enumeration of desktop outputs.
//!
//! No GPU, no surfaces. On Wayland a short-lived connection binds `wl_output`
//! and, when present, `zxdg_output_manager_v1`, collects the initial state of
//! every output and closes. In an X11 session (`crate::backend`) it reads the
//! RandR outputs that drive a CRTC and the global scale (`Xft.dpi`). On macOS
//! the outputs are the `NSScreen`s (`appkit_screen.rs`, decision `platform/macos-output-name-localized`).

use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
use smithay_client_toolkit::reexports::{
    calloop::EventLoop,
    calloop_wayland_source::WaylandSource,
    protocols::xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
#[cfg(target_os = "linux")]
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::protocol::ProtocolError,
    protocol::{wl_callback, wl_output, wl_registry},
};

use crate::PhysicalSize;

#[cfg(target_os = "linux")]
/// Highest `wl_output` version this module understands (v4 adds `name`/`description`).
const WL_OUTPUT_MAX_VERSION: u32 = 4;
#[cfg(target_os = "linux")]
/// Highest `zxdg_output_manager_v1` version this module understands.
const XDG_OUTPUT_MANAGER_MAX_VERSION: u32 = 3;
#[cfg(target_os = "linux")]
/// Denominator of the scale grid; the same 1/120 step `wp_fractional_scale_v1` uses.
const SCALE_DENOMINATOR: f64 = 120.0;

/// Why output enumeration failed.
#[derive(Debug, thiserror::Error)]
pub enum OutputsError {
    /// No display of the session's window system is reachable (`backend` is
    /// `Wayland` or `X11`): variable unset, socket missing, refused, no libxcb.
    #[error("no {backend} display")]
    NoDisplay {
        /// Window system that was asked.
        backend: &'static str,
        /// Why it could not be reached.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },
    /// The display did not deliver the complete output state before the deadline.
    #[error("output enumeration did not finish within {0:?}")]
    Timeout(Duration),
    /// The compositor reported a protocol error on the connection.
    #[cfg(target_os = "linux")]
    #[error("Wayland protocol error during output enumeration")]
    Protocol(#[source] ProtocolError),
    /// The connection or the local event loop failed.
    #[error("Wayland I/O failed during output enumeration")]
    Io(#[source] std::io::Error),
    /// The X server refused a request or the connection failed.
    #[cfg(target_os = "linux")]
    #[error("X11 output enumeration failed: {0}")]
    X11(String),
    /// AppKit refused the query: `NSScreen` is readable only on the main
    /// thread of the process (decision `platform/macos-output-name-localized`).
    #[cfg(target_os = "macos")]
    #[error("AppKit output enumeration: {0}")]
    AppKit(&'static str),
    /// No output source for this OS (decision `platform/cfg-module-boundary`).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[error("no output source on this OS")]
    Unsupported,
}

/// `wl_output.transform`: rotation counter-clockwise, optionally after a flip
/// around the vertical axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OutputTransform {
    /// No transform.
    Normal,
    /// 90 degrees.
    Rotate90,
    /// 180 degrees.
    Rotate180,
    /// 270 degrees.
    Rotate270,
    /// Flipped.
    Flipped,
    /// Flipped, then 90 degrees.
    Flipped90,
    /// Flipped, then 180 degrees.
    Flipped180,
    /// Flipped, then 270 degrees.
    Flipped270,
}

impl OutputTransform {
    /// Whether the transform swaps the horizontal and vertical axes (90 and 270 variants).
    pub fn swaps_axes(self) -> bool {
        matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::Flipped90 | Self::Flipped270
        )
    }

    /// Maps the protocol value; values outside the protocol enum read as `Normal`.
    #[cfg(target_os = "linux")]
    pub(crate) fn from_protocol(value: WEnum<wl_output::Transform>) -> Self {
        use wl_output::Transform as T;
        match value {
            WEnum::Value(T::Normal) => Self::Normal,
            WEnum::Value(T::_90) => Self::Rotate90,
            WEnum::Value(T::_180) => Self::Rotate180,
            WEnum::Value(T::_270) => Self::Rotate270,
            WEnum::Value(T::Flipped) => Self::Flipped,
            WEnum::Value(T::Flipped90) => Self::Flipped90,
            WEnum::Value(T::Flipped180) => Self::Flipped180,
            WEnum::Value(T::Flipped270) => Self::Flipped270,
            _ => Self::Normal,
        }
    }
}

/// Where [`OutputDescription::scale`] came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScaleSource {
    /// Current mode size divided by the `xdg_output` logical size.
    Fractional,
    /// The integer `wl_output.scale` (no usable `xdg_output` logical size or mode).
    Integer,
    /// One scale for the whole X screen (`Xft.dpi`); X11 has no per-output scale.
    Global,
    /// `NSScreen.backingScaleFactor` (macOS: 1, 2 or 3 per screen).
    Backing,
}

/// Output position and size in compositor logical units (`xdg_output`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogicalGeometry {
    /// Left edge in the global logical space.
    pub x: i32,
    /// Top edge in the global logical space.
    pub y: i32,
    /// Logical width (after transform).
    pub width: u32,
    /// Logical height (after transform).
    pub height: u32,
}

/// One desktop output as the compositor reported it. Fields the compositor did
/// not report are `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputDescription {
    /// Connector name (`DP-1`): `wl_output.name`, else `xdg_output.name`.
    pub name: String,
    /// Human-readable description.
    pub description: Option<String>,
    /// Manufacturer from `wl_output.geometry`; empty strings read as absent.
    pub make: Option<String>,
    /// Model from `wl_output.geometry`; empty strings read as absent.
    pub model: Option<String>,
    /// Logical position and size; absent without `xdg_output` or with a zero size.
    pub logical: Option<LogicalGeometry>,
    /// Current mode in pixels, untransformed (as the mode is advertised).
    pub physical: Option<PhysicalSize>,
    /// Output scale.
    ///
    /// With [`ScaleSource::Fractional`] it is the current mode width (height for
    /// 90/270 transforms, so the axis matches the logical width) divided by the
    /// `xdg_output` logical width, rounded to the nearest 1/120 — the step of
    /// `wp_fractional_scale_v1`, which cannot be queried without a surface. This
    /// absorbs the compositor rounding the logical size to whole units
    /// (2560 / 1707 reads as 1.5). Otherwise it is the integer `wl_output.scale`
    /// (1 when not reported).
    pub scale: f64,
    /// How `scale` was obtained.
    pub scale_source: ScaleSource,
    /// Current mode refresh rate in mHz; absent when the compositor reports 0.
    pub refresh_mhz: Option<u32>,
    /// Output transform.
    pub transform: OutputTransform,
}

#[cfg(target_os = "linux")]
/// Lists desktop outputs through a dedicated short-lived Wayland connection.
///
/// Waits at most `timeout` in total (connect excluded: it is a local socket
/// connect): the event loop polls the socket with the remaining time and gives
/// up with [`OutputsError::Timeout`] at the deadline. Output order follows the
/// registry. Outputs without any connector name are skipped, since nothing can
/// refer to them. The connection closes before the function returns.
pub fn enumerate_outputs(timeout: Duration) -> Result<Vec<OutputDescription>, OutputsError> {
    if crate::backend::Backend::from_env() == crate::backend::Backend::X11 {
        return enumerate_x11(timeout);
    }
    let deadline = Instant::now() + timeout;
    let connection = Connection::connect_to_env().map_err(|error| OutputsError::NoDisplay {
        backend: "Wayland",
        source: Box::new(error),
    })?;
    let queue = connection.new_event_queue::<Enumeration>();
    let qh = queue.handle();
    let display = connection.display();
    let registry = display.get_registry(&qh, ());
    display.sync(&qh, SyncPhase::Globals);

    let mut events = EventLoop::<Enumeration>::try_new().map_err(|e| OutputsError::Io(e.into()))?;
    WaylandSource::new(connection.clone(), queue)
        .insert(events.handle())
        .map_err(|e| OutputsError::Io(e.error.into()))?;

    let mut state = Enumeration {
        registry,
        output_globals: Vec::new(),
        xdg_manager_global: None,
        outputs: Vec::new(),
        complete: false,
    };
    while !state.complete {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(OutputsError::Timeout(timeout));
        }
        events.dispatch(Some(remaining), &mut state).map_err(|e| {
            connection
                .protocol_error()
                .map_or_else(|| OutputsError::Io(e.into()), OutputsError::Protocol)
        })?;
    }
    Ok(state
        .outputs
        .into_iter()
        .filter(|output| !output.removed)
        .filter_map(|output| describe(output.raw))
        .collect())
}

#[cfg(target_os = "linux")]
/// Current `wl_output` mode as advertised.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RawMode {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) refresh_mhz: i32,
}

#[cfg(target_os = "linux")]
/// Protocol facts collected for one output, before interpretation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RawOutput {
    pub(crate) name: Option<String>,
    pub(crate) xdg_name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) xdg_description: Option<String>,
    pub(crate) make: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) integer_scale: i32,
    pub(crate) transform: OutputTransform,
    pub(crate) current_mode: Option<RawMode>,
    pub(crate) logical_position: Option<(i32, i32)>,
    pub(crate) logical_size: Option<(i32, i32)>,
}

#[cfg(target_os = "linux")]
impl Default for RawOutput {
    fn default() -> Self {
        Self {
            name: None,
            xdg_name: None,
            description: None,
            xdg_description: None,
            make: None,
            model: None,
            integer_scale: 1,
            transform: OutputTransform::Normal,
            current_mode: None,
            logical_position: None,
            logical_size: None,
        }
    }
}

#[cfg(target_os = "linux")]
/// Interprets the collected protocol facts; `None` for an output without a name.
pub(crate) fn describe(raw: RawOutput) -> Option<OutputDescription> {
    let name = raw.name.or(raw.xdg_name)?;
    let physical = raw.current_mode.and_then(|mode| {
        Some(PhysicalSize {
            width: positive(mode.width)?,
            height: positive(mode.height)?,
        })
    });
    let refresh_mhz = raw.current_mode.and_then(|mode| positive(mode.refresh_mhz));
    let logical =
        raw.logical_position
            .zip(raw.logical_size)
            .and_then(|((x, y), (width, height))| {
                Some(LogicalGeometry {
                    x,
                    y,
                    width: positive(width)?,
                    height: positive(height)?,
                })
            });
    let fractional = raw
        .logical_size
        .zip(physical)
        .and_then(|((width, _), mode)| {
            let logical_width = positive(width)?;
            let mode_width = if raw.transform.swaps_axes() {
                mode.height
            } else {
                mode.width
            };
            let ratio = f64::from(mode_width) / f64::from(logical_width);
            let rounded = (ratio * SCALE_DENOMINATOR).round() / SCALE_DENOMINATOR;
            (rounded > 0.0).then_some(rounded)
        });
    let (scale, scale_source) = match fractional {
        Some(scale) => (scale, ScaleSource::Fractional),
        None => (f64::from(raw.integer_scale.max(1)), ScaleSource::Integer),
    };
    Some(OutputDescription {
        name,
        description: raw.description.or(raw.xdg_description),
        make: raw.make,
        model: raw.model,
        logical,
        physical,
        scale,
        scale_source,
        refresh_mhz,
        transform: raw.transform,
    })
}

/// RandR outputs over a short-lived libxcb connection, bounded by `timeout`
/// (connect included: libxcb itself has no timeout).
#[cfg(target_os = "linux")]
fn enumerate_x11(timeout: Duration) -> Result<Vec<OutputDescription>, OutputsError> {
    let query = crate::x11::bounded(timeout, || {
        let display = crate::x11::Display::connect()?;
        Ok((display.outputs()?, display.scale120()?))
    });
    match query {
        Ok(Some((outputs, scale120))) => Ok(outputs
            .into_iter()
            .map(|output| describe_x11(output, scale120))
            .collect()),
        Ok(None) => Err(OutputsError::Timeout(timeout)),
        Err(error) if error.is_unreachable() => Err(OutputsError::NoDisplay {
            backend: "X11",
            source: Box::new(error),
        }),
        Err(error) => Err(OutputsError::X11(error.to_string())),
    }
}

/// One RandR output at the global scale: logical geometry is the CRTC
/// rectangle divided by the scale; physical size is the untransformed mode.
#[cfg(target_os = "linux")]
pub(crate) fn describe_x11(output: crate::x11::RandrOutput, scale120: u32) -> OutputDescription {
    let scale120 = scale120.max(1);
    let logical = |pixels: i64| -> i64 {
        (pixels * 120 + i64::from(scale120) / 2).div_euclid(i64::from(scale120))
    };
    let geometry = output.geometry;
    let size = |pixels: u16| {
        u32::try_from(logical(i64::from(pixels)))
            .unwrap_or(0)
            .max(1)
    };
    OutputDescription {
        name: output.name,
        description: None,
        make: None,
        model: None,
        logical: Some(LogicalGeometry {
            x: i32::try_from(logical(i64::from(geometry.x))).unwrap_or(0),
            y: i32::try_from(logical(i64::from(geometry.y))).unwrap_or(0),
            width: size(geometry.width),
            height: size(geometry.height),
        }),
        physical: output.mode_size.map(|(width, height)| PhysicalSize {
            width: u32::from(width),
            height: u32::from(height),
        }),
        scale: f64::from(scale120) / SCALE_DENOMINATOR,
        scale_source: ScaleSource::Global,
        refresh_mhz: output.refresh_mhz,
        transform: output.transform,
    }
}

#[cfg(target_os = "linux")]
fn positive(value: i32) -> Option<u32> {
    u32::try_from(value).ok().filter(|v| *v > 0)
}

#[cfg(target_os = "linux")]
pub(crate) fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

#[cfg(target_os = "linux")]
/// Which `wl_display.sync` round a callback closes.
#[derive(Clone, Copy, Debug)]
enum SyncPhase {
    /// All globals have been announced: bind outputs now.
    Globals,
    /// All initial events of the bound outputs have arrived.
    Outputs,
}

#[cfg(target_os = "linux")]
struct BoundOutput {
    global: u32,
    removed: bool,
    raw: RawOutput,
}

#[cfg(target_os = "linux")]
struct Enumeration {
    registry: wl_registry::WlRegistry,
    output_globals: Vec<(u32, u32)>,
    xdg_manager_global: Option<(u32, u32)>,
    outputs: Vec<BoundOutput>,
    complete: bool,
}

#[cfg(target_os = "linux")]
impl Enumeration {
    fn output(&mut self, global: u32) -> Option<&mut RawOutput> {
        self.outputs
            .iter_mut()
            .find(|output| output.global == global)
            .map(|output| &mut output.raw)
    }

    fn bind_outputs(&mut self, qh: &QueueHandle<Self>) {
        let manager = self.xdg_manager_global.map(|(name, version)| {
            self.registry.bind::<ZxdgOutputManagerV1, _, _>(
                name,
                version.min(XDG_OUTPUT_MANAGER_MAX_VERSION),
                qh,
                (),
            )
        });
        for &(global, version) in &self.output_globals {
            let output = self.registry.bind::<wl_output::WlOutput, _, _>(
                global,
                version.min(WL_OUTPUT_MAX_VERSION),
                qh,
                global,
            );
            if let Some(manager) = &manager {
                manager.get_xdg_output(&output, qh, global);
            }
            self.outputs.push(BoundOutput {
                global,
                removed: false,
                raw: RawOutput::default(),
            });
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_registry::WlRegistry, ()> for Enumeration {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == wl_output::WlOutput::interface().name {
                    state.output_globals.push((name, version));
                } else if interface == ZxdgOutputManagerV1::interface().name {
                    state.xdg_manager_global = Some((name, version));
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.output_globals.retain(|(global, _)| *global != name);
                if let Some(output) = state.outputs.iter_mut().find(|o| o.global == name) {
                    output.removed = true;
                }
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_callback::WlCallback, SyncPhase> for Enumeration {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        phase: &SyncPhase,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_callback::Event::Done { .. } = event else {
            return;
        };
        match phase {
            SyncPhase::Globals => {
                state.bind_outputs(qh);
                conn.display().sync(qh, SyncPhase::Outputs);
            }
            SyncPhase::Outputs => state.complete = true,
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_output::WlOutput, u32> for Enumeration {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(raw) = state.output(*global) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                make,
                model,
                transform,
                ..
            } => {
                raw.make = non_empty(make);
                raw.model = non_empty(model);
                raw.transform = OutputTransform::from_protocol(transform);
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let current = match flags {
                    WEnum::Value(flags) => flags.contains(wl_output::Mode::Current),
                    WEnum::Unknown(bits) => bits & wl_output::Mode::Current.bits() != 0,
                };
                if current {
                    raw.current_mode = Some(RawMode {
                        width,
                        height,
                        refresh_mhz: refresh,
                    });
                }
            }
            wl_output::Event::Scale { factor } => raw.integer_scale = factor,
            wl_output::Event::Name { name } => raw.name = non_empty(name),
            wl_output::Event::Description { description } => {
                raw.description = non_empty(description);
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<ZxdgOutputManagerV1, ()> for Enumeration {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<ZxdgOutputV1, u32> for Enumeration {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(raw) = state.output(*global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => raw.logical_position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                raw.logical_size = Some((width, height));
            }
            zxdg_output_v1::Event::Name { name } => raw.xdg_name = non_empty(name),
            zxdg_output_v1::Event::Description { description } => {
                raw.xdg_description = non_empty(description);
            }
            _ => {}
        }
    }
}

/// No output source for this OS.
///
/// # Errors
/// Always [`OutputsError::Unsupported`].
/// Lists the connected `NSScreen`s (decision `platform/macos-output-name-localized`).
///
/// The query is local and synchronous, so `timeout` is not needed. Output
/// names follow `appkit_screen::output_names`: the localized screen name, or
/// `<name> #<CGDirectDisplayID>` for screens sharing a name.
///
/// # Errors
/// [`OutputsError::AppKit`] off the main thread: AppKit's `NSScreen` is
/// main-thread only.
#[cfg(target_os = "macos")]
pub fn enumerate_outputs(_timeout: Duration) -> Result<Vec<OutputDescription>, OutputsError> {
    let mtm = crate::appkit::main_thread().ok_or(OutputsError::AppKit(
        "NSScreen can be read only on the main thread",
    ))?;
    Ok(crate::appkit_screen::describe(&crate::appkit::screens(mtm)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn enumerate_outputs(_timeout: Duration) -> Result<Vec<OutputDescription>, OutputsError> {
    Err(OutputsError::Unsupported)
}

#[cfg(test)]
#[path = "outputs_tests.rs"]
mod outputs_tests;
