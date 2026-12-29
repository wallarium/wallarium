//! Wayland backend of the presentation loop: connection, roles (layer surface,
//! xdg window), frame callbacks, surface input, visual withdrawal and surface hold.

use super::*;
use crate::frame_requests::{FeedbackUse, FrameRequests, RequestedFrame};
use crate::frame_stats::{FrameMeter, FrameSource};
use crate::layer_order::{FirstFrame, LayerOrder, Raise};
use crate::schedule::{Backend, FeedbackPeriodChange};
use crate::vblank::VblankClock;
use crate::visual::VisualLifecycle;
use crate::{
    CompositorProfile, GnomeRefusal,
    gnome::{Claim, window_tag},
    native::Role,
};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_output, delegate_registry, delegate_xdg_shell,
    delegate_xdg_window,
    globals::GlobalData,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        calloop_wayland_source::WaylandSource,
        protocols::{
            wp::{
                fractional_scale::v1::client::{
                    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
                },
                presentation_time::client::{
                    wp_presentation::{self, WpPresentation},
                    wp_presentation_feedback::{self, WpPresentationFeedback},
                },
                viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
            },
            xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1,
        },
        protocols_wlr::layer_shell::v1::client::{
            zwlr_layer_shell_v1::ZwlrLayerShellV1,
            zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
        },
    },
    registry::{ProvidesRegistryState, RegistryHandler, RegistryState},
    seat::SeatState,
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure, LayerSurfaceData, SurfaceKind,
        },
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, raw::RawPool},
};
use wayland_client::{
    ConnectError, Connection, Dispatch, Proxy, QueueHandle,
    backend::WaylandError,
    delegate_dispatch, delegate_noop,
    globals::registry_queue_init,
    protocol::{wl_buffer, wl_callback, wl_output, wl_shm, wl_surface},
};

#[path = "desktop_trace.rs"]
mod desktop_trace;
use desktop_trace::{DesktopTrace, TraceEnd};

#[path = "pointer_native.rs"]
mod pointer_native;
use pointer_native::NativePointer;

#[path = "pointer_surface.rs"]
mod pointer_surface;
use pointer_surface::{PointerTarget, matches_pointer_surface};

// Kept between Presenter callbacks: no acquired SurfaceTexture can cross this
// boundary. The native closure retires the pointer layer, then marshals the
// visible surface's null attach/commit and display sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WithdrawalPhase {
    Begin,
    FenceReturned,
    NativeQueued,
    CallbackReceived,
    CallbackConsumed,
}

#[derive(Debug, Default)]
struct WithdrawalDispatchObservation {
    count: u64,
    first_enter_ns: Option<u128>,
    last_enter_ns: Option<u128>,
    first_return_ns: Option<u128>,
    last_return_ns: Option<u128>,
    last_ok: Option<bool>,
}

#[derive(Debug)]
struct WithdrawalDoneIdentity {
    actual_id: u32,
    pending_id: Option<u32>,
    proxy_match: bool,
    request_match: bool,
    actual_request: VisualWithdrawalRequest,
}

#[derive(Debug, Default)]
struct WithdrawalDoneObservation {
    count: u64,
    first_ns: Option<u128>,
    last_ns: Option<u128>,
    last: Option<WithdrawalDoneIdentity>,
}

/// One bounded observation record. It never grants a fence or cleanup receipt.
#[derive(Debug)]
struct WithdrawalDiagnostic {
    request: VisualWithdrawalRequest,
    began: Instant,
    phase: WithdrawalPhase,
    fence_returned_ns: Option<u128>,
    native_queued_ns: Option<u128>,
    callback_received_ns: Option<u128>,
    callback_consumed_ns: Option<u128>,
    issued_callback_id: Option<u32>,
    dispatch: WithdrawalDispatchObservation,
    raw_done: WithdrawalDoneObservation,
}

impl WithdrawalDiagnostic {
    fn new(request: VisualWithdrawalRequest, began: Instant) -> Self {
        Self {
            request,
            began,
            phase: WithdrawalPhase::Begin,
            fence_returned_ns: None,
            native_queued_ns: None,
            callback_received_ns: None,
            callback_consumed_ns: None,
            issued_callback_id: None,
            dispatch: WithdrawalDispatchObservation::default(),
            raw_done: WithdrawalDoneObservation::default(),
        }
    }
    fn elapsed_ns(&self, now: Instant) -> u128 {
        now.saturating_duration_since(self.began).as_nanos()
    }
    fn received(&mut self, request: VisualWithdrawalRequest, now: Instant) {
        if self.request == request && self.phase == WithdrawalPhase::NativeQueued {
            self.callback_received_ns = Some(self.elapsed_ns(now));
            self.phase = WithdrawalPhase::CallbackReceived;
        }
    }
    fn consumed(&mut self, request: VisualWithdrawalRequest, now: Instant) {
        if self.request == request && self.phase == WithdrawalPhase::CallbackReceived {
            self.callback_consumed_ns = Some(self.elapsed_ns(now));
            self.phase = WithdrawalPhase::CallbackConsumed;
        }
    }
    fn dispatch_enter(&mut self, now: Instant) {
        let elapsed = self.elapsed_ns(now);
        self.dispatch.count = self.dispatch.count.saturating_add(1);
        self.dispatch.first_enter_ns.get_or_insert(elapsed);
        self.dispatch.last_enter_ns = Some(elapsed);
    }
    fn dispatch_return(&mut self, now: Instant, ok: bool) {
        let elapsed = self.elapsed_ns(now);
        self.dispatch.first_return_ns.get_or_insert(elapsed);
        self.dispatch.last_return_ns = Some(elapsed);
        self.dispatch.last_ok = Some(ok);
    }
    fn raw_done(&mut self, now: Instant, identity: WithdrawalDoneIdentity) {
        let elapsed = self.elapsed_ns(now);
        self.raw_done.count = self.raw_done.count.saturating_add(1);
        self.raw_done.first_ns.get_or_insert(elapsed);
        self.raw_done.last_ns = Some(elapsed);
        self.raw_done.last = Some(identity);
    }
    fn context(&self, branch: &str, now: Instant, error: impl std::fmt::Display) -> String {
        let dispatch = (
            self.dispatch.count,
            self.dispatch.first_enter_ns,
            self.dispatch.last_enter_ns,
            self.dispatch.first_return_ns,
            self.dispatch.last_return_ns,
            self.dispatch.last_ok,
        );
        let last_done = self.raw_done.last.as_ref().map(|identity| {
            (
                identity.actual_id,
                identity.pending_id,
                identity.proxy_match,
                identity.request_match,
                identity.actual_request,
            )
        });
        format!(
            "{error}; withdrawal branch={branch} phase={:?} elapsed_ns={} begin_ns=0 fence_returned_ns={:?} native_queued_ns={:?} callback_received_ns={:?} callback_consumed_ns={:?} request={:?} issued_callback_id={:?} dispatch(count,first_enter_ns,last_enter_ns,first_return_ns,last_return_ns,last_ok)={:?} raw_done_count={} raw_done_first_ns={:?} raw_done_last_ns={:?} raw_done_last(actual_id,pending_id,proxy_match,request_match,actual_request)={:?}",
            self.phase,
            self.elapsed_ns(now),
            self.fence_returned_ns,
            self.native_queued_ns,
            self.callback_received_ns,
            self.callback_consumed_ns,
            self.request,
            self.issued_callback_id,
            dispatch,
            self.raw_done.count,
            self.raw_done.first_ns,
            self.raw_done.last_ns,
            last_done
        )
    }
    fn error(&self, branch: &str, now: Instant, error: &str) -> PlatformError {
        wayland("visual withdrawal", self.context(branch, now, error))
    }
}

fn begin_visual_withdrawal<R: Presenter, T>(
    renderer: &mut R,
    visual: &mut VisualLifecycle,
    request: VisualWithdrawalRequest,
    issue_withdrawal: impl FnOnce() -> T,
    mut now: impl FnMut() -> Instant,
) -> Result<(T, WithdrawalDiagnostic), PlatformError> {
    let began = now();
    let mut diagnostic = WithdrawalDiagnostic::new(request, began);
    visual
        .begin(request)
        .map_err(|error| diagnostic.error("begin", began, error))?;
    let fence = match renderer.fence_visual(request) {
        Ok(fence) => fence,
        Err(error) => {
            visual.invalidate("presenter visual fence failed");
            return Err(presenter(
                "visual fence",
                diagnostic.context("fence-error", now(), error),
            ));
        }
    };
    let fence_returned = now();
    diagnostic.fence_returned_ns = Some(diagnostic.elapsed_ns(fence_returned));
    diagnostic.phase = WithdrawalPhase::FenceReturned;
    match fence {
        VisualFence::Fenced => (),
        VisualFence::Unsupported => {
            visual.invalidate("presenter does not support visual fence");
            return Err(wayland(
                "visual withdrawal",
                diagnostic.context(
                    "unsupported-fence",
                    fence_returned,
                    "presenter does not support visual fence",
                ),
            ));
        }
    }
    let callback = issue_withdrawal();
    let queued = now();
    diagnostic.native_queued_ns = Some(diagnostic.elapsed_ns(queued));
    diagnostic.phase = WithdrawalPhase::NativeQueued;
    Ok((callback, diagnostic))
}

pub(super) fn wayland(stage: &'static str, error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Wayland {
        stage,
        message: error.to_string(),
    }
}

fn connection_error(
    connection: &Connection,
    stage: &'static str,
    message: impl std::fmt::Display,
) -> PlatformError {
    match connection.backend().last_error() {
        Some(error) if crate::wayland_watch::closed(&error) => {
            PlatformError::WaylandCompositorLost {
                stage,
                message: message.to_string(),
            }
        }
        _ => wayland(stage, message),
    }
}

/// A presenter error on a connection the compositor has closed is the loss of
/// the compositor: the driver uses the same connection and reports its end as
/// some GPU error (Mesa refuses to configure the surface, for example). A
/// compositor that refused a request closes the connection too, after saying
/// so: that stays a presenter error and carries the compositor's words.
fn presenter_or_connection_error(connection: &Connection, error: PlatformError) -> PlatformError {
    match error {
        PlatformError::Presenter { stage, message }
            if crate::wayland_watch::hung_up(connection) =>
        {
            let end = drain(connection);
            if crate::wayland_watch::closed(&end) {
                PlatformError::WaylandCompositorLost { stage, message }
            } else {
                PlatformError::Presenter {
                    stage,
                    message: format!("{message}; the compositor closed the connection: {end}"),
                }
            }
        }
        error => error,
    }
}

/// Reads what the compositor sent before it closed the connection and returns
/// the error the connection ended with. Never waits: the closed socket always
/// has either data or its end.
fn drain(connection: &Connection) -> WaylandError {
    loop {
        let read = match connection.prepare_read() {
            Some(guard) => guard.read(),
            // Events already read come first.
            None => connection.backend().dispatch_inner_queue(),
        };
        if let Err(error) = read {
            return error;
        }
    }
}

/// The first connect never reports `WaylandCompositorLost`: a missing or wrong
/// socket there is a setup error, not the loss of an established connection.
fn connect_error(error: ConnectError) -> PlatformError {
    wayland("connect", error)
}

// A normal compositor layer close is not a GPU SurfaceLost error. Retire the
// closed role, then retry at most once a second while keeping the connection.
pub(super) const LAYER_CLOSE_RETRY: Duration = Duration::from_secs(1);

pub(super) fn surface_accepts_configure(closed: bool, output_removed: bool) -> bool {
    !closed && !output_removed
}

pub(super) fn clean_surface_confirmation(
    same_surface: bool,
    same_output: bool,
    closed: bool,
    removed: bool,
) -> bool {
    same_surface && same_output && (closed || removed)
}

pub(super) fn close_retry_ready(deadline: &mut Option<Instant>, now: Instant) -> bool {
    now >= *deadline.get_or_insert(now + LAYER_CLOSE_RETRY)
}

/// The shell the surface gets its role from, bound once for the run.
enum SurfaceShell<'a> {
    /// An ordinary window.
    Preview { shell: XdgShell, size: (u32, u32) },
    /// A background layer surface on `output`.
    Layer { shell: LayerShell, output: &'a str },
    /// GNOME: a tagged window the Shell extension keeps on the desktop of
    /// `output`.
    Desktop {
        shell: XdgShell,
        tags: XdgToplevelTagManagerV1,
        output: &'a str,
    },
}

struct PendingSurfaceInitialization {
    error: PlatformError,
    expires: Instant,
    output: Option<wl_output::WlOutput>,
    surface: wl_surface::WlSurface,
}

