//! Synthetic single-output presentation for the offscreen bench (feature `sim`).
//!
//! The loop is `run_inner` without Wayland: the same [`Schedule`] and the same
//! per-iteration order update → admit → present → completed → callback request
//! → dispatch until the next deadline or event, sharing the policy helpers in
//! `platform.rs`. A
//! [`SimDisplay`] replaces the compositor: a vblank clock (refresh, jitter),
//! frame callbacks at the vblank that latches the last presented image, and a
//! small FIFO image ring whose images are released by vblanks. Acquisition can
//! be delayed to model a slow output. Not modelled: Wayland socket traffic,
//! Mesa WSI threads/locks, resize, visual withdrawal and pointer input. A
//! surface hold retires the presenter and recreates it on release.

use std::{
    collections::VecDeque,
    error::Error,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use smithay_client_toolkit::reexports::calloop::EventLoop;

use crate::{
    FactoryError, OutputMode, PhysicalSize, PlatformError, Presenter, RunOptions, RunReport,
    StopReason, SurfaceSize,
    bench::{Counter, count},
    platform::{
        AttemptCompletion, LoopWait, admit_receipt_wake, admit_submission_request, apply_rate,
        attempt_due, complete_attempt, finish_presenter, forget_presenter_wake, loop_wait,
        physical_size, prepare_attempt, presenter, validate_options, wake_loop_on_control,
    },
    retire_presenter,
    schedule::Schedule,
};

/// Swapchain-like images per output: one scanned out, at most two in flight
/// (FIFO with `desired_maximum_frame_latency: 2`).
pub const IMAGES: usize = 3;
/// Histogram resolution and range (0.1 ms buckets up to 200 ms, then overflow).
pub const BUCKET: Duration = Duration::from_micros(100);
/// Number of histogram buckets including the final overflow bucket.
pub const BUCKETS: usize = 2001;
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(1);

/// One synthetic output.
#[derive(Clone, Copy, Debug)]
pub struct SimConfig {
    /// Refresh rate in Hz (for example 60, 120 or 144).
    pub refresh_hz: f64,
    /// Peak deterministic vblank jitter; must stay below half a period.
    pub jitter: Duration,
    /// Extra blocking time injected into every acquisition (slow output).
    pub acquire_delay: Duration,
    /// Answer a callback requested while nothing new is queued this long after
    /// the request instead of at the next vblank, like niri on an idle output
    /// (1-2 ms, measured). `None`: always at a vblank.
    pub idle_callback: Option<Duration>,
    /// Extra deterministic delay of each frame callback, uniform in
    /// `[0, callback_jitter]`, independent of the vblank jitter.
    pub callback_jitter: Duration,
    /// Physical size used for background mode.
    pub size: PhysicalSize,
}

/// Fixed-bucket latency histogram.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    /// Counts per [`BUCKET`]-wide bucket; the last bucket holds overflow.
    pub buckets: Vec<u64>,
    /// Number of samples.
    pub count: u64,
    /// Sum of samples in nanoseconds.
    pub sum_ns: u128,
    /// Largest sample in nanoseconds.
    pub max_ns: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            buckets: vec![0; BUCKETS],
            count: 0,
            sum_ns: 0,
            max_ns: 0,
        }
    }
}

