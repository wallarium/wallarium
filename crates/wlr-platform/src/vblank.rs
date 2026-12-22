//! Commit timing locked to the compositor's vblank clock (decision
//! `power/divisor-vblank-lock`).
//!
//! A divisor frame (n refreshes each) is planned for a vblank, not for a timer
//! started at the previous present: the target is the vblank n refreshes after
//! the one the previous frame was shown at, and the commit goes in the middle
//! of the window of commits that vblank latches. Presentation feedback gives
//! each frame's vblank time and counter; the window comes from the observed
//! commit-to-vblank leads. Nothing accumulates: every target is a whole number
//! of periods from a reported vblank. Pure logic on the process clock, no I/O,
//! the same on every platform; without vblank times the schedule keeps its
//! timer floor.

use std::time::{Duration, Instant};

/// Signed nanoseconds from `earlier` to `later` (negative when `later` is first).
fn signed_ns(later: Instant, earlier: Instant) -> i64 {
    match later.checked_duration_since(earlier) {
        Some(ahead) => i64::try_from(ahead.as_nanos()).unwrap_or(i64::MAX),
        None => i64::try_from((earlier - later).as_nanos()).map_or(i64::MIN, |behind| -behind),
    }
}

fn nanos(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

/// Whether the period differs from the reference by more than 5%.
pub(crate) fn period_differs(period: Duration, reference: Duration) -> bool {
    period.abs_diff(reference).as_nanos() * 20 > reference.as_nanos()
}

/// `at` moved by signed nanoseconds; `None` outside the clock's range.
fn shifted(at: Instant, ns: i64) -> Option<Instant> {
    let magnitude = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        at.checked_add(magnitude)
    } else {
        at.checked_sub(magnitude)
    }
}

/// A presentation timestamp of the compositor's clock as a process instant:
/// `clock_now` (that clock read at `now`) less the time since `stamp`. Both
/// clocks advance alike (the caller pairs them only for the same clock), so a
/// single reading converts every stamp.
pub(crate) fn clock_instant(stamp_ns: u128, clock_now_ns: u128, now: Instant) -> Option<Instant> {
    if stamp_ns <= clock_now_ns {
        now.checked_sub(Duration::from_nanos(
            u64::try_from(clock_now_ns - stamp_ns).ok()?,
        ))
    } else {
        now.checked_add(Duration::from_nanos(
            u64::try_from(stamp_ns - clock_now_ns).ok()?,
        ))
    }
}

/// What is known of the compositor's latch lead d: a commit made at least d
/// before a vblank is shown at it, a later one at the next vblank. A frame
/// committed `lead` before the vblank it was shown at says d ≤ lead (it made
/// that vblank) and d ≥ lead − P (it missed the one before). `[lo, hi]` is
/// the intersection of those intervals since d last changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Latch {
    lo: i64,
    hi: i64,
}

impl Latch {
    /// The interval one observation allows; d is never negative (a commit is
    /// not shown at a vblank before it).
    pub(crate) fn from_lead(lead_ns: i64, period_ns: i64) -> Self {
        Self {
            lo: lead_ns.saturating_sub(period_ns).max(0),
            hi: lead_ns.max(0),
        }
    }

    /// Adds one observation. A consistent one narrows the interval. One that
    /// contradicts it means d moved (niri busy or idle, another client's frame
    /// in flight); d moved just past the commits that saw it change, so it is
    /// taken at the near edge of the new observation: the lower edge when d
    /// grew (a frame missed its vblank), the upper one when it shrank (a frame
    /// made the vblank before its target).
    #[must_use]
    pub(crate) fn observe(self, lead_ns: i64, period_ns: i64) -> Self {
        let seen = Self::from_lead(lead_ns, period_ns);
        let lo = self.lo.max(seen.lo);
        let hi = self.hi.min(seen.hi);
        if lo <= hi {
            Self { lo, hi }
        } else if seen.lo > self.hi {
            Self {
                lo: seen.lo,
                hi: seen.lo,
            }
        } else {
            Self {
                lo: seen.hi,
                hi: seen.hi,
            }
        }
    }

    /// Whether the frame could have been shown a vblank earlier.
    fn missed(self, lead_ns: i64, period_ns: i64) -> bool {
        lead_ns - period_ns > self.estimate()
    }

    /// Best estimate of d: the middle of what is known.
    pub(crate) fn estimate(self) -> i64 {
        self.lo + (self.hi - self.lo) / 2
    }