pub(super) fn run_inner<R, E>(
    options: RunOptions,
    mut factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
    mut measurement: Option<MeasurementRun<'_>>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    validate_options(&options)?;
    let started = Instant::now();
    let deadline = options
        .duration
        .map(|duration| {
            started
                .checked_add(duration)
                .ok_or(PlatformError::InvalidOptions(
                    "duration overflows monotonic clock",
                ))
        })
        .transpose()?;
    let connection = Connection::connect_to_env().map_err(connect_error)?;
    let (globals, queue) = registry_queue_init::<State>(&connection)
        .map_err(|error| connection_error(&connection, "registry", error))?;
    let qh = queue.handle();
    // The registry of this connection decides the profile (decision `manager/layer-surface-namespace-profile`).
    let profile = globals.contents().with_list(|list| {
        CompositorProfile::from_globals(list.iter().map(|global| global.interface.as_str()))
    });
    let compositor =
        CompositorState::bind(&globals, &qh).map_err(|e| wayland("wl_compositor", e))?;
    let mut events = EventLoop::<State>::try_new().map_err(|e| wayland("event loop", e))?;
    // Connection::clone shares the libwayland display owner with the native lease.
    WaylandSource::new(connection.clone(), queue)
        .insert(events.handle())
        .map_err(|e| wayland("event source", e))?;
    let _control_wake =
        wake_loop_on_control(&options, &events.handle()).map_err(|e| wayland("control wake", e))?;
    // A measurement request is read on the next iteration; readiness only wakes the loop.
    if let Some(measurement) = &measurement {
        let control = measurement
            .session
            .control
            .wake_fd()
            .map_err(|e| wayland("measurement control", e))?;
        events
            .handle()
            .insert_source(
                Generic::new(control, Interest::READ, Mode::Level),
                |_, _, _: &mut State| Ok(PostAction::Continue),
            )
            .map_err(|e| wayland("measurement control", e))?;
    }
    let native_pointer = NativePointer::new(&globals, &qh, options.pointer_policy)?;
    let mut state = State {
        compositor,
        native_pointer,
        input: SurfaceInputState::new(options.pointer_policy),
        input_error: None,
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        target: None,
        input_surface: None,
        pointer_target: PointerTarget::None,
        selected_output: None,
        logical: (800, 600),
        scale120: 120,
        integer_scale: 1,
        fractional: None,
        viewport: None,
        configured: false,
        dirty: false,
        closed: false,
        output_removed: false,
        frame_ready: false,
        requested_frame: RequestedFrame::default(),
        output_updated: false,
        refresh_mhz: None,
        presenter_wake: false,
        wake_sequence: 0,
        trace: None,
        feedback: PresentationFeedback::default(),
        presentation_clock: None,
        visual: VisualLifecycle::new().map_err(|error| wayland("visual identity", error))?,
        visual_delivered: None,
        visual_sync: None,
        visual_done: None,
        visual_diagnostic: None,
        hold_sync: None,
        order: None,
        order_sync: None,
        outgoing: None,
        incoming: None,
    };
    // Initial output names arrive asynchronously. Dispatch remains bounded even
    // when a compositor never provides output metadata or configure permission.
    events
        .dispatch(Duration::ZERO, &mut state)
        .map_err(|error| connection_error(&connection, "initial dispatch", error))?;
    // Bind required shell protocols before waiting, so unsupported compositors
    // fail explicitly even when the requested connector is currently absent.
    let xdg_shell = || XdgShell::bind(&globals, &qh).map_err(|e| wayland("xdg shell", e));
    let surface_shell = match &options.mode {
        OutputMode::Preview { width, height } => SurfaceShell::Preview {
            shell: xdg_shell()?,
            size: (*width, *height),
        },
        OutputMode::Background { output } if profile == CompositorProfile::Mutter => {
            SurfaceShell::Desktop {
                shell: xdg_shell()?,
                tags: globals
                    .bind(&qh, 1..=1, ())
                    .map_err(|_| GnomeRefusal::TooOld)?,
                output,
            }
        }
        OutputMode::Background { output } => SurfaceShell::Layer {
            shell: LayerShell::bind(&globals, &qh).map_err(|e| wayland("layer shell", e))?,
            output,
        },
    };
    let empty_input =
        Region::new(&state.compositor).map_err(|e| wayland("empty input region", e))?;
    let fractional_manager = globals
        .bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ())
        .ok();
    let viewporter = globals.bind::<WpViewporter, _, _>(&qh, 1..=1, ()).ok();
    let pointer_target = PointerTarget::select(
        options.pointer_policy,
        &options.mode,
        profile,
        viewporter.is_some(),
    );
    state.pointer_target = pointer_target;
    if pointer_target == PointerTarget::Visible
        && profile == CompositorProfile::Generic
        && matches!(options.mode, OutputMode::Background { .. })
        && viewporter.is_none()
    {
        eprintln!(concat!(
            "Wayland wp_viewporter unavailable. The visible wallpaper surface receives pointer input. ",
            "A backdrop rule matching that surface will disable its input."
        ));
    }
    // Optional: without it the divisor uses a timer grid at the output mode period.
    let presentation = globals.bind::<WpPresentation, _, _>(&qh, 1..=1, ()).ok();
    let new_schedule = |now| {
        let backend = if presentation.is_some() {
            Backend::Feedback
        } else {
            Backend::Callbacks
        };
        Schedule::new(now, options.max_fps, backend)
    };
    let continuous = options.duration.is_none();
    let recover_layer_close = continuous && matches!(options.mode, OutputMode::Background { .. });
    // The wallpaper's surface in the background layer of the selected output and
    // the input surface above it, where that is separate.
    let layer_role = |state: &State, shell: &LayerShell, output: &str| {
        let selected_output = state
            .selected_output
            .as_ref()
            .expect("background creation requires a selected output");
        let layer = create_background_layer(
            shell,
            &qh,
            state.compositor.create_surface(&qh),
            profile.layer_namespace(),
            selected_output,
        );
        let input = if pointer_target == PointerTarget::Separate {
            let namespace = profile
                .input_layer_namespace()
                .expect("only the Generic profile selects a separate input surface");
            let viewporter = viewporter
                .as_ref()
                .expect("a separate input surface requires wp_viewporter");
            let buffer = TransparentBuffer::new(state.native_pointer.shm(), &qh)?;
            let layer = create_background_layer(
                shell,
                &qh,
                state.compositor.create_surface(&qh),
                Some(namespace),
                selected_output,
            );
            Some((namespace, InputSurface::new(layer, viewporter, buffer, &qh)))
        } else {
            None
        };
        let (input_namespace, input) = input.unzip();
        eprintln!(
            "creating background on Wayland output {output} \
             (compositor profile {}, layer namespace {}, input layer namespace {})",
            profile.name(),
            // from_globals gives only Wayland profiles, all named.
            profile.layer_namespace().unwrap_or_default(),
            input_namespace.unwrap_or("none"),
        );
        Ok::<_, PlatformError>((Role::Background(layer), input))
    };
    // What a new surface gets besides its role; its first commit asks for a
    // configure.
    let dress =
        |state: &State, target: &NativeTarget, input: Option<&InputSurface>| {
            let surface = target.surface();
            if pointer_target.visible_accepts_input() {
                let region = Region::new(&state.compositor)
                    .map_err(|error| wayland("surface input region", error))?;
                region.add(0, 0, state.logical.0 as i32, state.logical.1 as i32);
                surface.set_input_region(Some(region.wl_region()));
            } else {
                surface.set_input_region(Some(empty_input.wl_region()));
            }
            let scaling = fractional_manager.as_ref().zip(viewporter.as_ref()).map(
                |(manager, viewporter)| {
                    (
                        manager.get_fractional_scale(surface, &qh, ()),
                        viewporter.get_viewport(surface, &qh, ()),
                    )
                },
            );
            surface.commit();
            if let Some(input) = input {
                // Request the visible geometry before the input layer's initial configure.
                input.layer.wl_surface().commit();
            }
            Ok::<_, PlatformError>(scaling)
        };
    // KWin orders the wallpaper by its own script (`desktop::PlasmaDesktop`).
    if recover_layer_close
        && profile == CompositorProfile::Generic
        && let SurfaceShell::Layer { output, .. } = &surface_shell
    {
        let (waker, source) =
            crate::presentation_wake().map_err(|e| wayland("layer order wake", e))?;
        events
            .handle()
            .insert_source(source.0, |(), &mut (), _: &mut State| {})
            .map_err(|e| wayland("layer order wake", e))?;
        state.order = Some(LayerOrder::new(
            output,
            options.compositor_ipc.as_ref(),
            waker,
        ));
    }
    let mut renderer: Option<R> = None;
    let mut wake_registration = None;
    // Read the opt-in once. Disabled tracing adds no diagnostic clocks or formatting.
    state.trace =
        std::env::var_os("WLR_DESKTOP_TRACE").map(|_| DesktopTrace::new(started, Instant::now()));
    let result = (|| {
        let mut frames = 0_u64;
        let mut schedule = new_schedule(started);
        let mut notified_interval = None;
        let mut applied_cap = None;
        let mut close_deadline = None;
        let mut surface_lost = false;
        let mut pending_initialization: Option<PendingSurfaceInitialization> = None;
        let mut waiting_logged = false;
        let reason = loop {
            let now = Instant::now();
            state
                .visual
                .check()
                .map_err(|error| state.withdrawal_error("loop", now, error))?;
            if options.stop.is_stopped() {
                state
                    .visual
                    .invalidate("stop requested during visual withdrawal");
                break StopReason::Requested;
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                state
                    .visual
                    .invalidate("run deadline during visual withdrawal");
                state
                    .visual
                    .check()
                    .map_err(|error| wayland("visual withdrawal", error))?;
                break StopReason::Deadline;
            }
            if let Some(pending) = &pending_initialization {
                if clean_surface_confirmation(
                    state.is_current_surface(&pending.surface),
                    pending.output.is_some() && state.selected_output == pending.output,
                    state.closed,
                    state.output_removed,
                ) {
                    pending_initialization = None;
                } else if now >= pending.expires {
                    return Err(pending_initialization
                        .take()
                        .expect("pending initialization")
                        .error);
                }
            }
            let target_lost = state.closed || state.output_removed;
            if target_lost {
                // Stop hit testing before presenter detachment or a layer-close retry.
                state.input_surface = None;
            }
            if target_lost || state.input_error.is_some() || state.input.failure().is_some() {
                deliver_surface_input(&mut state.input, renderer.as_mut(), &options.stop)?;
            }
            if let Some(error) = state.input_error.take() {
                return Err(error);
            }
            if let Some(error) = state.input.failure() {
                return Err(wayland("surface input", error));
            }
            if state.output_removed && !state.visual.fenced() {
                if !continuous {
                    break StopReason::Closed;
                }
                // Release GPU surface leases before destroying the native role.
                retire_surface_presenter(
                    &mut renderer,
                    &mut notified_interval,
                    &mut wake_registration,
                    |token| events.handle().remove(token),
                    &mut schedule,
                    &mut state.presenter_wake,
                )?;
                state.clear_target();
                close_deadline = None;
                surface_lost = false;
                waiting_logged = false;
            }
            if state.closed && !state.visual.fenced() {
                if !continuous || (!recover_layer_close && !surface_lost) {
                    break StopReason::Closed;
                }
                // Some compositors close the layer before sending global_remove.
                // Never draw into that surface while waiting. A normal close can
                // also outlive output metadata after suspend; retry with a fresh
                // surface generation instead of exiting the continuous worker.
                retire_surface_presenter(
                    &mut renderer,
                    &mut notified_interval,
                    &mut wake_registration,
                    |token| events.handle().remove(token),
                    &mut schedule,
                    &mut state.presenter_wake,
                )?;
                let ready = if surface_lost {
                    now >= *close_deadline.get_or_insert(now + Duration::from_millis(250))
                } else {
                    close_retry_ready(&mut close_deadline, now)
                };
                if ready {
                    if surface_lost {
                        return Err(presenter("surface", "surface lost without output removal"));
                    }
                    state.clear_target();
                    close_deadline = None;
                    waiting_logged = false;
                }
            }
            let held = options.hold.held();
            if held && state.visual.fenced() {
                // A sticky visual withdrawal never recreates its surface, so a
                // release could not bring it back.
                options.hold.refuse();
            } else if held {
                if let Some(target) = state.target.clone() {
                    // The presenter and its GPU swapchain go first: no late WSI
                    // attach can follow the null attach.
                    retire_surface_presenter(
                        &mut renderer,
                        &mut notified_interval,
                        &mut wake_registration,
                        |token| events.handle().remove(token),
                        &mut schedule,
                        &mut state.presenter_wake,
                    )?;
                    if !state.closed && !state.output_removed {
                        target.surface().attach(None, 0, 0);
                        target.surface().commit();
                    }
                    state.clear_target();
                    // The last lease: the role and its wl_surface are destroyed.
                    drop(target);
                    state.hold_sync = Some(connection.display().sync(&qh, SurfaceHoldSync));
                    // This surface lifetime is retired here; nothing is left to confirm.
                    pending_initialization = None;
                    close_deadline = None;
                    surface_lost = false;
                    waiting_logged = false;
                }
                if state.hold_sync.is_none() {
                    options.hold.confirm();
                }
            }
            if may_raise(&state, renderer.as_ref(), held)
                && let Some(order) = &mut state.order
                && order.due(now)
            {
                match (order.raise(), &surface_shell) {
                    (Raise::Relayer, _) => state.relayer(&connection, &qh),
                    (Raise::Replace, SurfaceShell::Layer { shell, output }) => {
                        let (role, input_surface) = layer_role(&state, shell, output)?;
                        let target = Arc::new(NativeTarget::new(role, connection.clone()));
                        let scaling = dress(&state, &target, input_surface.as_ref())?;
                        state.incoming = Some(IncomingSurface {
                            target,
                            input_surface,
                            scaling,
                            scale120: None,
                            configured: None,
                        });
                    }
                    (Raise::Replace, _) => unreachable!("only a layer surface has an order"),
                }
            }
            if let Some(renderer) = &mut renderer
                && renderer.presentation_allowed()
                && let Some((incoming, size)) = state
                    .incoming
                    .take_if(|incoming| incoming.configured.is_some())
                    .and_then(|incoming| incoming.configured.map(|size| (incoming, size)))
            {
                // The presenter goes on where it was: neither its source nor the
                // host sees a surface go or come.
                let moved = renderer
                    .replace_surface(Arc::clone(&incoming.target))
                    .map_err(|error| presenter("replace surface", error))?;
                if moved {
                    state.adopt(incoming, size)?;
                    schedule.cancel_pending();
                    // The first commit of a surface waits for no frame callback.
                    schedule.permission = true;
                } else if let Some(order) = &mut state.order {
                    order.confirmed();
                }
            }
            if state.target.is_none() && !held && !state.closed && !state.visual.fenced() {
                let available = match &options.mode {
                    OutputMode::Preview { .. } => true,
                    OutputMode::Background { output } => {
                        state.selected_output = state.outputs.outputs().find(|o| {
                            state.outputs.info(o).and_then(|info| info.name).as_deref()
                                == Some(output.as_str())
                        });
                        if state.selected_output.is_none() {
                            let described = state.outputs.outputs().next().is_some()
                                && state
                                    .outputs
                                    .outputs()
                                    .all(|o| state.outputs.info(&o).is_some());
                            if !continuous && described {
                                return Err(PlatformError::OutputUnavailable(output.clone()));
                            }
                            if !waiting_logged {
                                eprintln!("waiting for Wayland output {output}");
                                waiting_logged = true;
                            }
                        }
                        state.selected_output.is_some()
                    }
                };
                if available {
                    let role = match &surface_shell {
                        SurfaceShell::Preview { shell, size } => {
                            state.logical = *size;
                            let surface = state.compositor.create_surface(&qh);
                            let window =
                                shell.create_window(surface, WindowDecorations::RequestServer, &qh);
                            window.set_title("Wallarium preview");
                            window.set_app_id("io.github.wallarium.preview");
                            window.set_min_size(Some((64, 64)));
                            Role::Window(window)
                        }
                        SurfaceShell::Desktop {
                            shell,
                            tags,
                            output,
                        } => {
                            // Before the window exists: the extension takes only
                            // windows of a process that asked first.
                            let claim = Claim::request(output)?;
                            if let Some((width, height)) = state.selected_logical_size() {
                                state.logical = (width, height);
                            }
                            let window = shell.create_window(
                                state.compositor.create_surface(&qh),
                                WindowDecorations::None,
                                &qh,
                            );
                            window.set_title("Wallarium wallpaper");
                            window.set_app_id("io.github.wallarium.wallpaper");
                            tags.set_toplevel_tag(window.xdg_toplevel(), window_tag(output));
                            eprintln!(
                                "creating background on Wayland output {output} \
                                 (compositor profile {}, desktop window)",
                                profile.name(),
                            );
                            Role::Desktop {
                                window,
                                _claim: claim,
                            }
                        }
                        SurfaceShell::Layer { shell, output } => {
                            let (role, input_surface) = layer_role(&state, shell, output)?;
                            state.input_surface = input_surface;
                            role
                        }
                    };
                    // Arc lease retains native handles until the presenter drops.
                    let target = Arc::new(NativeTarget::new(role, connection.clone()));
                    state
                        .visual
                        .new_target()
                        .map_err(|error| wayland("visual identity", error))?;
                    state.visual_delivered = None;
                    state
                        .input
                        .new_target()
                        .map_err(|error| wayland("surface input", error))?;
                    let scaling = dress(&state, &target, state.input_surface.as_ref())?;
                    (state.fractional, state.viewport) = scaling.unzip();
                    state.target = Some(target);
                    if let Some(trace) = &mut state.trace {
                        trace.target_created(Instant::now());
                    }
                    schedule = new_schedule(now);
                    state.refresh_mhz = state.read_refresh_mhz();
                    apply_rate(&mut schedule, &options, state.refresh_mhz, applied_cap);
                    state.feedback.new_target();
                    waiting_logged = false;
                }
            }
            if state.frame_ready {
                schedule.permission = true;
                state.frame_ready = false;
                if let Some(renderer) = renderer.as_mut() {
                    renderer.frame_requested();
                }
            }
            if let Some(presented) = state.feedback.take() {
                presented.apply(&mut schedule, Instant::now());
            }
            let cap = renderer
                .as_ref()
                .and_then(Presenter::presentation_cap)
                .filter(|fps| (1..=240).contains(fps));
            let cap_changed = std::mem::replace(&mut applied_cap, cap) != cap;
            if (std::mem::take(&mut state.output_updated) || cap_changed) && state.target.is_some()
            {
                state.refresh_mhz = state.read_refresh_mhz();
                apply_rate(&mut schedule, &options, state.refresh_mhz, applied_cap);
            }
            if let Some(renderer) = renderer.as_mut() {
                let nominal = crate::schedule::pacing(
                    options.max_fps,
                    options.fps_mode,
                    state.refresh_mhz,
                    applied_cap,
                )
                .nominal();
                if notified_interval != Some(nominal) {
                    renderer.frame_interval_changed(nominal);
                    notified_interval = Some(nominal);
                }
                if let Some(stats) = state.feedback.meter.tick(Instant::now()) {
                    renderer.frame_stats_changed(stats);
                }
                if let Some(stacking) = state.order.as_mut().and_then(LayerOrder::undelivered) {
                    renderer.desktop_stacking_changed(stacking);
                }
            }
            state
                .visual
                .check()
                .map_err(|error| wayland("visual withdrawal", error))?;
            if let Some((request, consumed_at)) = state
                .visual_done
                .take()
                .map(|request| (request, Instant::now()))
                && let Some(receipt) = state.visual.complete(request).map_err(|error| {
                    state.withdrawal_error("callback-consume", consumed_at, error)
                })?
            {
                if let Some(diagnostic) = &mut state.visual_diagnostic {
                    diagnostic.consumed(request, consumed_at);
                }
                let renderer = renderer
                    .as_mut()
                    .ok_or_else(|| wayland("visual withdrawal", "receipt without presenter"))?;
                renderer.visual_withdrawn(receipt).map_err(|error| {
                    let context = state.visual_diagnostic.as_ref().map_or_else(
                        || error.to_string(),
                        |diagnostic| diagnostic.context("receipt-delivery", consumed_at, &error),
                    );
                    presenter("visual withdrawn", context)
                })?;
            }
            if state.configured
                && state.dirty
                && !state.closed
                && !state.visual.fenced()
                && pending_initialization.is_none()
            {
                let size = SurfaceSize {
                    physical: physical_size(state.logical, state.scale120)?,
                    css_size: [state.logical.0, state.logical.1],
                    scale120: state.scale120,
                };
                if let Some(viewport) = &state.viewport {
                    viewport.set_destination(state.logical.0 as i32, state.logical.1 as i32);
                    state.target().surface().set_buffer_scale(1);
                } else {
                    state
                        .target()
                        .surface()
                        .set_buffer_scale(state.integer_scale);
                }
                // An empty input region stays in effect across resizes.
                if pointer_target.visible_accepts_input() {
                    let region = Region::new(&state.compositor)
                        .map_err(|error| wayland("surface input region", error))?;
                    region.add(0, 0, size.css_size[0] as i32, size.css_size[1] as i32);
                    state
                        .target()
                        .surface()
                        .set_input_region(Some(region.wl_region()));
                    state.discard_uncommitted_frame_requests();
                    state.target().surface().commit();
                }
                if let Some(renderer) = renderer.as_mut() {
                    while !options.stop.is_stopped() {
                        let Some(event) = state.input.pop_invalidation() else {
                            break;
                        };
                        renderer
                            .surface_input(event)
                            .map_err(|error| presenter("surface input", error))?;
                    }
                    if options.stop.is_stopped() {
                        break StopReason::Requested;
                    }
                    R::resize(renderer, size).map_err(|e| presenter("resize", e))?;
                    schedule.cancel_pending();
                } else {
                    let old_output = state.selected_output.clone();
                    let old_surface = state.target().surface().clone();
                    let target = Arc::clone(state.target());
                    if initialize_presenter(
                        &mut renderer,
                        || factory(target, size),
                        |error| {
                            if clean_cancel_action(recover_layer_close, old_output.is_some())
                                == CleanCancelAction::Fail
                            {
                                return Err(error);
                            }
                            // The factory's marker proves pre-source cleanup, not
                            // output death. Await authoritative events for this
                            // exact surface/output without re-running the factory.
                            pending_initialization = Some(PendingSurfaceInitialization {
                                error,
                                expires: Instant::now() + LAYER_CLOSE_RETRY,
                                output: old_output,
                                surface: old_surface,
                            });
                            Ok(FactoryOutcome::WaitForOutput)
                        },
                    )? == FactoryOutcome::WaitForOutput
                    {
                        continue;
                    }
                }
                if let (Some(binding), Some(renderer)) = (state.visual.binding(), renderer.as_mut())
                    && state.visual_delivered != Some(binding)
                {
                    renderer
                        .visual_state(binding)
                        .map_err(|error| presenter("visual identity", error))?;
                    state.visual_delivered = Some(binding);
                }
                state.dirty = false;
            }
            if let Some(source) = renderer.as_mut().and_then(Presenter::take_wake_source) {
                forget_presenter_wake(
                    &mut wake_registration,
                    |token| events.handle().remove(token),
                    &mut schedule,
                    &mut state.presenter_wake,
                );
                state.wake_sequence = state
                    .wake_sequence
                    .checked_add(1)
                    .ok_or_else(|| wayland("presenter wake", "lifetime exhausted"))?;
                let sequence = state.wake_sequence;
                wake_registration = Some(
                    events
                        .handle()
                        .insert_source(source.0, move |(), &mut (), state: &mut State| {
                            if state.wake_sequence == sequence {
                                state.presenter_wake = true;
                            }
                        })
                        .map_err(|error| wayland("presenter wake", error))?,
                );
                // Registration succeeded. A generic control notifier alone must
                // never opt a presenter into receipt-driven Pending service.
                admit_receipt_wake(renderer.as_mut(), &mut schedule);
            }
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            deliver_surface_input(&mut state.input, renderer.as_mut(), &options.stop)?;
            if let Some(error) = state.input_error.take() {
                return Err(error);
            }
            if let Some(error) = state.input.failure() {
                return Err(wayland("surface input", error));
            }
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            if let Some(measurement) = measurement.as_mut() {
                measurement.poll(
                    renderer.as_mut(),
                    state.visual.binding(),
                    state.closed || state.visual.fenced(),
                );
            }
            let commit_at = schedule.commit_deadline();
            schedule.held_commit = renderer
                .as_mut()
                .is_some_and(|renderer| renderer.hold_commit(commit_at));
            let frame_now = Instant::now();
            let elapsed = frame_now.saturating_duration_since(started);
            if let Some(renderer) = renderer.as_mut()
                && (!state.closed || state.visual.fenced())
            {
                let update_started = state.trace.as_ref().map(|_| frame_now);
                if let Some(measurement) = measurement.as_mut() {
                    measurement.increment(|c| &mut c.updates);
                }
                let update = renderer.update(elapsed);
                if let (Some(trace), Some(update_started)) = (&mut state.trace, update_started) {
                    trace.update(
                        update_started.elapsed(),
                        update.is_err(),
                        schedule.permission,
                    );
                }
                update.map_err(|error| presenter("update", error))?;
                if let Some(request) = renderer.take_visual_withdrawal_request() {
                    let target = Arc::clone(state.target());
                    let (callback, mut diagnostic) = begin_visual_withdrawal(
                        renderer,
                        &mut state.visual,
                        request,
                        || {
                            // This runs only after the fence succeeds and before the null commit.
                            state.input_surface = None;
                            state.outgoing = None;
                            state.incoming = None;
                            if let Some(order) = &mut state.order {
                                order.surface_gone();
                            }
                            target.withdraw(&qh, request)
                        },
                        Instant::now,
                    )?;
                    diagnostic.issued_callback_id = Some(callback.id().protocol_id());
                    state.withdraw_input();
                    state.visual_sync = Some((callback, request));
                    state.visual_diagnostic = Some(diagnostic);
                    state.frame_ready = false;
                    state.discard_uncommitted_frame_requests();
                }
                if !state.visual.fenced() {
                    admit_submission_request(renderer, &mut schedule, state.closed);
                }
            }
            prepare_attempt(
                renderer.as_mut(),
                &mut schedule,
                std::mem::take(&mut state.presenter_wake),
            );
            let present_started = Instant::now();
            if let Some(renderer) = renderer.as_mut()
                && attempt_due(
                    renderer,
                    &schedule,
                    !state.closed && !state.visual.fenced(),
                    present_started,
                )
            {
                // Include this iteration's update, up to the time the frame is ready.
                let work_started = schedule.render_start().map(|start| start.max(frame_now));
                if let Some(measurement) = measurement.as_mut() {
                    measurement.increment(|c| &mut c.attempts);
                }
                // Only opted-in measurement samples clocks. Both readings enclose this
                // exact present call; sample post-return before trace or source hooks.
                let measurement_before = measurement
                    .as_mut()
                    .map(|measurement| (measurement.clock)());
                // The frame callback and feedback ride on the buffer commit the
                // native present makes (one commit a frame, decision
                // `power/divisor-vblank-lock`). A synchronous hold waits inside
                // present, so no Wayland dispatch or other surface commit can
                // intervene. A retry reuses the requests until a commit consumes them.
                let surface = state
                    .target
                    .as_ref()
                    .expect("a present attempt requires a native target")
                    .surface();
                let requested = state.requested_frame.before_present(
                    &schedule,
                    crate::cadence_probe::wants_feedback(),
                    &mut SurfaceRequests {
                        surface,
                        qh: &qh,
                        presentation: presentation.as_ref(),
                        feedback: &mut state.feedback,
                    },
                );
                if requested && let Some(trace) = &mut state.trace {
                    trace.callback_requested(Instant::now());
                }
                crate::cadence_probe::stall(present_started);
                let outcome = renderer.present(present_started.saturating_duration_since(started));
                let measurement_bracket = measurement.as_mut().map(|measurement| {
                    let after = (measurement.clock)();
                    measurement_before
                        .unwrap_or(Err(Fault::CaptureFailed))
                        .and_then(|before| {
                            after.and_then(|after| {
                                crate::measurement::ReadBracket::new(before, after)
                            })
                        })
                });
                if let Some(Err(fault)) = measurement_bracket
                    && let Some(measurement) = measurement.as_mut()
                {
                    measurement.session.probe.invalidate(fault);
                }
                if let Some(trace) = &mut state.trace {
                    trace.present(outcome.as_ref().ok().copied());
                    if outcome
                        .as_ref()
                        .is_ok_and(|outcome| *outcome == PresentOutcome::Presented)
                    {
                        trace.native_completion(
                            renderer.diagnostic_native_completion(),
                            Instant::now(),
                        );
                    }
                }
                let outcome = outcome.map_err(|e| presenter("frame", e))?;
                if outcome == PresentOutcome::Presented
                    && let Some(measurement) = measurement.as_mut()
                {
                    measurement.submitted(
                        renderer,
                        state.visual.binding(),
                        measurement_bracket.unwrap_or(Err(Fault::CaptureFailed)),
                    );
                }
                if outcome == PresentOutcome::Presented
                    && let Some(work_started) = work_started
                    && let Some(ready) = renderer.last_ready_time()
                {
                    schedule.prepared(work_started, ready);
                }
                let frame = schedule.frame_id();
                let completion =
                    complete_attempt(renderer, &mut schedule, outcome, present_started);
                if completion == AttemptCompletion::SurfaceLost {
                    if !continuous {
                        return Err(presenter("surface", "surface lost"));
                    }
                    state.closed = true;
                    state.withdraw_input();
                    surface_lost = true;
                } else if completion == AttemptCompletion::Presented {
                    crate::cadence_probe::present(frames, present_started, Instant::now());
                    frames += 1;
                    state.feedback.buffer_committed(frame);
                    match state
                        .order
                        .as_mut()
                        .and_then(|order| order.frame_shown(Instant::now()))
                    {
                        Some(FirstFrame::RaiseAndConfirm) => state.relayer(&connection, &qh),
                        Some(FirstFrame::Confirm) => state.confirm_order(&connection, &qh),
                        None => {}
                    }
                }
            }
            let LoopWait {
                wait,
                allowed,
                at: wait_now,
            } = loop_wait(
                renderer.as_ref(),
                &schedule,
                deadline,
                !state.closed && !state.visual.fenced(),
                [
                    pending_initialization
                        .as_ref()
                        .map(|pending| pending.expires),
                    close_deadline,
                    renderer.as_ref().and(state.feedback.meter.next_tick()),
                    state
                        .order
                        .as_ref()
                        .filter(|_| may_raise(&state, renderer.as_ref(), options.hold.held()))
                        .and_then(LayerOrder::deadline),
                ],
            );
            if let Some(trace) = &mut state.trace {
                trace.observe(
                    wait_now,
                    schedule.permission,
                    allowed,
                    renderer.is_some() && !state.closed,
                );
                trace.emit(wait_now, TraceEnd::Running);
            }
            // Observe only the held withdrawal, without changing dispatch/flush/wait.
            let observe_withdrawal = state.visual.pending();
            if observe_withdrawal && let Some(diagnostic) = &mut state.visual_diagnostic {
                diagnostic.dispatch_enter(Instant::now());
            }
            crate::bench::count(crate::bench::Counter::LoopIterations);
            crate::cadence_probe::tick(Instant::now());
            let dispatch = events.dispatch(wait, &mut state);
            if observe_withdrawal && let Some(diagnostic) = &mut state.visual_diagnostic {
                diagnostic.dispatch_return(Instant::now(), dispatch.is_ok());
            }
            dispatch.map_err(|error| {
                let context = state
                    .visual_diagnostic
                    .as_ref()
                    .filter(|_| observe_withdrawal)
                    .map_or_else(
                        || error.to_string(),
                        |diagnostic| diagnostic.context("dispatch-error", Instant::now(), &error),
                    );
                connection_error(&connection, "dispatch", context)
            })?;
        };
        if frames == 0 && reason == StopReason::Deadline {
            return Err(wayland(
                "initial frame",
                "deadline elapsed without a presentation",
            ));
        }
        Ok(RunReport {
            frames_presented: frames,
            elapsed: started.elapsed(),
            reason,
        })
    })()
    .map_err(|error| presenter_or_connection_error(&connection, error));
    crate::cadence_probe::finish();
    if let Some(trace) = &mut state.trace {
        let end = match &result {
            Ok(report) => TraceEnd::Stopped(report.reason),
            Err(_) => TraceEnd::Failed,
        };
        trace.emit(Instant::now(), end);
    }
    if let Some(measurement) = measurement.as_mut()
        && (measurement
            .session
            .binding
            .is_some_and(|binding| state.visual.binding() != Some(binding))
            || state.closed
            || state.output_removed
            || state.visual.fenced())
    {
        measurement.session.probe.invalidate(Fault::IdentityChanged);
    }
    let run_failed = result.is_err();
    let result = finish_presenter(&mut renderer, result);
    if let Some(trace) = &state.trace {
        trace.cleanup(
            Instant::now(),
            run_failed,
            trace_cleanup_failed(run_failed, &result),
        );
    }
    result
}

