//! `cap` as an exact average (decision `power/cap-exact-average`), on
//! deterministic simulated vblanks driving the real [`Schedule`] through
//! [`apply_rate`]: the frame-callback request, the callback, the attempt and
//! the commit it latches.

use super::*;
use crate::platform::apply_rate;
use crate::{OutputMode, PointerPolicy, RunOptions, StopToken};

fn options(max_fps: u32, fps_mode: FpsMode) -> RunOptions {
    RunOptions {
        pointer_policy: PointerPolicy::Passthrough,
        mode: OutputMode::Background {
            output: "sim-0".into(),
        },
        duration: None,
        max_fps,
        fps_mode,
        stop: StopToken::default(),
        hold: crate::SurfaceHold::default(),
        compositor_ipc: None,
    }
}

/// How the compositor answers a frame-callback request.
#[derive(Clone, Copy, Debug)]
enum Callbacks {
    /// Frames in flight: callbacks come once per vblank, each offset by a
    /// deterministic uniform `±jitter` of a period, and the request is answered
    /// by the first callback after it (never the one being handled). A commit on the callback of vblank v is
    /// shown at v.
    Phased { jitter: f64 },
    /// niri on an idle output: a request made while nothing is queued is
    /// answered `delay` plus a uniform `0..extra` later (at the latching vblank
    /// while a commit is still queued); the work before the commit takes a
    /// uniform `0..work`, and a commit is shown at the first free vblank after
    /// it (FIFO). The schedule is charged with the native submission (the
    /// commit), as `complete_attempt` does with `last_submission_time`.
    Idle {
        delay: Duration,
        extra: Duration,
        work: Duration,
    },
    /// The same compositor behind a backend without presentation feedback: the
    /// loop blocks for the work, and the schedule is charged from the attempt's
    /// start.
    Timer {
        delay: Duration,
        extra: Duration,
        work: Duration,
    },
}

/// Deterministic uniform `0..1`.
struct Lcg(u32);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.0 >> 8) / f64::from(1_u32 << 24)
    }
}

/// The least time between two iterations of a loop that was blocked.
const TICK: Duration = Duration::from_nanos(1);

/// What a simulated run shows.
#[derive(Debug)]
struct Run {
    /// Vblank index showing each committed frame.
    shown: Vec<u64>,
    /// Vblanks per second.
    refresh: f64,
    /// Loop wakeups: callback arrivals, callback requests and timer deadlines.
    wakeups: u64,
}

impl Run {
    fn holds(&self) -> Vec<u64> {
        self.shown
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect()
    }
    /// Frames per second over the whole run.
    fn fps(&self) -> f64 {
        let span = (self.shown.last().unwrap() - self.shown[0]) as f64 / self.refresh;
        (self.shown.len() - 1) as f64 / span
    }
    /// Most frames shown within any one second of vblanks.
    fn max_per_second(&self) -> usize {
        let window = self.refresh.round() as u64;
        (0..self.shown.len())
            .map(|first| {
                self.shown[first..]
                    .iter()
                    .take_while(|vblank| **vblank < self.shown[first] + window)
                    .count()
            })
            .max()
            .unwrap()
    }
    /// Distinct holds and how many frames had each.
    fn histogram(&self) -> Vec<(u64, usize)> {
        let mut counts = std::collections::BTreeMap::new();
        for hold in self.holds() {
            *counts.entry(hold).or_insert(0) += 1;
        }
        counts.into_iter().collect()
    }
}

