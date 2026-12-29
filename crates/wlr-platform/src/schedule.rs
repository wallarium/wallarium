//! Frame permission and maximum-rate scheduling independent of the event loop.

use crate::attempt_work::AttemptWork;
use crate::vblank::{VblankLock, period_differs};
use crate::{FpsMode, PresentOutcome, RefreshDivisor};
use std::time::{Duration, Instant};

/// A presented frame as presentation feedback reports it, on the process
/// clock: the frame number ([`Schedule::frame_id`] at its submission), the
/// vblank it was shown at and the compositor's vblank counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) frame: u64,
    pub(crate) vblank: Instant,
    pub(crate) seq: u64,
}

/// Refresh changes within a single delivery of presentation feedback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FeedbackPeriodChange {
    Unchanged,
    /// Both an unknown refresh and a single known period were reported.
    CompareToMode(Duration),
    /// At least two different known periods were reported.
    Changed,
}

impl FeedbackPeriodChange {
    pub(crate) fn coalesce(self, previous: Option<Duration>, refresh: Option<Duration>) -> Self {
        match (self, previous, refresh) {
            (_, Some(previous), Some(refresh)) if previous != refresh => Self::Changed,
            (Self::Unchanged, Some(period), None) | (Self::Unchanged, None, Some(period)) => {
                Self::CompareToMode(period)
            }
            (Self::CompareToMode(period), _, Some(refresh)) if period != refresh => Self::Changed,
            _ => self,
        }
    }
}

/// Refresh rate assumed by `RefreshDivisor` while the output reports none
/// (virtual output, preview window): a divisor has no rate of its own, and
/// 60 Hz is the common lowest refresh, so n / 60 s never runs faster than the
/// same divisor would on a real output.
const FALLBACK_REFRESH_HZ: f64 = 60.0;

/// The refresh period; `None` while the refresh is unknown (0 or absent).
pub(crate) fn refresh_period(refresh_mhz: Option<u32>) -> Option<Duration> {
    let mhz = refresh_mhz.filter(|mhz| *mhz > 0)?;
    Some(Duration::from_secs_f64(1000.0 / f64::from(mhz)))
}

/// How presents are paced on an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pacing {
    /// Every n-th refresh of a known `period`: `refresh-divisor`, `output`
    /// (n = 1) and a `cap` that is a whole number of refreshes
    /// ([`wlr_control::fps::cap_divisor`]). Spacing `n - 1/2` periods with the
    /// n-period present floor (decisions `power/frame-callback-at-deadline`,
    /// `power/cap-divisor-upper-bound-floor`).
    Divisor {
        n: u32,
        period: Duration,
        rate: DivisorRate,
    },
    /// A `cap` kept as an exact average on a known `period`: frames on an
    /// absolute grid of `step` = 1 / fps (decision `power/cap-exact-average`).
    Grid { step: Duration, period: Duration },
    /// The refresh is unknown: plain start-to-start spacing.
    Plain(Duration),
}

/// Whether the divisor is configured directly or comes from a requested cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DivisorRate {
    Fixed { cap_interval: Option<Duration> },
    Cap(Duration),
}

impl DivisorRate {
    fn minimum_cap_interval(self) -> Option<Duration> {
        match self {
            Self::Fixed { cap_interval } => cap_interval,
            Self::Cap(interval) => Some(interval),
        }
        .map(minimum_cap_interval)
    }
}

impl Pacing {
    /// Expected spacing of presented frames, for sources and status: n
    /// periods, 1 / fps of an exact cap, or the plain spacing.
    pub(crate) fn nominal(self) -> Duration {
        match self {
            Self::Divisor { n, period, .. } => period * n,
            Self::Grid { step, .. } => step,
            Self::Plain(interval) => interval,
        }
    }

    /// Minimum spacing with frame callbacks: `n - 1/2`
    /// periods (half a period of slack keeps the n-th jittered callback
    /// eligible without letting the (n-1)-th one through), a grid step less
    /// the same half period, or the plain spacing. Applied from the attempt
    /// start, or from the native commit for a held frame.
    pub(crate) fn spacing(self) -> Duration {
        match self {
            Self::Divisor { n, period, .. } => period.mul_f64(f64::from(n) - 0.5),
            Self::Grid { step, period } => step.saturating_sub(period / 2),
            Self::Plain(interval) => interval,
        }
    }
}

/// Pacing of `max_fps`/`mode` on `refresh_mhz` under the host presentation
/// cap `cap` (`reduce`, decision `power/reduce-is-display-cap`): the rate is
/// min(normal rate, cap), and a cap below a divisor's rate is an exact cap.
/// Without a known refresh (virtual output, preview window) `Cap` spaces by
/// `1 / max_fps`, `RefreshDivisor` by n / 60 s, and the host
/// cap by at least `1 / cap`.
pub(crate) fn pacing(
    max_fps: u32,
    mode: FpsMode,
    refresh_mhz: Option<u32>,
    cap: Option<u32>,
) -> Pacing {
    let Some((mhz, period)) = refresh_mhz
        .filter(|mhz| *mhz > 0)
        .and_then(|mhz| Some((mhz, refresh_period(Some(mhz))?)))
    else {
        let interval = fallback(max_fps, mode);
        return Pacing::Plain(cap.map_or(interval, |fps| interval.max(per_frame(fps))));
    };
    let exact = |fps: u32| match wlr_control::fps::cap_divisor(mhz, fps) {
        Some(n) => Pacing::Divisor {
            n,
            period,
            rate: DivisorRate::Cap(per_frame(fps)),
        },
        None => Pacing::Grid {
            step: per_frame(fps),
            period,
        },
    };
    let n = match mode {
        FpsMode::Cap => return exact(cap.map_or(max_fps, |cap| cap.min(max_fps))),
        FpsMode::RefreshDivisor(divisor) => divisor.get(),
    };
    match cap {
        // The cap allows refresh / n: the divisor stays.
        Some(cap) if RefreshDivisor::under_cap(mhz, cap) > n => exact(cap),
        _ => Pacing::Divisor {
            n,
            period,
            rate: DivisorRate::Fixed {
                cap_interval: cap.map(per_frame),
            },
        },
    }
}

fn per_frame(fps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps.max(1)))
}

/// Spacing while the refresh is unknown: `1 / max_fps`, or n / 60 s.
fn fallback(max_fps: u32, mode: FpsMode) -> Duration {
    match mode {
        FpsMode::RefreshDivisor(divisor) => {
            Duration::from_secs_f64(f64::from(divisor.get()) / FALLBACK_REFRESH_HZ)
        }
        FpsMode::Cap => per_frame(max_fps),
    }
}

/// The absolute grid of an exact cap: frame i is due at `target_i - slack`,
/// target_i = target_0 + i * step, so the average is exactly 1 / step
/// whatever each frame's rounding to a refresh. One attempt per grid cell.
#[derive(Clone, Copy, Debug)]
struct Grid {
    step: Duration,
    /// Half a period with frame callbacks (the first callback at or after
    /// `target - P/2` presents, the one nearest the target); zero without.
    slack: Duration,
    /// Target of the last submitted frame, once a submission anchors the grid.
    target: Option<Instant>,
}

impl Grid {
    /// Deadline of the frame after the one submitted at `now`.
    ///
    /// The frame submitted now has the next target on the grid. A submission
    /// at or after the target of the frame after it (a long frame, a late
    /// callback, a discarded or stalled output) moves this frame's target by
    /// the fewest whole steps that bring it to `now` or later: the grid keeps
    /// its phase, the lost cells are not caught up, and the next deadline is
    /// at least a step less the slack after `now`. A submission between the
    /// next deadline and the next target keeps the grid, so a late callback
    /// costs no phase; the next attempt still waits for its own callback.
    /// One attempt per cell either way, and the grid is never ahead of
    /// itself, so the average stays at most 1 / step.
    fn advance(&mut self, now: Instant) -> Instant {
        let target = match self.target.map(|target| target + self.step) {
            Some(current) if now >= current + self.step => {
                let behind = (now - current).as_nanos();
                let steps = behind.div_ceil(self.step.as_nanos().max(1));
                // A stall of more than a million steps restarts the grid at now.
                u32::try_from(steps)
                    .ok()
                    .filter(|steps| *steps <= MAX_SKIPPED_STEPS)
                    .map_or(now, |steps| current + self.step * steps)
            }
            Some(current) => current,
            None => now,
        };
        self.target = Some(target);
        target + self.step - self.slack
    }
}

/// Longest stall, in grid steps, that keeps the grid's phase.
const MAX_SKIPPED_STEPS: u32 = 1 << 20;
/// A native present that blocks for longer waits for the GPU. Rendering earlier
/// shortens that wait, and the rest is within the slack of a commit.
const MAX_NATIVE_BLOCK: Duration = Duration::from_millis(1);
const RENDER_WORK_SAMPLES: usize = 16;
const MIN_RETRY_BACKOFF: Duration = Duration::from_millis(16);
// 1 % clock tolerance of real panels.
const CAP_CLOCK_TOLERANCE_PERCENT: u128 = 1;

fn divisor_commit_spacing(n: u64, period: Duration) -> Duration {
    Duration::from_nanos_u128(period.as_nanos() * u128::from(n) - (period / 2).as_nanos())
}

fn minimum_cap_interval(cap: Duration) -> Duration {
    // Round up to the first whole nanosecond that meets the cap boundary.
    let nanos = (cap.as_nanos() * (100 - CAP_CLOCK_TOLERANCE_PERCENT)).div_ceil(100);
    Duration::from_nanos_u128(nanos)
}

fn cap_lock_divisor(cap: Duration, period: Duration) -> u64 {
    // The rounded-up divisor meets the tolerated cap interval in whole vblanks.
    let whole = minimum_cap_interval(cap)
        .as_nanos()
        .div_ceil(period.as_nanos())
        .max(1);
    u64::try_from(whole).unwrap_or(u64::MAX)
}

fn fixed_lock_divisor(interval_ns: u128, period: Duration) -> u64 {
    // Round up in reported vblanks. A tolerance of 1/50 keeps 4.01 at 4.
    let period_ns = period.as_nanos();
    let scaled = (interval_ns * 50).saturating_sub(period_ns);
    let whole = scaled.div_ceil(period_ns * 50).max(1);
    u64::try_from(whole).unwrap_or(u64::MAX)
}

/// What the backend tells of the compositor's frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    /// Frame callbacks and the time each frame was shown: Wayland with `wp_presentation`.
    Feedback,
    /// Frame callbacks alone: Wayland without it, AppKit, the sim.
    Callbacks,
    /// Nothing, only the timer paces: X11.
    Timer,
}

impl Backend {
    fn has_callbacks(self) -> bool {
        match self {
            Self::Feedback | Self::Callbacks => true,
            Self::Timer => false,
        }
    }
}

/// The mode the next frame is paced by, with everything that belongs to that mode.
/// A change of mode replaces the value, so nothing of the old one stays.
#[derive(Debug)]
enum Pace {
    /// [`Schedule::interval`] from start to start: an unknown refresh, every
    /// refresh, or a divisor without frame callbacks.
    Plain,
    /// Absolute deadlines of an exact cap.
    Grid {
        grid: Grid,
        /// Least time from a commit to the next: the whole refreshes in a step on
        /// the clock of the output mode, when there are two or more.
        floor: Option<Duration>,
    },
    /// Every n-th refresh, n >= 2.
    Divisor {
        n: u32,
        rate: DivisorRate,
        clock: DivisorClock,
    },
}

/// What tells a divisor the time of its vblanks.
#[derive(Debug)]
enum DivisorClock {
    /// Presentation feedback.
    Feedback(Box<FeedbackClock>),
    /// No feedback on this backend: an absolute timer.
    Timer {
        /// Deadline of the next frame, independent of retries, once a frame anchors it.
        target: Option<Instant>,
    },
}

#[derive(Debug, Default)]
struct FeedbackClock {
    /// Commit timing locked to the reported vblanks.
    lock: VblankLock,
    /// The pending deadline was planned by the lock. It keeps its timing even if
    /// the counter disappears and the lock is reset.
    planned: bool,
    reported: ReportedClock,
}

/// The output's clock as the latest feedback reports it.
#[derive(Clone, Copy, Debug, Default)]
struct ReportedClock {
    /// Refresh period, when known.
    period: Option<Duration>,
    /// Whether there is a vblank counter, even if the lock's anchor is stale.
    counter: bool,
}

impl FeedbackClock {
    /// Forgets the vblanks and the plan made on them.
    fn restart(&mut self) {
        self.lock = VblankLock::default();
        self.planned = false;
    }
}

impl DivisorClock {
    fn new(backend: Backend) -> Self {
        match backend {
            Backend::Feedback => Self::Feedback(Box::default()),
            Backend::Callbacks | Backend::Timer => Self::Timer { target: None },
        }
    }

    /// Starts the cadence anew on the same output clock.
    fn restart(&mut self) {
        match self {
            Self::Feedback(clock) => clock.restart(),
            Self::Timer { target } => *target = None,
        }
    }
}