impl Histogram {
    fn record(&mut self, sample: Duration) {
        let nanos = u64::try_from(sample.as_nanos()).unwrap_or(u64::MAX);
        let index = usize::try_from(nanos / BUCKET.as_nanos() as u64)
            .unwrap_or(usize::MAX)
            .min(BUCKETS - 1);
        self.buckets[index] += 1;
        self.count += 1;
        self.sum_ns += u128::from(nanos);
        // A window difference cannot restore an earlier maximum; keep the latest.
        self.max_ns = self.max_ns.max(nanos);
    }
    /// Samples recorded after `earlier` (maximum is the cumulative maximum).
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            buckets: self
                .buckets
                .iter()
                .zip(&earlier.buckets)
                .map(|(now, then)| now - then)
                .collect(),
            count: self.count - earlier.count,
            sum_ns: self.sum_ns - earlier.sum_ns,
            max_ns: self.max_ns,
        }
    }
    /// Upper bucket edge containing quantile `q` in milliseconds, if nonempty.
    pub fn quantile_ms(&self, q: f64) -> Option<f64> {
        if self.count == 0 {
            return None;
        }
        let target = ((self.count as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (index, count) in self.buckets.iter().enumerate() {
            seen += count;
            if seen >= target {
                return Some((index + 1) as f64 * BUCKET.as_secs_f64() * 1e3);
            }
        }
        None
    }
    /// Mean in milliseconds, if nonempty.
    pub fn mean_ms(&self) -> Option<f64> {
        (self.count != 0).then(|| self.sum_ns as f64 / self.count as f64 / 1e6)
    }
}

/// Cumulative per-output facts; take two snapshots and subtract for a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SimStats {
    /// Actual presents of acquired images.
    pub presents: u64,
    /// Acquired images dropped without present.
    pub released: u64,
    /// Acquisitions that timed out.
    pub acquire_timeouts: u64,
    /// Frame callbacks delivered to the loop.
    pub callbacks: u64,
    /// Presenter `present` calls made by the loop.
    pub attempts: u64,
    /// Loop iterations (dispatches).
    pub loop_iterations: u64,
    /// Post-start iterations with no callback receipt, callback request, or present
    /// attempt, except the [`Self::rate_tick_iterations`].
    pub non_frame_iterations: u64,
    /// Those [`Self::non_frame_iterations`] whose wait ended at the presenter's
    /// source service deadline.
    pub service_iterations: u64,
    /// Iterations without frame work whose wait ended with a second of the
    /// frame-rate meter: one per second of a presenting output, whatever its
    /// frames and its source do.
    pub rate_tick_iterations: u64,
    /// Dispatches ended by the presenter wake source.
    pub wake_dispatches: u64,
    /// Dispatches ended by a due frame callback.
    pub callback_dispatches: u64,
    /// Dispatches ended by timeout alone.
    pub timeout_dispatches: u64,
    /// Timeout dispatches whose following iteration made no present attempt.
    pub idle_timeout_dispatches: u64,
    /// Present-to-present intervals.
    pub present_interval: Histogram,
    /// Production-to-present age of presented images (when stamped).
    pub production_age: Histogram,
    /// Time blocked waiting for a free image (excludes injected delay).
    pub acquire_wait: Histogram,
    /// Vblank-to-vblank intervals between latches of new images: what the
    /// display actually shows, unlike the present-call [`Self::present_interval`].
    pub scanout_interval: Histogram,
    /// Frames counted in [`Self::planned_refreshes`].
    pub planned_frames: u64,
    /// Refreshes from the vblank latching one frame to the first one after the
    /// time the loop asked to be woken for the next. A machine that wakes the
    /// loop late does not change it; pacing that asks too late does. A frame
    /// already latched when its present returned starts no such interval.
    pub planned_refreshes: u64,
}