/// Runs `seconds` of `refresh_mhz` vblanks with `max_fps`/`mode` and the
/// `reduce` cap `cap`.
fn simulate(
    refresh_mhz: u32,
    max_fps: u32,
    mode: FpsMode,
    cap: Option<u32>,
    callbacks: Callbacks,
    seconds: u32,
) -> Run {
    let base = Instant::now();
    let refresh = f64::from(refresh_mhz) / 1000.0;
    // The period the schedule uses, so whole periods line up exactly.
    let period = refresh_period(Some(refresh_mhz)).unwrap();
    let period_ns = period.as_nanos() as f64;
    let vblank = |index: u64| base + period * u32::try_from(index).unwrap();
    // First vblank at or after `at`.
    let vblank_after = |at: Instant| {
        let index = at.saturating_duration_since(base).as_nanos() / period.as_nanos();
        let index = u64::try_from(index).unwrap();
        if vblank(index) < at { index + 1 } else { index }
    };
    let end = vblank(u64::from(seconds) * refresh.round() as u64);
    let blocks = matches!(callbacks, Callbacks::Timer { .. });
    let backend = if blocks {
        Backend::Callbacks
    } else {
        Backend::Feedback
    };
    let mut schedule = Schedule::new(base, max_fps, backend);
    apply_rate(
        &mut schedule,
        &options(max_fps, mode),
        Some(refresh_mhz),
        cap,
    );
    let mut random = Lcg(0x2545_f491);
    let jitter_of = |index: u64, jitter: f64| {
        // One fixed offset per vblank.
        let mut lcg = Lcg((index as u32).wrapping_mul(0x9e37_79b9) ^ 0x2545_f491);
        lcg.next();
        (lcg.next() - 0.5) * 2.0 * jitter
    };
    let mut now = base;
    let mut callback: Option<(Instant, Option<u64>)> = None;
    let mut shown: Vec<u64> = Vec::new();
    let mut wakeups = 0;
    while now < end {
        wakeups += 1;
        let mut on_vblank = None;
        if let Some((at, index)) = callback
            && at <= now
        {
            callback = None;
            schedule.permission = true;
            on_vblank = index;
        }
        if schedule.ready(now) {
            let (commit, index) = match callbacks {
                Callbacks::Phased { .. } => (now, on_vblank.unwrap_or_else(|| vblank_after(now))),
                Callbacks::Idle { work, .. } | Callbacks::Timer { work, .. } => {
                    let commit = now + work.mul_f64(random.next());
                    let free = shown.last().map_or(0, |last| last + 1);
                    (commit, vblank_after(commit).max(free))
                }
            };
            let anchor = match callbacks {
                Callbacks::Phased { .. } | Callbacks::Timer { .. } => now,
                Callbacks::Idle { .. } => commit,
            };
            assert!(schedule.completed(anchor, commit, PresentOutcome::Presented));
            shown.push(index);
            if blocks {
                now = commit;
            }
        }
        if schedule.take_callback_request(now) {
            callback = Some(match callbacks {
                Callbacks::Phased { jitter } => {
                    let mut index = vblank_after(now).saturating_sub(1);
                    loop {
                        let at = vblank(index);
                        let offset = jitter_of(index, jitter) * period_ns;
                        let at = if offset >= 0.0 {
                            at + Duration::from_nanos(offset as u64)
                        } else {
                            at - Duration::from_nanos((-offset) as u64)
                        };
                        // A later vblank than the one showing the last frame.
                        if at > now && shown.last().is_none_or(|last| index > *last) {
                            break (at, Some(index));
                        }
                        index += 1;
                    }
                }
                Callbacks::Idle { delay, extra, .. } | Callbacks::Timer { delay, extra, .. } => {
                    let queued = shown.last().filter(|last| vblank(**last) > now);
                    let at = queued.map_or(now + delay, |last| vblank(*last));
                    (at + extra.mul_f64(random.next()), None)
                }
            });
        }
        let next = [
            callback.map(|(at, _)| at),
            schedule.callback_due(),
            schedule.permission.then_some(schedule.next_frame),
        ]
        .into_iter()
        .flatten()
        // What came due while the loop was blocked is next at once.
        .map(|at| if blocks { at.max(now + TICK) } else { at })
        .filter(|at| *at > now)
        .min();
        now = next.unwrap_or(end);
    }
    Run {
        shown,
        refresh,
        wakeups,
    }
}

const STEADY: Callbacks = Callbacks::Phased { jitter: 0.0 };
const JITTER: Callbacks = Callbacks::Phased { jitter: 0.2 };

#[test]
fn exact_cap_144_hz_cap_100_averages_100_with_holds_of_one_and_two() {
    let run = simulate(144_000, 100, FpsMode::Cap, None, STEADY, 10);
    let fps = run.fps();
    eprintln!("144 Hz cap 100: {fps:.3} fps, holds {:?}", run.histogram());
    assert!(
        (99.0..=101.0).contains(&fps),
        "fps {fps}, {:?}",
        run.histogram()
    );
    assert!(
        (fps - 100.0).abs() < 1.0,
        "long-window error over 1 %: {fps}"
    );
    assert!(run.max_per_second() <= 100, "{}", run.max_per_second());
    assert!(
        run.holds().iter().all(|hold| (1..=2).contains(hold)),
        "{:?}",
        run.histogram()
    );
}