impl Pace {
    /// The mode `pacing` asks for. Only the same mode carries its cadence over: a
    /// grid with the same cells its target, a divisor with the same n its clock.
    /// Another n restarts the cadence. Entering a mode always starts it clean.
    fn changed_to(self, pacing: Pacing, backend: Backend) -> Self {
        let callbacks = backend.has_callbacks();
        match pacing {
            Pacing::Divisor { n, rate, .. } if callbacks && n >= 2 => {
                let clock = match self {
                    Self::Divisor {
                        n: old, mut clock, ..
                    } => {
                        if old != n {
                            clock.restart();
                        }
                        clock
                    }
                    Self::Plain | Self::Grid { .. } => DivisorClock::new(backend),
                };
                Self::Divisor { n, rate, clock }
            }
            Pacing::Grid { step, period } => {
                let slack = if callbacks {
                    period / 2
                } else {
                    Duration::ZERO
                };
                let target = match self {
                    Self::Grid { grid, .. } if grid.step == step && grid.slack == slack => {
                        grid.target
                    }
                    _ => None,
                };
                let whole =
                    u32::try_from(step.as_nanos() / period.as_nanos().max(1)).unwrap_or(u32::MAX);
                Self::Grid {
                    grid: Grid {
                        step,
                        slack,
                        target,
                    },
                    floor: (callbacks && whole >= 2).then(|| period * whole),
                }
            }
            Pacing::Divisor { .. } | Pacing::Plain(_) => Self::Plain,
        }
    }

    /// The divisor, if any.
    fn divisor(&self) -> Option<(u32, DivisorRate)> {
        match self {
            Self::Divisor { n, rate, .. } => Some((*n, *rate)),
            Self::Plain | Self::Grid { .. } => None,
        }
    }
}

/// The next attempt on the fallback divisor's timer grid.
fn advance_divisor_target(
    target: Instant,
    started: Instant,
    completed: Instant,
    period: Duration,
    divisor: u32,
) -> Instant {
    let step = period * divisor;
    // A callback more than one refresh late missed its slot. Wait a full
    // divisor interval before the next attempt instead of catching up.
    let earliest = if started > target + period {
        completed.max(started + step)
    } else {
        completed
    };
    let next = target + step;
    if earliest < next {
        return next;
    }

    // Skip expired refresh boundaries without accumulating wake-up or work time.
    let missed = (earliest - next).as_nanos() / period.as_nanos().max(1);
    u32::try_from(missed + 1)
        .ok()
        .filter(|steps| *steps <= MAX_SKIPPED_STEPS)
        .map_or(earliest + period, |steps| next + period * steps)
}

#[derive(Debug)]
pub(crate) struct Schedule {
    pub(crate) permission: bool,
    /// Pacing deadline. For a held frame this gates the native commit.
    pub(crate) next_frame: Instant,
    /// Pending deadline before the commit guard, so rate changes can replace the guard.
    next_frame_before_guard: Instant,
    /// Earliest retry after a failed attempt, until a successful present.
    retry_deadline: Option<Instant>,
    /// Acquisition backoff independent of the refresh clock and cap.
    retry_backoff: Option<Instant>,
    interval: Duration,
    /// Full pacing interval used to classify gaps between frames.
    nominal_interval: Duration,
    next_preparation: Instant,
    pub(crate) early_preparation: bool,
    /// Whether the presenter agreed to hold the next synchronous commit.
    pub(crate) held_commit: bool,
    render_work: [Option<Duration>; RENDER_WORK_SAMPLES],
    next_render_sample: usize,
    render_estimate: Duration,
    /// How much earlier to render so that the GPU finishes a held frame before
    /// its release. Zero where the native present does not wait for the GPU.
    gpu_lead: Duration,
    // Opt-in only after the current presenter's wake source was registered.
    pub(crate) durable_receipt_wake: bool,
    pending_poll: Option<Instant>,
    /// Refresh period of the output mode, when known.
    period: Option<Duration>,
    /// The mode changed and the pacing for its period has yet to be applied.
    mode_changed: bool,
    /// Start of the last successful present, or the release of its native present when held.
    last_start: Option<Instant>,
    /// Native commit for a held present, otherwise the successful present's
    /// return, which cannot precede its commit. Bounds the next render start and
    /// anchors commit spacing and pacing after a mode change or skipped attempt.
    last_commit: Option<Instant>,
    /// When to request the frame callback for the last presented frame.
    callback_due: Option<Instant>,
    backend: Backend,
    pace: Pace,
    /// Work of recent attempts, for deadlines counted from a commit.
    work: AttemptWork,
    /// Frames presented so far; the next one's number.
    frames: u64,
}

impl Schedule {
    pub(crate) fn new(now: Instant, fps: u32, backend: Backend) -> Self {
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        Self {
            permission: true,
            next_frame: now,
            next_frame_before_guard: now,
            retry_deadline: None,
            retry_backoff: None,
            interval,
            nominal_interval: interval,
            pending_poll: None,
            next_preparation: now,
            early_preparation: false,
            held_commit: false,
            render_work: [None; RENDER_WORK_SAMPLES],
            next_render_sample: 0,
            render_estimate: Duration::ZERO,
            gpu_lead: Duration::ZERO,
            durable_receipt_wake: false,
            period: None,
            mode_changed: false,
            last_start: None,
            last_commit: None,
            callback_due: None,
            backend,
            pace: Pace::Plain,
            work: AttemptWork::default(),
            frames: 0,
        }
    }

    /// Number of the next presented frame, to tag its presentation feedback.
    pub(crate) fn frame_id(&self) -> u64 {
        self.frames
    }

    /// Whether presentation feedback is worth requesting for the next frame:
    /// only a divisor with n >= 2 uses it (the vblank lock and the short-hold
    /// payback). Every refresh, an exact cap and an unknown refresh pace
    /// without it.
    pub(crate) fn wants_feedback(&self) -> bool {
        matches!(self.pace, Pace::Divisor { .. })
    }

    /// The divisor paced by presentation feedback, if it is the mode.
    fn feedback_divisor(&self) -> Option<(u32, DivisorRate, &FeedbackClock)> {
        match &self.pace {
            Pace::Divisor {
                n,
                rate,
                clock: DivisorClock::Feedback(clock),
            } => Some((*n, *rate, clock)),
            _ => None,
        }
    }

    fn feedback_clock(&mut self) -> Option<&mut FeedbackClock> {
        match &mut self.pace {
            Pace::Divisor {
                clock: DivisorClock::Feedback(clock),
                ..
            } => Some(clock),
            _ => None,
        }
    }

    /// Whether the lock planned the pending deadline.
    fn planned(&self) -> bool {
        self.feedback_divisor()
            .is_some_and(|(_, _, clock)| clock.planned)
    }

    fn set_planned(&mut self, planned: bool) {
        if let Some(clock) = self.feedback_clock() {
            clock.planned = planned;
        }
    }

    /// When a held frame is released to its native present. Only feedback-driven
    /// divisors can split render start from commit time. The lock, floor and guard
    /// compute the deadline in `next_frame`, less the time the native present takes.
    pub(crate) fn commit_deadline(&self) -> Option<Instant> {
        self.feedback_divisor().map(|_| self.next_frame)
    }

    pub(crate) fn holds_commit(&self) -> bool {
        self.held_commit && self.commit_deadline().is_some()
    }

    /// Records work up to readiness for commit, excluding the hold itself.
    /// Call for a successful present before [`Self::completed`] updates the
    /// previous commit stamp.
    /// Omit the first successful frame and the first after a gap longer than
    /// one second or two nominal intervals, whichever is longer.
    /// Over the last 16 samples, p90 covers ordinary variance. Four times the
    /// median limits the influence of a lone outlier in a short window.
    /// Both bounds include a millisecond of margin.
    pub(crate) fn prepared(&mut self, started: Instant, ready: Instant) {
        let gap = Duration::from_secs(1).max(self.nominal_interval.saturating_mul(2));
        if self
            .last_commit
            .is_none_or(|commit| started.saturating_duration_since(commit) > gap)
        {
            return;
        }

        let work = ready.saturating_duration_since(started);
        self.render_work[self.next_render_sample] = Some(work);
        self.next_render_sample = (self.next_render_sample + 1) % RENDER_WORK_SAMPLES;
        let mut recent = self.render_work;
        recent.sort_unstable();
        let sample_count = recent.iter().flatten().count();
        let samples = &recent[RENDER_WORK_SAMPLES - sample_count..];
        let p90 = samples[sample_count - 1 - sample_count / 10].unwrap_or(work);
        let lower_middle = samples[(sample_count - 1) / 2].unwrap_or(work);
        let upper_middle = samples[sample_count / 2].unwrap_or(work);
        let median = lower_middle + (upper_middle - lower_middle) / 2;
        self.render_estimate = p90
            .min(median.saturating_mul(4))
            .saturating_add(Duration::from_millis(1));
    }

    /// Wake for rendering instead of the commit deadline when the presenter can
    /// wait inside `present`. The native present itself still obeys `next_frame`.
    pub(crate) fn render_start(&self) -> Option<Instant> {
        if !self.held_commit {
            return None;
        }
        let deadline = self.commit_deadline()?;
        let advance = self.render_lead_limit().map_or(Duration::ZERO, |limit| {
            (self.render_estimate + self.gpu_lead).min(limit)
        });
        let start = deadline.checked_sub(advance).unwrap_or(deadline);
        let start = self.retry_deadline.map_or(start, |retry| start.max(retry));
        Some(self.last_commit.map_or(start, |commit| start.max(commit)))
    }

    /// Accounts for the time a held frame's native present blocked after its
    /// release. The commit is only as even as that time, so the wait for the GPU
    /// moves into the hold: the lead grows while presents block, and shrinks
    /// slowly while they do not, since the GPU then may need less.
    fn native_present_blocked(&mut self, block: Duration) {
        self.gpu_lead = if block > MAX_NATIVE_BLOCK {
            let limit = self.render_lead_limit().unwrap_or_default();
            (self.gpu_lead + block / 2).min(limit)
        } else {
            self.gpu_lead.saturating_sub(self.gpu_lead / 64)
        };
    }

    /// Limit the lead to `(n - 1) * P` on the effective clock so rendering
    /// starts after the previous frame's slot. The 100 ms limit bounds how long
    /// a ready frame, its swapchain image and its scene time can be held at low caps.
    fn render_lead_limit(&self) -> Option<Duration> {
        // A deadline can outlive the counter. The lead limit follows current pacing.
        let (n, _, clock) = self.feedback_divisor()?;
        let slot_limit = if clock.lock.has_plan()
            && let Some((n, period)) = self.lock_pacing()
        {
            Duration::from_nanos_u128(period.as_nanos() * u128::from(n - 1))
        } else {
            self.floor_period(clock)? * (n - 1)
        };
        Some(slot_limit.min(Duration::from_millis(100)))
    }

    fn lock_pacing(&self) -> Option<(u64, Duration)> {
        if self.mode_changed {
            // Until set_pacing supplies the new divisor, keep the old one in the guard.
            return None;
        }
        let (n, rate, clock) = self.feedback_divisor()?;
        let period = clock.reported.period.or(self.period)?;
        let n = match rate {
            DivisorRate::Cap(interval) => cap_lock_divisor(interval, period),
            DivisorRate::Fixed { cap_interval } => {
                let n = u64::from(n);
                let fixed = if let Some(mode) = self.period
                    && period_differs(period, mode)
                {
                    // Away from the mode clock, keep the nominal interval of a fixed divisor.
                    fixed_lock_divisor(mode.as_nanos() * u128::from(n), period)
                } else {
                    n
                };
                cap_interval.map_or(fixed, |cap| fixed.max(cap_lock_divisor(cap, period)))
            }
        };
        // A single vblank (or a ratio that rounded to zero) needs no lock.
        (n >= 2).then_some((n, period))
    }

    /// Plans the next pacing deadline on the feedback clock when the lock has a fresh anchor.
    fn plan_locked_frame(&mut self, n: u64, period: Duration, now: Instant) -> bool {
        let now = self.retry_deadline.map_or(now, |retry| now.max(retry));
        let work = self.work.median();
        let Some(clock) = self.feedback_clock() else {
            return false;
        };
        let Some(start) = clock.lock.next(n, period, work, now) else {
            return false;
        };
        clock.planned = true;
        // A plan after a late commit can come too close to it. The time a held
        // frame blocked is part of that interval, so its bound counts from the
        // commit. Other attempts are spaced from start to start.
        let spacing = divisor_commit_spacing(n, period);
        let earliest = if self.holds_commit() {
            self.last_commit
                .map(|commit| self.start_for_commit(commit + spacing))
        } else {
            self.last_start.map(|previous| previous + spacing)
        };
        self.next_frame_before_guard = earliest.map_or(start, |earliest| start.max(earliest));
        self.enforce_commit_guard();
        true
    }

