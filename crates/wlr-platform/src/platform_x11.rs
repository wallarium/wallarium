//! X11 backend of the presentation loop (decisions `platform/x11-wayland-one-binary-runtime-choice`, `platform/x11rb-direct-dependency`, `platform/x11-frame-pacing-randr-refresh`, `platform/x11-pointer-click-through`).
//!
//! One `_NET_WM_WINDOW_TYPE_DESKTOP` window on the CRTC of the named RandR
//! output (or an ordinary preview window) with a Vulkan Xcb surface. The loop
//! steps are the shared ones in `platform.rs`; what differs from Wayland:
//!
//! - Frame permission: X11 has no `wl_surface.frame`. Permission returns right
//!   after a real presentation and the pace comes from the schedule interval
//!   (n whole refresh periods of the RandR mode) plus FIFO back pressure. A
//!   presenter with nothing to show sleeps on the same bounded dispatch as on
//!   Wayland: no timer runs while presentation is paused (decision `platform/x11-frame-pacing-randr-refresh`).
//! - Visual withdrawal is never confirmed: the X11 presentation engine may
//!   submit a frame after the GPU present call returns, so no receipt is
//!   issued (`NativeTarget::confirms_visual_withdrawal`).
//! - Pointer input is not implemented: the window always has an empty input
//!   shape (decision `platform/x11-pointer-click-through`). Measured runs and the desktop trace are Wayland-only.
//! - The background is docked against the desktop manager's window (nemo,
//!   xfdesktop, caja; `desktop_stacking`): re-decided after every change of
//!   the window manager's stacking list, reported to the presenter.

use std::os::fd::AsFd as _;

use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, Mode, PostAction, generic::Generic,
};
use x11rb::{connection::Connection as _, protocol::Event};

use super::*;
use crate::{
    desktop_stacking::DesktopStacking,
    native::X11Window,
    schedule::Backend,
    visual::VisualLifecycle,
    x11::{CrtcGeometry, Display, RandrOutput, WindowRole},
    x11_desktop::DesktopDock,
};

/// A closed background (window destroyed by someone else) is recreated at
/// most once a second, as a closed Wayland layer is.
const CLOSE_RETRY: Duration = Duration::from_secs(1);
/// After a lost surface without output removal the run fails, as on Wayland.
const SURFACE_LOST_WAIT: Duration = Duration::from_millis(250);
/// X errors are reported on stderr, at most this many per run.
const MAX_REPORTED_ERRORS: u32 = 8;

fn x11(stage: &'static str, error: impl std::fmt::Display) -> PlatformError {
    PlatformError::X11 {
        stage,
        message: error.to_string(),
    }
}

struct State {
    display: Display,
    /// Outputs from the last RandR query.
    outputs: Vec<RandrOutput>,
    target: Option<Arc<NativeTarget>>,
    /// Name of the output the background follows (None for a preview).
    output: Option<String>,
    /// Rectangle the window was asked to take.
    placed: Option<CrtcGeometry>,
    /// Window size in pixels from the latest ConfigureNotify.
    physical: (u32, u32),
    scale120: u32,
    configured: bool,
    dirty: bool,
    closed: bool,
    output_removed: bool,
    refresh_mhz: Option<u32>,
    output_updated: bool,
    outputs_changed: bool,
    resources_changed: bool,
    input: SurfaceInputState,
    input_error: Option<PlatformError>,
    visual: VisualLifecycle,
    visual_delivered: Option<VisualBinding>,
    presenter_wake: bool,
    wake_sequence: u64,
    reported_errors: u32,
    /// Docking against the desktop manager (backgrounds only).
    dock: Option<DesktopDock>,
    /// The stacking may have changed: re-decide after the event batch.
    stacking_changed: bool,
    /// The profile last logged and the one the presenter last received.
    stacking_logged: Option<DesktopStacking>,
    stacking_delivered: Option<DesktopStacking>,
}

impl State {
    fn window(&self) -> Option<u32> {
        self.target.as_ref().map(|target| target.x11_window().id())
    }

    fn target(&self) -> &Arc<NativeTarget> {
        self.target
            .as_ref()
            .expect("native window installed before configure")
    }