impl SimStats {
    /// Facts recorded after `earlier`.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            presents: self.presents - earlier.presents,
            released: self.released - earlier.released,
            acquire_timeouts: self.acquire_timeouts - earlier.acquire_timeouts,
            callbacks: self.callbacks - earlier.callbacks,
            attempts: self.attempts - earlier.attempts,
            loop_iterations: self.loop_iterations - earlier.loop_iterations,
            non_frame_iterations: self.non_frame_iterations - earlier.non_frame_iterations,
            service_iterations: self.service_iterations - earlier.service_iterations,
            rate_tick_iterations: self.rate_tick_iterations - earlier.rate_tick_iterations,
            wake_dispatches: self.wake_dispatches - earlier.wake_dispatches,
            callback_dispatches: self.callback_dispatches - earlier.callback_dispatches,
            timeout_dispatches: self.timeout_dispatches - earlier.timeout_dispatches,
            idle_timeout_dispatches: self.idle_timeout_dispatches - earlier.idle_timeout_dispatches,
            present_interval: self.present_interval.since(&earlier.present_interval),
            production_age: self.production_age.since(&earlier.production_age),
            acquire_wait: self.acquire_wait.since(&earlier.acquire_wait),
            scanout_interval: self.scanout_interval.since(&earlier.scanout_interval),
            planned_frames: self.planned_frames - earlier.planned_frames,
            planned_refreshes: self.planned_refreshes - earlier.planned_refreshes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Image {
    Free,
    Acquired,
    Queued,
    Scanout,
}

#[derive(Debug)]
struct DisplayState {
    images: [Image; IMAGES],
    queue: VecDeque<usize>,
    scanout: Option<usize>,
    last_presented: Option<usize>,
    /// Index of the latest vblank already applied.
    processed: u64,
    previous_present: Option<Instant>,
    /// Vblank that latched the latest new image.
    last_latch: Option<u64>,
    /// Frame callbacks scheduled so far (seed of the callback jitter).
    callbacks: u64,
    stats: SimStats,
}

/// Synthetic compositor/display for one output, shared by the loop thread and
/// whichever thread acquires and presents its images.
#[derive(Debug)]
pub struct SimDisplay {
    config: SimConfig,
    origin: Instant,
    period: Duration,
    state: Mutex<DisplayState>,
}

impl SimDisplay {
    /// Creates a display whose vblank 0 is now.
    ///
    /// # Panics
    /// Panics on a non-finite or non-positive refresh or jitter of half a period or more.
    pub fn new(config: SimConfig) -> Arc<Self> {
        assert!(
            config.refresh_hz.is_finite() && config.refresh_hz > 0.0,
            "positive finite refresh"
        );
        let period = Duration::from_secs_f64(1.0 / config.refresh_hz);
        assert!(config.jitter * 2 < period, "jitter below half a period");
        Arc::new(Self {
            config,
            origin: Instant::now(),
            period,
            state: Mutex::new(DisplayState {
                images: [Image::Free; IMAGES],
                queue: VecDeque::with_capacity(IMAGES),
                scanout: None,
                last_presented: None,
                processed: 0,
                previous_present: None,
                last_latch: None,
                callbacks: 0,
                stats: SimStats::default(),
            }),
        })
    }