    /// Lead to aim commits at: the middle of the latch window `[d, d + P)` for
    /// the estimated d, half a period from either edge.
    pub(crate) fn aim(self, period_ns: i64) -> i64 {
        self.estimate() + period_ns / 2
    }
}

/// A presented frame: the vblank it was shown at and the compositor's counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub(crate) vblank: Instant,
    pub(crate) seq: u64,
}

/// Presentation stamps the phase is taken from.
const STAMPS: usize = 16;

/// Numbers the vblanks of presented frames (decision `power/vblank-number-from-stamps`).
///
/// Hardware stamps on a fixed refresh are enough. A compositor without a counter
/// sends zero, or counts frames instead of vblanks, so its counter is used only
/// where the stamps give no number.
///
/// A driver can stamp a vblank late, by up to half a period, but never early.
/// Folded into one period, the recent stamps then leave a gap that ends at the
/// vblank itself. Without such a gap the stamps follow no grid and give nothing.
#[derive(Debug, Default)]
pub(crate) struct VblankClock {
    stamps: [Option<Instant>; STAMPS],
    next: usize,
    period: Duration,
    last: Option<Anchor>,
    /// The compositor's counter at the last frame, if it sent one.
    counter: Option<u64>,
}

impl VblankClock {
    /// The vblank of a new frame stamped at `stamp`, with the compositor's
    /// `counter` if it sent one. `grid` is the fixed refresh period hardware
    /// stamps follow.
    pub(crate) fn number(
        &mut self,
        stamp: Instant,
        counter: Option<u64>,
        grid: Option<Duration>,
    ) -> Option<Anchor> {
        let previous = std::mem::replace(&mut self.counter, counter);
        let on_grid = grid.and_then(|period| Some((self.on_grid(stamp, period)?, period)));
        let anchor = if let Some((vblank, period)) = on_grid {
            let seq = match self.last {
                Some(last) => {
                    let ahead = i128::from(signed_ns(vblank, last.vblank));
                    let period_ns = i128::from(nanos(period));
                    // Two frames never share a vblank.
                    let periods = ((ahead + period_ns / 2) / period_ns).max(1);
                    last.seq.saturating_add(u64::try_from(periods).ok()?)
                }
                None => counter.unwrap_or(1),
            };
            Anchor { vblank, seq }
        } else {
            let counter = counter?;
            let seq = match (self.last, previous) {
                (Some(last), Some(previous)) => {
                    last.seq.saturating_add(counter.saturating_sub(previous))
                }
                (Some(last), None) => counter.max(last.seq.saturating_add(1)),
                (None, _) => counter,
            };
            Anchor { vblank: stamp, seq }
        };
        self.last = Some(anchor);
        Some(anchor)
    }

    /// The vblank `stamp` reports on a grid of `period`.
    fn on_grid(&mut self, stamp: Instant, period: Duration) -> Option<Instant> {
        if self.period != period {
            self.stamps = [None; STAMPS];
            self.period = period;
        }
        self.stamps[self.next] = Some(stamp);
        self.next = (self.next + 1) % STAMPS;
        stamp.checked_sub(self.lateness(stamp)?)
    }

    /// How long after its vblank the newest stamp was made. `None` if the widest
    /// gap between the folded stamps is under a third of the period.
    fn lateness(&self, newest: Instant) -> Option<Duration> {
        let period = i64::try_from(self.period.as_nanos()).ok()?;
        let mut phases = [0; STAMPS];
        let mut count = 0;
        for stamp in self.stamps.iter().flatten() {
            let from_newest = signed_ns(*stamp, newest);
            // An older stamp would show the error of the reported period.
            if from_newest >= -nanos(FRESH) {
                phases[count] = from_newest.rem_euclid(period);
                count += 1;
            }
        }
        let phases = &mut phases[..count];
        phases.sort_unstable();
        let wrap = phases.first()? + period - phases.last()?;
        let (gap, vblank) = phases
            .windows(2)
            .map(|pair| (pair[1] - pair[0], pair[1]))
            .fold((wrap, phases[0]), |widest, next| {
                if next.0 > widest.0 { next } else { widest }
            });
        (gap * 3 >= period)
            .then(|| Duration::from_nanos((-vblank).rem_euclid(period).unsigned_abs()))
    }
}

/// When to start the next attempt and the vblank it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Vblank counter the frame is meant to be shown at.
    pub(crate) seq: u64,
    /// When to start the attempt so its commit lands `aim` before that vblank.
    pub(crate) start: Instant,
}