#[test]
fn exact_cap_whole_refresh_cases_are_even() {
    for (refresh_mhz, fps, every) in [
        // A dirty refresh 0.001 Hz above the cap: every refresh, never a 2.
        (144_001, 144, 1),
        (144_000, 144, 1),
        (59_940, 60, 1),
        (60_000, 30, 2),
        (144_000, 72, 2),
        (120_000, 60, 2),
        // A cap above the refresh: every refresh.
        (60_000, 144, 1),
    ] {
        let run = simulate(refresh_mhz, fps, FpsMode::Cap, None, STEADY, 5);
        assert!(
            run.holds().iter().all(|hold| *hold == every),
            "{refresh_mhz} mHz cap {fps}: {:?}",
            run.histogram()
        );
    }
}

#[test]
fn exact_cap_under_callback_jitter_stays_within_the_cap() {
    for (refresh_mhz, fps) in [
        (144_000, 100),
        (144_000, 60),
        (144_000, 143),
        (120_000, 50),
        (165_000, 100),
        (60_000, 144),
        (60_000, 50),
        (240_000, 100),
    ] {
        let run = simulate(refresh_mhz, fps, FpsMode::Cap, None, JITTER, 10);
        let limit = f64::from(fps).min(f64::from(refresh_mhz) / 1000.0);
        let label = format!("{refresh_mhz} mHz cap {fps}: {:?}", run.histogram());
        let rate = run.fps();
        eprintln!(
            "{label}: {rate:.2} fps, {:.0} wakeups/s",
            run.wakeups as f64 / 10.0
        );
        assert!(rate <= limit * 1.001, "{label}: {rate}");
        assert!(rate >= limit * 0.98, "{label}: {rate}");
        // At most two over in a second: a frame rounded or called back late
        // and the next one on time (decision `power/cap-exact-average`).
        assert!(run.max_per_second() <= fps as usize + 2, "{label}");
    }
}

/// The guarantee of decision `power/cap-divisor-upper-bound-floor`, kept for
/// the exact cap: whatever the idle-compositor callback timing and the work
/// before the commit, the average stays at most `fps` (at least 98 % of it),
/// every frame is shown for ⌊R/fps⌋ or ⌈R/fps⌉ refreshes, and the loop wakes
/// about twice a frame.
#[test]
fn exact_cap_is_an_upper_bound_on_an_idle_compositor() {
    for (refresh_mhz, fps) in [
        (144_000, 100),
        (120_000, 50),
        (144_000, 60),
        (120_000, 100),
        (120_000, 90),
    ] {
        let refresh = f64::from(refresh_mhz) / 1000.0;
        let idle = Callbacks::Idle {
            delay: Duration::from_micros(1600),
            extra: Duration::from_secs_f64(0.4 / refresh),
            work: Duration::from_millis(3),
        };
        let run = simulate(refresh_mhz, fps, FpsMode::Cap, None, idle, 10);
        let label = format!("{refresh_mhz} mHz cap {fps}: {:?}", run.histogram());
        let rate = run.fps();
        eprintln!(
            "{label}: {rate:.2} fps, {:.0} wakeups/s",
            run.wakeups as f64 / 10.0
        );
        assert!(rate <= f64::from(fps) * 1.001, "{label}: {rate}");
        assert!(rate >= f64::from(fps) * 0.99, "{label}: {rate}");
        assert!(run.max_per_second() <= fps as usize + 2, "{label}");
        let low = (refresh / f64::from(fps)).floor() as u64;
        assert!(
            run.holds()
                .iter()
                .all(|hold| (low..=low + 1).contains(hold)),
            "{label}"
        );
        // About two wakeups a frame: the callback request at the deadline and
        // the callback itself; now and then a third for the present floor.
        let per_second = run.wakeups as f64 / 10.0;
        assert!(
            per_second <= 2.25 * f64::from(fps) + 10.0,
            "{label}: {per_second} wakeups/s"
        );
    }
}

