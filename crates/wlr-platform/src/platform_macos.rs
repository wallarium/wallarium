//! AppKit backend of the presentation loop (decisions `platform/macos-backend-cfg-modules`, `platform/macos-output-name-localized`, `platform/macos-refresh-rate-source`, `platform/macos-display-link-frame-pacing`, `platform/macos-activation-policy`, `platform/macos-background-window-level`, `platform/macos-no-visual-withdrawal-confirm`).
//!
//! One borderless `NSWindow` at `kCGDesktopWindowLevel` on the named screen
//! (or an ordinary preview window) whose content `NSView` wgpu turns into a
//! `CAMetalLayer`. The loop steps are the shared ones in `platform.rs`; what
//! differs from Wayland:
//!
//! - Thread: AppKit windows live on the main thread, so `run` must be called
//!   there; the loop pumps `NSApplication`'s event queue itself
//!   (`nextEventMatchingMask` with the bounded wait) instead of calling
//!   `NSApplication.run`. Presenter calls stay on this thread, as on Wayland.
//! - Frame permission: the `NSView` display link (macOS 14+) is used like
//!   `wl_surface.frame`: paused, resumed when the schedule says a callback is
//!   due, and paused again by its first callback, which grants one frame.
//!   While presentation is paused no callback is requested, so no timer runs.
//!   A requested callback that does not arrive within `CALLBACK_STALL`
//!   grants the frame anyway (decision `platform/macos-display-link-frame-pacing`).
//! - Visual withdrawal is never confirmed (`NativeTarget::
//!   confirms_visual_withdrawal`), pointer input is not delivered (the window
//!   is click-through), measured runs and the desktop trace are Wayland-only.
//!
//! **[not verified on a Mac]** Type-checked only; see `appkit.rs`.

use super::*;
use crate::{
    appkit::{self, Activation, DisplayLink, Events, Role},
    appkit_screen::{self, CALLBACK_STALL, ScreenInfo, ScreenRect, callback_stalled},
    schedule::Backend,
    visual::VisualLifecycle,
};

/// A closed background window is recreated at most once a second, as a
/// closed Wayland layer is.
const CLOSE_RETRY: Duration = Duration::from_secs(1);
/// After a lost surface without output removal the run fails, as on Wayland.
const SURFACE_LOST_WAIT: Duration = Duration::from_millis(250);
fn appkit(stage: &'static str, error: impl std::fmt::Display) -> PlatformError {
    PlatformError::AppKit {
        stage,
        message: error.to_string(),
    }
}

/// Window role, frame, `CGDirectDisplayID` and refresh (mHz) of a new window.
struct Placement(Role, ScreenRect, Option<u32>, Option<u32>);

struct State {
    mtm: objc2::MainThreadMarker,
    events: Events,
    /// Screens from the last query.
    screens: Vec<ScreenInfo>,
    target: Option<Arc<NativeTarget>>,
    link: Option<DisplayLink>,
    /// The background's requested output name (None for a preview).
    output: Option<String>,
    /// `CGDirectDisplayID` of the screen the window is on.
    display_id: Option<u32>,
    /// Frame the background window was asked to take.
    placed: Option<ScreenRect>,
    /// Content view size in points and the backing scale, last read.
    geometry: (f64, f64, f64),
    configured: bool,
    dirty: bool,
    closed: bool,
    output_removed: bool,
    refresh_mhz: Option<u32>,
    output_updated: bool,
    /// When the pending display-link callback was requested.
    callback_requested: Option<Instant>,
    stall_reported: bool,
    input: SurfaceInputState,
    input_error: Option<PlatformError>,
    visual: VisualLifecycle,
    visual_delivered: Option<VisualBinding>,
}

impl State {
    fn target(&self) -> &Arc<NativeTarget> {
        self.target
            .as_ref()
            .expect("native window installed before configure")
    }

    /// Applies what the AppKit callbacks reported since the last iteration.
    fn drain(&mut self) {
        if self.events.take_closed() && self.target.is_some() {
            self.close("window closed during visual withdrawal");
        }
        if self.events.take_screens() {
            self.screens = appkit::screens(self.mtm);
            self.follow_screen();
        }
        if self.events.take_window() && self.target.is_some() {
            self.read_window();
        }
    }

    fn close(&mut self, reason: &'static str) {
        self.closed = true;
        self.visual.invalidate(reason);
        self.input.withdraw();
    }