pub(super) fn trace_cleanup_failed<T>(run_failed: bool, result: &Result<T, PlatformError>) -> bool {
    matches!(result, Err(PlatformError::Cleanup { .. }))
        || (!run_failed
            && matches!(
                result,
                Err(PlatformError::Presenter {
                    stage: "shutdown",
                    ..
                })
            ))
}

fn create_background_layer(
    shell: &LayerShell,
    qh: &QueueHandle<State>,
    surface: wl_surface::WlSurface,
    namespace: Option<&str>,
    output: &wl_output::WlOutput,
) -> LayerSurface {
    let layer = shell.create_layer_surface(qh, surface, Layer::Background, namespace, Some(output));
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_size(0, 0);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer
}

/// Takes the surface out of the background layer and back: the compositor adds
/// it on top. Both commits reach it together, so no frame shows the way.
fn relayer(layer: &LayerSurface) {
    // `set_layer` came with version 2; an older compositor keeps the order.
    if !matches!(layer.kind(), SurfaceKind::Wlr(wlr) if wlr.version() >= 2) {
        return;
    }
    for step in [Layer::Bottom, Layer::Background] {
        layer.set_layer(step);
        layer.commit();
    }
}

struct TransparentBuffer {
    proxy: wl_buffer::WlBuffer,
    _pool: RawPool,
}

impl TransparentBuffer {
    fn new(shm: &Shm, qh: &QueueHandle<State>) -> Result<Self, PlatformError> {
        let mut pool = RawPool::new(4, shm).map_err(|error| wayland("input surface shm", error))?;
        pool.mmap().fill(0);
        let proxy = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, (), qh);
        Ok(Self { proxy, _pool: pool })
    }
}

impl Drop for TransparentBuffer {
    fn drop(&mut self) {
        // The pixel is immutable and its backing storage is never reused.
        self.proxy.destroy();
    }
}

struct InputSurface {
    viewport: WpViewport,
    // Fields drop in order. SCTK destroys the layer role and wl_surface before the buffer.
    layer: LayerSurface,
    buffer: TransparentBuffer,
    attached: bool,
}

impl InputSurface {
    fn new(
        layer: LayerSurface,
        viewporter: &WpViewporter,
        buffer: TransparentBuffer,
        qh: &QueueHandle<State>,
    ) -> Self {
        let surface = layer.wl_surface();
        let viewport = viewporter.get_viewport(surface, qh, ());
        // A null region covers the whole surface at every viewport size.
        surface.set_input_region(None);
        Self {
            viewport,
            layer,
            buffer,
            attached: false,
        }
    }

    fn configure(&mut self, (width, height): (u32, u32)) {
        let (Ok(width), Ok(height)) = (i32::try_from(width), i32::try_from(height)) else {
            return;
        };
        if width == 0 || height == 0 {
            return;
        }

        let surface = self.layer.wl_surface();
        self.viewport.set_destination(width, height);
        if !self.attached {
            surface.attach(Some(&self.buffer.proxy), 0, 0);
            if surface.version() >= 4 {
                surface.damage_buffer(0, 0, 1, 1);
            } else {
                surface.damage(0, 0, width, height);
            }
            self.attached = true;
        }
        // Viewport changes preserve the current buffer on subsequent commits.
        surface.commit();
    }
}