/// Without presentation feedback a frame at every refresh takes one wakeup, its
/// callback. A cap below the refresh takes two: for the callback and for the
/// frame, which also requests the next callback or falls on its answer. Only a
/// late loop takes one more. The frames come at the rate meanwhile.
#[test]
fn a_cap_without_feedback_takes_few_wakeups_a_frame() {
    for (refresh_mhz, fps, wakeups) in [
        (120_000, 180, 1.0),
        (60_000, 60, 1.0),
        (120_000, 60, 2.0),
        (144_000, 60, 2.0),
    ] {
        for work in [300, 1_000, 3_000].map(Duration::from_micros) {
            let timer = Callbacks::Timer {
                delay: Duration::from_micros(1600),
                extra: Duration::ZERO,
                work,
            };
            let run = simulate(refresh_mhz, fps, FpsMode::Cap, None, timer, 10);
            let label = format!("{refresh_mhz} mHz cap {fps}, work {work:?}");
            let per_frame = run.wakeups as f64 / run.shown.len() as f64;
            eprintln!("{label}: {per_frame:.3} wakeups a frame");
            assert!(
                per_frame <= wakeups + 0.05,
                "{label}: {per_frame:.3} wakeups a frame"
            );
            let expected = (f64::from(refresh_mhz) / 1000.0).min(f64::from(fps));
            let rate = run.fps();
            assert!(rate >= expected * 0.99, "{label}: {rate:.2} fps");
        }
    }
}

/// Without presentation feedback the cap still limits the average and is reached,
/// with callback jitter and variable work. On a timer-only divisor, a change in
/// commit phase can shift the scanout by one refresh in either direction. An exact
/// cap allows for the least recent work, so only a frame faster than all of those
/// can be a refresh early.
#[test]
fn a_cap_without_feedback_is_an_upper_bound_that_is_reached() {
    let divisor = |n| FpsMode::RefreshDivisor(RefreshDivisor::new(n).unwrap());
    for (refresh_mhz, fps, mode) in [
        (120_000, 60, divisor(2)),
        (120_000, 60, divisor(3)),
        (120_000, 40, FpsMode::Cap),
        (120_000, 60, FpsMode::Cap),
        (120_000, 50, FpsMode::Cap),
        (120_000, 100, FpsMode::Cap),
        (120_000, 90, FpsMode::Cap),
        (144_000, 60, divisor(2)),
        (144_000, 60, divisor(3)),
        (144_000, 72, FpsMode::Cap),
        (144_000, 100, FpsMode::Cap),
        (144_000, 60, FpsMode::Cap),
    ] {
        let refresh = f64::from(refresh_mhz) / 1000.0;
        let timer = Callbacks::Timer {
            delay: Duration::from_micros(1600),
            extra: Duration::from_secs_f64(0.4 / refresh),
            work: Duration::from_millis(3),
        };
        let run = simulate(refresh_mhz, fps, mode, None, timer, 300);
        let pacing = pacing(fps, mode, Some(refresh_mhz), None);
        let nominal = pacing.nominal().as_secs_f64().recip();
        let ratio = refresh / nominal;
        let exact = matches!(pacing, Pacing::Grid { .. });
        let low = if exact { ratio.floor() } else { ratio.round() } as u64;
        let rate = run.fps();
        let label = format!("{refresh_mhz} mHz {mode:?} {fps}: {:?}", run.histogram());
        eprintln!("{label}: {rate:.2} of {nominal:.2} fps");
        assert!(rate <= nominal * 1.002, "{label}: {rate}");
        assert!(rate >= nominal * 0.98, "{label}: {rate}");
        let holds = run.holds();
        assert!(holds.iter().all(|hold| hold + 1 >= low), "{label}");
        let early = holds.iter().filter(|hold| **hold < low).count();
        assert!(early * 1000 <= holds.len(), "{label}: {early} early frames");
        if !exact {
            assert!(holds.iter().all(|hold| *hold == low), "{label}");
        }
    }
}

/// A late callback must not cost the grid its phase: with a step under 1.5
/// periods the attempt (the idle answer, up to 0.4-0.6 of a period of
/// callback jitter and 3-5 ms of work before the native submission) often
/// lands after the next deadline. Re-anchoring there with the submission as
/// the new target lost most of a period each time (120 Hz cap 100: 98.2 and
/// 97.7 a second here, 93 measured); keeping the phase holds the rate within
/// 1 % of the cap (decision `power/cap-exact-average`).
#[test]
fn exact_cap_keeps_its_rate_when_callbacks_come_late() {
    for (extra, work) in [(0.6, 3), (0.4, 5)] {
        for (refresh_mhz, fps) in [(144_000, 100), (120_000, 100), (120_000, 90)] {
            let refresh = f64::from(refresh_mhz) / 1000.0;
            let late = Callbacks::Idle {
                delay: Duration::from_micros(1600),
                extra: Duration::from_secs_f64(extra / refresh),
                work: Duration::from_millis(work),
            };
            let run = simulate(refresh_mhz, fps, FpsMode::Cap, None, late, 10);
            let label = format!(
                "{refresh_mhz} mHz cap {fps}, extra {extra} P, work {work} ms: {:?}",
                run.histogram()
            );
            let rate = run.fps();
            eprintln!("{label}: {rate:.2} fps");
            assert!(rate <= f64::from(fps) * 1.001, "{label}: {rate}");
            assert!(rate >= f64::from(fps) * 0.99, "{label}: {rate}");
            assert!(run.max_per_second() <= fps as usize + 2, "{label}");
        }
    }
}