    /// Applies `pacing`. With frame callbacks (Wayland, AppKit, the sim) frames
    /// are spaced by [`Pacing::spacing`] with the present floor: n of a
    /// divisor when n >= 2, ⌊step / P⌋ of a grid when it is 2 or more (no
    /// frame shown for fewer refreshes than the slowest whole step). Without
    /// (X11) a divisor spaces by n periods and a grid has no slack.
    ///
    /// During a retry the backoff still bounds the next attempt. A feedback
    /// divisor reapplies its commit guard, a timer divisor uses the new spacing
    /// after a mode change, a new grid takes the last commit as its initial
    /// target, and plain pacing spaces from the last successful start.
    pub(crate) fn set_pacing(&mut self, pacing: Pacing) {
        let callbacks = self.backend.has_callbacks();
        let mode_changed = std::mem::take(&mut self.mode_changed);
        let held_mode_changed = mode_changed && self.holds_commit();
        let was_feedback_divisor = self.feedback_divisor().is_some();
        let old_rate = (self.interval, self.pace.divisor());
        self.nominal_interval = pacing.nominal();
        let interval = match pacing {
            Pacing::Divisor { n, period, .. } if !callbacks => period * n,
            Pacing::Grid { step, .. } if !callbacks => step,
            _ => pacing.spacing(),
        };
        self.pace = std::mem::replace(&mut self.pace, Pace::Plain).changed_to(pacing, self.backend);
        let is_feedback_divisor = self.feedback_divisor().is_some();
        if was_feedback_divisor != is_feedback_divisor {
            // Only a held frame's work leaves out its rendering.
            self.work = AttemptWork::default();
        }
        let rate_changed = old_rate != (interval, self.pace.divisor());
        // Reapplying unchanged pacing leaves a deadline already planned by the lock intact.
        if rate_changed || !self.planned() {
            self.set_interval(interval);
        }
        if self.retry_deadline.is_some() {
            if mode_changed
                && self.backend == Backend::Callbacks
                && matches!(pacing, Pacing::Divisor { .. })
            {
                self.rebase_retry(interval);
            } else if (rate_changed || mode_changed)
                && (was_feedback_divisor || is_feedback_divisor)
            {
                self.rebase_retry(Duration::ZERO);
            }
            if let Pace::Grid { grid, .. } = &mut self.pace
                && let Some(commit) = self.last_commit
            {
                let target = *grid.target.get_or_insert(commit);
                let deadline = target + grid.step - grid.slack;
                self.set_next_frame(deadline);
                self.next_preparation = self.next_frame;
            } else if let Pacing::Plain(interval) = pacing
                && let Some(start) = self.last_start
            {
                self.set_next_frame(start + interval);
            }
        } else if held_mode_changed && let Some(commit) = self.last_commit {
            // Output events are dispatched after a synchronous held present returns.
            // Start the new cadence at that commit instead of shifting the old plan.
            if let Pace::Grid { grid, .. } = &mut self.pace {
                grid.target = Some(commit);
            }
            let cap = match pacing {
                Pacing::Divisor { rate, .. } => rate.minimum_cap_interval(),
                Pacing::Grid { .. } | Pacing::Plain(_) => None,
            };
            let interval = self.nominal_interval.max(cap.unwrap_or_default());
            self.set_next_frame(self.start_for_commit(commit + interval));
        }
    }

    /// Sets the refresh period of the output mode (`None` while unknown). A new
    /// period drops the one reported by presentation feedback for the old mode.
    pub(crate) fn set_period(&mut self, period: Option<Duration>) {
        let changed = self.period != period;
        if changed {
            self.mode_changed = true;
            if let Pace::Divisor { clock, .. } = &mut self.pace {
                clock.restart();
                if let DivisorClock::Feedback(clock) = clock {
                    clock.reported.period = None;
                }
            }
        }
        self.period = period;
        if changed && self.feedback_divisor().is_some() {
            self.rebase_retry(Duration::ZERO);
        }
        self.enforce_commit_guard();
    }

    /// Drops the plan and anchor when the counter disappears. The deadline
    /// already planned by the lock survives (decision `power/presented-seq-zero-no-counter`).
    #[cfg(target_os = "linux")]
    pub(crate) fn vblank_counter_lost(&mut self) {
        let previous_spacing = self.commit_guard_spacing();
        let Some(clock) = self.feedback_clock() else {
            return;
        };
        clock.reported.counter = false;
        clock.lock = VblankLock::default();
        if self.retry_deadline.is_some() && previous_spacing != self.commit_guard_spacing() {
            self.rebase_retry(Duration::ZERO);
        }
        self.enforce_commit_guard();
    }

    #[cfg(test)]
    pub(crate) fn presented_feedback(
        &mut self,
        refresh: Option<Duration>,
        held: Option<u64>,
        shown: Option<Shown>,
        now: Instant,
    ) {
        self.presented_feedback_batch(refresh, held, shown, FeedbackPeriodChange::Unchanged, now);
    }

    /// Applies the latest presentation feedback and any intermediate period changes.
    /// The lock uses the reported clock, falling back to the mode for variable
    /// refresh. Without a plan, a short hold pays back the missing refreshes.
    /// Only a divisor listens: feedback of its last frames can still come after a
    /// change to a mode that asks for none.
    pub(crate) fn presented_feedback_batch(
        &mut self,
        refresh: Option<Duration>,
        held: Option<u64>,
        shown: Option<Shown>,
        period_change: FeedbackPeriodChange,
        now: Instant,
    ) {
        let previous_spacing = self.commit_guard_spacing();
        let mode_period = self.period;
        let Some(clock) = self.feedback_clock() else {
            return;
        };
        let previous_period = clock.reported.period.or(mode_period);
        clock.reported = ReportedClock {
            period: refresh.filter(|refresh| !refresh.is_zero()),
            counter: shown.is_some(),
        };
        let period_changed = previous_period != clock.reported.period.or(mode_period)
            || match period_change {
                FeedbackPeriodChange::Unchanged => false,
                FeedbackPeriodChange::CompareToMode(period) => mode_period != Some(period),
                FeedbackPeriodChange::Changed => true,
            };
        let had_plan = clock.lock.has_plan();
        if self.retry_deadline.is_some()
            && (period_changed || previous_spacing != self.commit_guard_spacing())
        {
            self.rebase_retry(Duration::ZERO);
        }
        let locked = self.lock_pacing();
        if let Some(clock) = self.feedback_clock() {
            match (locked, shown) {
                (Some((_, period)), Some(shown)) => {
                    clock
                        .lock
                        .presented(shown.frame, shown.vblank, shown.seq, period);
                }
                (Some(_), None) => {}
                (None, _) => clock.lock = VblankLock::default(),
            }
        }
        if let Some((n, period)) = locked
            && self.plan_locked_frame(n, period, now)
        {
            return;
        }
        if had_plan || shown.is_some() || period_changed {
            // Only an unchanged clock can keep a deadline after counter loss.
            self.set_planned(false);
        }
        if let Some((n, _, clock)) = self.feedback_divisor()
            && let Some(held) = held.filter(|&held| held < u64::from(n))
            && let Some(period) = self.floor_period(clock)
        {
            let missing = u32::try_from(u64::from(n) - held).expect("below a u32 divisor");
            self.set_next_frame(self.next_frame_before_guard + period * missing);
            self.callback_due = self.callback_due.map(|due| due + period * missing);
        } else {
            self.enforce_commit_guard();
        }
    }