impl Drop for InputSurface {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

struct State {
    compositor: CompositorState,
    native_pointer: NativePointer,
    input: SurfaceInputState,
    input_error: Option<PlatformError>,
    registry: RegistryState,
    outputs: OutputState,
    target: Option<Arc<NativeTarget>>,
    input_surface: Option<InputSurface>,
    /// Which surface takes pointer input; fixed for the run.
    pointer_target: PointerTarget,
    selected_output: Option<wl_output::WlOutput>,
    logical: (u32, u32),
    scale120: u32,
    integer_scale: i32,
    fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    configured: bool,
    dirty: bool,
    closed: bool,
    output_removed: bool,
    frame_ready: bool,
    requested_frame: RequestedFrame,
    /// The selected output reported new properties (refresh may have changed).
    output_updated: bool,
    /// Cached refresh of the selected output in mHz, read when the surface is
    /// created and whenever that output reports an update.
    refresh_mhz: Option<u32>,
    presenter_wake: bool,
    wake_sequence: u64,
    trace: Option<DesktopTrace>,
    feedback: PresentationFeedback,
    /// Clock of presentation timestamps (`wp_presentation.clock_id`).
    presentation_clock: Option<u32>,
    visual: VisualLifecycle,
    visual_delivered: Option<VisualBinding>,
    visual_sync: Option<(wl_callback::WlCallback, VisualWithdrawalRequest)>,
    visual_done: Option<VisualWithdrawalRequest>,
    visual_diagnostic: Option<WithdrawalDiagnostic>,
    /// Round trip after a held surface was destroyed; the hold is confirmed
    /// once it is answered.
    hold_sync: Option<wl_callback::WlCallback>,
    /// The wallpaper's place among other backgrounds, where this loop holds it.
    order: Option<LayerOrder>,
    /// Round trip after a raise or the first frame of a surface ([`LayerOrder::confirmed`]).
    order_sync: Option<wl_callback::WlCallback>,
    /// The surface a [`Raise::Replace`] replaces. It keeps its last picture on
    /// the screen until the compositor has drawn the new one.
    outgoing: Option<Arc<NativeTarget>>,
    /// The surface that will replace the current one, until it is configured.
    incoming: Option<IncomingSurface>,
}

/// A new surface for the same wallpaper on the same output ([`Raise::Replace`]).
/// It is not a new visual: the picture, its size and identity stay.
struct IncomingSurface {
    target: Arc<NativeTarget>,
    input_surface: Option<InputSurface>,
    scaling: Option<(WpFractionalScaleV1, WpViewport)>,
    /// Scale the compositor told this surface.
    scale120: Option<u32>,
    /// Logical size, once configured.
    configured: Option<(u32, u32)>,
}

impl Drop for IncomingSurface {
    fn drop(&mut self) {
        if let Some((fractional, viewport)) = self.scaling.take() {
            viewport.destroy();
            fractional.destroy();
        }
    }
}

/// Whether the wallpaper may be raised now: its surface is shown and stays. A
/// new surface also needs a frame, which a paused or not yet admitted presenter
/// does not draw.
fn may_raise<R: Presenter>(state: &State, renderer: Option<&R>, held: bool) -> bool {
    let shown = state.target.is_some()
        && state.incoming.is_none()
        && !held
        && !state.closed
        && !state.output_removed
        && !state.visual.fenced();
    shown
        && state
            .order
            .as_ref()
            .is_some_and(|order| match order.raise() {
                Raise::Relayer => true,
                Raise::Replace => renderer.is_some_and(Presenter::presentation_allowed),
            })
}

impl State {
    fn withdrawal_error(&self, branch: &str, now: Instant, error: &str) -> PlatformError {
        self.visual_diagnostic.as_ref().map_or_else(
            || wayland("visual withdrawal", error),
            |diagnostic| diagnostic.error(branch, now, error),
        )
    }
    fn target(&self) -> &Arc<NativeTarget> {
        self.target
            .as_ref()
            .expect("native surface installed before configure dispatch")
    }
    /// Current refresh of the selected output in mHz; `None` when unknown (no
    /// selected output, preview window, or a virtual output reporting zero).
    fn read_refresh_mhz(&self) -> Option<u32> {
        let info = self.outputs.info(self.selected_output.as_ref()?)?;
        info.modes
            .iter()
            .find(|mode| mode.current)
            .and_then(|mode| u32::try_from(mode.refresh_rate).ok())
            .filter(|mhz| *mhz > 0)
    }
    /// Logical size of the selected output, as the compositor reports it.
    fn selected_logical_size(&self) -> Option<(u32, u32)> {
        let (width, height) = self
            .outputs
            .info(self.selected_output.as_ref()?)?
            .logical_size?;
        Some((width.try_into().ok()?, height.try_into().ok()?)).filter(|(w, h)| *w > 0 && *h > 0)
    }
    fn is_current_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| target.surface() == surface)
    }
    fn is_pointer_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        !self.visual.fenced()
            && matches_pointer_surface(
                self.pointer_target,
                surface,
                self.target.as_ref().map(|target| target.surface()),
                self.input_surface
                    .as_ref()
                    .map(|input| input.layer.wl_surface()),
            )
    }
    fn withdraw_input(&mut self) {
        self.synchronize_input_buttons();
        self.input.withdraw();
    }
    fn discard_uncommitted_frame_requests(&mut self) {
        self.requested_frame.state_only_commit();
        self.feedback.invalidate_request();
    }
    /// Puts the wallpaper's surfaces on top of their layer, the input surface
    /// above the visible one. The state alone is committed: the picture stays.
    fn relayer(&mut self, connection: &Connection, qh: &QueueHandle<Self>) {
        self.discard_uncommitted_frame_requests();
        if let Some(layer) = self.target().layer() {
            relayer(layer);
        }
        if let Some(input) = self.input_surface.as_ref().filter(|input| input.attached) {
            relayer(&input.layer);
        }
        self.confirm_order(connection, qh);
    }
    /// Goes over to a surface configured with `size`; the old one stays on the
    /// screen until the new one is drawn.
    fn adopt(
        &mut self,
        mut incoming: IncomingSurface,
        size: (u32, u32),
    ) -> Result<(), PlatformError> {
        self.input.forget_delivery();
        self.withdraw_input();
        self.outgoing = self.target.replace(Arc::clone(&incoming.target));
        self.input_surface = incoming.input_surface.take();
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        if let Some(fractional) = self.fractional.take() {
            fractional.destroy();
        }
        (self.fractional, self.viewport) = incoming.scaling.take().unzip();
        if let Some(scale120) = incoming.scale120 {
            self.scale120 = scale120;
        }
        self.input
            .new_target()
            .map_err(|error| wayland("surface input", error))?;
        self.frame_ready = false;
        self.requested_frame = RequestedFrame::default();
        self.feedback.new_target();
        if let Some(order) = &mut self.order {
            order.surface_replaced();
        }
        if let Some(trace) = &mut self.trace {
            trace.target_created(Instant::now());
        }
        self.configure(size);
        Ok(())
    }
    fn confirm_order(&mut self, connection: &Connection, qh: &QueueHandle<Self>) {
        self.order_sync = Some(connection.display().sync(qh, LayerOrderSync));
    }
    /// The surface's native role goes: its input deliveries are forgotten and
    /// its target released.
    fn clear_target(&mut self) {
        self.outgoing = None;
        self.incoming = None;
        self.order_sync = None;
        if let Some(order) = &mut self.order {
            order.surface_gone();
        }
        self.input.forget_delivery();
        self.withdraw_input();
        self.input_surface = None;
        if let Some(trace) = &mut self.trace {
            trace.target_retired(Instant::now());
        }
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        if let Some(fractional) = self.fractional.take() {
            fractional.destroy();
        }
        self.target = None;
        self.selected_output = None;
        self.logical = (800, 600);
        self.scale120 = 120;
        self.integer_scale = 1;
        self.configured = false;
        self.dirty = false;
        self.closed = false;
        self.output_removed = false;
        self.frame_ready = false;
        self.requested_frame = RequestedFrame::default();
        self.feedback.invalidate_request();
        self.refresh_mhz = None;
        self.output_updated = false;
    }
    fn configure(&mut self, logical: (u32, u32)) {
        if !surface_accepts_configure(self.closed, self.output_removed) {
            return;
        }
        self.logical = logical;
        self.configured = true;
        self.dirty = true;
        self.refresh_input_geometry();
    }
    fn refresh_input_geometry(&mut self) {
        // A withdrawn visual takes no input and shows nothing: its size concerns nobody.
        if self.visual.fenced()
            || !self.configured
            || self.closed
            || self.output_removed
            || self.input_error.is_some()
        {
            return;
        }
        let geometry = physical_size(self.logical, self.scale120).and_then(|physical| {
            let size = SurfaceSize {
                physical,
                css_size: [self.logical.0, self.logical.1],
                scale120: self.scale120,
            };
            if self
                .input
                .receipt_geometry()
                .is_none_or(|geometry| geometry.size != size)
            {
                self.synchronize_input_buttons();
            }
            self.visual
                .geometry(size)
                .map_err(|error| wayland("visual geometry", error))?;
            self.input
                .set_geometry(size)
                .map_err(|error| wayland("surface input", error))?;
            Ok(())
        });
        if let Err(error) = geometry {
            self.withdraw_input();
            self.input_error = Some(error);
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.input_surface = None;
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        if let Some(fractional) = &self.fractional {
            fractional.destroy();
        }
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if !self.is_current_surface(surface) {
            return;
        }
        self.integer_scale = factor.max(1);
        if self.fractional.is_none() {
            self.scale120 = (self.integer_scale as u32).saturating_mul(120);
            self.dirty = true;
            self.refresh_input_geometry();
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if self.is_current_surface(surface) && !self.visual.fenced() {
            crate::cadence_probe::callback(Instant::now());
            self.frame_ready = true;
            self.outgoing = None;
            if let Some(trace) = &mut self.trace {
                trace.callback(Instant::now());
            }
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl WindowHandler for State {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if self.is_current_surface(window.wl_surface()) {
            self.closed = true;
            self.visual
                .invalidate("surface closed during visual withdrawal");
            self.withdraw_input();
        }
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if !self.is_current_surface(window.wl_surface()) {
            return;
        }
        self.configure((
            configure.new_size.0.map_or(self.logical.0, |v| v.get()),
            configure.new_size.1.map_or(self.logical.1, |v| v.get()),
        ));
    }
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.is_current_surface(layer.wl_surface())
            || self
                .input_surface
                .as_ref()
                .is_some_and(|input| input.layer == *layer)
        {
            self.closed = true;
            self.visual
                .invalidate("surface closed during visual withdrawal");
            self.withdraw_input();
        } else if self
            .incoming
            .take_if(|incoming| {
                incoming.target.surface() == layer.wl_surface()
                    || incoming
                        .input_surface
                        .as_ref()
                        .is_some_and(|input| input.layer == *layer)
            })
            .is_some()
            && let Some(order) = &mut self.order
        {
            // The old surface goes on.
            order.confirmed();
        }
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if self.is_current_surface(layer.wl_surface()) {
            if self.configured
                && self.logical == configure.new_size
                && let Some(order) = &mut self.order
            {
                order.configured_again(Instant::now());
            }
            self.configure(configure.new_size);
        } else if surface_accepts_configure(self.closed, self.output_removed)
            && let Some(input) = &mut self.input_surface
            && input.layer == *layer
        {
            input.configure(configure.new_size);
        } else if let Some(incoming) = &mut self.incoming {
            if incoming.target.surface() == layer.wl_surface() {
                incoming.configured = Some(configure.new_size);
            } else if let Some(input) = &mut incoming.input_surface
                && input.layer == *layer
            {
                input.configure(configure.new_size);
            }
        }
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.selected_output.as_ref() == Some(&output) {
            self.output_updated = true;
        }
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.selected_output.as_ref() == Some(&output) {
            self.output_removed = true;
            self.visual
                .invalidate("output removed during visual withdrawal");
            self.withdraw_input();
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        fractional: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = &event
            && let Some(incoming) = &mut state.incoming
            && incoming.scaling.as_ref().map(|(object, _)| object) == Some(fractional)
        {
            incoming.scale120 = Some(*scale);
            return;
        }
        if state.fractional.as_ref() != Some(fractional) {
            return;
        }
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.scale120 = scale;
            state.dirty = true;
            state.refresh_input_geometry();
        }
    }
}

impl Dispatch<wl_callback::WlCallback, VisualWithdrawalRequest> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        request: &VisualWithdrawalRequest,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Raw typed Done entry is separate from acceptance below. In particular,
        // numeric protocol IDs alone are not proxy/connection identity proof.
        if matches!(event, wl_callback::Event::Done { .. })
            && let Some(diagnostic) = &mut state.visual_diagnostic
        {
            let pending = state.visual_sync.as_ref();
            diagnostic.raw_done(
                Instant::now(),
                WithdrawalDoneIdentity {
                    actual_id: callback.id().protocol_id(),
                    pending_id: pending.map(|(callback, _)| callback.id().protocol_id()),
                    proxy_match: pending.is_some_and(|(expected, _)| expected == callback),
                    request_match: pending.is_some_and(|(_, expected)| expected == request),
                    actual_request: *request,
                },
            );
        }
        if matches!(event, wl_callback::Event::Done { .. })
            && state
                .visual_sync
                .as_ref()
                .is_some_and(|(expected, pending)| expected == callback && pending == request)
        {
            state.visual_sync = None;
            state.visual_done = Some(*request);
            if let Some(diagnostic) = &mut state.visual_diagnostic {
                diagnostic.received(*request, Instant::now());
            }
        }
    }
}

/// Retires a surface's presenter and forgets its wake, before the surface's
/// native role goes: the GPU leases and swapchain go first, so no late WSI
/// attach can follow (closed, removed and held surfaces alike).
fn retire_surface_presenter<R: Presenter, T>(
    renderer: &mut Option<R>,
    notified_interval: &mut Option<Duration>,
    wake_registration: &mut Option<T>,
    remove: impl FnOnce(T),
    schedule: &mut Schedule,
    presenter_wake: &mut bool,
) -> Result<(), PlatformError> {
    detach_presenter(renderer, notified_interval)?;
    forget_presenter_wake(wake_registration, remove, schedule, presenter_wake);
    Ok(())
}

/// User data of the round trip that confirms a held surface's destruction.
struct SurfaceHoldSync;

impl Dispatch<wl_callback::WlCallback, SurfaceHoldSync> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &SurfaceHoldSync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. })
            && state.hold_sync.as_ref() == Some(callback)
        {
            state.hold_sync = None;
        }
    }
}

/// User data of the round trip that follows a raise in the layer.
struct LayerOrderSync;

impl Dispatch<wl_callback::WlCallback, LayerOrderSync> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &LayerOrderSync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. })
            && state.order_sync.as_ref() == Some(callback)
        {
            state.order_sync = None;
            if let Some(order) = &mut state.order {
                order.confirmed();
            }
        }
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    fn runtime_add_global(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        name: u32,
        interface: &str,
        version: u32,
    ) {
        <OutputState as RegistryHandler<Self>>::new_global(
            self, conn, qh, name, interface, version,
        );
        if self.native_pointer.seats.is_some() {
            <SeatState as RegistryHandler<Self>>::new_global(
                self, conn, qh, name, interface, version,
            );
        }
    }
    fn runtime_remove_global(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        name: u32,
        interface: &str,
    ) {
        <OutputState as RegistryHandler<Self>>::remove_global(self, conn, qh, name, interface);
        if self.native_pointer.seats.is_some() {
            <SeatState as RegistryHandler<Self>>::remove_global(self, conn, qh, name, interface);
        }
    }
}

struct FrameCallback {
    surface: wl_surface::WlSurface,
    sequence: u64,
}

impl Dispatch<wl_callback::WlCallback, FrameCallback> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        callback: &FrameCallback,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { callback_data } = event
            && state.requested_frame.accepts_callback(callback.sequence)
        {
            state.frame(connection, qh, &callback.surface, callback_data);
        }
    }
}

/// [`FrameRequests`] on the current surface.
struct SurfaceRequests<'a> {
    surface: &'a wl_surface::WlSurface,
    qh: &'a QueueHandle<State>,
    presentation: Option<&'a WpPresentation>,
    feedback: &'a mut PresentationFeedback,
}

impl FrameRequests for SurfaceRequests<'_> {
    fn frame_callback(&mut self, sequence: u64) {
        self.surface.frame(
            self.qh,
            FrameCallback {
                surface: self.surface.clone(),
                sequence,
            },
        );
    }
    fn presentation_feedback(&mut self, frame: u64, purpose: FeedbackUse) {
        if let Some(presentation) = self.presentation {
            let tag = match purpose {
                FeedbackUse::Schedule => self.feedback.tag(frame),
                FeedbackUse::ProbeOnly => self.feedback.probe_tag(frame),
            };
            self.feedback.request =
                Some(presentation.feedback(self.surface, self.qh, FeedbackRequest::new(tag)));
        }
    }
}

/// Identifies one frame's `wp_presentation_feedback` within a surface generation.
#[derive(Clone, Copy, Debug)]
struct FeedbackTag {
    generation: u64,
    frame: u64,
    /// Requested only for the cadence probe (`sim` feature, `WLR_CADENCE_PROBE`)
    /// on a frame the schedule wanted no feedback for: logged, never fed to
    /// [`PresentationFeedback`].
    probe_only: bool,
}

/// The protocol leaves feedback attached to the next commit. Invalidation
/// lets its events arrive without crediting a state-only commit to the frame.
struct FeedbackRequest {
    tag: FeedbackTag,
    // Reads and writes stay on the loop thread. Wayland user data must be Sync.
    invalidated: AtomicBool,
}