/// The hostile pattern of the exact cap's window bound: every 13th frame is
/// attempted just before the next frame's target (past its deadline, so the
/// grid keeps its phase), and the frames after it follow a refresh apart
/// until they are back on their deadlines. A second that starts at a late
/// frame k reaches the on-time frame k + fps + 1 (13 divides neither fps nor
/// fps + 1, and the catch-up after the previous late frame is over by then):
/// fps + 2 frames, never more, and the mean stays at most fps (decision
/// `power/cap-exact-average`).
#[test]
fn exact_cap_window_bound_under_a_late_then_on_time_pattern() {
    for (refresh_mhz, fps) in [(120_000, 100), (144_000, 100), (120_000, 90)] {
        let base = Instant::now();
        let period = refresh_period(Some(refresh_mhz)).unwrap();
        let step = Duration::from_secs_f64(1.0 / f64::from(fps));
        let mut schedule = Schedule::new(base, fps, Backend::Feedback);
        apply_rate(
            &mut schedule,
            &options(fps, FpsMode::Cap),
            Some(refresh_mhz),
            None,
        );
        let end = base + Duration::from_secs(10);
        let mut attempts = Vec::new();
        let mut now = base;
        while now < end {
            schedule.permission = true;
            assert!(schedule.ready(now), "{refresh_mhz} mHz cap {fps}");
            assert!(schedule.completed(now, now, PresentOutcome::Presented));
            attempts.push(now);
            let deadline = schedule.next_frame;
            // Never two attempts closer than a refresh: one callback each.
            let earliest = deadline.max(now + period);
            now = if attempts.len() % 13 == 0 {
                // Just before the target of the frame after this one.
                earliest.max(deadline + step + period / 2 - Duration::from_micros(10))
            } else {
                earliest
            };
        }
        let second = Duration::from_secs(1);
        let most = (0..attempts.len())
            .map(|first| {
                attempts[first..]
                    .iter()
                    .take_while(|at| **at < attempts[first] + second)
                    .count()
            })
            .max()
            .unwrap();
        let label = format!(
            "{refresh_mhz} mHz cap {fps}: {} frames in 10 s, at most {most} in 1 s",
            attempts.len()
        );
        eprintln!("{label}");
        assert!(attempts.len() <= 10 * fps as usize + 2, "{label}");
        assert!(most <= fps as usize + 2, "{label}");
        assert!(
            most > fps as usize,
            "the pattern reaches the bound: {label}"
        );
    }
}

#[test]
fn reduce_takes_the_exact_path_too() {
    // Divisor 1 on 144 Hz reduced to 100: 100 a second, not 72.
    let one = FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap());
    let run = simulate(144_000, 60, one, Some(100), STEADY, 10);
    assert!((99.0..=101.0).contains(&run.fps()), "{:?}", run.histogram());
    // A reduce cap that is a whole number of refreshes stays even.
    let run = simulate(60_000, 60, FpsMode::Cap, Some(15), STEADY, 5);
    assert!(
        run.holds().iter().all(|hold| *hold == 4),
        "{:?}",
        run.histogram()
    );
    // A divisor already slower than the reduce cap keeps its own spacing.
    let two = FpsMode::RefreshDivisor(RefreshDivisor::new(2).unwrap());
    let run = simulate(144_000, 60, two, Some(100), STEADY, 5);
    assert!(
        run.holds().iter().all(|hold| *hold == 2),
        "{:?}",
        run.histogram()
    );
    // The cap and reduce: the lower one wins.
    let run = simulate(144_000, 100, FpsMode::Cap, Some(60), STEADY, 10);
    assert!((59.4..=60.6).contains(&run.fps()), "{:?}", run.histogram());
}