    /// When the frame callback for the last presented frame is to be requested.
    ///
    /// The compositor sends a requested callback at its next frame and only
    /// to a surface that asked, so a callback requested right after a present
    /// arrives about one refresh later. With a deadline of a refresh or more it
    /// would be stale by the deadline and the frame would go out on the bare
    /// timer, with the timer's phase. Requesting it at the `n - 1/2`-period
    /// deadline instead lands the present on a callback; while niri still has a
    /// frame in flight that callback is phased with the refresh, which keeps
    /// divisor 2 even (decision `power/frame-callback-at-deadline`). On an idle output niri answers 1-2 ms
    /// after the request; there the floor keeps n (decision `power/cap-divisor-upper-bound-floor`).
    /// An exact cap requests at its grid deadline `target - P/2` (decision
    /// `power/cap-exact-average`). A timer-only divisor requests with the
    /// present: the absolute deadline paces the next frame, and the callback
    /// grants permission (decision `power/divisor-vblank-lock`). A deadline
    /// shorter than a refresh or an unknown refresh also requests at once.
    #[allow(
        dead_code,
        reason = "AppKit and the sim ask at the deadline; Wayland sends the request with the buffer commit"
    )]
    pub(crate) fn callback_due(&self) -> Option<Instant> {
        self.callback_due
    }

    /// Takes a due callback request: true once, when it is due at `now`.
    #[allow(
        dead_code,
        reason = "AppKit and the sim ask at the deadline; Wayland sends the request with the buffer commit"
    )]
    pub(crate) fn take_callback_request(&mut self, now: Instant) -> bool {
        let due = self.callback_due.is_some_and(|due| now >= due);
        if due {
            self.callback_due = None;
        }
        due
    }

    /// On an unchanged mode, a counter keeps the reported clock even after the
    /// anchor goes stale. Otherwise the longer known period gives the conservative floor.
    fn floor_period(&self, clock: &FeedbackClock) -> Option<Duration> {
        let reported = clock.reported.period;
        if clock.reported.counter && !self.mode_changed {
            reported.or(self.period)
        } else {
            reported.max(self.period)
        }
    }

    fn set_next_frame(&mut self, deadline: Instant) {
        self.set_planned(false);
        self.next_frame_before_guard = deadline;
        self.enforce_commit_guard();
    }

    /// When to start an attempt (or release a held native present) so that it
    /// commits at `commit`. A native present can block until the GPU has finished
    /// the frame. Spacing measured from the last commit must not add that time
    /// to every frame. The least recent work keeps the commit at or after
    /// `commit` unless a frame is faster than all of those. A divisor without a
    /// hold keeps the strict bound: its attempt never starts before `commit`.
    fn start_for_commit(&self, commit: Instant) -> Instant {
        if self.holds_commit() || matches!(self.pace, Pace::Grid { .. }) {
            commit.checked_sub(self.work.least()).unwrap_or(commit)
        } else {
            commit
        }
    }

    fn commit_guard_spacing(&self) -> Option<Duration> {
        let (n, _, clock) = self.feedback_divisor()?;
        // A retry clears the plan, but the counter can still identify the clock.
        let (n, period) = if clock.reported.counter
            && let Some(pacing) = self.lock_pacing()
        {
            pacing
        } else {
            (u64::from(n), self.floor_period(clock)?)
        };
        Some(divisor_commit_spacing(n, period))
    }

    /// Replace the old retry delay using the current spacing and commit guard.
    fn rebase_retry(&mut self, spacing: Duration) {
        if let Some(backoff) = self.retry_backoff {
            // Backoff already includes the first 16 ms after the skipped attempt.
            let deadline = backoff + spacing.saturating_sub(MIN_RETRY_BACKOFF);
            self.retry_deadline = Some(backoff);
            self.set_next_frame(deadline);
            self.retry_deadline = Some(self.next_frame);
            self.next_preparation = self.next_frame;
        }
    }

    /// On Wayland with `wp_presentation`, a divisor `n >= 2` keeps a pending
    /// deadline at least `n - 1/2` effective periods after the last commit
    /// (using the present return as a proxy for ordinary presents) whenever
    /// the deadline was computed outside the vblank lock. A reported counter
    /// lets the guard use the lock's divisor and clock even without a plan.
    /// With a counter and a fresh anchor, the lock plans against vblanks and
    /// spaces attempts or held commits using its own divisor and clock.
    ///
    /// A deadline already planned by the lock keeps its time when the counter
    /// is lost, preserving the locked cadence as the counter comes and goes.
    /// A pacing change or failed attempt ends that exemption.
    ///
    /// The timer-only divisor on AppKit, the sim, and Wayland without
    /// `wp_presentation` keeps the absolute timer and has no guard.
    fn enforce_commit_guard(&mut self) {
        let deadline = self.next_frame_before_guard;
        self.next_frame = self
            .retry_deadline
            .map_or(deadline, |retry| deadline.max(retry));
        if !self.planned()
            && let Some(commit) = self.last_commit
            && let Some(spacing) = self.commit_guard_spacing()
        {
            // A legacy attempt commits after it starts. A held attempt can
            // start earlier, but the presenter must wait for this deadline.
            self.next_frame = self.next_frame.max(self.start_for_commit(commit + spacing));
        }
    }

    /// Replaces the minimum spacing. A shorter spacing applies to the pending
    /// deadline too (anchored at the last start or held commit), so lifting a
    /// cap allows the next frame at once instead of waiting out the old interval.
    /// A longer one applies from the next submission. Setting the interval
    /// clears the lock plan and reapplies the commit guard when eligible.
    pub(crate) fn set_interval(&mut self, interval: Duration) {
        if let Some(earlier) = self.interval.checked_sub(interval)
            && let Some(next) = self.next_frame_before_guard.checked_sub(earlier)
        {
            self.next_frame_before_guard = next;
            let preparation = self.next_preparation.min(next);
            self.next_preparation = self
                .retry_deadline
                .map_or(preparation, |retry| preparation.max(retry));
            self.callback_due = self.callback_due.map(|due| due.min(next));
        }
        self.interval = interval;
        if let Some(clock) = self.feedback_clock() {
            clock.lock.clear_plan();
            clock.planned = false;
        }
        self.enforce_commit_guard();
    }

    pub(crate) fn ready(&self, now: Instant) -> bool {
        self.permission && now >= self.attempt_deadline()
    }

    pub(crate) fn submitted(&mut self, now: Instant) {
        self.pending_poll = None;
        self.permission = false;
        let deadline = match &mut self.pace {
            Pace::Grid { grid, .. } => grid.advance(now),
            Pace::Plain | Pace::Divisor { .. } => now + self.interval,
        };
        self.set_next_frame(deadline);
        self.next_preparation = now;
    }

    /// Charges an attempt. For a presented frame, `started` is the attempt's
    /// start, or the release of a held frame to its native present, and
    /// `completed` is the native commit or the return that bounds it.
    pub(crate) fn completed(
        &mut self,
        started: Instant,
        completed: Instant,
        outcome: PresentOutcome,
    ) -> bool {
        match outcome {
            PresentOutcome::Presented => {
                self.retry_deadline = None;
                self.retry_backoff = None;
                self.submitted(started);
                let deadline = self.next_frame_before_guard;
                // The first present also builds the swapchain.
                if self.holds_commit() && self.last_commit.is_some() {
                    self.native_present_blocked(completed.saturating_duration_since(started));
                }
                self.last_start = Some(started);
                self.last_commit = Some(completed);
                self.work
                    .record(completed.saturating_duration_since(started));
                let frame = self.frames;
                self.frames += 1;
                let locked = self.lock_pacing();
                let held = self.holds_commit();
                if let Some(clock) = self.feedback_clock() {
                    clock.lock.committed(frame, completed);
                    if let Some((_, period)) = locked
                        && held
                    {
                        // A held frame commits on time unless the GPU was late. The
                        // next one must not be planned for the vblank it missed.
                        clock.lock.void_missed_plan(period);
                    }
                }
                if let Some((n, period)) = locked
                    && self.plan_locked_frame(n, period, completed)
                {
                    self.callback_due = Some(completed);
                    return true;
                }
                let mode_period = self.period;
                let floor = match &mut self.pace {
                    Pace::Plain => None,
                    Pace::Grid { floor, .. } => *floor,
                    Pace::Divisor {
                        n,
                        clock: DivisorClock::Timer { target },
                        ..
                    } => {
                        if let Some(period) = mode_period {
                            let next = advance_divisor_target(
                                target.unwrap_or(started),
                                started,
                                completed,
                                period,
                                *n,
                            );
                            *target = Some(next);
                            self.set_next_frame(next);
                            self.callback_due = Some(completed);
                            return true;
                        }
                        None
                    }
                    Pace::Divisor { .. } => self
                        .feedback_divisor()
                        .and_then(|(n, _, clock)| Some(self.floor_period(clock)? * n)),
                };
                if let Some(floor) = floor {
                    let floor = self.start_for_commit(completed + floor);
                    self.set_next_frame(deadline.max(floor));
                } else {
                    self.enforce_commit_guard();
                }
                // An exact cap always asks at its `target - P/2` deadline.
                let defer = matches!(self.pace, Pace::Grid { .. })
                    || self.period.is_some_and(|period| self.interval >= period);
                self.callback_due = Some(if defer {
                    deadline.max(completed)
                } else {
                    completed
                });
                true
            }
            PresentOutcome::Pending => {
                // Receipt polling is not a failed acquire or a new compositor
                // permission. A registered durable receipt owner needs only the
                // bounded health fallback; ordinary/default presenters retain 4ms.
                self.pending_poll = Some(
                    completed
                        + Duration::from_millis(if self.durable_receipt_wake { 100 } else { 4 }),
                );
                false
            }
            PresentOutcome::Skipped | PresentOutcome::SurfaceLost => {
                self.pending_poll = None;
                self.permission = true;
                if let Some(clock) = self.feedback_clock() {
                    clock.lock.clear_plan();
                }
                self.retry_backoff = Some(completed + MIN_RETRY_BACKOFF);
                self.set_next_frame(completed + self.interval.max(MIN_RETRY_BACKOFF));
                self.retry_deadline = Some(self.next_frame);
                self.next_preparation = self.next_frame;
                false
            }
        }
    }

    pub(crate) fn receipt_ready(&mut self, now: Instant) {
        // A native receipt can make only an already-pending poll due. Neither
        // compositor permission nor the actual native cap is granted here.
        if self.pending_poll.is_some() {
            self.pending_poll = Some(now);
        }
    }

    /// The presenter configured its surface: the images are new, and the first
    /// present of new images waits for no earlier frame. The old native receipt is
    /// drained; the frame cap stays.
    pub(crate) fn surface_configured(&mut self) {
        self.pending_poll = None;
        self.permission = true;
    }

    fn attempt_deadline(&self) -> Instant {
        self.pending_poll
            .or_else(|| self.render_start())
            .unwrap_or(if self.early_preparation {
                self.next_preparation
            } else {
                self.next_frame
            })
    }

    pub(crate) fn wait(&self, now: Instant, remaining: Duration) -> Duration {
        if self.permission {
            remaining.min(self.attempt_deadline().saturating_duration_since(now))
        } else {
            remaining
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Start-to-start spacing with frame callbacks and no host cap.
    fn frame_interval(max_fps: u32, mode: FpsMode, refresh_mhz: Option<u32>) -> Duration {
        pacing(max_fps, mode, refresh_mhz, None).spacing()
    }

    fn nominal_interval(max_fps: u32, mode: FpsMode, refresh_mhz: Option<u32>) -> Duration {
        pacing(max_fps, mode, refresh_mhz, None).nominal()
    }

    /// Whole refreshes the present floor keeps between commits.
    fn floor_refreshes(schedule: &Schedule) -> Option<u32> {
        match schedule.pace {
            Pace::Plain => None,
            Pace::Divisor { n, .. } => Some(n),
            Pace::Grid { floor, .. } => floor.map(|floor| {
                let period = schedule.period.expect("a grid knows the refresh");
                u32::try_from(floor.as_nanos() / period.as_nanos()).unwrap()
            }),
        }
    }

    fn has_plan(schedule: &Schedule) -> bool {
        schedule
            .feedback_divisor()
            .is_some_and(|(_, _, clock)| clock.lock.has_plan())
    }

    /// The feedback divisor's reported period and the one its floor counts in.
    fn clock_periods(schedule: &Schedule) -> (Option<Duration>, Option<Duration>) {
        let (_, _, clock) = schedule.feedback_divisor().expect("a feedback divisor");
        (clock.reported.period, schedule.floor_period(clock))
    }

    /// The present floor [`Schedule::set_pacing`] applies with frame callbacks.
    fn floor_divisor(max_fps: u32, mode: FpsMode, refresh_mhz: Option<u32>) -> Option<u32> {
        let mut schedule = Schedule::new(Instant::now(), max_fps, Backend::Feedback);
        schedule.set_period(refresh_period(refresh_mhz));
        schedule.set_pacing(pacing(max_fps, mode, refresh_mhz, None));
        floor_refreshes(&schedule)
    }

    /// Vblank indices that present within one second of jittered callbacks:
    /// one callback per period, offset by a deterministic +-20% of a period,
    /// presenting on the first callback at or after the deadline, anchored there.
    fn presented_vblanks(refresh_hz: f64, interval: Duration) -> Vec<usize> {
        let period = 1.0 / refresh_hz;
        let mut seed = 0x2545_f491_u32;
        let mut next = f64::MIN;
        let mut presented = Vec::new();
        for vblank in 0..(refresh_hz as usize) {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let jitter = (f64::from(seed >> 8) / f64::from(1_u32 << 24) - 0.5) * 0.4 * period;
            let at = vblank as f64 * period + jitter;
            if at >= next {
                presented.push(vblank);
                next = at + interval.as_secs_f64();
            }
        }
        presented
    }

    /// Presents at `interval` on `refresh_mhz` and checks the count and that
    /// every gap is exactly `every` refreshes.
    fn assert_even(refresh_mhz: u32, interval: Duration, expected: usize, every: usize) {
        let hz = f64::from(refresh_mhz) / 1000.0;
        let presented = presented_vblanks(hz, interval);
        assert_eq!(presented.len(), expected, "{refresh_mhz} mHz, {interval:?}");
        assert!(
            presented.windows(2).all(|pair| pair[1] - pair[0] == every),
            "{refresh_mhz} mHz, {interval:?}: uneven {presented:?}"
        );
    }

    #[test]
    fn refresh_divisor_presents_every_nth_refresh() {
        // `presented_vblanks` covers the whole callbacks of one second:
        // 143.912 Hz and 59.94 Hz give 143 and 59 of them.
        for (refresh_mhz, divisor, expected) in [
            (144_001, 1, 144),
            (143_912, 1, 143),
            (144_001, 2, 72),
            (59_940, 1, 59),
            (240_000, 2, 120),
            (144_000, 3, 48),
            (165_000, 3, 55),
            (60_000, 8, 8),
        ] {
            let mode = FpsMode::RefreshDivisor(RefreshDivisor::new(divisor).unwrap());
            // `max_fps` plays no part once the divisor is set.
            for max_fps in [1, 60, 240] {
                let interval = frame_interval(max_fps, mode, Some(refresh_mhz));
                assert_even(refresh_mhz, interval, expected, divisor as usize);
                let period = Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz));
                assert_eq!(
                    nominal_interval(max_fps, mode, Some(refresh_mhz)),
                    period * divisor
                );
            }
        }
    }

    #[test]
    fn floor_holds_n_periods_from_the_present_return() {
        let now = Instant::now();
        let period = refresh_period(Some(120_000)).unwrap();
        let three = FpsMode::RefreshDivisor(RefreshDivisor::new(3).unwrap());
        for (max_fps, mode, floor) in [
            (
                60,
                FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap()),
                None,
            ),
            (120, FpsMode::Cap, None),
            (60, FpsMode::Cap, Some(2)),
            (40, FpsMode::Cap, Some(3)),
            // An exact cap of 2.4 refreshes: no frame under two.
            (50, FpsMode::Cap, Some(2)),
            (100, FpsMode::Cap, None),
            (60, three, Some(3)),
        ] {
            assert_eq!(floor_divisor(max_fps, mode, Some(120_000)), floor);
            assert_eq!(
                floor_divisor(max_fps, mode, None),
                None,
                "no refresh, no floor"
            );
        }
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(60, three, Some(120_000), None));
        // 2 ms of work before the present returned: the floor counts from the return.
        let done = now + Duration::from_millis(2);
        assert!(schedule.completed(now, done, PresentOutcome::Presented));
        assert_eq!(schedule.next_frame, done + period * 3);
        // The longer reported period wins. A frame held for only two refreshes
        // delays the next one by the missing refresh.
        let reported = Duration::from_nanos(8_333_400);
        schedule.presented_feedback(Some(reported), Some(3), None, done);
        assert_eq!(schedule.next_frame, done + period * 3, "held n: no change");
        schedule.presented_feedback(Some(reported), Some(2), None, done);
        assert_eq!(schedule.next_frame, done + period * 3 + reported);
        assert!(schedule.completed(done, done, PresentOutcome::Presented));
        assert_eq!(schedule.next_frame, done + reported * 3);
        // A new output mode drops the reported period.
        schedule.set_period(refresh_period(Some(60_000)));
        assert!(schedule.completed(done, done, PresentOutcome::Presented));
        assert_eq!(
            schedule.next_frame,
            done + refresh_period(Some(60_000)).unwrap() * 3
        );
        // No floor: the plain (n - 1/2)-period spacing from the start.
        schedule.set_pacing(Pacing::Plain(frame_interval(60, three, Some(120_000))));
        assert!(schedule.completed(now, done, PresentOutcome::Presented));
        assert_eq!(
            schedule.next_frame,
            now + frame_interval(60, three, Some(120_000))
        );
    }

    fn cap_on_120_hz(now: Instant, cap: u32) -> (Schedule, Duration) {
        let mut schedule = Schedule::new(now, cap, Backend::Feedback);
        let period = refresh_period(Some(120_000)).unwrap();
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(cap, FpsMode::Cap, Some(120_000), None));
        (schedule, period)
    }

    fn cap_30_on_120_hz(now: Instant) -> (Schedule, Duration) {
        cap_on_120_hz(now, 30)
    }

    #[test]
    fn commit_deadline_requires_a_feedback_divisor() {
        let now = Instant::now();
        let mode = Some(120_000);
        let (feedback_divisor, _) = cap_30_on_120_hz(now);
        // The shorter divisor spacing already moved the pending deadline.
        assert_eq!(
            feedback_divisor.commit_deadline(),
            Some(feedback_divisor.next_frame)
        );
        assert_eq!(
            feedback_divisor.render_start(),
            None,
            "presenter has not opted in"
        );

        let mut timer_divisor = Schedule::new(now, 30, Backend::Callbacks);
        timer_divisor.set_period(refresh_period(mode));
        timer_divisor.set_pacing(pacing(30, FpsMode::Cap, mode, None));
        assert_eq!(timer_divisor.commit_deadline(), None);

        for (cap, refresh, backend) in [
            (50, mode, Backend::Feedback), // Exact cap grid, with a floor of two refreshes.
            (120, mode, Backend::Feedback), // Every refresh.
            (30, None, Backend::Feedback), // Plain spacing.
            (30, mode, Backend::Timer),    // X11-style divisor without callbacks.
        ] {
            let mut schedule = Schedule::new(now, cap, backend);
            schedule.set_period(refresh_period(refresh));
            schedule.set_pacing(pacing(cap, FpsMode::Cap, refresh, None));
            schedule.held_commit = true;
            assert_eq!(schedule.commit_deadline(), None);
            assert_eq!(schedule.render_start(), None);
        }
    }

    #[test]
    fn held_render_estimate_uses_recent_percentile_and_survives_pacing_changes() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        schedule.held_commit = true;
        assert_eq!(
            schedule.render_start(),
            Some(schedule.next_frame),
            "no samples yet"
        );
        assert!(schedule.completed(now, now, PresentOutcome::Presented));

        for millis in [90, 12, 13, 14, 15, 16, 17, 18, 19, 8, 9, 10, 11, 12, 13, 14] {
            schedule.prepared(now, now + Duration::from_millis(millis));
        }
        let deadline = now + period * 4;
        assert_eq!(schedule.commit_deadline(), Some(deadline));
        assert_eq!(
            schedule.render_start(),
            Some(deadline - Duration::from_millis(20))
        );

        schedule.prepared(now, now + Duration::from_millis(10)); // Replaces the 90 ms outlier.
        assert_eq!(
            schedule.render_start(),
            Some(deadline - Duration::from_millis(19))
        );

        let divisor_two = pacing(60, FpsMode::Cap, Some(120_000), None);
        schedule.set_pacing(divisor_two);
        let deadline = schedule.commit_deadline().unwrap();
        assert_eq!(schedule.render_start(), Some(deadline - period));

        let grid = pacing(50, FpsMode::Cap, Some(120_000), None);
        schedule.set_pacing(grid);
        assert_eq!(schedule.render_start(), None);
        schedule.set_pacing(pacing(30, FpsMode::Cap, Some(120_000), None));
        let deadline = schedule.commit_deadline().unwrap();
        assert_eq!(
            schedule.render_start(),
            Some(deadline - Duration::from_millis(19))
        );
    }

    #[test]
    fn held_render_lead_uses_the_effective_lock_or_floor_period() {
        let now = Instant::now();
        let (mut schedule, _) = cap_30_on_120_hz(now);
        schedule.held_commit = true;
        assert!(schedule.completed(now, now, PresentOutcome::Presented));
        schedule.prepared(now, now + Duration::from_millis(60));

        let slower = refresh_period(Some(72_000)).unwrap();
        schedule.presented_feedback(Some(slower), None, None, now + slower);
        let deadline = schedule.commit_deadline().unwrap();
        assert_eq!(schedule.render_start(), Some(deadline - slower * 3));

        let faster = refresh_period(Some(144_000)).unwrap();
        let vblank = now + faster;
        schedule.presented_feedback(
            Some(faster),
            None,
            Some(Shown {
                frame: 0,
                vblank,
                seq: 1,
            }),
            vblank + Duration::from_millis(1),
        );
        assert!(has_plan(&schedule));
        let deadline = schedule.commit_deadline().unwrap();
        assert_eq!(
            schedule.render_start(),
            Some(deadline - faster * 4),
            "rounded-up divisor of five"
        );
    }

    #[test]
    fn held_render_wake_obeys_completion_retry_and_permission() {
        let first_commit = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(first_commit);
        schedule.held_commit = true;
        assert!(schedule.completed(first_commit, first_commit, PresentOutcome::Presented));
        let now = first_commit + period * 8;
        schedule.prepared(now - Duration::from_millis(30), now);
        // The native present blocks for two periods after its release.
        let committed = now + period * 2;
        assert!(schedule.completed(now, committed, PresentOutcome::Presented));
        // The floor counts from the commit. The lead is limited to three periods.
        assert_eq!(schedule.commit_deadline(), Some(committed + period * 4));
        let render_at = committed + period;
        assert_eq!(schedule.render_start(), Some(render_at));

        let remaining = Duration::from_secs(10);
        assert!(!schedule.ready(render_at));
        assert_eq!(schedule.wait(now, remaining), remaining);
        schedule.permission = true;
        assert!(!schedule.ready(render_at - Duration::from_nanos(1)));
        assert!(schedule.ready(render_at));
        assert_eq!(schedule.wait(now, remaining), render_at - now);

        let skipped = render_at + Duration::from_millis(1);
        assert!(!schedule.completed(render_at, skipped, PresentOutcome::Skipped));
        let retry = schedule.retry_deadline.unwrap();
        assert_eq!(schedule.render_start(), Some(retry));
        assert!(!schedule.ready(retry - Duration::from_nanos(1)));
        assert!(schedule.ready(retry));
        assert_eq!(schedule.wait(skipped, remaining), retry - skipped);
    }

    /// Fills the work window with frames whose native present blocks for `block`.
    /// Returns the last commit.
    fn present_blocking_frames(schedule: &mut Schedule, block: Duration) -> Instant {
        let mut commit = schedule.next_frame;
        for _ in 0..8 {
            let release = schedule.commit_deadline().unwrap();
            commit = release + block;
            assert!(schedule.completed(release, commit, PresentOutcome::Presented));
        }
        commit
    }

    #[test]
    fn held_render_waits_for_the_return_of_a_long_native_present() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        schedule.held_commit = true;
        let block = Duration::from_millis(12);
        let last = present_blocking_frames(&mut schedule, block);
        // Rendering uses the whole lead of three periods.
        let release = schedule.commit_deadline().unwrap();
        assert_eq!(release, last + period * 4 - block);
        schedule.prepared(release - Duration::from_millis(30), release);
        // The release less that lead falls before the previous present returned.
        assert!(release - period * 3 < last);
        assert_eq!(schedule.render_start(), Some(last));
        schedule.permission = true;
        assert!(!schedule.ready(last - Duration::from_nanos(1)));
        assert!(schedule.ready(last));
    }

    #[test]
    fn locked_plan_counts_a_blocked_commit_when_the_latch_grows() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        schedule.held_commit = true;
        let present = |schedule: &mut Schedule, block: u64| {
            let release = schedule.commit_deadline().unwrap();
            let commit = release + Duration::from_millis(block);
            assert!(schedule.completed(release, commit, PresentOutcome::Presented));
            commit
        };
        let first = present(&mut schedule, 1);
        let vblank = first + Duration::from_millis(2);
        let feedback = |schedule: &mut Schedule, frame: u64, refresh: u32| {
            let vblank = vblank + period * refresh;
            let shown = Shown {
                frame,
                vblank,
                seq: 1 + u64::from(refresh),
            };
            schedule.presented_feedback(Some(period), None, Some(shown), vblank);
        };
        feedback(&mut schedule, 0, 0);
        for frame in 1..8 {
            present(&mut schedule, 1);
            feedback(&mut schedule, u64::from(frame), frame * 4);
        }
        // Frame 8 misses its vblank, but its feedback arrives after frame 9 is
        // out. Frame 9 blocks for 4 ms more than the others, still on time.
        present(&mut schedule, 1);
        let last = present(&mut schedule, 5);
        feedback(&mut schedule, 8, 33);
        let commit = schedule.commit_deadline().unwrap() + Duration::from_millis(1);
        assert!(
            commit - last >= period * 4 - period / 2,
            "commit interval {:?}",
            commit - last
        );
    }

    /// The present floor of an exact cap must not come after the grid deadline of
    /// the next frame, or every frame wakes once more and the rate falls.
    #[test]
    fn an_exact_cap_floor_allows_for_the_work() {
        let now = Instant::now();
        let period = refresh_period(Some(144_000)).unwrap();
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(60, FpsMode::Cap, Some(144_000), None));
        let step = Duration::from_secs_f64(1.0 / 60.0);
        for frame in 0..30 {
            let start = schedule.next_frame;
            let commit = start + Duration::from_millis(8);
            assert!(schedule.completed(start, commit, PresentOutcome::Presented));
            // The work window is full, and the grid caught up with its phase.
            if frame >= 20 {
                assert_eq!(schedule.next_frame - start, step, "frame {frame}");
            }
        }
    }

    #[test]
    fn held_mode_change_keeps_the_native_block_out_of_the_new_interval() {
        let now = Instant::now();
        let (mut schedule, _) = cap_30_on_120_hz(now);
        schedule.held_commit = true;
        let block = Duration::from_millis(5);
        let last = present_blocking_frames(&mut schedule, block);
        let period = refresh_period(Some(180_000)).unwrap();
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(30, FpsMode::Cap, Some(180_000), None));
        assert_eq!(
            schedule.commit_deadline().unwrap() + block,
            last + period * 6
        );
    }

    fn present_held_frame(schedule: &mut Schedule, started: Instant, work: Duration) -> Instant {
        let ready = started + work;
        let commit = schedule.commit_deadline().unwrap().max(ready);
        schedule.prepared(started, ready);
        assert!(schedule.completed(commit, commit, PresentOutcome::Presented));
        commit
    }

    fn render_lead(schedule: &Schedule) -> Duration {
        schedule.commit_deadline().unwrap() - schedule.render_start().unwrap()
    }

    #[test]
    fn held_render_estimate_omits_a_two_second_first_frame_at_cap_one() {
        let now = Instant::now();
        let (mut schedule, period) = cap_on_120_hz(now, 1);
        schedule.held_commit = true;
        let commit = present_held_frame(&mut schedule, now, Duration::from_secs(2));
        assert_eq!(render_lead(&schedule), Duration::ZERO);

        // A gap of exactly two nominal intervals still counts at cap one.
        let started = commit + period * 240;
        present_held_frame(&mut schedule, started, Duration::from_millis(10));
        assert_eq!(render_lead(&schedule), Duration::from_millis(11));
    }

    #[test]
    fn held_render_estimate_limits_an_outlier_in_a_short_window() {
        let now = Instant::now();
        let (mut schedule, _) = cap_on_120_hz(now, 1);
        schedule.held_commit = true;
        present_held_frame(&mut schedule, now, Duration::from_millis(10));
        for work in [10, 10, 10, 2_000] {
            let started = schedule.render_start().unwrap();
            present_held_frame(&mut schedule, started, Duration::from_millis(work));
        }
        assert_eq!(render_lead(&schedule), Duration::from_millis(41));
    }

    #[test]
    fn held_render_lead_is_at_most_one_hundred_millis_at_low_caps() {
        let now = Instant::now();
        let (mut schedule, _) = cap_on_120_hz(now, 1);
        schedule.held_commit = true;
        present_held_frame(&mut schedule, now, Duration::from_millis(300));
        for _ in 0..3 {
            let started = schedule.render_start().unwrap();
            present_held_frame(&mut schedule, started, Duration::from_millis(300));
        }
        assert_eq!(render_lead(&schedule), Duration::from_millis(100));
    }

    #[test]
    fn held_render_estimate_resumes_sampling_on_the_second_frame_after_a_gap() {
        let now = Instant::now();
        let (mut schedule, _) = cap_30_on_120_hz(now);
        schedule.held_commit = true;
        present_held_frame(&mut schedule, now, Duration::from_millis(10));
        let started = schedule.render_start().unwrap();
        let commit = present_held_frame(&mut schedule, started, Duration::from_millis(10));
        assert_eq!(render_lead(&schedule), Duration::from_millis(11));

        let resumed = commit + Duration::from_millis(1_500);
        present_held_frame(&mut schedule, resumed, Duration::from_millis(100));
        assert_eq!(render_lead(&schedule), Duration::from_millis(11));

        let started = schedule.render_start().unwrap();
        present_held_frame(&mut schedule, started, Duration::from_millis(15));
        assert_eq!(render_lead(&schedule), Duration::from_millis(16));
    }

    fn first_locked_frame(schedule: &mut Schedule, now: Instant, period: Duration) -> Instant {
        let completed = now + Duration::from_millis(10);
        assert!(schedule.completed(now, completed, PresentOutcome::Presented));
        let vblank = now + period * 2;
        schedule.presented_feedback(
            Some(period),
            None,
            Some(Shown {
                frame: 0,
                vblank,
                seq: 2,
            }),
            vblank + Duration::from_millis(1),
        );
        assert!(has_plan(schedule));
        completed
    }

    #[test]
    fn late_feedback_preserves_the_retry_deadline_after_a_skipped_attempt() {
        // Frame 2 skips before the feedback for frame 1 arrives.
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        first_locked_frame(&mut schedule, now, period);

        schedule.permission = true;
        let started = schedule.next_frame;
        assert!(schedule.ready(started), "frame 1 has callback permission");
        let last_commit = started + Duration::from_millis(10);
        assert!(schedule.completed(started, last_commit, PresentOutcome::Presented));

        schedule.permission = true;
        let started = schedule.next_frame;
        assert!(schedule.ready(started), "frame 2 has callback permission");
        let skipped_at = started + Duration::from_micros(100);
        assert!(!schedule.completed(started, skipped_at, PresentOutcome::Skipped));
        let earliest_retry = schedule
            .next_frame
            .max(last_commit + (period * 4 - period / 2));

        // Feedback at 66.93 ms is only 1.1 ms past the 65.83 ms lock start.
        // That is within half a period, while the skip backs off until 95.10 ms.
        schedule.presented_feedback(
            Some(period),
            Some(4),
            Some(Shown {
                frame: 1,
                vblank: now + period * 6,
                seq: 6,
            }),
            skipped_at + Duration::from_millis(1),
        );
        assert!(
            schedule.ready(schedule.next_frame),
            "the retry keeps callback permission"
        );
        assert!(
            !schedule.ready(earliest_retry - Duration::from_nanos(1)),
            "late feedback allowed a retry at {:?}, before {:?}",
            schedule.next_frame - now,
            earliest_retry - now,
        );
    }

    #[test]
    fn stale_counter_anchor_uses_the_reported_period_after_a_pause() {
        for refresh_mhz in [119_900, 120_100] {
            let now = Instant::now();
            let (mut schedule, mode) = cap_30_on_120_hz(now);
            let reported = refresh_period(Some(refresh_mhz)).unwrap();
            first_locked_frame(&mut schedule, now, reported);

            let resumed = now + Duration::from_secs(2);
            assert!(!schedule.ready(resumed));
            schedule.permission = true;
            assert!(schedule.ready(resumed));
            let completed = resumed + Duration::from_millis(10);
            assert!(schedule.completed(resumed, completed, PresentOutcome::Presented));
            assert!(!has_plan(&schedule));
            let deadline = completed + reported * 4;
            assert_eq!(schedule.next_frame, deadline, "{refresh_mhz} mHz");

            // Shorten the spacing so the guard sets the deadline by itself.
            schedule.set_interval(mode);
            assert_eq!(
                schedule.next_frame,
                deadline - reported / 2,
                "{refresh_mhz} mHz"
            );

            schedule.presented_feedback(Some(reported), None, None, completed + reported);
            let period = mode.max(reported);
            assert_eq!(
                schedule.next_frame,
                completed + period * 4 - period / 2,
                "{refresh_mhz} mHz without a counter"
            );
        }
    }

    #[test]
    fn no_counter_uses_the_longer_period_after_a_pause() {
        for refresh_mhz in [119_900, 120_100] {
            let now = Instant::now();
            let (mut schedule, mode) = cap_30_on_120_hz(now);
            let reported = refresh_period(Some(refresh_mhz)).unwrap();
            let completed = now + Duration::from_millis(10);
            assert!(schedule.completed(now, completed, PresentOutcome::Presented));
            schedule.presented_feedback(Some(reported), None, None, now + reported * 2);

            let resumed = now + Duration::from_secs(2);
            assert!(!schedule.ready(resumed));
            schedule.permission = true;
            assert!(schedule.ready(resumed));
            let completed = resumed + Duration::from_millis(10);
            assert!(schedule.completed(resumed, completed, PresentOutcome::Presented));
            let period = mode.max(reported);
            let deadline = completed + period * 4;
            assert_eq!(schedule.next_frame, deadline, "{refresh_mhz} mHz");

            schedule.set_interval(mode);
            assert_eq!(
                schedule.next_frame,
                deadline - period / 2,
                "{refresh_mhz} mHz"
            );
        }
    }

    #[test]
    fn unknown_refresh_clears_the_reported_period() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        let reported = Duration::from_millis(10);
        for unknown in [None, Some(Duration::ZERO)] {
            schedule.presented_feedback(Some(reported), None, None, now);
            assert_eq!(clock_periods(&schedule).1, Some(reported));
            schedule.presented_feedback(unknown, None, None, now);
            assert_eq!(clock_periods(&schedule), (None, Some(period)));
        }
        assert!(schedule.completed(now, now, PresentOutcome::Presented));
        assert_eq!(schedule.next_frame, now + period * 4);
    }

    #[test]
    fn shortening_the_interval_cannot_bypass_the_commit_guard() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        let completed = now + Duration::from_millis(10);
        assert!(schedule.completed(now, completed, PresentOutcome::Presented));
        schedule.set_interval(period);
        let guard = completed + Duration::from_nanos(29_166_666);
        schedule.permission = true;
        assert_eq!(schedule.next_frame, guard);
        assert!(!schedule.ready(guard - Duration::from_nanos(1)));
        assert!(schedule.ready(guard));

        schedule.set_pacing(pacing(120, FpsMode::Cap, Some(120_000), None));
        assert!(schedule.ready(guard - Duration::from_nanos(1)));
    }

    #[test]
    fn mode_change_keeps_the_guard_from_the_last_commit() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        let completed = first_locked_frame(&mut schedule, now, period);
        let new_period = refresh_period(Some(60_000)).unwrap();
        let guard = completed + Duration::from_nanos(25_000_001);
        assert!(
            schedule.next_frame < guard,
            "the old plan would start too soon"
        );

        schedule.set_period(Some(new_period));
        assert!(!has_plan(&schedule));
        assert!(schedule.next_frame >= completed + new_period * 4 - new_period / 2);
        schedule.set_pacing(pacing(30, FpsMode::Cap, Some(60_000), None));
        assert_eq!(floor_refreshes(&schedule), Some(2));
        assert_eq!(schedule.last_commit, Some(completed));
        assert_eq!(schedule.next_frame, guard);
    }

    #[test]
    fn counter_locks_to_the_reported_clock_or_the_mode_for_vrr() {
        for (label, reported, divisor) in [
            ("121 Hz", refresh_period(Some(121_000)), 4),
            ("144 Hz", refresh_period(Some(144_000)), 5),
            ("VRR", None, 4),
        ] {
            let now = Instant::now();
            let (mut schedule, mode) = cap_30_on_120_hz(now);
            let period = reported.unwrap_or(mode);
            let work = Duration::from_millis(10);
            let completed = now + work;
            assert!(schedule.completed(now, completed, PresentOutcome::Presented));
            let vblank = now + period * 2;
            schedule.presented_feedback(
                reported,
                None,
                Some(Shown {
                    frame: 0,
                    vblank,
                    seq: 2,
                }),
                vblank + Duration::from_millis(1),
            );
            assert_eq!(
                schedule.lock_pacing(),
                Some((u64::from(divisor), period)),
                "{label}"
            );
            assert!(has_plan(&schedule), "{label}");
            // The first lead bounds the latch between zero and that lead. Aim
            // half a period ahead of its midpoint, with time for the observed work.
            let aim = (vblank - completed) / 2 + period / 2;
            assert_eq!(
                schedule.next_frame,
                vblank + period * divisor - aim - work,
                "{label}"
            );
        }
    }

    #[test]
    fn second_feedback_rate_change_retargets_from_the_actual_vblank() {
        // A 120 Hz mode stays advertised while feedback moves from 240 to 60 Hz.
        let now = Instant::now();
        let mode_period = refresh_period(Some(120_000)).unwrap();
        let period_240 = refresh_period(Some(240_000)).unwrap();
        let period_60 = refresh_period(Some(60_000)).unwrap();
        let cap = pacing(1, FpsMode::Cap, Some(120_000), None);
        assert_eq!(
            cap,
            Pacing::Divisor {
                n: 120,
                period: mode_period,
                rate: DivisorRate::Cap(Duration::from_secs(1)),
            },
            "1 fps on the advertised mode must use a 120-vblank divisor",
        );
        let mut schedule = Schedule::new(now, 1, Backend::Feedback);
        schedule.set_period(Some(mode_period));
        schedule.set_pacing(cap);

        let work = Duration::from_millis(10);
        let seq = 1000;
        let first_vblank = now + period_240 * 4;
        assert!(schedule.completed(now, now + work, PresentOutcome::Presented));
        schedule.presented_feedback(
            Some(period_240),
            None,
            Some(Shown {
                frame: 0,
                vblank: first_vblank,
                seq,
            }),
            first_vblank + Duration::from_millis(1),
        );

        // At 240 Hz, 238 vblanks meet the 990 ms minimum interval.
        assert_eq!(schedule.lock_pacing(), Some((238, period_240)));
        schedule.permission = true;
        let started = schedule.next_frame;
        assert!(schedule.ready(started), "frame 1 has callback permission");
        assert!(schedule.completed(started, started + work, PresentOutcome::Presented));
        let second_vblank = first_vblank + period_60 * 60;
        schedule.presented_feedback(
            Some(period_60),
            Some(60),
            Some(Shown {
                frame: 1,
                vblank: second_vblank,
                seq: seq + 60,
            }),
            second_vblank + Duration::from_millis(1),
        );

        // Add 60 vblanks to the actual presentation at seq + 60 to target seq + 120.
        assert_eq!(schedule.lock_pacing(), Some((60, period_60)));
        // Allow one extra 60 Hz period late, and the commit lead plus work early.
        let latest_start = second_vblank + period_60 * 61;
        let earliest_start = second_vblank + period_60 * 58 - work;
        assert!(
            (earliest_start..=latest_start).contains(&schedule.next_frame),
            "next start {:?} is outside {:?}..={:?} from the last vblank",
            schedule.next_frame.saturating_duration_since(second_vblank),
            earliest_start - second_vblank,
            latest_start - second_vblank,
        );
    }

    #[test]
    fn lock_divisor_rounds_up_only_past_the_mode_tolerance() {
        let period = |mhz| refresh_period(Some(mhz)).unwrap();
        for (mode, reported, n, cap, expected) in [
            // Within 5% of the mode the configured divisor stays.
            (120_000, 121_000, 2, None, 2),
            (120_000, 121_000, 4, None, 4),
            (120_000, 122_000, 4, None, 4),
            (144_000, 144_000, 2, None, 2),
            (144_000, 144_000, 4, None, 4),
            // Beyond it the interval rounds up to whole reported vblanks.
            (120_000, 144_000, 4, None, 5),
            (120_000, 144_000, 2, None, 3),
            (120_000, 72_000, 4, None, 3),
            // Fixed divisor rounding has a tolerance of 0.02 vblanks.
            (120_000, 160_400, 3, None, 4),
            (120_000, 161_000, 3, None, 5),
            // A host cap adds a lower bound even within 5% of the mode.
            (120_000, 121_000, 4, Some(30), 4),
            (120_000, 122_000, 4, Some(30), 5),
            (120_000, 122_000, 6, Some(30), 6),
        ] {
            let now = Instant::now();
            let mut schedule = Schedule::new(now, 30, Backend::Feedback);
            schedule.set_period(Some(period(mode)));
            schedule.set_pacing(Pacing::Divisor {
                n,
                period: period(mode),
                rate: DivisorRate::Fixed {
                    cap_interval: cap.map(per_frame),
                },
            });
            schedule.presented_feedback(Some(period(reported)), None, None, now);
            assert_eq!(
                schedule.lock_pacing(),
                Some((expected, period(reported))),
                "{mode} mHz mode, {reported} mHz feedback, divisor {n}, cap {cap:?}"
            );
        }
    }

    #[test]
    fn lock_divisor_one_uses_the_timer_floor_and_guard() {
        let now = Instant::now();
        let (mut schedule, _) = cap_30_on_120_hz(now);
        let reported = refresh_period(Some(30_000)).unwrap();
        let completed = now + Duration::from_millis(10);
        assert!(schedule.completed(now, completed, PresentOutcome::Presented));
        let vblank = now + reported;
        schedule.presented_feedback(
            Some(reported),
            None,
            Some(Shown {
                frame: 0,
                vblank,
                seq: 1,
            }),
            vblank + Duration::from_millis(1),
        );
        assert!(!has_plan(&schedule));
        let next = completed + reported * 4 - reported / 2;
        assert_eq!(schedule.next_frame, next);
        assert!(schedule.completed(next, next, PresentOutcome::Presented));
        assert_eq!(schedule.next_frame, next + reported * 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn counter_loss_preserves_the_locked_deadline() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        let reported = refresh_period(Some(120_100)).unwrap();
        let completed = first_locked_frame(&mut schedule, now, reported);
        let planned = schedule.next_frame;
        assert!(planned < completed + period * 4 - period / 2);

        schedule.vblank_counter_lost();
        assert!(!has_plan(&schedule));
        assert_eq!(schedule.next_frame, planned);
        assert_eq!(clock_periods(&schedule).1, Some(period));
        schedule.presented_feedback(
            Some(reported),
            None,
            None,
            now + reported * 2 + Duration::from_millis(1),
        );
        assert_eq!(schedule.next_frame, planned);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn slower_feedback_after_counter_loss_reapplies_the_commit_floor() {
        // The first zero sequence preserves the plan. The next reports a slower clock.
        let now = Instant::now();
        let (mut schedule, period_120) = cap_30_on_120_hz(now);
        let last_commit = first_locked_frame(&mut schedule, now, period_120);
        let planned = schedule.next_frame;
        let feedback_at = now + period_120 * 3;

        schedule.vblank_counter_lost();
        schedule.presented_feedback(Some(period_120), None, None, feedback_at);
        assert_eq!(
            schedule.next_frame, planned,
            "unchanged period keeps the plan"
        );

        let period_60 = refresh_period(Some(60_000)).unwrap();
        schedule.presented_feedback(Some(period_60), None, None, feedback_at + period_60);
        let earliest_start = last_commit + (period_60 * 4 - period_60 / 2);
        assert!(
            schedule.next_frame >= earliest_start,
            "the slower feedback left the start at {:?}, before the {:?} floor",
            schedule.next_frame - now,
            earliest_start - now,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setting_the_interval_ends_the_exemption_after_counter_loss() {
        let now = Instant::now();
        let (mut schedule, period) = cap_30_on_120_hz(now);
        let completed = first_locked_frame(&mut schedule, now, period);
        let guard = completed + period * 4 - period / 2;
        assert!(schedule.next_frame < guard);

        schedule.vblank_counter_lost();
        // Even explicitly reapplying the same interval ends the exemption.
        schedule.set_interval(schedule.interval);
        schedule.permission = true;
        assert_eq!(schedule.next_frame, guard);
        assert!(!schedule.ready(guard - Duration::from_nanos(1)));
        assert!(schedule.ready(guard));
    }

    #[test]
    fn refresh_divisor_without_refresh_assumes_60_hz() {
        let three = FpsMode::RefreshDivisor(RefreshDivisor::new(3).unwrap());
        for refresh in [None, Some(0)] {
            assert_eq!(
                frame_interval(144, three, refresh),
                Duration::from_secs_f64(3.0 / 60.0)
            );
            assert_eq!(
                nominal_interval(144, three, refresh),
                Duration::from_secs_f64(3.0 / 60.0)
            );
        }
        // `Cap` keeps the plain `1 / max_fps` there.
        let cap = Duration::from_secs_f64(1.0 / 60.0);
        assert_eq!(frame_interval(60, FpsMode::Cap, None), cap);
        assert_eq!(frame_interval(60, FpsMode::Cap, Some(0)), cap);
        assert_eq!(nominal_interval(60, FpsMode::Cap, None), cap);
    }

    #[test]
    fn plain_cap_at_a_whole_number_of_refreshes_drops_frames() {
        // What `Cap` did before it snapped to refreshes: 1/144 s is a hair
        // longer than a 144.001 Hz period, so under jitter many callbacks
        // missed the deadline and waited a second refresh.
        let plain = presented_vblanks(144.001, Duration::from_secs_f64(1.0 / 144.0));
        assert!(plain.len() < 120, "{}", plain.len());
        // Same at an exact multiple: 72 on 144 Hz alternated 2 and 3 refreshes.
        let plain = presented_vblanks(144.0, Duration::from_secs_f64(1.0 / 72.0));
        let gaps: Vec<_> = plain.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(gaps.contains(&2) && gaps.contains(&3), "{gaps:?}");
    }

    #[test]
    fn whole_refresh_cap_is_even() {
        for (refresh_mhz, fps, expected, every) in [
            // A cap at the (dirty) refresh is every refresh.
            (144_001, 144, 144, 1),
            (144_000, 144, 144, 1),
            (60_000, 60, 60, 1),
            (59_940, 60, 59, 1),
            // A cap at an exact multiple of the period is even.
            (60_000, 30, 30, 2),
            (120_000, 60, 60, 2),
            (144_000, 72, 72, 2),
            (240_000, 120, 120, 2),
            (240_000, 60, 60, 4),
            // A cap above the refresh is every refresh.
            (60_000, 144, 60, 1),
        ] {
            let interval = frame_interval(fps, FpsMode::Cap, Some(refresh_mhz));
            assert_even(refresh_mhz, interval, expected, every);
            let period = Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz));
            assert_eq!(
                nominal_interval(fps, FpsMode::Cap, Some(refresh_mhz)),
                period * every as u32,
                "{refresh_mhz} mHz, fps {fps}"
            );
        }
    }

    #[test]
    fn exact_cap_nominal_interval_is_one_over_fps() {
        for (refresh_mhz, fps) in [(144_000, 100), (144_000, 60), (165_000, 60), (120_000, 50)] {
            assert_eq!(
                pacing(fps, FpsMode::Cap, Some(refresh_mhz), None),
                Pacing::Grid {
                    step: Duration::from_secs_f64(1.0 / f64::from(fps)),
                    period: refresh_period(Some(refresh_mhz)).unwrap(),
                },
                "{refresh_mhz} mHz, fps {fps}"
            );
            assert_eq!(
                nominal_interval(fps, FpsMode::Cap, Some(refresh_mhz)),
                Duration::from_secs_f64(1.0 / f64::from(fps))
            );
        }
    }

    /// A late submission keeps the grid's phase: past the next deadline it
    /// stays on the grid, past the next target it skips whole steps; never a
    /// catch-up frame at once.
    #[test]
    fn late_frame_re_anchors_the_grid_without_catch_up() {
        let now = Instant::now();
        let period = refresh_period(Some(144_000)).unwrap();
        let step = Duration::from_millis(10);
        let mut schedule = Schedule::new(now, 100, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(100, FpsMode::Cap, Some(144_000), None));
        let slack = period / 2;
        schedule.submitted(now);
        assert_eq!(schedule.next_frame, now + step - slack);
        // On the grid: the deadlines stay at target - P/2 whatever the attempt time.
        let on_time = now + step - slack + period / 2;
        schedule.submitted(on_time);
        assert_eq!(schedule.next_frame, now + step * 2 - slack);
        // Late past the next deadline but before the next target: the grid stays.
        let late_callback = now + step * 3 - slack + period / 4;
        schedule.submitted(late_callback);
        assert_eq!(schedule.next_frame, now + step * 3 - slack);
        // Stall past the next target: whole steps skipped, the phase kept.
        let stalled = now + Duration::from_millis(83);
        schedule.submitted(stalled);
        // (83 ms: this frame takes the 90 ms target, the next one 100 ms.)
        assert_eq!(schedule.next_frame, now + step * 10 - slack);
        schedule.submitted(now + step * 10 - slack);
        assert_eq!(schedule.next_frame, now + step * 11 - slack);
    }

    #[test]
    fn grid_retry_keeps_the_backoff_and_skips_expired_targets() {
        let commit = Instant::now();
        let step = per_frame(7);
        for (stall, next_slot) in [(Duration::ZERO, 2), (step * 3, 5)] {
            let (mut schedule, period) = cap_30_on_120_hz(commit);
            schedule.held_commit = true;
            assert!(schedule.completed(commit, commit, PresentOutcome::Presented));

            let attempt = schedule.next_frame;
            let skipped_at = attempt.max(commit + stall);
            schedule.permission = true;
            assert!(schedule.ready(attempt));
            assert!(!schedule.completed(attempt, skipped_at, PresentOutcome::Skipped));

            schedule.set_pacing(pacing(30, FpsMode::Cap, Some(120_000), Some(7)));
            let grid_deadline = commit + step - period / 2;
            let retry = grid_deadline.max(skipped_at + Duration::from_millis(16));
            for early_preparation in [false, true] {
                schedule.early_preparation = early_preparation;
                assert!(!schedule.ready(retry - Duration::from_nanos(1)));
                assert!(schedule.ready(retry));
            }
            assert!(schedule.completed(retry, retry, PresentOutcome::Presented));
            // In the stalled case the retry takes target 4, skipping the expired cells.
            assert_eq!(schedule.next_frame, commit + step * next_slot - period / 2);
        }
    }

    /// Presents within `span` of 60 Hz callbacks (one per period), applying
    /// `cap` from `cap_from` on and lifting it at `lift`.
    fn capped_presents(cap_from: usize, lift: usize, span: usize) -> Vec<usize> {
        let now = Instant::now();
        let period = Duration::from_secs_f64(1.0 / 60.0);
        let every = crate::FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap());
        let rate = |cap| pacing(60, every, Some(60_000), cap);
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.set_pacing(rate(None));
        let mut presented = Vec::new();
        for vblank in 0..span {
            let at = now + period * vblank as u32;
            if vblank == cap_from {
                schedule.set_pacing(rate(Some(15)));
            }
            if vblank == lift {
                schedule.set_pacing(rate(None));
            }
            schedule.permission = true; // the compositor callback of this vblank
            if schedule.ready(at) {
                schedule.completed(at, at, PresentOutcome::Presented);
                presented.push(vblank);
            }
        }
        presented
    }

    #[test]
    fn reduce_cap_limits_presents_whatever_the_fps_mode() {
        // One second of 60 Hz callbacks capped at 15: at most 15 presents,
        // never closer than 1/15 s.
        let presented = capped_presents(0, usize::MAX, 60);
        assert!((12..=15).contains(&presented.len()), "{presented:?}");
        assert!(presented.windows(2).all(|pair| pair[1] - pair[0] >= 4));
        for mode in [
            crate::FpsMode::Cap,
            crate::FpsMode::RefreshDivisor(RefreshDivisor::new(2).unwrap()),
            crate::FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap()),
        ] {
            assert_eq!(
                pacing(60, mode, Some(144_000), Some(15)).nominal(),
                Duration::from_secs_f64(1.0 / 15.0),
                "{mode:?}"
            );
            assert_eq!(
                pacing(60, mode, Some(144_000), None).nominal(),
                nominal_interval(60, mode, Some(144_000))
            );
            // Without a known refresh: at least 1 / cap.
            assert_eq!(
                pacing(60, mode, None, Some(15)).nominal(),
                Duration::from_secs_f64(1.0 / 15.0)
            );
        }
        // A cap above the normal rate has no effect.
        assert_eq!(
            pacing(60, crate::FpsMode::Cap, Some(144_000), Some(120)),
            pacing(60, crate::FpsMode::Cap, Some(144_000), None)
        );
    }

    #[test]
    fn lifting_the_cap_presents_on_the_next_callback() {
        let capped_only = capped_presents(0, usize::MAX, 30);
        let last = *capped_only
            .iter()
            .take_while(|vblank| **vblank < 20)
            .last()
            .unwrap();
        // Lift one refresh after a capped present: that very callback presents,
        // without waiting for the next 15 fps tick, and every refresh after it.
        let lifted = capped_presents(0, last + 1, 30);
        assert_eq!(
            &lifted[..capped_only.iter().position(|v| *v == last).unwrap() + 1],
            &capped_only[..capped_only.iter().position(|v| *v == last).unwrap() + 1]
        );
        assert!(!capped_only.contains(&(last + 1)));
        assert!(lifted.contains(&(last + 1)), "{lifted:?}");
        assert!(
            (last + 1..30).all(|vblank| lifted.contains(&vblank)),
            "{lifted:?}"
        );
        // Entering the cap delays only from the next submission on.
        let entered = capped_presents(5, usize::MAX, 14);
        assert_eq!(&entered[..6], &[0, 1, 2, 3, 4, 5]);
        assert!(entered[6..].iter().all(|vblank| *vblank >= 9));
    }

    #[test]
    fn divisor_one_presents_every_refresh_whatever_max_fps() {
        let every = crate::FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap());
        for (refresh_mhz, fps) in [(144_000, 60), (60_000, 240), (165_000, 1), (240_000, 30)] {
            let hz = f64::from(refresh_mhz) / 1000.0;
            let presented = presented_vblanks(hz, frame_interval(fps, every, Some(refresh_mhz)));
            assert_eq!(presented.len(), hz as usize, "{refresh_mhz} mHz, fps {fps}");
            assert_eq!(
                nominal_interval(fps, every, Some(refresh_mhz)),
                Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz))
            );
        }
    }

    #[test]
    fn durable_pending_health_deadline_is_opt_in_and_control_hints_do_not_refresh_it() {
        let now = Instant::now();
        for (registered, millis) in [(false, 4), (true, 100)] {
            let mut schedule = Schedule::new(now, 60, Backend::Feedback);
            schedule.durable_receipt_wake = registered;
            schedule.completed(now, now, PresentOutcome::Pending);
            let deadline = now + Duration::from_millis(millis);
            for micros in [0, 1, 1000, 3999] {
                let control = now + Duration::from_micros(micros);
                // A control hint with no queued result never calls receipt_ready.
                assert!(!schedule.ready(control));
                assert_eq!(schedule.pending_poll, Some(deadline));
                assert_eq!(
                    schedule.wait(control, Duration::from_secs(1)),
                    deadline - control
                );
            }
            assert!(
                schedule.ready(deadline),
                "bounded health still services the lane"
            );
            schedule.permission = false;
            schedule.receipt_ready(now);
            assert!(
                !schedule.ready(deadline),
                "a receipt cannot grant callback permission"
            );
        }
    }

    #[test]
    fn durable_pending_resize_keeps_registration_but_retirement_restores_default() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 240, Backend::Feedback);
        schedule.durable_receipt_wake = true;
        schedule.submitted(now);
        let cap = schedule.next_frame;
        schedule.permission = true;
        schedule.completed(now, now, PresentOutcome::Pending);
        schedule.surface_configured(); // Resize retains the same registered native owner.
        assert_eq!(schedule.next_frame, cap);
        assert!(schedule.durable_receipt_wake);
        schedule.receipt_ready(now);
        assert!(
            schedule.pending_poll.is_none(),
            "old generation hint cannot revive a request"
        );
        schedule.completed(now, now, PresentOutcome::Pending);
        assert_eq!(
            schedule.pending_poll,
            Some(now + Duration::from_millis(100))
        );
        for outcome in [PresentOutcome::Skipped, PresentOutcome::SurfaceLost] {
            schedule.completed(now, now, outcome);
            assert_eq!(schedule.next_frame, now + Duration::from_millis(16));
            assert!(schedule.pending_poll.is_none());
        }
        schedule.durable_receipt_wake = false; // Retired/replacement source, before opt-in.
        schedule.completed(now, now, PresentOutcome::Pending);
        assert_eq!(schedule.pending_poll, Some(now + Duration::from_millis(4)));
    }

    #[test]
    fn durable_receipt_wake_advances_only_pending_poll_and_keeps_callback_order_and_cap() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.early_preparation = true;
        let native = now + Duration::from_millis(2);
        schedule.completed(now, now, PresentOutcome::Pending);
        assert!(!schedule.ready(native));
        schedule.receipt_ready(native);
        assert!(schedule.ready(native));
        schedule.completed(native, native, PresentOutcome::Presented);
        let cap = schedule.next_frame;
        schedule.receipt_ready(native);
        assert!(
            !schedule.ready(cap),
            "receipt wake cannot request a compositor callback"
        );
        assert_eq!(schedule.next_frame, cap);
        schedule.permission = true; // Actual callback.
        assert!(schedule.ready(native));
        schedule.completed(native, native, PresentOutcome::Pending);
        schedule.surface_configured(); // Successful resize cancels the old request.
        schedule.receipt_ready(native);
        assert_eq!(schedule.next_frame, cap);
        assert!(
            schedule.pending_poll.is_none(),
            "stale receipt hint cannot revive a drained request"
        );
    }

    #[test]
    fn asynchronous_receipts_do_not_charge_a_second_cap_interval() {
        let now = Instant::now();
        let cap = Duration::from_secs_f64(1.0 / 60.0);
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        let mut frames = 0;
        for frame in 0..600_u32 {
            let request = now + cap * frame;
            assert!(schedule.ready(request));
            assert!(!schedule.completed(request, request, PresentOutcome::Pending));
            let receipt = request + Duration::from_millis(4);
            assert!(schedule.ready(receipt));
            // The platform supplies the real native completion, not receipt time.
            frames += usize::from(schedule.completed(request, receipt, PresentOutcome::Presented));
            assert!(
                !schedule.ready(request + cap),
                "success still requires a callback"
            );
            schedule.permission = true; // compositor callback, never a source publication
            assert!(!schedule.ready(request + cap - Duration::from_nanos(1)));
            assert!(schedule.ready(request + cap));
        }
        assert_eq!(frames, 600, "Pending is not a successful submission");
    }

    #[test]
    fn phased_outputs_prepare_two_ms_of_work_inside_the_native_submission_period() {
        let origin = Instant::now();
        let cap = Duration::from_secs_f64(1.0 / 60.0);
        let latency = Duration::from_millis(2);
        for phase in [Duration::ZERO, Duration::from_millis(7)] {
            let mut schedule = Schedule::new(origin + phase, 60, Backend::Feedback);
            schedule.early_preparation = true;
            let mut actual = origin + phase;
            schedule.completed(actual, actual, PresentOutcome::Presented);
            for _ in 0..600 {
                let callback = actual + Duration::from_millis(5); // after the previous ACK
                schedule.permission = true; // real available callback for this output
                assert!(schedule.ready(callback));
                let deadline = schedule.next_frame;
                assert!(!schedule.completed(callback, callback, PresentOutcome::Pending));
                let composed = callback + latency;
                assert!(
                    composed < deadline,
                    "nonzero pipeline work fits before native cap"
                );
                assert!(!schedule.ready(composed), "positive receipt-poll deadline");
                // Native lane enforces not-before, not the proxy request time.
                let next_actual = composed.max(deadline);
                assert_eq!(next_actual - actual, cap);
                let ack = next_actual + Duration::from_millis(4);
                assert!(schedule.completed(next_actual, ack, PresentOutcome::Presented));
                assert_eq!(schedule.next_frame, next_actual + cap);
                assert!(
                    !schedule.ready(ack),
                    "success still consumes callback permission"
                );
                actual = next_actual;
            }
            assert_eq!(actual, origin + phase + cap * 600);
        }
    }

    #[test]
    fn early_preparation_preserves_timeout_backoff_and_slow_completion_cap() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.early_preparation = true;
        let late_native = now + Duration::from_millis(80);
        schedule.completed(late_native, late_native, PresentOutcome::Presented);
        let cap_deadline = schedule.next_frame;
        assert!(!schedule.ready(late_native + Duration::from_secs(1)));
        schedule.permission = true;
        assert!(schedule.ready(late_native));
        assert_eq!(cap_deadline, late_native + schedule.interval);
        schedule.completed(late_native, late_native, PresentOutcome::Pending);
        assert!(!schedule.ready(late_native + Duration::from_millis(3)));
        let failed = late_native + Duration::from_millis(4);
        schedule.completed(failed, failed, PresentOutcome::Skipped);
        assert!(!schedule.ready(schedule.next_frame - Duration::from_nanos(1)));
        assert!(schedule.ready(schedule.next_frame));
        assert_eq!(schedule.next_preparation, schedule.next_frame);
    }

    #[test]
    fn delayed_ack_and_slow_native_present_use_actual_completion_for_the_cap() {
        let now = Instant::now();
        let cap = Duration::from_secs_f64(1.0 / 60.0);
        for (native_delay, ack_delay) in [(1, 25), (30, 32)] {
            let mut schedule = Schedule::new(now, 60, Backend::Feedback);
            assert!(!schedule.completed(now, now, PresentOutcome::Pending));
            let actual = now + Duration::from_millis(native_delay);
            let receipt = now + Duration::from_millis(ack_delay);
            assert!(schedule.completed(actual, receipt, PresentOutcome::Presented));
            assert_eq!(schedule.next_frame, actual + cap);
            assert!(
                !schedule.ready(receipt + cap),
                "actual success needs a callback"
            );
            schedule.permission = true;
            if native_delay == 1 {
                assert!(schedule.ready(receipt), "late ACK must not add another cap");
            } else {
                assert!(
                    !schedule.ready(receipt),
                    "late native completion cannot create a burst"
                );
                assert!(!schedule.ready(actual + cap - Duration::from_nanos(1)));
                assert!(schedule.ready(actual + cap));
            }
        }
    }

    #[test]
    fn pending_polls_have_positive_deadlines_and_real_timeout_keeps_its_backoff() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 240, Backend::Feedback);
        let poll = Duration::from_millis(4);
        for index in 0..4 {
            let at = now + poll * index;
            assert!(schedule.ready(at));
            assert!(!schedule.completed(at, at, PresentOutcome::Pending));
            for micros in [0, 1, 1000, 3999] {
                let event = at + Duration::from_micros(micros);
                assert!(
                    !schedule.ready(event),
                    "event storms cannot poll before the deadline"
                );
                assert!(schedule.wait(event, Duration::from_secs(1)) > Duration::ZERO);
            }
            assert_eq!(schedule.wait(at, Duration::from_secs(1)), poll);
        }
        let timeout = now + Duration::from_millis(16);
        assert!(!schedule.completed(timeout, timeout, PresentOutcome::Skipped));
        assert!(schedule.pending_poll.is_none());
        assert!(!schedule.ready(timeout + Duration::from_millis(15)));
        assert!(schedule.ready(timeout + Duration::from_millis(16)));

        schedule.permission = false;
        schedule.completed(timeout, timeout, PresentOutcome::Pending);
        assert!(
            !schedule.permission,
            "Pending never grants compositor permission"
        );
        assert!(!schedule.ready(timeout + Duration::from_secs(1)));
    }

    /// The compositor never asks for a frame while the monitor is off. New images
    /// need no permission for their first frame, and only for that one.
    #[test]
    fn a_configured_surface_presents_once_without_a_frame_callback() {
        let now = Instant::now();
        let interval = Duration::from_millis(50);
        let mut schedule = Schedule::new(now, 20, Backend::Feedback);
        assert!(schedule.ready(now), "the first frame of a surface");
        schedule.completed(now, now, PresentOutcome::Presented);
        assert!(
            !schedule.ready(now + interval * 100),
            "no callback, no frame"
        );

        schedule.surface_configured();
        assert!(!schedule.ready(now), "the frame cap stays");
        let second = now + interval;
        assert!(schedule.ready(second), "new images wait for no callback");
        schedule.completed(second, second, PresentOutcome::Presented);
        assert!(!schedule.ready(second + interval * 100));
    }

    #[test]
    fn resize_cancels_pending_poll_without_erasing_previous_cap() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 20, Backend::Feedback);
        schedule.submitted(now);
        schedule.permission = true; // existing compositor permission
        let request = now + Duration::from_millis(50);
        assert!(!schedule.ready(request - Duration::from_nanos(1)));
        assert!(schedule.ready(request));
        let previous_cap = schedule.next_frame;
        schedule.completed(request, request, PresentOutcome::Pending);
        let resized = request + Duration::from_millis(1);
        assert!(!schedule.ready(resized));
        schedule.surface_configured();
        assert!(schedule.pending_poll.is_none());
        assert_eq!(
            schedule.next_frame, previous_cap,
            "resize preserves the existing cap"
        );
        assert!(
            schedule.ready(resized),
            "drained old receipt cannot leave an obsolete polling deadline"
        );
    }

    #[test]
    fn successful_work_is_inside_start_to_start_cap() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 30, Backend::Feedback);
        let interval = Duration::from_secs_f64(1. / 30.);
        schedule.completed(
            now,
            now + Duration::from_millis(8),
            PresentOutcome::Presented,
        );
        assert!(
            !schedule.ready(now + interval),
            "callback permission remains independent"
        );
        schedule.permission = true;
        assert!(!schedule.ready(now + interval - Duration::from_nanos(1)));
        assert!(
            schedule.ready(now + interval),
            "8ms work must not extend the period to41ms"
        );
    }
    #[test]
    fn slow_work_and_late_callback_anchor_next_attempt_without_catchup() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 30, Backend::Feedback);
        schedule.completed(
            now,
            now + Duration::from_millis(100),
            PresentOutcome::Presented,
        );
        assert!(!schedule.ready(now + Duration::from_millis(100)));
        schedule.permission = true;
        let actual = now + Duration::from_millis(100);
        assert!(schedule.ready(actual));
        schedule.completed(actual, actual, PresentOutcome::Presented);
        schedule.permission = true;
        assert!(!schedule.ready(actual + Duration::from_millis(1)));
        let late = now + Duration::from_secs(1);
        assert!(schedule.ready(late));
        schedule.completed(late, late, PresentOutcome::Presented);
        schedule.permission = true;
        assert!(!schedule.ready(late + Duration::from_millis(1)));
    }
    #[test]
    fn failed_acquisition_backoff_starts_after_work_completion() {
        let now = Instant::now();
        let end = now + Duration::from_millis(100);
        for (fps, backoff) in [(240, Duration::from_millis(16)), (30, per_frame(30))] {
            let mut schedule = Schedule::new(now, fps, Backend::Feedback);
            assert!(!schedule.completed(now, end, PresentOutcome::Skipped));
            let retry = end + backoff;
            assert!(!schedule.ready(retry - Duration::from_nanos(1)));
            assert!(schedule.ready(retry));
        }
    }

    #[test]
    fn retry_with_a_new_plain_interval_obeys_spacing_and_backoff() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start, 50, Backend::Feedback);
        let commit = start + Duration::from_millis(5);
        assert!(schedule.completed(start, commit, PresentOutcome::Presented));

        let attempt = start + Duration::from_millis(20);
        let skipped_at = start + Duration::from_millis(35);
        schedule.permission = true;
        assert!(schedule.ready(attempt));
        assert!(!schedule.completed(attempt, skipped_at, PresentOutcome::Skipped));

        let interval = Duration::from_millis(100);
        schedule.set_pacing(Pacing::Plain(interval));
        assert_eq!(schedule.next_frame, start + interval);

        schedule.set_pacing(Pacing::Plain(Duration::from_millis(50)));
        assert_eq!(schedule.next_frame, skipped_at + Duration::from_millis(20));
    }

    #[test]
    fn callbacks_do_not_bypass_frame_cap_or_create_catchup_bursts() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 20, Backend::Feedback);
        assert!(schedule.ready(now));
        schedule.submitted(now);
        assert!(!schedule.ready(now + Duration::from_secs(1)));
        schedule.permission = true;
        assert!(!schedule.ready(now + Duration::from_millis(49)));
        assert!(schedule.ready(now + Duration::from_millis(50)));
        schedule.submitted(now + Duration::from_secs(1));
        schedule.permission = true;
        assert!(!schedule.ready(now + Duration::from_millis(1001)));
    }

    #[test]
    fn hidden_surface_still_observes_stop_deadline() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.submitted(now);
        assert_eq!(
            schedule.wait(now, Duration::from_millis(80)),
            Duration::from_millis(80)
        );
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    #[test]
    fn skipped_acquires_retry_without_callback_and_only_success_counts() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 240, Backend::Feedback);
        let mut frames = 0;
        for step in 0..3 {
            let now = now + Duration::from_millis(step * 16);
            assert!(schedule.ready(now));
            frames += u64::from(schedule.completed(now, now, PresentOutcome::Skipped));
            assert!(!schedule.ready(now));
            assert_eq!(
                schedule.wait(now, Duration::from_secs(1)),
                Duration::from_millis(16)
            );
        }
        assert_eq!(frames, 0);
        let now = now + Duration::from_millis(48);
        assert!(schedule.ready(now));
        frames += u64::from(schedule.completed(now, now, PresentOutcome::Presented));
        assert_eq!(frames, 1);
        assert!(
            !schedule.ready(now + Duration::from_secs(1)),
            "actual presentation requires compositor callback"
        );
    }
}

#[cfg(test)]
#[path = "schedule_cap_tests.rs"]
mod cap_tests;

#[cfg(test)]
#[path = "schedule_backlog_tests.rs"]
mod backlog_tests;

#[cfg(test)]
#[path = "schedule_mode_tests.rs"]
mod mode_tests;