impl FeedbackRequest {
    fn new(tag: FeedbackTag) -> Self {
        Self {
            tag,
            invalidated: AtomicBool::new(false),
        }
    }

    fn invalidate(&self) {
        self.invalidated.store(true, Ordering::Relaxed);
    }

    fn valid_tag(&self) -> Option<FeedbackTag> {
        (!self.invalidated.load(Ordering::Relaxed)).then_some(self.tag)
    }
}

/// The latest `presented` event and changes since the last delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Presented {
    /// Refresh period reported with the presentation; `None` when unknown (0).
    refresh: Option<Duration>,
    /// Refreshes the previous frame was shown for, from two consecutive commits with counters.
    held: Option<u64>,
    /// The vblank it was shown at, with a refresh counter and a timestamp on
    /// the process clock (`CLOCK_MONOTONIC`).
    shown: Option<crate::schedule::Shown>,
    /// A previously available counter was lost since the last delivery.
    counter_lost: bool,
    period_change: FeedbackPeriodChange,
}

impl Presented {
    fn apply(self, schedule: &mut Schedule, now: Instant) {
        if self.counter_lost {
            schedule.vblank_counter_lost();
        }
        schedule.presented_feedback_batch(
            self.refresh,
            self.held,
            self.shown,
            self.period_change,
            now,
        );
    }
}

#[derive(Debug)]
struct LastPresented {
    frame: u64,
    seq: Option<NonZeroU64>,
    /// A discard breaks held accounting and leaves the last observed counter
    /// available for loss detection (decision `power/presented-seq-zero-no-counter`).
    discarded_since: bool,
}

/// Presentation feedback and measured frame rate of the current surface.
#[derive(Debug)]
struct PresentationFeedback {
    generation: u64,
    /// The request still pending for the next commit on this surface.
    request: Option<WpPresentationFeedback>,
    last: Option<LastPresented>,
    pending: Option<Presented>,
    /// Most recent frame counted or excluded from the measurement window.
    counted: Option<u64>,
    /// Shown frames while pacing requests feedback, else committed ones.
    meter_source: FrameSource,
    meter: FrameMeter,
    vblank_clock: VblankClock,
}

impl Default for PresentationFeedback {
    fn default() -> Self {
        Self {
            generation: 0,
            request: None,
            last: None,
            pending: None,
            counted: None,
            meter_source: FrameSource::Commit,
            meter: FrameMeter::new(FrameSource::Commit),
            vblank_clock: VblankClock::default(),
        }
    }
}

impl PresentationFeedback {
    /// A new surface starts its own measurement window.
    fn new_target(&mut self) {
        self.invalidate_request();
        self.generation += 1;
        self.last = None;
        self.pending = None;
        self.counted = None;
        self.meter_source = FrameSource::Commit;
        self.meter.reset(self.meter_source);
        self.vblank_clock = VblankClock::default();
    }

    fn invalidate_request(&mut self) {
        if let Some(request) = self.request.take()
            && let Some(data) = request.data::<FeedbackRequest>()
        {
            data.invalidate();
        }
    }

    fn buffer_committed(&mut self, frame: u64) {
        let has_feedback = self.request.take().is_some_and(|request| {
            request
                .data::<FeedbackRequest>()
                .is_some_and(|data| !data.tag.probe_only)
        });
        self.committed(frame, has_feedback);
    }

    /// Each report uses one source. Start a fresh window when the request
    /// carried by the actual buffer commit changes that source.
    fn committed(&mut self, frame: u64, has_feedback: bool) {
        let source = if has_feedback {
            FrameSource::Presentation
        } else {
            FrameSource::Commit
        };
        if source != self.meter_source {
            self.meter_source = source;
            self.meter.reset(source);
            // Feedback already in flight from an earlier window is stale.
            self.counted = frame.checked_sub(1);
        }
        if source == FrameSource::Commit {
            self.meter.frame();
        }
    }

    fn first_for(&mut self, tag: FeedbackTag) -> bool {
        let first = self.meter_source == FrameSource::Presentation
            && self.counted.is_none_or(|counted| tag.frame > counted);
        if first {
            self.counted = Some(tag.frame);
        }
        first
    }
    fn tag(&self, frame: u64) -> FeedbackTag {
        FeedbackTag {
            generation: self.generation,
            frame,
            probe_only: false,
        }
    }
    /// Tag of feedback only the cadence probe asked for.
    fn probe_tag(&self, frame: u64) -> FeedbackTag {
        FeedbackTag {
            probe_only: true,
            ..self.tag(frame)
        }
    }
    /// Repeated feedback for a frame, or feedback of an earlier surface.
    fn stale(&self, tag: FeedbackTag) -> bool {
        tag.generation != self.generation
            || self
                .last
                .as_ref()
                .is_some_and(|last| last.frame == tag.frame)
    }

    /// The number and time of the vblank the event reports, number zero if unknown.
    fn vblank(
        &mut self,
        tag: FeedbackTag,
        seq: u64,
        refresh_ns: u32,
        stamp: Option<Instant>,
        hardware: bool,
    ) -> (u64, Option<Instant>) {
        let Some(at) = stamp.filter(|_| !self.stale(tag)) else {
            return (seq, stamp);
        };
        let grid =
            (hardware && refresh_ns != 0).then(|| Duration::from_nanos(u64::from(refresh_ns)));
        self.vblank_clock
            .number(at, (seq != 0).then_some(seq), grid)
            .map_or((0, stamp), |vblank| (vblank.seq, Some(vblank.vblank)))
    }

    fn presented(&mut self, tag: FeedbackTag, seq: u64, refresh_ns: u32, vblank: Option<Instant>) {
        // Repeated feedback for a frame keeps the first event's held count.
        if self.stale(tag) {
            return;
        }
        if self.first_for(tag) {
            self.meter.frame();
        }
        // A zero sequence means the output has no counter. The frame still
        // counts as shown for FPS (decision `power/presented-seq-zero-no-counter`).
        let seq = NonZeroU64::new(seq);
        let last = self.last.as_ref();
        let held = last
            .filter(|last| !last.discarded_since && last.frame.checked_add(1) == Some(tag.frame))
            .and_then(|last| last.seq.zip(seq))
            .map(|(previous, current)| current.get().saturating_sub(previous.get()));
        let counter_lost = seq.is_none() && last.is_some_and(|last| last.seq.is_some());
        self.last = Some(LastPresented {
            frame: tag.frame,
            seq,
            discarded_since: false,
        });
        // Keep a counter loss when dispatch coalesces pending feedback
        // (decision `power/presented-seq-zero-no-counter`).
        let counter_lost = counter_lost || self.pending.is_some_and(|pending| pending.counter_lost);
        let refresh = (refresh_ns != 0).then(|| Duration::from_nanos(u64::from(refresh_ns)));
        let period_change = self
            .pending
            .map_or(FeedbackPeriodChange::Unchanged, |pending| {
                pending.period_change.coalesce(pending.refresh, refresh)
            });
        self.pending = Some(Presented {
            refresh,
            held,
            shown: vblank.zip(seq).map(|(vblank, seq)| crate::schedule::Shown {
                frame: tag.frame,
                vblank,
                seq: seq.get(),
            }),
            counter_lost,
            period_change,
        });
    }
    /// A discarded frame was never shown: the next one has no held count.
    fn discarded(&mut self, tag: FeedbackTag) {
        if tag.generation == self.generation {
            if let Some(last) = &mut self.last {
                last.discarded_since = true;
            }
            if self.first_for(tag) {
                self.meter.discarded();
            }
        }
    }
    fn take(&mut self) -> Option<Presented> {
        self.pending.take()
    }
}

impl Dispatch<WpPresentationFeedback, FeedbackRequest> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        request: &FeedbackRequest,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(tag) = request.valid_tag() else {
            return;
        };
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                let seq = (u64::from(seq_hi) << 32) | u64::from(seq_lo);
                let stamp = ((u128::from(tv_sec_hi) << 32) | u128::from(tv_sec_lo)) * 1_000_000_000
                    + u128::from(tv_nsec);
                crate::cadence_probe::presented(
                    tag.frame,
                    seq,
                    u64::try_from(stamp).unwrap_or(u64::MAX),
                    refresh,
                );
                // Feedback the probe asked for on its own is not a scheduler input.
                if tag.probe_only {
                    return;
                }
                let stamp = state
                    .presentation_clock
                    .filter(|clock| *clock == CLOCK_MONOTONIC)
                    .and_then(|_| monotonic_instant(stamp));
                let hardware = flags.into_result().is_ok_and(|flags| {
                    flags.contains(
                        wp_presentation_feedback::Kind::Vsync
                            | wp_presentation_feedback::Kind::HwClock,
                    )
                });
                let (seq, vblank) = state.feedback.vblank(tag, seq, refresh, stamp, hardware);
                state.feedback.presented(tag, seq, refresh, vblank);
            }
            wp_presentation_feedback::Event::Discarded => {
                crate::cadence_probe::discarded(tag.frame);
                if !tag.probe_only {
                    state.feedback.discarded(tag);
                }
            }
            _ => {}
        }
    }
}

delegate_compositor!(State);
delegate_output!(State);
delegate_registry!(State);
delegate_xdg_shell!(State);
delegate_xdg_window!(State);
delegate_dispatch!(State: [ZwlrLayerShellV1: GlobalData] => LayerShell);

impl Dispatch<ZwlrLayerSurfaceV1, LayerSurfaceData> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        data: &LayerSurfaceData,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Without a buffer a surface starts anew, and the configures sent before
        // are void: wlroots ends the connection of a client that acknowledges
        // one, as the toolkit does below. Such a configure can be on its way
        // while the picture is withdrawn.
        if state.visual.fenced() && matches!(event, zwlr_layer_surface_v1::Event::Configure { .. })
        {
            return;
        }
        <LayerShell as Dispatch<_, _, Self>>::event(state, layer, event, data, connection, qh);
    }
}

delegate_noop!(State: ignore WpFractionalScaleManagerV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore XdgToplevelTagManagerV1);
delegate_noop!(State: ignore wl_buffer::WlBuffer);

/// `CLOCK_MONOTONIC` as `wp_presentation.clock_id` reports it on Linux; the
/// clock of `Instant` there.
const CLOCK_MONOTONIC: u32 = 1;

/// A `CLOCK_MONOTONIC` timestamp as an `Instant`: one reading of the clock
/// next to `Instant::now()` gives the offset (decision `power/divisor-vblank-lock`).
fn monotonic_instant(stamp_ns: u128) -> Option<Instant> {
    let now = Instant::now();
    let clock = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let clock_ns =
        u128::try_from(clock.tv_sec).ok()? * 1_000_000_000 + u128::try_from(clock.tv_nsec).ok()?;
    crate::vblank::clock_instant(stamp_ns, clock_ns, now)
}

impl Dispatch<WpPresentation, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.presentation_clock = Some(clk_id);
        }
    }
}
delegate_noop!(State: ignore WpViewport);

#[cfg(test)]
#[path = "layer_order_compositor_tests.rs"]
mod layer_order_compositor_tests;
#[cfg(test)]
#[path = "visual_platform_tests.rs"]
mod visual_platform_tests;
#[cfg(test)]
#[path = "withdrawal_compositor_tests.rs"]
mod withdrawal_compositor_tests;

#[cfg(test)]
mod connect_error_tests {
    use super::*;

    /// A wrong socket or environment at the first connect is a setup error:
    /// it never reports a lost compositor.
    #[test]
    fn first_connect_failure_is_not_a_lost_compositor() {
        for error in [ConnectError::NoCompositor, ConnectError::InvalidFd] {
            assert!(
                matches!(
                    connect_error(error),
                    PlatformError::Wayland {
                        stage: "connect",
                        ..
                    }
                ),
                "first connect must stay a Wayland setup error"
            );
        }
    }

    #[test]
    fn presenter_error_on_a_closed_connection_is_a_lost_compositor() {
        let (client, server) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let connection = Connection::from_socket(client).expect("client connection");
        let refused = || PlatformError::Presenter {
            stage: "resize",
            message: "surface configure".into(),
        };
        assert!(matches!(
            presenter_or_connection_error(&connection, refused()),
            PlatformError::Presenter { .. }
        ));
        drop(server);
        assert!(matches!(
            presenter_or_connection_error(&connection, refused()),
            PlatformError::WaylandCompositorLost {
                stage: "resize",
                ..
            }
        ));
        assert!(matches!(
            presenter_or_connection_error(&connection, PlatformError::Geometry),
            PlatformError::Geometry
        ));
    }

    /// The refusal can be about the object of any interface; libwayland keeps
    /// an error of `wl_display` itself as an I/O error.
    #[test]
    fn presenter_error_after_a_refused_request_is_not_a_lost_compositor() {
        use std::io::Write;

        let (client, mut server) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let connection = Connection::from_socket(client).expect("client connection");
        // Events of more than one read precede the refusal:
        // wl_display.delete_id (opcode 1) of an unused id, 12 bytes each.
        let mut events = [1_u32, 12 << 16 | 1, 40].repeat(400);
        // wl_display.error (opcode 0): object 1, code 0, "bad".
        events.extend([1, 24 << 16, 1, 0, 4, u32::from_ne_bytes(*b"bad\0")]);
        let events: Vec<u8> = events.into_iter().flat_map(u32::to_ne_bytes).collect();
        // One write: the socket buffer has no room for a thousand small ones.
        server.write_all(&events).expect("events");
        drop(server);
        let error = presenter_or_connection_error(
            &connection,
            PlatformError::Presenter {
                stage: "resize",
                message: "surface configure".into(),
            },
        );
        assert!(
            matches!(&error, PlatformError::Presenter { stage: "resize", message }
                if message.starts_with("surface configure; the compositor closed")),
            "{error}"
        );
    }
}

#[cfg(test)]
#[path = "."]
mod presentation_feedback_tests {
    use super::*;
    use crate::schedule::{Pacing, pacing, refresh_period};
    use std::collections::VecDeque;

    #[path = "presentation_feedback_backlog_tests.rs"]
    mod backlog_tests;
    #[path = "presentation_feedback_native_tests.rs"]
    mod native_tests;

    #[test]
    fn invalidated_feedback_leaves_the_retried_frame_eligible() {
        let mut feedback = PresentationFeedback::default();
        let frame = 1;
        let previous = FeedbackRequest::new(feedback.tag(frame - 1));
        let resize = FeedbackRequest::new(feedback.tag(frame));
        let retry = FeedbackRequest::new(feedback.tag(frame));
        resize.invalidate();

        // Even after the retry commits, the resize's Presented or Discarded
        // event has no valid tag. It cannot consume the retry's frame ID.
        assert!(resize.valid_tag().is_none());
        feedback.presented(previous.valid_tag().unwrap(), 100, 8_333_333, None);
        feedback.take();
        let vblank = Instant::now();
        feedback.presented(retry.valid_tag().unwrap(), 104, 8_333_333, Some(vblank));
        let presented = feedback.take().expect("retry feedback is delivered");
        assert_eq!(presented.held, Some(4));
        assert_eq!(
            presented.shown,
            Some(crate::schedule::Shown {
                frame,
                vblank,
                seq: 104
            })
        );
    }

    #[test]
    fn held_refreshes_need_consecutive_presented_frames_of_this_surface() {
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        feedback.presented(feedback.tag(0), 100, 8_333_333, None);
        let first = feedback.take().expect("presented");
        assert_eq!(first.held, None, "no previous frame");
        assert_eq!(first.refresh, Some(Duration::from_nanos(8_333_333)));
        assert_eq!(feedback.take(), None, "taken once");
        feedback.presented(feedback.tag(1), 103, 0, None);
        assert_eq!(
            feedback.take(),
            Some(Presented {
                refresh: None,
                held: Some(3),
                shown: None,
                counter_lost: false,
                period_change: FeedbackPeriodChange::Unchanged,
            })
        );
        // A discarded frame breaks the chain.
        feedback.discarded(feedback.tag(2));
        feedback.presented(feedback.tag(3), 108, 8_333_333, None);
        assert_eq!(feedback.take().and_then(|p| p.held), None);
        // A skipped frame number (no feedback for it) too.
        feedback.presented(feedback.tag(5), 114, 8_333_333, None);
        assert_eq!(feedback.take().and_then(|p| p.held), None);
        // Events of an old surface are ignored.
        let old = feedback.tag(6);
        feedback.new_target();
        feedback.presented(old, 117, 8_333_333, None);
        assert_eq!(feedback.take(), None);
    }