    fn handle(&mut self, event: Event) {
        let window = self.window();
        match event {
            Event::MapNotify(event) if Some(event.window) == window => {
                if !self.closed && !self.output_removed && !self.configured {
                    self.configured = true;
                    self.dirty = true;
                    self.stacking_changed = true;
                    self.refresh_input_geometry();
                }
            }
            Event::ConfigureNotify(event) if Some(event.window) == window => {
                let size = (u32::from(event.width), u32::from(event.height));
                if size != self.physical {
                    self.physical = size;
                    if self.configured {
                        self.dirty = true;
                        self.refresh_input_geometry();
                    }
                }
            }
            Event::DestroyNotify(event) if Some(event.window) == window => {
                self.close("window destroyed during visual withdrawal");
            }
            Event::ClientMessage(event)
                if Some(event.window) == window
                    && event.type_ == self.display.atoms.WM_PROTOCOLS
                    && event.data.as_data32()[0] == self.display.atoms.WM_DELETE_WINDOW =>
            {
                self.close("window closed during visual withdrawal");
            }
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                self.outputs_changed = true;
            }
            Event::PropertyNotify(event)
                if event.window == self.display.root
                    && event.atom
                        == u32::from(x11rb::protocol::xproto::AtomEnum::RESOURCE_MANAGER) =>
            {
                self.resources_changed = true;
            }
            Event::PropertyNotify(event)
                if event.window == self.display.root
                    && event.atom == self.display.atoms._NET_CLIENT_LIST_STACKING =>
            {
                self.stacking_changed = true;
            }
            Event::PropertyNotify(event)
                if event.window == self.display.root
                    && (event.atom == self.display.atoms._NET_SUPPORTING_WM_CHECK
                        || event.atom == self.display.atoms._NET_SUPPORTED) =>
            {
                if let Some(dock) = &mut self.dock {
                    dock.window_manager_changed();
                }
                self.stacking_changed = true;
            }
            Event::Error(error) if self.reported_errors < MAX_REPORTED_ERRORS => {
                self.reported_errors += 1;
                eprintln!("X11 error: {error:?}");
            }
            _ => {}
        }
    }

    fn close(&mut self, reason: &'static str) {
        self.closed = true;
        self.visual.invalidate(reason);
        self.input.withdraw();
    }

    /// Handles every event libxcb holds or can read without blocking;
    /// returns whether there was any.
    fn take_events(&mut self) -> Result<bool, PlatformError> {
        let mut taken = false;
        while let Some(event) = self
            .display
            .connection
            .poll_for_event()
            .map_err(|error| x11("events", error))?
        {
            self.handle(event);
            taken = true;
        }
        Ok(taken)
    }

    /// Drains every queued event; libxcb may have read some while waiting
    /// for a reply, so the socket alone does not say whether any are queued.
    fn drain(&mut self) -> Result<(), PlatformError> {
        self.take_events()?;
        if std::mem::take(&mut self.outputs_changed) {
            self.outputs = self.display.outputs()?;
            self.follow_output()?;
        }
        if std::mem::take(&mut self.resources_changed) {
            let scale120 = self.display.scale120()?;
            if scale120 != self.scale120 {
                self.scale120 = scale120;
                if self.configured {
                    self.dirty = true;
                    self.refresh_input_geometry();
                }
            }
        }
        if std::mem::take(&mut self.stacking_changed) {
            self.dock()?;
        }
        Ok(())
    }

    /// Re-decides the docking of the mapped background (one decision per
    /// event batch) and logs a new profile.
    fn dock(&mut self) -> Result<(), PlatformError> {
        let (Some(window), Some(placed)) = (self.window(), self.placed) else {
            return Ok(());
        };
        let Some(dock) = self.dock.as_mut() else {
            return Ok(());
        };
        if !self.configured || self.closed || self.output_removed {
            return Ok(());
        }
        dock.refresh(&self.display, window, placed, Instant::now())?;
        let stacking = dock.stacking();
        if let Some(stacking) = stacking
            && self.stacking_logged != Some(stacking)
        {
            eprintln!("{}", crate::x11_desktop::describe(&stacking));
        }
        self.stacking_logged = stacking;
        Ok(())
    }

    /// Hands a new profile to the presenter; a new presenter gets the
    /// current one.
    fn deliver_stacking<R: Presenter>(&mut self, renderer: Option<&mut R>) {
        let Some(renderer) = renderer else {
            self.stacking_delivered = None;
            return;
        };
        let stacking = self.dock.as_ref().and_then(DesktopDock::stacking);
        if let Some(stacking) = stacking
            && self.stacking_delivered != Some(stacking)
        {
            renderer.desktop_stacking_changed(stacking);
            self.stacking_delivered = Some(stacking);
        }
    }

    /// Applies the latest RandR state to the current background window: gone
    /// output → removed; moved or resized CRTC → move the window; new mode →
    /// new refresh.
    fn follow_output(&mut self) -> Result<(), PlatformError> {
        let (Some(name), Some(window)) = (self.output.as_deref(), self.window()) else {
            return Ok(());
        };
        if self.closed || self.output_removed {
            return Ok(());
        }
        match self.outputs.iter().find(|output| output.name == name) {
            None => {
                eprintln!("X11 output {name} disappeared");
                self.output_removed = true;
                self.visual
                    .invalidate("output removed during visual withdrawal");
                self.input.withdraw();
            }
            Some(output) => {
                if self.placed != Some(output.geometry) {
                    self.display.place(window, output.geometry)?;
                    self.placed = Some(output.geometry);
                    // Other desktop windows may overlap the new rectangle.
                    self.stacking_changed = true;
                }
                if self.refresh_mhz != output.refresh_mhz {
                    self.refresh_mhz = output.refresh_mhz;
                    self.output_updated = true;
                }
            }
        }
        Ok(())
    }

    fn surface_size(&self) -> Result<SurfaceSize, PlatformError> {
        crate::x11::surface_size(self.physical, self.scale120)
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
        let geometry = self.surface_size().and_then(|size| {
            self.visual
                .geometry(size)
                .map_err(|error| x11("visual geometry", error))?;
            self.input
                .set_geometry(size)
                .map_err(|error| x11("surface input", error))?;
            Ok(())
        });
        if let Err(error) = geometry {
            self.input.withdraw();
            self.input_error = Some(error);
        }
    }

    fn clear_target(&mut self) {
        self.input.withdraw();
        if let Some(dock) = &mut self.dock {
            dock.forget();
        }
        self.stacking_logged = None;
        // Dropping the last owner destroys the window (X11Window::drop).
        self.target = None;
        self.placed = None;
        self.physical = (0, 0);
        self.configured = false;
        self.dirty = false;
        self.closed = false;
        self.output_removed = false;
        self.refresh_mhz = None;
        self.output_updated = false;
    }
}