    /// Applies the latest screen list to a background window: gone screen →
    /// removed; moved or resized screen → move the window; new mode → new
    /// refresh. A preview follows its window (`read_window`).
    fn follow_screen(&mut self) {
        if self.output.is_none() || self.target.is_none() || self.closed || self.output_removed {
            return;
        }
        let Some(display_id) = self.display_id else {
            return;
        };
        match self
            .screens
            .iter()
            .find(|screen| screen.display_id == display_id)
        {
            None => {
                eprintln!(
                    "AppKit screen {} disappeared",
                    self.output.as_deref().unwrap_or_default()
                );
                self.output_removed = true;
                self.visual
                    .invalidate("output removed during visual withdrawal");
                self.input.withdraw();
            }
            Some(screen) => {
                let frame = screen.frame;
                let refresh =
                    appkit_screen::refresh_mhz(screen.mode_refresh_hz, screen.maximum_fps);
                if self.placed != Some(frame) {
                    appkit::place(self.mtm, self.target().window(), frame);
                    self.placed = Some(frame);
                    self.read_window();
                }
                if self.refresh_mhz != refresh {
                    self.refresh_mhz = refresh;
                    self.output_updated = true;
                }
            }
        }
    }

    /// Re-reads the content size, the backing scale and (for a preview) the
    /// screen the window is on.
    fn read_window(&mut self) {
        let geometry = appkit::content_geometry(self.mtm, self.target().window());
        if geometry != self.geometry {
            self.geometry = geometry;
            if self.configured {
                self.dirty = true;
                self.refresh_input_geometry();
            }
        }
        if self.output.is_none() {
            let display_id = appkit::window_display(self.mtm, self.target().window());
            if display_id != self.display_id {
                self.display_id = display_id;
                let refresh = display_id
                    .and_then(|id| appkit::screen(self.mtm, id))
                    .and_then(|screen| {
                        appkit_screen::refresh_mhz(screen.mode_refresh_hz, screen.maximum_fps)
                    });
                if refresh != self.refresh_mhz {
                    self.refresh_mhz = refresh;
                    self.output_updated = true;
                }
            }
        }
    }

    fn surface_size(&self) -> Result<SurfaceSize, PlatformError> {
        let (width, height, scale) = self.geometry;
        appkit_screen::surface_size(width, height, scale)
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
                .map_err(|error| appkit("visual geometry", error))?;
            self.input
                .set_geometry(size)
                .map_err(|error| appkit("surface input", error))
        });
        if let Err(error) = geometry {
            self.input.withdraw();
            self.input_error = Some(error);
        }
    }

    /// Releases the window: notifications first, then the display link,
    /// then the loop's owner. The window leaves the screen here, on this, the
    /// main, thread, even when another owner (a clone a factory kept) holds
    /// the target past this call; that owner's drop then only queues the
    /// release on the main queue and never waits for it (decision
    /// `platform/macos-target-release-never-waits`).
    fn clear_target(&mut self) {
        self.input.withdraw();
        if let Some(target) = &self.target {
            appkit::forget_window(self.mtm, &self.events, target.window());
            appkit::hide_window(self.mtm, target.window());
            if Arc::strong_count(target) > 1 {
                eprintln!(
                    "AppKit: native target still owned outside the loop; \
                     its window is released later on the main queue"
                );
            }
        }
        self.link = None;
        self.target = None;
        self.display_id = None;
        self.placed = None;
        self.geometry = (0.0, 0.0, 0.0);
        self.configured = false;
        self.dirty = false;
        self.closed = false;
        self.output_removed = false;
        self.refresh_mhz = None;
        self.output_updated = false;
        self.callback_requested = None;
    }

    /// Where the window goes: the background's screen, or a centred preview;
    /// `None` while the background's screen is absent.
    fn placement(&self, mode: &OutputMode) -> Option<Placement> {
        match mode {
            OutputMode::Preview { width, height } => Some(Placement(
                Role::Preview,
                ScreenRect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(*width),
                    height: f64::from(*height),
                },
                None,
                None,
            )),
            OutputMode::Background { output } => appkit_screen::find_screen(output, &self.screens)
                .map(|index| {
                    let screen = &self.screens[index];
                    Placement(
                        Role::Background,
                        screen.frame,
                        Some(screen.display_id),
                        appkit_screen::refresh_mhz(screen.mode_refresh_hz, screen.maximum_fps),
                    )
                }),
        }
    }
}