    #[test]
    fn a_repeated_event_for_the_same_commit_keeps_the_held_count() {
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        feedback.presented(feedback.tag(0), 100, 8_333_333, None);
        feedback.take();
        feedback.presented(feedback.tag(1), 103, 8_333_333, None);
        // Two feedback objects on frame 1's commit: the second event is the same.
        feedback.presented(feedback.tag(1), 103, 8_333_333, None);
        assert_eq!(feedback.take().and_then(|p| p.held), Some(3));
        assert_eq!(feedback.take(), None, "one event per commit");
        // The next frame still counts from frame 1.
        feedback.presented(feedback.tag(2), 106, 8_333_333, None);
        assert_eq!(feedback.take().and_then(|p| p.held), Some(3));
    }

    #[test]
    fn a_monotonic_timestamp_names_the_frame_and_its_vblank() {
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        let vblank = Instant::now();
        feedback.presented(feedback.tag(4), 200, 8_333_333, Some(vblank));
        assert_eq!(
            feedback.take().and_then(|presented| presented.shown),
            Some(crate::schedule::Shown {
                frame: 4,
                vblank,
                seq: 200,
            })
        );
        // The clock pairing: a stamp read just now is about now.
        let clock = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let stamp = u128::try_from(clock.tv_sec).unwrap() * 1_000_000_000
            + u128::try_from(clock.tv_nsec).unwrap();
        let converted = monotonic_instant(stamp).expect("in range");
        let now = Instant::now();
        assert!(now.saturating_duration_since(converted) < Duration::from_millis(50));
        assert!(converted.saturating_duration_since(now) < Duration::from_millis(50));
    }

    #[derive(Clone, Copy)]
    enum CallbackTiming {
        AtVblank,
        OncePerSecond,
        Never,
        Paused { from: Duration, until: Duration },
    }

    #[derive(Clone, Copy)]
    enum HoldInterruption {
        LowerCap(u32),
        Pause(Duration),
    }

    const MODE_REFRESH_MHZ: u32 = 120_000;
    const WARMUP: Duration = Duration::from_secs(1);
    const LATCH: Duration = Duration::from_micros(1_500);

    type Work = fn(u64, u32) -> Duration;

    struct Scenario {
        mode_mhz: u32,
        reported_refresh_ns: u32,
        cap: u32,
        fps_mode: FpsMode,
        work: Work,
        hidden: Work,
        /// How long the native present blocks before it commits.
        native: Work,
        /// How long the GPU works on a frame once it is ready. The native
        /// present blocks for what is left of it.
        gpu: Work,
        held: bool,
        counter: fn(u64) -> bool,
        /// The counter counts frames instead of vblanks.
        counts_frames: bool,
        /// Hardware stamps, and how late each is. Its events are as late.
        stamps: Option<Work>,
        callbacks: CallbackTiming,
        latch: Duration,
        jitter: bool,
        duration: Duration,
        mode_change: Option<(Duration, u32)>,
        hold_interruption: Option<(u64, HoldInterruption)>,
    }

    impl Scenario {
        fn cap_30() -> Self {
            Self {
                mode_mhz: MODE_REFRESH_MHZ,
                reported_refresh_ns: 8_333_333,
                cap: 30,
                fps_mode: FpsMode::Cap,
                work: |_, _| Duration::from_millis(10),
                hidden: |_, _| Duration::ZERO,
                native: |_, _| Duration::ZERO,
                gpu: |_, _| Duration::ZERO,
                held: false,
                counter: |_| true,
                counts_frames: false,
                stamps: None,
                callbacks: CallbackTiming::AtVblank,
                latch: Duration::ZERO,
                jitter: false,
                duration: Duration::from_secs(100),
                mode_change: None,
                hold_interruption: None,
            }
        }
    }

    struct Metrics {
        frames: u64,
        fps: f64,
        min_commit: Duration,
        max_commit: Duration,
        min_hold: u32,
        max_hold: u32,
        off_share: f64,
    }

    impl Metrics {
        fn assert_counter_fps(&self, label: &str, min_fps: f64, reported_rate: f64, divisor: u32) {
            let max_fps = reported_rate / f64::from(divisor) * 1.01;
            assert!(
                (min_fps..=max_fps).contains(&self.fps),
                "{label}: expected {min_fps:.2}..={max_fps:.2} fps, {self}"
            );
        }
    }