pub(super) fn run_inner<R, E>(
    options: RunOptions,
    mut factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
    measurement: Option<MeasurementRun<'_>>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    validate_options(&options)?;
    if measurement.is_some() {
        return Err(x11(
            "measurement",
            "measured runs need the Wayland backend (decision `platform/measured-runs-wayland-only`)",
        ));
    }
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
    let display = Display::connect()?;
    display.require_input_shape()?;
    display.watch_root()?;
    if options.pointer_policy == PointerPolicy::SurfaceLocal {
        eprintln!(
            "X11: surface-local pointer input is not implemented; \
             the window stays click-through and receives no pointer events"
        );
    }
    let outputs = display.outputs()?;
    let scale120 = display.scale120()?;
    let mut events = EventLoop::<State>::try_new().map_err(|error| x11("event loop", error))?;
    // A duplicate descriptor of the same socket: readiness only wakes the
    // loop; events are always read through libxcb in State::drain.
    let socket = display
        .connection
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| x11("event source", error))?;
    events
        .handle()
        .insert_source(
            Generic::new(socket, Interest::READ, Mode::Level),
            |_, _, _: &mut State| Ok(PostAction::Continue),
        )
        .map_err(|error| x11("event source", error))?;
    let _control_wake = wake_loop_on_control(&options, &events.handle())
        .map_err(|error| x11("control wake", error))?;
    let mut state = State {
        display,
        outputs,
        target: None,
        output: match &options.mode {
            OutputMode::Background { output } => Some(output.clone()),
            OutputMode::Preview { .. } => None,
        },
        placed: None,
        physical: (0, 0),
        scale120,
        configured: false,
        dirty: false,
        closed: false,
        output_removed: false,
        refresh_mhz: None,
        output_updated: false,
        outputs_changed: false,
        resources_changed: false,
        input: SurfaceInputState::new(options.pointer_policy),
        input_error: None,
        visual: VisualLifecycle::new().map_err(|error| x11("visual identity", error))?,
        visual_delivered: None,
        presenter_wake: false,
        wake_sequence: 0,
        reported_errors: 0,
        dock: matches!(options.mode, OutputMode::Background { .. }).then(DesktopDock::default),
        stacking_changed: false,
        stacking_logged: None,
        stacking_delivered: None,
    };
    let continuous = options.duration.is_none();
    let recover_close = continuous && matches!(options.mode, OutputMode::Background { .. });
    let mut renderer: Option<R> = None;
    let mut wake_registration = None;
    let result = (|| {
        let mut frames = 0_u64;
        let mut schedule = Schedule::new(started, options.max_fps, Backend::Timer);
        let mut notified_interval = None;
        // No presentation feedback here: the committed frames are counted.
        let mut meter = crate::frame_stats::FrameMeter::new(crate::FrameSource::Commit);
        let mut applied_cap = None;
        let mut close_deadline: Option<Instant> = None;
        let mut surface_lost = false;
        // A clean factory cancel waits for its own window's close or removal.
        let mut pending_initialization: Option<(PlatformError, Instant)> = None;
        let mut waiting_logged = false;
        let reason = loop {
            let now = Instant::now();
            state.drain()?;
            state
                .visual
                .expire(now)
                .map_err(|error| x11("visual withdrawal", error))?;
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                break StopReason::Deadline;
            }
            // A desktop window is not withdrawn on command here: the hold is
            // answered as unsupported and the window stays shown.
            if options.hold.held() {
                options.hold.refuse();
            }
            if let Some((_, expires)) = &pending_initialization {
                if state.closed || state.output_removed {
                    pending_initialization = None;
                } else if now >= *expires {
                    return Err(pending_initialization
                        .take()
                        .expect("pending initialization")
                        .0);
                }
            }
            if state.output_removed || state.closed || state.input_error.is_some() {
                deliver_surface_input(&mut state.input, renderer.as_mut(), &options.stop)?;
            }
            if let Some(error) = state.input_error.take() {
                return Err(error);
            }
            if let Some(error) = state.input.failure() {
                return Err(x11("surface input", error));
            }
            if state.output_removed {
                if !continuous {
                    break StopReason::Closed;
                }
                // Release the GPU surface before destroying the window.
                detach_presenter(&mut renderer, &mut notified_interval)?;
                forget_presenter_wake(
                    &mut wake_registration,
                    |token| events.handle().remove(token),
                    &mut schedule,
                    &mut state.presenter_wake,
                );
                state.input.forget_delivery();
                state.clear_target();
                close_deadline = None;
                surface_lost = false;
                waiting_logged = false;
            }
            if state.closed {
                if !continuous || (!recover_close && !surface_lost) {
                    break StopReason::Closed;
                }
                detach_presenter(&mut renderer, &mut notified_interval)?;
                forget_presenter_wake(
                    &mut wake_registration,
                    |token| events.handle().remove(token),
                    &mut schedule,
                    &mut state.presenter_wake,
                );
                let wait = if surface_lost {
                    SURFACE_LOST_WAIT
                } else {
                    CLOSE_RETRY
                };
                if now >= *close_deadline.get_or_insert(now + wait) {
                    if surface_lost {
                        return Err(presenter("surface", "surface lost without output removal"));
                    }
                    state.input.forget_delivery();
                    state.clear_target();
                    close_deadline = None;
                    waiting_logged = false;
                }
            }
            if state.target.is_none() && !state.closed {
                let placement = match &options.mode {
                    OutputMode::Preview { width, height } => Some((
                        WindowRole::Preview,
                        crate::x11::preview_pixels((*width, *height), state.scale120)?,
                        None,
                    )),
                    OutputMode::Background { output } => {
                        let found = state
                            .outputs
                            .iter()
                            .find(|candidate| candidate.name == *output);
                        match found {
                            Some(found) => {
                                Some((WindowRole::Desktop, found.geometry, found.refresh_mhz))
                            }
                            None => {
                                if !continuous {
                                    return Err(PlatformError::OutputUnavailable(output.clone()));
                                }
                                if !waiting_logged {
                                    eprintln!("waiting for X11 output {output}");
                                    waiting_logged = true;
                                }
                                None
                            }
                        }
                    }
                };
                if let Some((role, geometry, refresh_mhz)) = placement {
                    let window = state.display.create_window(role, geometry)?;
                    if let OutputMode::Background { output } = &options.mode {
                        eprintln!(
                            "creating background on X11 output {output} \
                             ({}x{}+{}+{}, window type desktop)",
                            geometry.width, geometry.height, geometry.x, geometry.y
                        );
                    }
                    let target = Arc::new(NativeTarget::x11(X11Window::new(
                        Arc::clone(&state.display.connection),
                        window,
                        state.display.root_visual,
                        i32::try_from(state.display.screen)
                            .map_err(|error| x11("screen", error))?,
                    )));
                    state
                        .visual
                        .new_target()
                        .map_err(|error| x11("visual identity", error))?;
                    state.visual_delivered = None;
                    state
                        .input
                        .new_target()
                        .map_err(|error| x11("surface input", error))?;
                    state.target = Some(target);
                    state.placed = Some(geometry);
                    meter.reset(crate::FrameSource::Commit);
                    state.physical = (u32::from(geometry.width), u32::from(geometry.height));
                    state.refresh_mhz = refresh_mhz;
                    schedule = Schedule::new(now, options.max_fps, Backend::Timer);
                    x11_rate(
                        &mut schedule,
                        options.max_fps,
                        options.fps_mode,
                        state.refresh_mhz,
                        applied_cap,
                    );
                    waiting_logged = false;
                }
            }
            let cap = renderer
                .as_ref()
                .and_then(Presenter::presentation_cap)
                .filter(|fps| (1..=240).contains(fps));
            let cap_changed = std::mem::replace(&mut applied_cap, cap) != cap;
            if (std::mem::take(&mut state.output_updated) || cap_changed) && state.target.is_some()
            {
                x11_rate(
                    &mut schedule,
                    options.max_fps,
                    options.fps_mode,
                    state.refresh_mhz,
                    applied_cap,
                );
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
                if let Some(stats) = meter.tick(Instant::now()) {
                    renderer.frame_stats_changed(stats);
                }
            }
            state
                .visual
                .check()
                .map_err(|error| x11("visual withdrawal", error))?;
            if state.configured
                && state.dirty
                && !state.closed
                && !state.output_removed
                && pending_initialization.is_none()
            {
                let size = state.surface_size()?;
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
                    R::resize(renderer, size).map_err(|error| presenter("resize", error))?;
                    schedule.cancel_pending();
                } else {
                    let target = Arc::clone(state.target());
                    if initialize_presenter(
                        &mut renderer,
                        || factory(target, size),
                        |error| {
                            // The window exists only on its found output.
                            if clean_cancel_action(recover_close, true) == CleanCancelAction::Fail {
                                return Err(error);
                            }
                            pending_initialization = Some((error, Instant::now() + CLOSE_RETRY));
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
                    .ok_or_else(|| x11("presenter wake", "lifetime exhausted"))?;
                let sequence = state.wake_sequence;
                wake_registration = Some(
                    events
                        .handle()
                        .insert_source(source.0, move |(), &mut (), state: &mut State| {
                            if state.wake_sequence == sequence {
                                state.presenter_wake = true;
                            }
                        })
                        .map_err(|error| x11("presenter wake", error))?,
                );
                admit_receipt_wake(renderer.as_mut(), &mut schedule);
            }
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            state.deliver_stacking(renderer.as_mut());
            deliver_surface_input(&mut state.input, renderer.as_mut(), &options.stop)?;
            if let Some(error) = state.input_error.take() {
                return Err(error);
            }
            if let Some(error) = state.input.failure() {
                return Err(x11("surface input", error));
            }
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            let visible = !state.closed && !state.output_removed;
            let elapsed = Instant::now().saturating_duration_since(started);
            if let Some(renderer) = renderer.as_mut()
                && visible
            {
                renderer
                    .update(elapsed)
                    .map_err(|error| presenter("update", error))?;
                if let Some(request) = renderer.take_visual_withdrawal_request() {
                    return Err(refuse_withdrawal(renderer, &mut state.visual, request));
                }
                admit_submission_request(renderer, &mut schedule, false);
            }
            prepare_attempt(
                renderer.as_mut(),
                &mut schedule,
                std::mem::take(&mut state.presenter_wake),
            );
            let present_started = Instant::now();
            if let Some(renderer) = renderer.as_mut()
                && attempt_due(renderer, &schedule, visible, present_started)
            {
                let outcome = renderer
                    .present(present_started.saturating_duration_since(started))
                    .map_err(|error| presenter("frame", error))?;
                match complete_attempt(renderer, &mut schedule, outcome, present_started) {
                    AttemptCompletion::SurfaceLost => {
                        if !continuous {
                            return Err(presenter("surface", "surface lost"));
                        }
                        state.closed = true;
                        state.input.withdraw();
                        surface_lost = true;
                    }
                    AttemptCompletion::Presented => {
                        // No frame callback on X11: the next frame is due by
                        // the interval alone (decision `platform/x11-frame-pacing-randr-refresh`).
                        schedule.permission = true;
                        renderer.frame_requested();
                        frames += 1;
                        meter.frame();
                    }
                    AttemptCompletion::Retry => {}
                }
            }
            let LoopWait { wait, .. } = loop_wait(
                renderer.as_ref(),
                &schedule,
                deadline,
                !state.closed && !state.output_removed,
                [
                    state.visual.pending_deadline(),
                    pending_initialization.as_ref().map(|(_, expires)| *expires),
                    close_deadline,
                    renderer.as_ref().and(meter.next_tick()),
                ],
            );
            state.display.flush()?;
            // Replies read since `drain` (outputs, scale, docking, the Vulkan
            // present on this connection) may have queued events in libxcb
            // and left the socket unreadable: they must not wait for a timeout.
            let wait = dispatch_wait(state.take_events()?, wait);
            crate::bench::count(crate::bench::Counter::LoopIterations);
            events
                .dispatch(wait, &mut state)
                .map_err(|error| x11("dispatch", error))?;
        };
        if frames == 0 && reason == StopReason::Deadline {
            return Err(x11(
                "initial frame",
                "deadline elapsed without a presentation",
            ));
        }
        Ok(RunReport {
            frames_presented: frames,
            elapsed: started.elapsed(),
            reason,
        })
    })();
    finish_presenter(&mut renderer, result)
}