/// Plans the next frame: the vblank `earliest` (a counter value, at least
/// the anchor's) or, when its commit could no longer land in the middle of
/// that vblank's window (more than half a period late at `now`), the first
/// later vblank where it can. The vblank time is the anchor's plus whole
/// periods, the commit `aim` before it, the start `work` before the commit.
/// Never earlier than `earliest`, so a late frame costs one refresh, not a
/// shorter hold of the next.
pub(crate) fn plan(
    anchor: Anchor,
    earliest: u64,
    period: Duration,
    aim_ns: i64,
    work: Duration,
    now: Instant,
) -> Option<Plan> {
    let period_ns = i128::from(nanos(period).max(1));
    let periods = i128::from(earliest.saturating_sub(anchor.seq));
    // Start relative to now, in nanoseconds.
    let mut offset = i128::from(signed_ns(anchor.vblank, now)) + periods * period_ns
        - i128::from(aim_ns)
        - i128::from(nanos(work));
    let mut seq = earliest.max(anchor.seq);
    let late = -period_ns / 2 - offset;
    if late > 0 {
        let skip = (late + period_ns - 1) / period_ns;
        seq = seq.saturating_add(u64::try_from(skip).ok()?);
        offset += skip * period_ns;
    }
    Some(Plan {
        seq,
        start: shifted(now, i64::try_from(offset).ok()?)?,
    })
}

/// The vblank a commit made at `at` is expected to be shown at.
fn predicted(at: Instant, anchor: Anchor, latch: Latch, period: Duration) -> Option<u64> {
    let period_ns = i128::from(nanos(period).max(1));
    let ahead = i128::from(signed_ns(at, anchor.vblank)) + i128::from(latch.estimate());
    let periods = ((ahead + period_ns - 1) / period_ns).max(1);
    Some(anchor.seq.saturating_add(u64::try_from(periods).ok()?))
}

/// A planned vblank on a particular clock.
#[derive(Clone, Copy, Debug)]
struct Target {
    seq: u64,
    period: Duration,
    /// When the frame was to be committed.
    commit: Instant,
}

/// A committed frame awaiting or having its presentation feedback.
#[derive(Clone, Copy, Debug)]
struct Commit {
    frame: u64,
    at: Instant,
    /// Vblank the frame was planned for, when it was.
    target: Option<Target>,
    /// Vblank it was shown at, once feedback said.
    shown: Option<u64>,
}

/// Frames kept for feedback: more than the compositor ever has in flight.
const COMMITS: usize = 8;
/// Work durations the estimate looks at.
const WORK: usize = 8;
/// An anchor older than this is stale: the output stopped presenting (hidden,
/// discarded frames); the timer floor takes over until feedback resumes.
const FRESH: Duration = Duration::from_secs(1);

/// Feedback-driven state of the vblank lock: commit times, the latch window,
/// the last presented vblank, recent work durations.
#[derive(Debug, Default)]
pub(crate) struct VblankLock {
    latch: Option<Latch>,
    /// The last frame was committed in time and still missed its vblank. Once,
    /// that is a hitch of the compositor. More in a row mean that d grew.
    missed: bool,
    anchor: Option<Anchor>,
    commits: [Option<Commit>; COMMITS],
    work: [Duration; WORK],
    works: usize,
    /// Target of the planned, not yet committed frame.
    next_target: Option<Target>,
}

impl VblankLock {
    /// Forgets the vblank clock: a new divisor, period or surface. The time
    /// from an attempt to its commit does not depend on that clock and stays
    /// until [`Self::forget_work`].
    pub(crate) fn reset(&mut self) {
        *self = Self {
            work: self.work,
            works: self.works,
            ..Self::default()
        };
    }

    /// Forgets the work durations: attempts now start at another point of the frame.
    pub(crate) fn forget_work(&mut self) {
        self.work = [Duration::ZERO; WORK];
        self.works = 0;
    }

    pub(crate) fn has_plan(&self) -> bool {
        self.next_target.is_some()
    }

    pub(crate) fn clear_plan(&mut self) {
        self.next_target = None;
    }

    /// Frame `frame` was committed; its attempt started at `started` and the
    /// present returned at `completed` (no earlier than the commit).
    pub(crate) fn committed(&mut self, frame: u64, started: Instant, completed: Instant) {
        let commit = Commit {
            frame,
            at: completed,
            target: self.next_target.take(),
            shown: None,
        };
        let slot = usize::try_from(frame % COMMITS as u64).expect("below COMMITS");
        self.commits[slot] = Some(commit);
        self.work[self.works % WORK] = completed.saturating_duration_since(started);
        self.works = self.works.wrapping_add(1);
    }