    impl std::fmt::Display for Metrics {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "fps={:.4} commit_ms={:.4}..{:.4} hold={}..{} off={:.4}",
                self.fps,
                self.min_commit.as_secs_f64() * 1_000.0,
                self.max_commit.as_secs_f64() * 1_000.0,
                self.min_hold,
                self.max_hold,
                self.off_share,
            )
        }
    }

    struct Submission {
        started: Duration,
        completed: Duration,
        shown: Duration,
        vblank: u32,
        divisor: Option<u32>,
    }

    struct Presentation {
        tag: FeedbackTag,
        /// The reported time of the vblank.
        stamp: Instant,
        seq: u64,
        refresh_ns: u32,
    }

    struct SkippedHold {
        policy_changed_at: Duration,
        skipped_at: Duration,
    }

    #[derive(Default)]
    struct SimulatedPresenter {
        held: bool,
        commit_at: Option<Instant>,
        ignore_commit_deadline: bool,
    }

    struct SimulatedPresent {
        returned_at: Instant,
        policy_changed_at: Option<Instant>,
    }

    impl SimulatedPresenter {
        fn hold_commit(&mut self, deadline: Option<Instant>) -> bool {
            self.commit_at = deadline.filter(|_| self.held);
            self.held
        }

        fn present(&self, ready: Instant, interrupt_hold: bool) -> SimulatedPresent {
            if let Some(deadline) = self.commit_at
                && !self.ignore_commit_deadline
                && ready < deadline
            {
                // The test policy changes halfway through the hold. A skipped
                // present returns at the old deadline without submitting a frame.
                return SimulatedPresent {
                    returned_at: deadline,
                    policy_changed_at: interrupt_hold.then(|| ready + (deadline - ready) / 2),
                };
            }
            SimulatedPresent {
                returned_at: ready,
                policy_changed_at: None,
            }
        }
    }

    struct Simulation {
        metrics: Metrics,
        submissions: Vec<Submission>,
        skipped_hold: Option<SkippedHold>,
        paused_wakeups: usize,
    }

    impl Simulation {
        fn assert_commit_floors(
            &self,
            floor: impl Fn(usize, &Submission) -> Option<(u32, Duration)>,
        ) {
            let mut checked = 0;
            for (previous_frame, pair) in self.submissions.windows(2).enumerate() {
                if let Some((n, period)) = floor(previous_frame, &pair[1]) {
                    let minimum = period * n - period / 2;
                    let interval = pair[1].completed - pair[0].completed;
                    assert!(
                        interval >= minimum,
                        "after frame {previous_frame}: commit interval {interval:?} < {minimum:?}"
                    );
                    checked += 1;
                }
            }
            assert!(checked > 0, "the scenario must exercise the commit floor");
        }
    }

    fn lcg(seed: &mut u32) -> u32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *seed
    }

    fn set_simulated_rate(
        schedule: &mut Schedule,
        scenario: &Scenario,
        refresh_mhz: u32,
        host_cap: u32,
    ) -> Option<u32> {
        let refresh_mhz = Some(refresh_mhz);
        let pacing = pacing(scenario.cap, scenario.fps_mode, refresh_mhz, Some(host_cap));
        schedule.set_period(refresh_period(refresh_mhz));
        schedule.set_pacing(pacing);
        match pacing {
            Pacing::Divisor { n, .. } => Some(n),
            _ => None,
        }
    }

    fn simulate(label: &str, scenario: Scenario) -> Simulation {
        let presenter = SimulatedPresenter {
            held: scenario.held,
            ..SimulatedPresenter::default()
        };
        simulate_with_presenter(label, scenario, presenter)
    }

    fn simulate_with_presenter(
        label: &str,
        scenario: Scenario,
        mut presenter: SimulatedPresenter,
    ) -> Simulation {
        let base = Instant::now();
        let end = base + scenario.duration;
        let feedback_delay = Duration::from_millis(1);
        let mut mode_mhz = scenario.mode_mhz;
        let mut host_cap = scenario.cap;
        let mut reported_refresh_ns = scenario.reported_refresh_ns;
        let mut real_period = reported_period(reported_refresh_ns, mode_mhz);
        let mut vblank_epoch = base;
        let mut epoch_seq = 0;
        let mut schedule = Schedule::new(base, scenario.cap, Backend::Feedback);
        let mut divisor = set_simulated_rate(&mut schedule, &scenario, mode_mhz, host_cap);
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();

        let mut now = base;
        let mut mode_change = scenario.mode_change.map(|(at, mhz)| (base + at, mhz));
        let mut hold_interruption = scenario.hold_interruption;
        let mut skipped_hold = None;
        let mut presentation_resume_at = None;
        let mut paused_wakeups = 0;
        let (mut pause_at, mut resume_at) = match scenario.callbacks {
            CallbackTiming::Paused { from, until } => (Some(base + from), Some(base + until)),
            _ => (None, None),
        };
        let mut callbacks_paused = false;
        let mut callback_at: Option<Instant> = None;
        // A long frame can leave the next attempt due before its feedback arrives.
        let mut presentations: VecDeque<Presentation> = VecDeque::new();
        let mut requested_feedback = None;
        let mut last_vblank = None;
        let mut had_counter = false;
        let mut submissions = Vec::new();
        // Separate streams give paired scenarios the same work even if they wake at different times.
        let mut work_seed = 0x2545_f491;
        let mut hidden_seed = 0x4528_21e6;
        let mut native_seed = 0x3c6e_f372;
        let mut gpu_seed = 0x5be0_cd19;
        let mut wake_seed = 0x4471_9a53;
        let mut stamp_seed = 0x1b87_3593;
        loop {
            let pacing_wake = now
                + presentation_wait(
                    &schedule,
                    presentation_resume_at.is_none(),
                    now,
                    Some(end - now),
                )
                .expect("bounded by the scenario end");
            let wake = [
                callback_at,
                presentations
                    .front()
                    .map(|event| event.stamp + feedback_delay),
                mode_change.map(|(at, _)| at),
                pause_at,
                resume_at,
                presentation_resume_at,
            ]
            .into_iter()
            .flatten()
            .fold(pacing_wake, Instant::min);
            let delay = if scenario.jitter {
                Duration::from_nanos(u64::from(lcg(&mut wake_seed) % 500_001))
            } else {
                Duration::ZERO
            };
            now = now.max(wake + delay);
            if now >= end {
                break;
            }
            if let Some(resume) = presentation_resume_at {
                if now < resume {
                    paused_wakeups += 1;
                    // Stop at the first unexpected wake to avoid spinning with a due retry.
                    break;
                }
                presentation_resume_at = None;
            }
            if let Some((at, mhz)) = mode_change.filter(|&(at, _)| at <= now) {
                // The switch is between flips. Keep counting physical vblanks across the mode change.
                assert!(presentations.iter().all(|event| event.stamp < at));
                epoch_seq +=
                    u32::try_from((at - vblank_epoch).as_nanos() / real_period.as_nanos()).unwrap();
                vblank_epoch = at;
                mode_mhz = mhz;
                real_period = refresh_period(Some(mhz)).unwrap();
                reported_refresh_ns = u32::try_from(real_period.as_nanos()).unwrap();
                divisor = set_simulated_rate(&mut schedule, &scenario, mode_mhz, host_cap);
                mode_change = None;
            }
            if pause_at.is_some_and(|at| at <= now) {
                schedule.permission = false;
                callbacks_paused = true;
                pause_at = None;
            }
            if callback_at.is_some_and(|at| at <= now) {
                schedule.permission = !callbacks_paused;
                callback_at = None;
            }
            if resume_at.is_some_and(|at| at <= now) {
                schedule.permission = true;
                callbacks_paused = false;
                resume_at = None;
            }
            while presentations
                .front()
                .is_some_and(|event| event.stamp + feedback_delay <= now)
            {
                let event = presentations.pop_front().unwrap();
                let (seq, vblank) = feedback.vblank(
                    event.tag,
                    event.seq,
                    event.refresh_ns,
                    Some(event.stamp),
                    scenario.stamps.is_some(),
                );
                feedback.presented(event.tag, seq, event.refresh_ns, vblank);
                feedback
                    .take()
                    .expect("presentation feedback")
                    .apply(&mut schedule, now);
            }
            let deadline = schedule.commit_deadline();
            schedule.held_commit = presenter.hold_commit(deadline);
            if schedule.ready(now) {
                let frame = schedule.frame_id();
                // A request rides the next commit even if this attempt skips.
                let requested =
                    *requested_feedback.get_or_insert_with(|| schedule.wants_feedback());
                let started = now + (scenario.hidden)(frame, lcg(&mut hidden_seed));
                let ready = started + (scenario.work)(frame, lcg(&mut work_seed));
                let interruption = hold_interruption.take_if(|(at, _)| *at == frame);
                let present = presenter.present(ready, interruption.is_some());
                let released = present.returned_at;
                let native = (scenario.native)(frame, lcg(&mut native_seed));
                let completed = if present.policy_changed_at.is_none() {
                    let gpu_done = ready + (scenario.gpu)(frame, lcg(&mut gpu_seed));
                    released.max(gpu_done) + native
                } else {
                    released
                };
                if present.policy_changed_at.is_none()
                    && let Some(deadline) = deadline
                {
                    assert!(
                        released >= deadline,
                        "{label}: frame {frame} released before the pacing deadline at {:?}, due {:?}",
                        released - base,
                        deadline - base,
                    );
                }
                if completed >= end {
                    break;
                }
                if let Some((_, interruption)) = interruption {
                    let changed_at = present
                        .policy_changed_at
                        .unwrap_or_else(|| panic!("{label}: frame {frame} must be held"));
                    skipped_hold = Some(SkippedHold {
                        policy_changed_at: changed_at - base,
                        skipped_at: completed - base,
                    });
                    assert!(!schedule.completed(started, completed, PresentOutcome::Skipped));
                    now = completed;
                    match interruption {
                        HoldInterruption::LowerCap(cap) => {
                            // Apply the new rate after charging the skip at the old rate.
                            host_cap = cap;
                            divisor =
                                set_simulated_rate(&mut schedule, &scenario, mode_mhz, host_cap);
                        }
                        HoldInterruption::Pause(duration) => {
                            // The presenter gate closes while the compositor permission survives.
                            presentation_resume_at = Some(changed_at + duration);
                        }
                    }
                    continue;
                }
                let anchor = if let Some(render_start) = schedule.render_start() {
                    schedule.prepared(render_start.max(now), ready);
                    released
                } else {
                    started
                };
                let tag = feedback.tag(frame);
                feedback.committed(frame, requested);
                requested_feedback = None;
                assert!(
                    schedule.completed(anchor, completed, PresentOutcome::Presented),
                    "{label}: frame {frame} must request a callback"
                );
                now = completed;

                let first_eligible = (completed - vblank_epoch + scenario.latch)
                    .as_nanos()
                    .div_ceil(real_period.as_nanos());
                let vblank_number = epoch_seq + u32::try_from(first_eligible).unwrap();
                assert!(
                    last_vblank != Some(vblank_number),
                    "{label}: frame {frame} shares vblank {vblank_number} with the previous frame"
                );
                let vblank = vblank_epoch + real_period * (vblank_number - epoch_seq);
                last_vblank = Some(vblank_number);
                let stamp = vblank
                    + scenario
                        .stamps
                        .map_or(Duration::ZERO, |late| late(frame, lcg(&mut stamp_seed)));
                callback_at = match scenario.callbacks {
                    CallbackTiming::AtVblank | CallbackTiming::Paused { .. } => Some(stamp),
                    CallbackTiming::OncePerSecond => {
                        Some(base + Duration::from_secs((completed - base).as_secs() + 1))
                    }
                    CallbackTiming::Never => None,
                };
                if requested {
                    let seq = if scenario.counts_frames {
                        frame + 1
                    } else if (scenario.counter)(frame) {
                        had_counter = true;
                        u64::from(vblank_number)
                    } else {
                        0
                    };
                    presentations.push_back(Presentation {
                        tag,
                        stamp,
                        seq,
                        refresh_ns: reported_refresh_ns,
                    });
                }
                submissions.push(Submission {
                    started: started - base,
                    completed: completed - base,
                    shown: vblank - base,
                    vblank: vblank_number,
                    divisor,
                });
            }
        }

        let warmup_end = submissions.partition_point(|frame| frame.shown < WARMUP);
        let shown_end = submissions.partition_point(|frame| frame.shown < scenario.duration);
        let steady = &submissions[warmup_end..shown_end];
        let holds = steady
            .windows(2)
            .map(|pair| pair[1].vblank - pair[0].vblank);
        let commit_intervals = submissions
            .windows(2)
            .map(|pair| pair[1].completed - pair[0].completed);
        let off = steady.windows(2).filter(|pair| {
            pair[1]
                .divisor
                .is_some_and(|n| pair[1].vblank - pair[0].vblank != n)
        });
        let hold_count = count(holds.clone().count());
        let metrics = Metrics {
            frames: schedule.frame_id(),
            fps: count(steady.len()) / (scenario.duration - WARMUP).as_secs_f64(),
            min_commit: commit_intervals.clone().min().unwrap_or_default(),
            max_commit: commit_intervals.max().unwrap_or_default(),
            min_hold: holds.clone().min().unwrap_or(0),
            max_hold: holds.max().unwrap_or(0),
            off_share: if hold_count > 0.0 {
                count(off.count()) / hold_count
            } else {
                0.0
            },
        };
        eprintln!("{label}: {metrics}");
        // A fixed divisor can run ahead of the mode when it locks to real vblanks.
        if !had_counter {
            let cap = f64::from(scenario.cap);
            assert!(
                metrics.fps <= cap * 1.001,
                "{label}: exceeded cap {cap}: {metrics}"
            );
        }
        Simulation {
            metrics,
            submissions,
            skipped_hold,
            paused_wakeups,
        }
    }

    fn count(frames: usize) -> f64 {
        f64::from(u32::try_from(frames).unwrap())
    }

    fn variable_work(frame: u64, _: u32) -> Duration {
        Duration::from_millis(if frame % 3 == 2 { 11 } else { 4 })
    }

    fn lcg_work(_: u64, sample: u32) -> Duration {
        Duration::from_nanos(1_500_000 + u64::from(sample % 2_000_001))
    }

    fn constant_counter(enabled: bool) -> fn(u64) -> bool {
        if enabled { |_| true } else { |_| false }
    }

    fn period_120_hz() -> Duration {
        refresh_period(Some(MODE_REFRESH_MHZ)).unwrap()
    }

    fn reported_period(refresh_ns: u32, mode_mhz: u32) -> Duration {
        if refresh_ns == 0 {
            refresh_period(Some(mode_mhz)).unwrap()
        } else {
            Duration::from_nanos(u64::from(refresh_ns))
        }
    }

    fn assert_held_cadence(
        label: &str,
        scenario: Scenario,
        divisor: u32,
        max_hold: u32,
    ) -> Simulation {
        assert!(scenario.held);
        let cap = f64::from(scenario.cap);
        let period = refresh_period(Some(scenario.mode_mhz)).unwrap();
        let result = simulate(label, scenario);
        result.assert_commit_floors(|_, _| Some((divisor, period)));
        let metrics = &result.metrics;
        assert!(
            (cap - 0.1..=cap * 1.001).contains(&metrics.fps),
            "{label}: {metrics}"
        );
        assert_eq!(metrics.min_hold, divisor, "{label}: {metrics}");
        assert!(metrics.max_hold <= max_hold, "{label}: {metrics}");
        result
    }

    #[test]
    fn held_commits_keep_cadence_with_variable_heavy_work() {
        for has_counter in [true, false] {
            // The second-largest sample plus margin can still miss an outlier.
            // Without the lock, that lateness shifts the timer's phase and can
            // occasionally cross one vblank. The FPS bound limits those misses.
            let max_hold = if has_counter { 4 } else { 5 };
            assert_held_cadence(
                &format!("12–20 ms work (counter={has_counter})"),
                Scenario {
                    work: |_, sample| {
                        Duration::from_nanos(12_000_000 + u64::from(sample % 8_000_001))
                    },
                    counter: constant_counter(has_counter),
                    held: true,
                    latch: LATCH,
                    ..Scenario::cap_30()
                },
                4,
                max_hold,
            );
        }
    }

    #[test]
    fn held_commits_budget_work_before_present() {
        assert_held_cadence(
            "8–12 ms update and 3 ms present",
            Scenario {
                hidden: |_, sample| Duration::from_nanos(8_000_000 + u64::from(sample % 4_000_001)),
                work: |_, _| Duration::from_millis(3),
                latch: LATCH,
                held: true,
                ..Scenario::cap_30()
            },
            4,
            4,
        );
    }

    #[test]
    fn held_commits_allow_work_up_to_the_render_budget() {
        for has_counter in [true, false] {
            assert_held_cadence(
                &format!("24 ms work (counter={has_counter})"),
                Scenario {
                    work: |_, _| Duration::from_millis(24),
                    counter: constant_counter(has_counter),
                    held: true,
                    latch: LATCH,
                    ..Scenario::cap_30()
                },
                4,
                4,
            );
        }
    }

    #[test]
    fn held_commits_preserve_light_work_cadence() {
        let legacy = simulate(
            "light work without hold",
            Scenario {
                work: lcg_work,
                latch: LATCH,
                ..Scenario::cap_30()
            },
        );
        let held = assert_held_cadence(
            "light work with hold",
            Scenario {
                work: lcg_work,
                latch: LATCH,
                held: true,
                ..Scenario::cap_30()
            },
            4,
            4,
        );
        assert_eq!(held.metrics.fps, legacy.metrics.fps);
        assert_eq!(held.metrics.min_hold, legacy.metrics.min_hold);
        assert_eq!(held.metrics.max_hold, legacy.metrics.max_hold);
        // The paired commits stay within the 3.5 ms upper bound on light work.
        for (frame, (held, legacy)) in held.submissions.iter().zip(&legacy.submissions).enumerate()
        {
            let shift = held.completed.abs_diff(legacy.completed);
            assert!(
                shift <= Duration::from_micros(3_500),
                "frame {frame}: {shift:?}"
            );
        }
    }

    #[test]
    fn held_commits_keep_cadence_at_other_rates_and_divisors() {
        let cases: [(u32, u32, FpsMode, u32, Work); 3] = [
            (60_000, 30, FpsMode::Cap, 2, |_, _| {
                Duration::from_millis(16)
            }),
            (144_000, 36, FpsMode::Cap, 4, |_, _| {
                Duration::from_millis(20)
            }),
            (
                120_000,
                60,
                FpsMode::RefreshDivisor(RefreshDivisor::new(2).unwrap()),
                2,
                |_, _| Duration::from_millis(6),
            ),
        ];
        for (mode_mhz, cap, fps_mode, divisor, work) in cases {
            let period = refresh_period(Some(mode_mhz)).unwrap();
            for has_counter in [true, false] {
                assert_held_cadence(
                    &format!("{mode_mhz} mHz, divisor {divisor} (counter={has_counter})"),
                    Scenario {
                        mode_mhz,
                        reported_refresh_ns: u32::try_from(period.as_nanos()).unwrap(),
                        cap,
                        fps_mode,
                        work,
                        counter: constant_counter(has_counter),
                        latch: LATCH,
                        held: true,
                        ..Scenario::cap_30()
                    },
                    divisor,
                    divisor,
                );
            }
        }
    }

    #[test]
    fn held_commits_obey_a_stricter_cap_after_a_skipped_hold() {
        let period = period_120_hz();
        let minimum = period * 8 - period / 2;
        for has_counter in [false, true] {
            let label = format!("cap 30 to 15 during a hold (counter={has_counter})");
            let result = simulate(
                &label,
                Scenario {
                    work: |_, _| Duration::from_millis(16),
                    counter: constant_counter(has_counter),
                    held: true,
                    latch: LATCH,
                    duration: Duration::from_secs(10),
                    hold_interruption: Some((60, HoldInterruption::LowerCap(15))),
                    ..Scenario::cap_30()
                },
            );
            let skipped = result.skipped_hold.expect("cap change during a hold");
            let first_after = result
                .submissions
                .partition_point(|frame| frame.completed < skipped.policy_changed_at);
            assert_eq!(first_after, 60, "{label}: commits before the change");
            let after = &result.submissions[first_after..];
            assert!(after.len() > 15, "{label}: paced frames after the change");
            assert!(
                after[0].completed > skipped.skipped_at,
                "{label}: old deadline committed"
            );

            for pair in result.submissions[first_after - 1..].windows(2) {
                let interval = pair[1].completed - pair[0].completed;
                assert!(
                    interval >= minimum,
                    "{label}: commit interval {interval:?} < {minimum:?}"
                );
                assert!(
                    pair[1].vblank - pair[0].vblank >= 8,
                    "{label}: exceeded cap 15"
                );
            }
            assert!(
                after
                    .windows(2)
                    .all(|pair| pair[1].vblank - pair[0].vblank == 8),
                "{label}: expected steady 15 fps with eight-refresh holds"
            );
        }
    }

    #[test]
    fn held_commits_retry_on_the_reported_vblank_clock() {
        let label = "cap 30 to 5 during a hold with 120 Hz feedback on a 60 Hz mode";
        let period = period_120_hz();
        let result = simulate(
            label,
            Scenario {
                mode_mhz: 60_000,
                reported_refresh_ns: u32::try_from(period.as_nanos()).unwrap(),
                work: |_, _| Duration::from_millis(1),
                held: true,
                latch: LATCH,
                duration: Duration::from_secs(10),
                hold_interruption: Some((60, HoldInterruption::LowerCap(5))),
                ..Scenario::cap_30()
            },
        );
        let skipped = result
            .skipped_hold
            .as_ref()
            .expect("cap change during a hold");
        let first_after = result
            .submissions
            .partition_point(|frame| frame.completed < skipped.policy_changed_at);
        assert_eq!(first_after, 60, "{label}: commits before the change");
        let after = &result.submissions[first_after..];
        assert!(after.len() > 15, "{label}: paced frames after the change");
        assert!(
            after[0].completed > skipped.skipped_at,
            "{label}: old deadline committed"
        );

        // A 12-vblank divisor at 60 Hz is 24 vblanks on the reported clock.
        // The first retry must wait at least 23.5 reported periods (195.833 ms).
        result.assert_commit_floors(|previous, _| {
            (previous + 1 >= first_after).then_some((24, period))
        });
        assert!(
            after
                .windows(2)
                .all(|pair| pair[1].vblank - pair[0].vblank >= 24),
            "{label}: exceeded 5 fps at the reported rate"
        );
    }

    #[test]
    fn held_commits_retry_on_the_new_exact_cap_grid() {
        let step = Duration::from_secs_f64(1.0 / 7.0);
        let minimum = step - period_120_hz() / 2;
        for has_counter in [false, true] {
            let label = format!("cap 30 to 7 during a hold (counter={has_counter})");
            let result = simulate(
                &label,
                Scenario {
                    work: |_, _| Duration::from_millis(1),
                    counter: constant_counter(has_counter),
                    held: true,
                    latch: LATCH,
                    duration: Duration::from_secs(10),
                    hold_interruption: Some((60, HoldInterruption::LowerCap(7))),
                    ..Scenario::cap_30()
                },
            );
            let skipped = result.skipped_hold.expect("cap change during a hold");
            let first_after = result
                .submissions
                .partition_point(|frame| frame.completed < skipped.policy_changed_at);
            assert_eq!(first_after, 60, "{label}: commits before the change");
            let last_commit = result.submissions[first_after - 1].completed;
            let after = &result.submissions[first_after..];
            assert!(after.len() > 40, "{label}: paced frames after the change");
            let gap = after[0].completed - last_commit;
            assert!(gap >= minimum, "{label}: commit gap {gap:?} < {minimum:?}");
            assert_eq!(
                after[0].started,
                last_commit + minimum,
                "{label}: grid anchor"
            );

            // Measure the average across whole grid steps between commits.
            let elapsed = after.last().unwrap().completed - after[0].completed;
            let min_elapsed = step * u32::try_from(after.len() - 1).unwrap();
            assert!(elapsed >= min_elapsed, "{label}: exceeded 7 fps");
        }
    }

    #[test]
    fn held_commits_do_not_wake_for_a_retry_while_paused() {
        let pause = Duration::from_millis(1_500);
        let result = simulate(
            "pause during a hold",
            Scenario {
                work: |_, _| Duration::from_millis(16),
                held: true,
                latch: LATCH,
                duration: Duration::from_secs(10),
                hold_interruption: Some((60, HoldInterruption::Pause(pause))),
                ..Scenario::cap_30()
            },
        );
        let skipped = result.skipped_hold.expect("pause during a hold");
        assert_eq!(result.paused_wakeups, 0, "presentation woke while paused");
        let first_after = result
            .submissions
            .partition_point(|frame| frame.completed < skipped.policy_changed_at);
        assert_eq!(first_after, 60, "commits before the pause");
        let resumed = result
            .submissions
            .get(first_after)
            .expect("resumed presentation");
        assert!(
            resumed.started >= skipped.policy_changed_at + pause,
            "attempt while paused"
        );
    }

    #[test]
    fn alternating_counter_loss_keeps_the_planned_cadence() {
        let metrics = simulate(
            "S1",
            Scenario {
                work: variable_work,
                counter: |frame| frame % 3 != 2,
                ..Scenario::cap_30()
            },
        )
        .metrics;
        metrics.assert_counter_fps("S1", 29.99, period_120_hz().as_secs_f64().recip(), 4);
        assert_eq!((metrics.min_hold, metrics.max_hold), (4, 4), "{metrics}");
        let minimum = Duration::from_micros(26_330) - Duration::from_micros(1);
        assert!(metrics.min_commit >= minimum, "{metrics}");
    }

    #[test]
    fn no_counter_workloads_keep_the_commit_floor_and_cadence() {
        let cases: [(&str, Work, bool, f64); 3] = [
            ("S2a", variable_work, false, 25.1),
            (
                "S2b",
                |frame, _| Duration::from_millis(if frame.is_multiple_of(2) { 2 } else { 20 }),
                false,
                22.5,
            ),
            ("S2c", lcg_work, true, 27.6),
        ];
        for (label, work, jitter, min_fps) in cases {
            let result = simulate(
                label,
                Scenario {
                    work,
                    counter: |_| false,
                    latch: if jitter { LATCH } else { Duration::ZERO },
                    jitter,
                    ..Scenario::cap_30()
                },
            );
            result.assert_commit_floors(|_, _| Some((4, period_120_hz())));
            let metrics = result.metrics;
            assert!(
                metrics.fps >= min_fps && metrics.min_hold >= 4,
                "{label}: {metrics}"
            );
        }
    }

    #[test]
    fn counter_divisor_two_with_a_slow_fifth_frame() {
        let metrics = simulate(
            "S3a",
            Scenario {
                cap: 60,
                fps_mode: FpsMode::RefreshDivisor(RefreshDivisor::new(2).unwrap()),
                work: |frame, _| Duration::from_millis(if frame % 5 == 4 { 14 } else { 3 }),
                latch: LATCH,
                ..Scenario::cap_30()
            },
        )
        .metrics;
        metrics.assert_counter_fps(
            "S3a",
            60.00 - 0.01,
            period_120_hz().as_secs_f64().recip(),
            2,
        );
        assert!(metrics.max_hold <= 3, "{metrics}");
    }

    #[test]
    fn counter_cap_30_keeps_main_cadence_for_each_workload() {
        let cases: [(&str, Work, bool, f64, bool); 3] = [
            ("S3b", |_, _| Duration::from_millis(10), false, 30.00, true),
            ("S3c", variable_work, false, 27.69, false),
            ("S3d", lcg_work, true, 30.00, true),
        ];
        for (label, work, jitter, main_fps, even_holds) in cases {
            let metrics = simulate(
                label,
                Scenario {
                    work,
                    latch: LATCH,
                    jitter,
                    ..Scenario::cap_30()
                },
            )
            .metrics;
            metrics.assert_counter_fps(
                label,
                main_fps - 0.01,
                period_120_hz().as_secs_f64().recip(),
                4,
            );
            if even_holds {
                assert_eq!(
                    (metrics.min_hold, metrics.max_hold),
                    (4, 4),
                    "{label}: {metrics}"
                );
            }
        }
    }

    #[test]
    fn faster_feedback_without_a_counter_keeps_the_mode_commit_floor() {
        // At 144 Hz, a short frame exposes a 28.28 ms gap if feedback sets the floor.
        for (label, reported_refresh_ns) in [("S4a", 6_944_444), ("S4d-off", 8_264_463)] {
            let result = simulate(
                label,
                Scenario {
                    reported_refresh_ns,
                    work: |frame, _| {
                        Duration::from_micros(if frame.is_multiple_of(2) { 6_000 } else { 500 })
                    },
                    counter: |_| false,
                    ..Scenario::cap_30()
                },
            );
            result.assert_commit_floors(|_, _| Some((4, period_120_hz())));
        }
    }

    #[test]
    fn slower_reported_clock_keeps_the_cap_with_three_vblank_holds() {
        // At 72 Hz the 33.33 ms cap interval is 2.4 vblanks. Rounding up to three
        // gives 24 fps, two would give 36 fps above the cap of 30.
        let label = "72 Hz feedback with a 120 Hz mode";
        let reported_refresh_ns = 13_888_889;
        let result = simulate(
            label,
            Scenario {
                reported_refresh_ns,
                work: |frame, _| Duration::from_millis(if frame == 1 { 2 } else { 6 }),
                // A late start followed by light work still makes its target.
                // The lock predicts the next start using the earlier 6 ms sample.
                callbacks: CallbackTiming::Paused {
                    from: Duration::from_millis(30),
                    until: Duration::from_millis(51),
                },
                latch: LATCH,
                ..Scenario::cap_30()
            },
        );
        let period = reported_period(reported_refresh_ns, MODE_REFRESH_MHZ);
        let late = &result.submissions[1];
        let next = &result.submissions[2];
        assert_eq!(late.started, Duration::from_millis(51), "{label}");
        assert_eq!(
            next.started - late.started,
            period * 3 - period / 2,
            "{label}: spacing must bind on the reported clock"
        );
        assert_eq!(
            next.vblank - late.vblank,
            3,
            "{label}: lost the lock target"
        );
        let metrics = result.metrics;
        assert_eq!(
            (metrics.min_hold, metrics.max_hold),
            (3, 3),
            "{label}: {metrics}"
        );
        metrics.assert_counter_fps(
            label,
            23.9,
            reported_period(reported_refresh_ns, MODE_REFRESH_MHZ)
                .as_secs_f64()
                .recip(),
            3,
        );
        assert!(metrics.fps <= 30.0, "{label}: exceeded cap 30: {metrics}");
    }

    #[test]
    fn counter_follows_the_reported_clock_or_mode_on_vrr() {
        let period_121_ns = 8_264_463;
        for (label, reported_refresh_ns, reported_rate, divisor, min_fps) in [
            // Main's 33.89 fps exceeded the configured 30 fps. The nominal
            // four-vblank cadence at 144 Hz is 36 fps. Five vblanks give 28.8 fps.
            ("S4b", 6_944_444, 144.0, 5, 28.5),
            (
                "S4d-on",
                period_121_ns,
                reported_period(period_121_ns, MODE_REFRESH_MHZ)
                    .as_secs_f64()
                    .recip(),
                4,
                30.25 - 0.01,
            ),
            (
                "S4e",
                0,
                period_120_hz().as_secs_f64().recip(),
                4,
                30.00 - 0.01,
            ),
        ] {
            let metrics = simulate(
                label,
                Scenario {
                    reported_refresh_ns,
                    work: |_, _| Duration::from_millis(6),
                    ..Scenario::cap_30()
                },
            )
            .metrics;
            metrics.assert_counter_fps(label, min_fps, reported_rate, divisor);
            assert_eq!(
                (metrics.min_hold, metrics.max_hold),
                (divisor, divisor),
                "{label}: {metrics}"
            );
        }
    }

    #[test]
    fn once_a_second_callback_still_one_frame_per_callback() {
        for has_counter in [true, false] {
            let metrics = simulate(
                &format!("S5a (counter={has_counter})"),
                Scenario {
                    counter: constant_counter(has_counter),
                    callbacks: CallbackTiming::OncePerSecond,
                    ..Scenario::cap_30()
                },
            )
            .metrics;
            assert!(
                (99..=101).contains(&metrics.frames),
                "{} frames: {metrics}",
                metrics.frames
            );
        }
    }

    #[test]
    fn closed_permission_stops_after_the_initial_commit() {
        for has_counter in [true, false] {
            let metrics = simulate(
                &format!("S5b (counter={has_counter})"),
                Scenario {
                    counter: constant_counter(has_counter),
                    callbacks: CallbackTiming::Never,
                    ..Scenario::cap_30()
                },
            )
            .metrics;
            assert_eq!(metrics.frames, 1, "{metrics}");
        }
    }

    #[test]
    fn mode_change_guards_the_first_commit_at_the_new_rate() {
        let switch = Duration::from_secs(10);
        let result = simulate(
            "S6",
            Scenario {
                counter: |_| false,
                mode_change: Some((switch, 60_000)),
                duration: Duration::from_secs(30),
                ..Scenario::cap_30()
            },
        );
        let period_60 = refresh_period(Some(60_000)).unwrap();
        result.assert_commit_floors(|_, later| {
            if later.started < switch {
                assert_eq!(later.divisor, Some(4));
                Some((4, period_120_hz()))
            } else {
                assert_eq!(later.divisor, Some(2));
                Some((2, period_60))
            }
        });
        let switched = result
            .submissions
            .partition_point(|frame| frame.started < switch);
        assert!(switched > 0 && switched < result.submissions.len());
        for pair in result.submissions[switched - 1..].windows(2) {
            assert!(pair[1].completed - pair[0].completed >= period_60 * 2 - period_60 / 2);
        }
    }

    #[test]
    fn resumed_callbacks_restore_cadence_without_a_burst() {
        let pause = Duration::from_secs(5);
        let resume = Duration::from_secs(7);
        let end = Duration::from_secs(20);
        for has_counter in [true, false] {
            let label = if has_counter { "S7-on" } else { "S7-off" };
            let result = simulate(
                label,
                Scenario {
                    counter: constant_counter(has_counter),
                    callbacks: CallbackTiming::Paused {
                        from: pause,
                        until: resume,
                    },
                    duration: end,
                    ..Scenario::cap_30()
                },
            );
            let resumed = result
                .submissions
                .partition_point(|frame| frame.started < resume);
            let before = &result.submissions[resumed - 1];
            let after = result.submissions[resumed].completed;
            // Work already in progress may complete after the gate closes.
            assert!(
                before.started < pause,
                "{label}: an attempt started during the pause"
            );
            assert!(after - before.completed >= period_120_hz() * 4 - period_120_hz() / 2);
            let fps = count(result.submissions.len() - resumed) / (end - resume).as_secs_f64();
            if has_counter {
                result.metrics.assert_counter_fps(
                    label,
                    26.89 - 0.01,
                    period_120_hz().as_secs_f64().recip(),
                    4,
                );
                assert!(fps >= 29.0, "{label}: resumed at {fps} fps");
            } else {
                result.assert_commit_floors(|_, _| Some((4, period_120_hz())));
                // A full 33.33 ms floor plus 10 ms of work gives about 23.08 fps.
                assert!(fps >= 23.0, "{label}: resumed at {fps} fps");
            }
        }
    }

    fn assert_divisor_cap_cadence(has_counter: bool) {
        let base = Instant::now();
        let end = base + Duration::from_secs(1);
        let work = Duration::from_millis(2);
        let feedback_delay = Duration::from_millis(1);
        let source_period = Duration::from_secs_f64(1.0 / 35.0);
        let refresh_ns = 8_333_333;
        let cap_pacing = pacing(30, FpsMode::Cap, Some(120_000), None);
        let Pacing::Divisor { n: 4, period, .. } = cap_pacing else {
            panic!("cap 30 on a 120 Hz output must select divisor 4, got {cap_pacing:?}");
        };
        let mut schedule = Schedule::new(base, 30, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(cap_pacing);
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();

        let mut now = base;
        let mut next_source = base;
        let mut source_pending = false;
        let mut callback_at: Option<Instant> = None;
        let mut presentation: Option<(FeedbackTag, Instant, u64)> = None;
        let mut last_vblank = None;
        loop {
            let wake = [
                Some(next_source),
                callback_at,
                presentation.map(|(_, vblank, _)| vblank + feedback_delay),
                (source_pending && schedule.permission).then_some(schedule.next_frame),
            ]
            .into_iter()
            .flatten()
            .min()
            .expect("the source always has an upcoming frame");
            now = now.max(wake);
            if now >= end {
                break;
            }
            if next_source <= now {
                source_pending = true;
                next_source += source_period;
            }
            if callback_at.is_some_and(|at| at <= now) {
                schedule.permission = true;
                callback_at = None;
            }
            if let Some((tag, vblank, seq)) = presentation
                && vblank + feedback_delay <= now
            {
                feedback.presented(tag, seq, refresh_ns, Some(vblank));
                feedback
                    .take()
                    .expect("presentation feedback")
                    .apply(&mut schedule, now);
                presentation = None;
            }
            if source_pending && schedule.ready(now) {
                let completed = now + work;
                if completed >= end {
                    break;
                }
                let frame = schedule.frame_id();
                let tag = feedback.tag(frame);
                feedback.committed(frame, true);
                assert!(schedule.completed(now, completed, PresentOutcome::Presented));
                now = completed;
                source_pending = false;

                let after_commit = (completed - base).as_nanos() / period.as_nanos() + 1;
                let vblank_number = u32::try_from(after_commit).unwrap();
                assert!(
                    last_vblank != Some(vblank_number),
                    "divisor cap cadence (counter={has_counter}): frame {frame} shares vblank \
                     {vblank_number} with the previous frame"
                );
                let vblank = base + period * vblank_number;
                let seq = if has_counter {
                    u64::from(vblank_number)
                } else {
                    0
                };
                last_vblank = Some(vblank_number);
                callback_at = Some(vblank);
                assert!(
                    presentation.replace((tag, vblank, seq)).is_none(),
                    "previous feedback is still pending at frame {frame}"
                );
            }
        }
        let submissions = schedule.frame_id();
        assert!(
            (25..=31).contains(&submissions),
            "cap 30 on 120 Hz submitted {submissions} frames in 1 s (counter available: {has_counter}), expected 25–31"
        );
    }

    #[test]
    fn divisor_cap_keeps_cadence_without_a_vblank_counter() {
        assert_divisor_cap_cadence(false);
    }

    #[test]
    fn divisor_cap_keeps_cadence_with_a_vblank_counter() {
        assert_divisor_cap_cadence(true);
    }

    #[test]
    fn zero_sequence_preserves_statistics_and_breaks_held_counts() {
        let base = Instant::now();
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        feedback.committed(0, true);
        assert_eq!(feedback.meter.tick(base), None);

        for (frame, seq, counter_lost) in
            [(0, 0, false), (1, 100, false), (2, 0, true), (3, 0, false)]
        {
            let tag = feedback.tag(frame);
            feedback.presented(tag, seq, 8_333_333, Some(base));
            let presented = feedback.take().expect("presentation feedback");
            assert_eq!(presented.shown.is_some(), seq != 0, "frame {frame}");
            assert_eq!(presented.held, None, "frame {frame}");
            assert_eq!(presented.counter_lost, counter_lost, "frame {frame}");
            feedback.presented(tag, seq, 8_333_333, Some(base));
            assert_eq!(feedback.take(), None, "duplicate of frame {frame}");
        }

        let stats = feedback.meter.tick(base + Duration::from_secs(1)).unwrap();
        assert_eq!(stats.source, FrameSource::Presentation);
        assert_eq!(stats.fps_tenths, 40, "all four frames were shown once");
    }

    #[test]
    fn counter_loss_survives_a_discard_and_coalesced_feedback() {
        let mut feedback = PresentationFeedback::default();
        feedback.presented(feedback.tag(0), 100, 8_333_333, None);
        assert!(!feedback.take().unwrap().counter_lost);
        feedback.discarded(feedback.tag(1));
        feedback.presented(feedback.tag(2), 0, 8_333_333, None);
        feedback.presented(feedback.tag(3), 0, 8_333_333, None);
        assert!(feedback.take().unwrap().counter_lost);
    }

    #[test]
    fn losing_the_counter_keeps_the_held_commit_and_render_start() {
        let base = Instant::now();
        let refresh_ns = 8_333_333;
        let period = Duration::from_nanos(u64::from(refresh_ns));
        let work = Duration::from_millis(1);
        let mut schedule = Schedule::new(base, 30, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(30, FpsMode::Cap, Some(120_000), None));
        schedule.held_commit = true;
        let mut feedback = PresentationFeedback::default();
        // Start the render history before measuring the work for the locked frames.
        feedback.committed(0, true);
        assert!(schedule.completed(base, base, PresentOutcome::Presented));

        let mut last_commit = base;
        for (frame, seq) in [(1, 1), (2, 0)] {
            schedule.permission = true;
            let started = schedule.render_start().unwrap();
            assert!(schedule.ready(started));
            let ready = started + work;
            last_commit = ready.max(schedule.commit_deadline().unwrap());
            schedule.prepared(started, ready);
            feedback.committed(frame, true);
            assert!(schedule.completed(last_commit, last_commit, PresentOutcome::Presented));
            let vblank = last_commit + period;
            feedback.presented(feedback.tag(frame), seq, refresh_ns, Some(vblank));
            feedback.take().unwrap().apply(&mut schedule, vblank);
        }

        let tolerance = Duration::from_nanos(1);
        let render_offset = schedule.render_start().unwrap() - last_commit;
        let commit_offset = schedule.commit_deadline().unwrap() - last_commit;
        assert!(
            render_offset.abs_diff(period * 4 - Duration::from_millis(2)) <= tolerance,
            "render start after counter loss: {render_offset:?}"
        );
        assert!(
            commit_offset.abs_diff(period * 4) <= tolerance,
            "commit deadline after counter loss: {commit_offset:?}"
        );
    }

    #[test]
    fn losing_the_counter_releases_the_vblank_lock() {
        let base = Instant::now();
        let refresh_ns = 8_333_333;
        let period = Duration::from_nanos(u64::from(refresh_ns));
        let work = Duration::from_millis(2);
        let mut schedule = Schedule::new(base, 30, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(30, FpsMode::Cap, Some(120_000), None));
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();

        for (seq, vblank) in [(1, base + period), (0, base + period * 5)] {
            let started = schedule.next_frame.max(base);
            let completed = started + work;
            let frame = schedule.frame_id();
            feedback.committed(frame, true);
            assert!(schedule.ready(started));
            assert!(schedule.completed(started, completed, PresentOutcome::Presented));
            schedule.permission = true;
            feedback.presented(feedback.tag(frame), seq, refresh_ns, Some(vblank));
            feedback
                .take()
                .expect("presentation feedback")
                .apply(&mut schedule, vblank + Duration::from_millis(1));
            if seq != 0 {
                assert!(
                    schedule.next_frame < completed + period * 4,
                    "valid feedback should lock the deadline to a vblank"
                );
            }
        }

        let started = schedule.next_frame;
        let completed = started + work;
        assert!(schedule.completed(started, completed, PresentOutcome::Presented));
        assert_eq!(
            schedule.next_frame,
            completed + period * 4,
            "counter loss should restore the completion-based floor"
        );
    }

    /// The measured rate counts each commit once and ignores feedback from
    /// surfaces that have been replaced (decision `protocol/status-frame-stats`).
    #[test]
    fn frame_rate_counts_each_commit_once() {
        let start = Instant::now();
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        feedback.committed(0, true);
        assert_eq!(feedback.meter.tick(start), None, "starts the clock");
        for frame in 0..60 {
            let tag = feedback.tag(frame);
            feedback.presented(tag, 1000 + frame, 16_666_666, None);
            // The duplicate of the same commit.
            feedback.presented(tag, 1000 + frame, 16_666_666, None);
        }
        let discarded = feedback.tag(60);
        feedback.discarded(discarded);
        feedback.discarded(discarded);
        let old = feedback.tag(61);
        let stats = feedback
            .meter
            .tick(start + Duration::from_secs(1))
            .expect("first second reported");
        assert_eq!(
            stats,
            crate::FrameStats {
                fps_tenths: 600,
                discarded_tenths: Some(10),
                source: FrameSource::Presentation,
            }
        );
        // A new surface: the old tag counts nothing, the rate starts anew.
        feedback.new_target();
        feedback.committed(0, true);
        feedback.presented(old, 2000, 16_666_666, None);
        assert_eq!(feedback.meter.tick(start + Duration::from_secs(2)), None);
        assert_eq!(
            feedback
                .meter
                .tick(start + Duration::from_secs(3))
                .map(|stats| stats.fps_tenths),
            Some(0)
        );
    }

    #[test]
    fn frame_rate_switches_sources_with_committed_frames() {
        let start = Instant::now();
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        assert_eq!(feedback.meter.tick(start), None);
        feedback.committed(0, false);
        let stats = feedback.meter.tick(start + Duration::from_secs(1)).unwrap();
        assert_eq!(stats.source, FrameSource::Commit);
        assert_eq!(stats.fps_tenths, 10);

        feedback.committed(1, true);
        feedback.committed(2, false);
        feedback.committed(3, true);
        assert_eq!(feedback.meter.tick(start + Duration::from_secs(2)), None);
        feedback.presented(feedback.tag(1), 100, 16_666_666, None);
        feedback.presented(feedback.tag(3), 102, 16_666_666, None);
        let stats = feedback.meter.tick(start + Duration::from_secs(3)).unwrap();
        assert_eq!(stats.source, FrameSource::Presentation);
        assert_eq!(
            stats.fps_tenths, 10,
            "the old measurement window is excluded"
        );
    }
}