pub(super) fn run_inner<R, E>(
    options: RunOptions,
    mut factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    validate_options(&options)?;
    let mtm = appkit::main_thread().ok_or_else(|| {
        appkit(
            "main thread",
            "AppKit windows can be created only on the main thread of the process",
        )
    })?;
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
    let activation = match options.mode {
        OutputMode::Background { .. } => Activation::Accessory,
        OutputMode::Preview { .. } => Activation::Regular,
    };
    let app = appkit::App::new(mtm, activation).map_err(|error| appkit("application", error))?;
    let _stop_wake = options.stop.register_loop_waker(appkit::stop_waker());
    let _hold_wake = options.hold.register_loop_waker(appkit::stop_waker());
    if options.pointer_policy == PointerPolicy::SurfaceLocal {
        eprintln!(
            "AppKit: surface-local pointer input is not implemented; \
             the window stays click-through and receives no pointer events"
        );
    }
    let mut state = State {
        mtm: app.mtm(),
        events: Events::new(mtm),
        screens: appkit::screens(mtm),
        target: None,
        link: None,
        output: match &options.mode {
            OutputMode::Background { output } => Some(output.clone()),
            OutputMode::Preview { .. } => None,
        },
        display_id: None,
        placed: None,
        geometry: (0.0, 0.0, 0.0),
        configured: false,
        dirty: false,
        closed: false,
        output_removed: false,
        refresh_mhz: None,
        output_updated: false,
        callback_requested: None,
        stall_reported: false,
        input: SurfaceInputState::new(options.pointer_policy),
        input_error: None,
        visual: VisualLifecycle::new().map_err(|error| appkit("visual identity", error))?,
        visual_delivered: None,
    };
    let continuous = options.duration.is_none();
    let recover_close = continuous && matches!(options.mode, OutputMode::Background { .. });
    let mut renderer: Option<R> = None;
    let result = (|| {
        let mut frames = 0_u64;
        let mut schedule = Schedule::new(started, options.max_fps, Backend::Callbacks);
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
            state.drain();
            state
                .visual
                .expire(now)
                .map_err(|error| appkit("visual withdrawal", error))?;
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                break StopReason::Deadline;
            }
            // The AppKit window is not withdrawn on command here: the hold is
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
                return Err(appkit("surface input", error));
            }
            if state.output_removed {
                if !continuous {
                    break StopReason::Closed;
                }
                // Release the GPU surface before closing the window.
                detach_presenter(&mut renderer, &mut notified_interval)?;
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
                let placement = state.placement(&options.mode);
                if placement.is_none()
                    && let OutputMode::Background { output } = &options.mode
                {
                    if !continuous {
                        return Err(PlatformError::OutputUnavailable(output.clone()));
                    }
                    if !waiting_logged {
                        eprintln!("waiting for AppKit screen {output}");
                        waiting_logged = true;
                    }
                }
                if let Some(Placement(role, frame, display_id, refresh_mhz)) = placement {
                    let window =
                        appkit::create_window(mtm, &state.events, role, frame, "Wallarium");
                    let Some(link) = DisplayLink::new(mtm, &state.events, &window) else {
                        appkit::forget_window(mtm, &state.events, &window);
                        return Err(appkit(
                            "display link",
                            "-[NSView displayLinkWithTarget:selector:] needs macOS 14 or newer",
                        ));
                    };
                    if let OutputMode::Background { output } = &options.mode {
                        eprintln!(
                            "creating background on AppKit screen {output} \
                             ({}x{} points at {},{}, desktop window level)",
                            frame.width, frame.height, frame.x, frame.y
                        );
                    } else {
                        app.activate();
                    }
                    state
                        .visual
                        .new_target()
                        .map_err(|error| appkit("visual identity", error))?;
                    state.visual_delivered = None;
                    state
                        .input
                        .new_target()
                        .map_err(|error| appkit("surface input", error))?;
                    state.target = Some(Arc::new(NativeTarget::new(window)));
                    state.link = Some(link);
                    state.placed = (role == Role::Background).then_some(frame);
                    meter.reset(crate::FrameSource::Commit);
                    state.display_id = display_id;
                    state.refresh_mhz = refresh_mhz;
                    state.geometry = (0.0, 0.0, 0.0);
                    state.read_window();
                    // AppKit windows exist once created: no configure round trip.
                    state.configured = true;
                    state.dirty = true;
                    state.refresh_input_geometry();
                    state.callback_requested = None;
                    schedule = Schedule::new(now, options.max_fps, Backend::Callbacks);
                    apply_rate(&mut schedule, &options, state.refresh_mhz, applied_cap);
                    waiting_logged = false;
                }
            }
            if state.events.take_frame() && state.callback_requested.take().is_some() {
                schedule.permission = true;
                if let Some(renderer) = renderer.as_mut() {
                    renderer.frame_requested();
                }
            } else if callback_stalled(state.callback_requested, Instant::now())
                && !state.closed
                && !state.output_removed
            {
                if !state.stall_reported {
                    eprintln!(
                        "AppKit: display link did not fire within {CALLBACK_STALL:?}; \
                         presenting without it"
                    );
                    state.stall_reported = true;
                }
                state.callback_requested = None;
                schedule.permission = true;
            }
            let cap = renderer
                .as_ref()
                .and_then(Presenter::presentation_cap)
                .filter(|fps| (1..=240).contains(fps));
            let cap_changed = std::mem::replace(&mut applied_cap, cap) != cap;
            if (std::mem::take(&mut state.output_updated) || cap_changed) && state.target.is_some()
            {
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
                if let Some(stats) = meter.tick(Instant::now()) {
                    renderer.frame_stats_changed(stats);
                }
            }
            state
                .visual
                .check()
                .map_err(|error| appkit("visual withdrawal", error))?;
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
                            // The window exists only on its found screen.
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
            // PresentationWakeSource is uninhabited on macOS: a presenter
            // cannot hand one over, so there is nothing to register.
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            deliver_surface_input(&mut state.input, renderer.as_mut(), &options.stop)?;
            if let Some(error) = state.input_error.take() {
                return Err(error);
            }
            if let Some(error) = state.input.failure() {
                return Err(appkit("surface input", error));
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
            prepare_attempt(renderer.as_mut(), &mut schedule, false);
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
                        frames += 1;
                        meter.frame();
                    }
                    AttemptCompletion::Retry => {}
                }
            }
            // Request the display-link callback only after a real
            // presentation, when the schedule says it is due.
            if visible
                && state.callback_requested.is_none()
                && schedule.take_callback_request(Instant::now())
                && let Some(link) = &state.link
            {
                link.request();
                state.callback_requested = Some(Instant::now());
            }
            let LoopWait { wait, .. } = loop_wait(
                renderer.as_ref(),
                &schedule,
                deadline,
                visible,
                [
                    schedule.callback_due().filter(|_| visible),
                    state
                        .callback_requested
                        .filter(|_| visible)
                        .map(|requested| requested + CALLBACK_STALL),
                    state.visual.pending_deadline(),
                    pending_initialization.as_ref().map(|(_, expires)| *expires),
                    close_deadline,
                    renderer.as_ref().and(meter.next_tick()),
                ],
            );
            crate::bench::count(crate::bench::Counter::LoopIterations);
            app.pump(wait);
        };
        if frames == 0 && reason == StopReason::Deadline {
            return Err(appkit(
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
    let result = finish_presenter(&mut renderer, result);
    // The GPU surface is gone; now the window can close.
    state.clear_target();
    result
}

/// macOS never confirms a visual withdrawal (decision `platform/macos-no-visual-withdrawal-confirm`): whatever the
/// presenter answers, the run fails without a receipt, as an unsupported
/// fence does on Wayland.
fn refuse_withdrawal<R: Presenter>(
    renderer: &mut R,
    visual: &mut VisualLifecycle,
    request: VisualWithdrawalRequest,
) -> PlatformError {
    // Pending first, so the failure below is permanent for this identity.
    if let Err(error) = visual.begin(request, Instant::now()) {
        return appkit("visual withdrawal", error);
    }
    let fence = renderer.fence_visual(request);
    visual.invalidate("AppKit cannot confirm visual withdrawal");
    match fence {
        Err(error) => presenter("visual fence", error),
        Ok(VisualFence::Unsupported) => appkit(
            "visual withdrawal",
            "presenter does not support visual fence",
        ),
        Ok(VisualFence::Fenced) => appkit(
            "visual withdrawal",
            "the AppKit backend cannot confirm a visual withdrawal",
        ),
    }
}