    /// The configuration this display was created with.
    pub fn config(&self) -> SimConfig {
        self.config
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DisplayState> {
        self.state.lock().expect("sim display poisoned")
    }

    fn vblank(&self, index: u64) -> Instant {
        // Deterministic per-vblank jitter in [-jitter, +jitter].
        let mut hash = index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 31;
        let unit = (hash % 2001) as f64 / 1000.0 - 1.0;
        let base = self.origin + self.period.mul_f64(index as f64);
        let offset = self.config.jitter.mul_f64(unit.abs());
        if unit < 0.0 {
            base - offset
        } else {
            base + offset
        }
    }

    /// Index of the first vblank after `at`.
    fn vblank_after(&self, at: Instant) -> u64 {
        let elapsed = at.saturating_duration_since(self.origin).as_secs_f64();
        // Jitter moves a vblank by less than half a period.
        let mut index = (elapsed / self.period.as_secs_f64()) as u64;
        index = index.saturating_sub(1);
        while self.vblank(index) <= at {
            index += 1;
        }
        index
    }

    /// The vblank that will latch the image presented last; `None` once it has.
    fn pending_latch(&self, now: Instant) -> Option<u64> {
        let mut state = self.lock();
        self.advance(&mut state, now);
        let last = state.last_presented?;
        let position = state.queue.iter().position(|queued| *queued == last)?;
        Some(state.processed + 1 + position as u64)
    }

    fn advance(&self, state: &mut DisplayState, now: Instant) {
        while self.vblank(state.processed + 1) <= now {
            state.processed += 1;
            if let Some(image) = state.queue.pop_front() {
                if let Some(old) = state.scanout.replace(image) {
                    state.images[old] = Image::Free;
                }
                state.images[image] = Image::Scanout;
                let latched = state.processed;
                if let Some(previous) = state.last_latch.replace(latched) {
                    let shown = self.vblank(latched) - self.vblank(previous);
                    state.stats.scanout_interval.record(shown);
                }
            }
        }
    }

    /// Blocks like a FIFO acquire: injected delay, then until an image is free.
    pub fn acquire(&self) -> Option<usize> {
        if !self.config.acquire_delay.is_zero() {
            std::thread::sleep(self.config.acquire_delay);
        }
        let started = Instant::now();
        loop {
            let now = Instant::now();
            let mut state = self.lock();
            self.advance(&mut state, now);
            if let Some(image) = state.images.iter().position(|image| *image == Image::Free) {
                state.images[image] = Image::Acquired;
                state.stats.acquire_wait.record(now - started);
                return Some(image);
            }
            if now - started >= ACQUIRE_TIMEOUT {
                state.stats.acquire_timeouts += 1;
                return None;
            }
            let next = self.vblank(state.processed + 1);
            drop(state);
            std::thread::sleep(next.saturating_duration_since(now));
        }
    }

    /// Queues an acquired image for the next free vblank.
    ///
    /// # Panics
    /// Panics if `image` was not acquired.
    pub fn present(&self, image: usize, produced_at: Option<Instant>) {
        let now = Instant::now();
        let mut state = self.lock();
        self.advance(&mut state, now);
        assert_eq!(
            state.images[image],
            Image::Acquired,
            "present of unacquired image"
        );
        state.images[image] = Image::Queued;
        state.queue.push_back(image);
        state.last_presented = Some(image);
        state.stats.presents += 1;
        if let Some(previous) = state.previous_present.replace(now) {
            state.stats.present_interval.record(now - previous);
        }
        if let Some(produced) = produced_at {
            state
                .stats
                .production_age
                .record(now.saturating_duration_since(produced));
        }
    }

    /// Returns an acquired image that will not be presented.
    pub fn release(&self, image: usize) {
        let mut state = self.lock();
        if state.images[image] == Image::Acquired {
            state.images[image] = Image::Free;
            state.stats.released += 1;
        }
    }

    /// Time of the frame callback for a commit made now: the vblank latching
    /// the last presented image (the next vblank if it is already on screen).
    fn callback_time(&self, now: Instant) -> Instant {
        let mut state = self.lock();
        self.advance(&mut state, now);
        let position = state
            .last_presented
            .and_then(|image| state.queue.iter().position(|queued| *queued == image));
        let at = match (position, self.config.idle_callback) {
            (None, Some(delay)) => now + delay,
            (position, _) => self.vblank(state.processed + 1 + position.unwrap_or(0) as u64),
        };
        state.callbacks += 1;
        let mut hash = state.callbacks.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 29;
        at + self
            .config
            .callback_jitter
            .mul_f64((hash % 1001) as f64 / 1000.0)
    }

    fn record(&self, update: impl FnOnce(&mut SimStats)) {
        update(&mut self.lock().stats);
    }

    /// Cumulative statistics.
    pub fn stats(&self) -> SimStats {
        self.lock().stats.clone()
    }

    /// The image presented last, if any: what a test reads back as the frame
    /// its presenter just submitted.
    pub fn last_presented(&self) -> Option<usize> {
        self.lock().last_presented
    }
}

/// Handle given to the presenter factory in place of a [`crate::NativeTarget`].
#[derive(Clone, Debug)]
pub struct SimTarget(pub Arc<SimDisplay>);

#[derive(Default)]
struct LoopState {
    presenter_wake: bool,
    wake_sequence: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Woken {
    Start,
    Wake,
    Callback,
    Timeout,
}

/// A deadline other than the frame's that ended a wait.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Timer {
    Service,
    RateTick,
}

/// Runs one synthetic output with `run`'s frame policy until deadline or stop.
///
/// The factory is called with the display's size (preview mode uses its
/// logical size at scale 1) at once and again after each [`crate::SurfaceHold`]
/// release, which stands in for a new configure. A hold retires the presenter
/// and is confirmed at once: the display has no protocol to round-trip.
///
/// # Errors
/// Rejects invalid options and returns presenter failures like `run`.
pub fn run<R, E>(
    options: RunOptions,
    display: Arc<SimDisplay>,
    mut factory: impl FnMut(SimTarget, SurfaceSize) -> Result<R, FactoryError<E>>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    validate_options(&options)?;
    let started = Instant::now();
    let deadline = options.duration.map(|duration| started + duration);
    let (logical, physical) = match options.mode {
        OutputMode::Preview { width, height } => {
            ((width, height), physical_size((width, height), 120)?)
        }
        OutputMode::Background { .. } => {
            let size = display.config.size;
            ((size.width, size.height), size)
        }
    };
    let size = SurfaceSize {
        physical,
        css_size: [logical.0, logical.1],
        scale120: 120,
    };
    let mut events =
        EventLoop::<LoopState>::try_new().map_err(|error| presenter("sim event loop", error))?;
    let mut state = LoopState::default();
    let _control_wake = wake_loop_on_control(&options, &events.handle())
        .map_err(|error| presenter("sim control wake", error))?;
    let mut renderer: Option<R> = None;
    let mut wake_registration = None;
    let result = (|| {
        let mut frames = 0_u64;
        let mut schedule = Schedule::new(started, options.max_fps).without_presentation_feedback();
        // The display's refresh stands in for the selected output's mode.
        let refresh_mhz = Some((display.config.refresh_hz * 1000.0).round() as u32);
        apply_rate(&mut schedule, &options, refresh_mhz, None);
        let mut callback_at: Option<Instant> = None;
        let mut woken = Woken::Start;
        let mut timer: Option<Timer> = None;
        // When the loop asked to be woken for this iteration.
        let mut asked = started;
        let mut latch: Option<u64> = None;
        // The synthetic display gives no presentation feedback.
        let mut meter = crate::frame_stats::FrameMeter::new(crate::FrameSource::Commit);
        let reason = loop {
            let now = Instant::now();
            if options.stop.is_stopped() {
                break StopReason::Requested;
            }
            if deadline.is_some_and(|deadline| now >= deadline) {
                break StopReason::Deadline;
            }
            if options.hold.held() {
                if renderer.is_some() {
                    retire_presenter(&mut renderer)?;
                    forget_presenter_wake(
                        &mut wake_registration,
                        |token| events.handle().remove(token),
                        &mut schedule,
                        &mut state.presenter_wake,
                    );
                    // The next presenter starts on a fresh schedule, as a new surface does.
                    schedule = Schedule::new(now, options.max_fps).without_presentation_feedback();
                    apply_rate(&mut schedule, &options, refresh_mhz, None);
                    callback_at = None;
                    latch = None;
                    meter = crate::frame_stats::FrameMeter::new(crate::FrameSource::Commit);
                }
                options.hold.confirm();
            } else if renderer.is_none() {
                renderer = Some(factory(SimTarget(Arc::clone(&display)), size).map_err(
                    |error| match error {
                        FactoryError::Fatal(error) | FactoryError::CleanSurfaceCancelled(error) => {
                            presenter("initialize", error)
                        }
                    },
                )?);
            }
            let callback_received = callback_at.is_some_and(|at| at <= now);
            if callback_received {
                callback_at = None;
                schedule.permission = true;
                display.record(|stats| stats.callbacks += 1);
            }
            let mut attempted = false;
            let mut callback_requested = false;
            if let Some(renderer_ref) = renderer.as_mut() {
                if let Some(source) = renderer_ref.take_wake_source() {
                    forget_presenter_wake(
                        &mut wake_registration,
                        |token| events.handle().remove(token),
                        &mut schedule,
                        &mut state.presenter_wake,
                    );
                    state.wake_sequence += 1;
                    let sequence = state.wake_sequence;
                    wake_registration = Some(
                        events
                            .handle()
                            .insert_source(source.0, move |(), &mut (), state: &mut LoopState| {
                                if state.wake_sequence == sequence {
                                    state.presenter_wake = true;
                                }
                            })
                            .map_err(|error| presenter("presenter wake", error))?,
                    );
                    admit_receipt_wake(Some(&mut *renderer_ref), &mut schedule);
                }
                let elapsed = Instant::now().saturating_duration_since(started);
                renderer_ref
                    .update(elapsed)
                    .map_err(|error| presenter("update", error))?;
                admit_submission_request(renderer_ref, &mut schedule, false);
                prepare_attempt(
                    Some(&mut *renderer_ref),
                    &mut schedule,
                    std::mem::take(&mut state.presenter_wake),
                );
                let present_started = Instant::now();
                if attempt_due(renderer_ref, &schedule, true, present_started) {
                    attempted = true;
                    let outcome = renderer_ref
                        .present(present_started.saturating_duration_since(started))
                        .map_err(|error| presenter("frame", error))?;
                    match complete_attempt(renderer_ref, &mut schedule, outcome, present_started) {
                        AttemptCompletion::SurfaceLost => {
                            return Err(presenter("surface", "sim surface lost"));
                        }
                        AttemptCompletion::Presented => {
                            frames += 1;
                            meter.frame();
                            if let Some(previous) = latch {
                                let next = display.vblank_after(asked).max(previous + 1);
                                display.record(|stats| {
                                    stats.planned_frames += 1;
                                    stats.planned_refreshes += next - previous;
                                });
                            }
                            latch = display.pending_latch(Instant::now());
                        }
                        AttemptCompletion::Retry => {}
                    }
                }
                if let Some(stats) = meter.tick(Instant::now()) {
                    renderer_ref.frame_stats_changed(stats);
                }
                callback_requested = schedule.take_callback_request(Instant::now());
                if callback_requested {
                    callback_at = Some(display.callback_time(Instant::now()));
                }
            }
            display.record(|stats| {
                if woken == Woken::Timeout && !attempted {
                    stats.idle_timeout_dispatches += 1;
                }
                if woken != Woken::Start && !(callback_received || callback_requested || attempted)
                {
                    match timer {
                        Some(Timer::RateTick) => stats.rate_tick_iterations += 1,
                        Some(Timer::Service) => {
                            stats.service_iterations += 1;
                            stats.non_frame_iterations += 1;
                        }
                        None => stats.non_frame_iterations += 1,
                    }
                }
                stats.attempts += u64::from(attempted);
                stats.loop_iterations += 1;
            });
            // Another output may move the shared deadline meanwhile: the wait
            // took it either as it was before or as it is after.
            let service_at = |renderer: &Option<R>| {
                renderer
                    .as_ref()
                    .and_then(Presenter::source_service_deadline)
            };
            let service_before = service_at(&renderer);
            let LoopWait { wait, at, .. } = loop_wait(
                renderer.as_ref(),
                &schedule,
                deadline,
                true,
                [
                    callback_at,
                    renderer.as_ref().and(schedule.callback_due()),
                    renderer.as_ref().and(meter.next_tick()),
                ],
            );
            // The wait is no longer than the time left to any deadline, so it
            // ends at those it reaches.
            let reached = |deadline: Option<Instant>| {
                wait.zip(deadline)
                    .is_some_and(|(wait, deadline)| deadline <= at + wait)
            };
            let ends_at = if reached(service_before) || reached(service_at(&renderer)) {
                Some(Timer::Service)
            } else if reached(renderer.as_ref().and(meter.next_tick())) {
                Some(Timer::RateTick)
            } else {
                None
            };
            count(Counter::LoopIterations);
            events
                .dispatch(wait, &mut state)
                .map_err(|error| presenter("sim dispatch", error))?;
            let now = Instant::now();
            woken = if state.presenter_wake {
                Woken::Wake
            } else if callback_at.is_some_and(|at| at <= now) {
                Woken::Callback
            } else {
                Woken::Timeout
            };
            timer = ends_at.filter(|_| woken == Woken::Timeout);
            asked = match (woken, wait) {
                (Woken::Callback | Woken::Timeout, Some(wait)) => now.min(at + wait),
                _ => now,
            };
            display.record(|stats| match woken {
                Woken::Wake => stats.wake_dispatches += 1,
                Woken::Callback => stats.callback_dispatches += 1,
                Woken::Timeout | Woken::Start => stats.timeout_dispatches += 1,
            });
        };
        Ok(RunReport {
            frames_presented: frames,
            elapsed: started.elapsed(),
            reason,
        })
    })();
    let result = finish_presenter(&mut renderer, result);
    if let Some(token) = wake_registration.take() {
        events.handle().remove(token);
    }
    result
}

#[cfg(test)]
#[path = "sim_tests.rs"]
mod tests;