    /// Frame `frame` was shown at vblank `seq`, at `vblank`.
    pub(crate) fn presented(&mut self, frame: u64, vblank: Instant, seq: u64, period: Duration) {
        let slot = usize::try_from(frame % COMMITS as u64).expect("below COMMITS");
        if let Some(commit) = self.commits[slot]
            .as_mut()
            .filter(|commit| commit.frame == frame)
        {
            let lead = signed_ns(vblank, commit.at);
            let period_ns = nanos(period);
            let in_time = commit
                .target
                .filter(|target| commit.at <= target.commit + period / 4);
            let missed = in_time.filter(|_| {
                self.latch
                    .is_some_and(|latch| latch.missed(lead, period_ns))
            });
            if let Some(target) = missed.filter(|_| !self.missed) {
                // A hitch says nothing of d and moves no later frame: they keep
                // their vblanks, and so their distance from each other.
                commit.shown = Some(target.seq.min(seq));
            } else {
                commit.shown = Some(seq);
                self.latch = Some(match self.latch {
                    Some(latch) => latch.observe(lead, period_ns),
                    None => Latch::from_lead(lead, period_ns),
                });
            }
            self.missed = missed.is_some();
        }
        if self.anchor.is_none_or(|anchor| seq >= anchor.seq) {
            self.anchor = Some(Anchor { vblank, seq });
        }
    }

    /// Median of the recent work durations.
    fn work(&self) -> Duration {
        let len = self.works.min(WORK);
        let mut recent = self.work;
        let recent = &mut recent[..len];
        recent.sort_unstable();
        recent.get(len / 2).copied().unwrap_or_default()
    }

    /// Work every one of the last [`WORK`] frames needed; zero until there are
    /// that many, so a slow first frame counts for nothing.
    pub(crate) fn least_work(&self) -> Duration {
        self.work.into_iter().min().unwrap_or_default()
    }

    /// The vblank the newest committed frame is, or will be, shown at: the
    /// reported one, never earlier than a plan on the same clock, or
    /// predicted from its commit time and d.
    fn newest_shown(&self, anchor: Anchor, latch: Latch, period: Duration) -> Option<u64> {
        let newest = self
            .commits
            .iter()
            .flatten()
            .max_by_key(|commit| commit.frame)?;
        let target = newest
            .target
            .filter(|target| !period_differs(target.period, period))
            .map(|target| target.seq);
        Some(match (newest.shown, target) {
            (Some(shown), Some(target)) => shown.max(target),
            (Some(shown), None) => shown,
            (None, Some(target)) => target,
            (None, None) => predicted(newest.at, anchor, latch, period)?,
        })
    }

    /// Drops the plan of the newest frame if its commit came too late for it.
    /// The next plan then counts from where the frame will be shown, without
    /// waiting for its feedback.
    pub(crate) fn void_missed_plan(&mut self, period: Duration) {
        let (Some(anchor), Some(latch)) = (self.anchor, self.latch) else {
            return;
        };
        if let Some(newest) = self
            .commits
            .iter_mut()
            .flatten()
            .max_by_key(|commit| commit.frame)
            && let Some(target) = newest.target
            && predicted(newest.at, anchor, latch, period).is_some_and(|seq| seq > target.seq)
        {
            newest.target = None;
        }
    }

    /// When to start the next attempt for a steady n refreshes per frame on
    /// `period`; `None` (keep the timer floor) without a fresh vblank anchor
    /// or a latch estimate.
    pub(crate) fn next(&mut self, n: u64, period: Duration, now: Instant) -> Option<Instant> {
        // An expired anchor must not leave the previous target on the timer path.
        self.clear_plan();
        let (anchor, latch) = (self.anchor?, self.latch?);
        if now.saturating_duration_since(anchor.vblank) > FRESH {
            return None;
        }
        let earliest = self.newest_shown(anchor, latch, period)?.saturating_add(n);
        let work = self.work();
        let plan = plan(
            anchor,
            earliest,
            period,
            latch.aim(nanos(period)),
            work,
            now,
        )?;
        self.next_target = Some(Target {
            seq: plan.seq,
            period,
            commit: plan.start + work,
        });
        Some(plan.start)
    }
}

#[cfg(test)]
#[path = "vblank_tests.rs"]
mod tests;