/// The dispatch sleep once the loop looked into libxcb's queue: events taken
/// there are handled on the next iteration at once, not at the next deadline
/// (there may be none).
fn dispatch_wait(events_taken: bool, wait: Option<Duration>) -> Option<Duration> {
    if events_taken {
        Some(Duration::ZERO)
    } else {
        wait
    }
}

/// Pacing on X11: whole refreshes exactly n periods apart start to start, an
/// exact cap on its absolute grid without slack (there are no jittered frame
/// callbacks to admit), or `1 / max_fps` without a known refresh; under the
/// host cap (decisions `power/cap-exact-average`, `power/reduce-is-display-cap`).
fn x11_rate(
    schedule: &mut Schedule,
    max_fps: u32,
    fps_mode: FpsMode,
    refresh_mhz: Option<u32>,
    cap: Option<u32>,
) {
    schedule.set_pacing(crate::schedule::pacing(max_fps, fps_mode, refresh_mhz, cap));
}

/// X11 never confirms a visual withdrawal: whatever the presenter answers,
/// the run fails without a receipt, as an unsupported fence does on Wayland.
fn refuse_withdrawal<R: Presenter>(
    renderer: &mut R,
    visual: &mut VisualLifecycle,
    request: VisualWithdrawalRequest,
) -> PlatformError {
    // Pending first, so the failure below is permanent for this identity.
    if let Err(error) = visual.begin(request, Instant::now()) {
        return x11("visual withdrawal", error);
    }
    let fence = renderer.fence_visual(request);
    visual.invalidate("X11 cannot confirm visual withdrawal");
    match fence {
        Err(error) => presenter("visual fence", error),
        Ok(VisualFence::Unsupported) => x11(
            "visual withdrawal",
            "presenter does not support visual fence",
        ),
        Ok(VisualFence::Fenced) => x11(
            "visual withdrawal",
            "the X11 backend cannot confirm a visual withdrawal",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Withdrawing {
        fence: VisualFence,
        fenced: Cell<u32>,
    }
    impl Presenter for Withdrawing {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            Ok(PresentOutcome::Presented)
        }
        fn fence_visual(&mut self, _: VisualWithdrawalRequest) -> Result<VisualFence, Self::Error> {
            self.fenced.set(self.fenced.get() + 1);
            Ok(self.fence)
        }
        fn visual_withdrawn(&mut self, _: VisualWithdrawalReceipt) -> Result<(), Self::Error> {
            panic!("X11 must never deliver a withdrawal receipt")
        }
    }

    fn request(visual: &mut VisualLifecycle) -> VisualWithdrawalRequest {
        visual.new_target().expect("target");
        visual
            .geometry(crate::x11::surface_size((64, 48), 120).expect("size"))
            .expect("geometry");
        VisualWithdrawalRequest {
            sequence: 1,
            expected: visual.binding().expect("binding"),
        }
    }

    #[test]
    fn withdrawal_is_refused_even_when_the_presenter_claims_a_fence() {
        for fence in [VisualFence::Fenced, VisualFence::Unsupported] {
            let mut visual = VisualLifecycle::new().expect("visual");
            let request = request(&mut visual);
            let mut presenter = Withdrawing {
                fence,
                fenced: Cell::new(0),
            };
            let error = refuse_withdrawal(&mut presenter, &mut visual, request);
            assert!(
                matches!(
                    error,
                    PlatformError::X11 {
                        stage: "visual withdrawal",
                        ..
                    }
                ),
                "{error:?}"
            );
            assert_eq!(presenter.fenced.get(), 1);
            // The lifecycle is failed: no later receipt can complete it.
            assert!(visual.check().is_err());
        }
    }

    /// Spacing of the frame after one submitted now.
    fn x11_interval(
        max_fps: u32,
        mode: FpsMode,
        refresh_mhz: Option<u32>,
        cap: Option<u32>,
    ) -> Duration {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, max_fps, Backend::Timer);
        x11_rate(&mut schedule, max_fps, mode, refresh_mhz, cap);
        schedule.submitted(now);
        schedule.next_frame - now
    }

    /// Without an X server in the test environment only the decision is
    /// tested; `take_events` is the same reader `drain` uses.
    #[test]
    fn events_queued_by_a_reply_end_the_sleep_at_once() {
        assert_eq!(dispatch_wait(true, None), Some(Duration::ZERO));
        assert_eq!(
            dispatch_wait(true, Some(Duration::from_secs(1))),
            Some(Duration::ZERO)
        );
        assert_eq!(
            dispatch_wait(false, None),
            None,
            "nothing queued: no timeout"
        );
        assert_eq!(
            dispatch_wait(false, Some(Duration::from_millis(7))),
            Some(Duration::from_millis(7))
        );
    }

    #[test]
    fn x11_spacing_is_whole_refresh_periods() {
        let mode = FpsMode::Cap;
        // 30 on 60 Hz: two periods, not the 1.5-period callback slack.
        let interval = x11_interval(30, mode, Some(60_000), None);
        assert!(
            (interval.as_secs_f64() - 2.0 / 60.0).abs() < 1e-6,
            "{interval:?}"
        );
        // Unknown refresh: 1 / max_fps; a host cap widens it.
        let interval = x11_interval(60, mode, None, None);
        assert!((interval.as_secs_f64() - 1.0 / 60.0).abs() < 1e-6);
        let interval = x11_interval(60, mode, Some(60_000), Some(10));
        assert!((interval.as_secs_f64() - 0.1).abs() < 1e-6);
        // Divisor 1: every refresh.
        let every = FpsMode::RefreshDivisor(crate::RefreshDivisor::new(1).unwrap());
        let interval = x11_interval(240, every, Some(144_000), None);
        assert!((interval.as_secs_f64() - 1.0 / 144.0).abs() < 1e-6);
        // An exact cap: its grid step, without slack.
        let interval = x11_interval(100, mode, Some(144_000), None);
        assert!((interval.as_secs_f64() - 0.01).abs() < 1e-6);
    }
}
