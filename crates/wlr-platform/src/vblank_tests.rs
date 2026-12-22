use super::*;
use crate::schedule::{Schedule, Shown, pacing};
use crate::{FpsMode, PresentOutcome, RefreshDivisor};

const MS: i64 = 1_000_000;

#[test]
fn latch_narrows_while_consistent_and_follows_a_moved_latency() {
    let period = 8 * MS;
    // Shown 5 ms after the commit: 0 <= d <= 5 ms (d is never negative).
    let latch = Latch::from_lead(5 * MS, period);
    assert_eq!((latch.lo, latch.hi), (0, 5 * MS));
    // 10 ms: d >= 2 ms (it missed the vblank 2 ms after the commit).
    let latch = latch.observe(10 * MS, period);
    assert_eq!((latch.lo, latch.hi), (2 * MS, 5 * MS));
    assert_eq!(latch.aim(period), 3_500_000 + 4 * MS);
    // A frame shown 13 ms after its commit missed the vblank 5 ms after it:
    // d > 5 ms, against the known d <= 5 ms. d grew, just past 5 ms.
    let grown = latch.observe(13 * MS + 1, period);
    assert_eq!((grown.lo, grown.hi), (5 * MS + 1, 5 * MS + 1));
    // A frame shown 1 ms after its commit: d shrank to at most 1 ms.
    let shrunk = latch.observe(MS, period);
    assert_eq!((shrunk.lo, shrunk.hi), (MS, MS));
}

#[test]
fn plan_targets_whole_periods_from_the_anchor_and_skips_only_when_late() {
    let base = Instant::now();
    let period = Duration::from_millis(8);
    let anchor = Anchor {
        vblank: base + Duration::from_millis(100),
        seq: 1000,
    };
    let work = Duration::from_millis(2);
    // Three periods on, commit 6 ms before that vblank, start 2 ms before.
    let now = base + Duration::from_millis(101);
    let at = plan(anchor, 1003, period, 6 * MS, work, now).unwrap();
    assert_eq!(at.seq, 1003);
    assert_eq!(at.start, base + Duration::from_millis(100 + 24 - 6 - 2));
    // Up to half a period late still targets that vblank.
    let now = at.start + Duration::from_millis(4);
    assert_eq!(plan(anchor, 1003, period, 6 * MS, work, now).unwrap(), at);
    // Later than that: the next vblank, never an earlier one.
    let now = at.start + Duration::from_millis(5);
    let later = plan(anchor, 1003, period, 6 * MS, work, now).unwrap();
    assert_eq!(later.seq, 1004);
    assert_eq!(later.start, at.start + period);
}

#[test]
fn least_work_needs_a_full_window_and_outlives_the_clock() {
    let start = Instant::now();
    let mut lock = VblankLock::default();
    // A slow first frame, then 5 ms each.
    for (frame, work) in (0..).zip([500, 5, 5, 5, 5, 5, 5, 5]) {
        assert_eq!(lock.least_work(), Duration::ZERO, "frame {frame}");
        lock.committed(frame, start, start + Duration::from_millis(work));
    }
    assert_eq!(lock.least_work(), Duration::from_millis(5));
    lock.reset();
    assert_eq!(lock.least_work(), Duration::from_millis(5));
    // One faster frame bounds the next eight.
    lock.committed(8, start, start + Duration::from_millis(1));
    assert_eq!(lock.least_work(), Duration::from_millis(1));
}

#[test]
fn clock_instant_converts_by_one_reading() {
    let now = Instant::now() + Duration::from_secs(10);
    assert_eq!(
        clock_instant(5_000_000_000, 5_000_000_700, now),
        Some(now - Duration::from_nanos(700))
    );
    assert_eq!(
        clock_instant(5_000_000_700, 5_000_000_000, now),
        Some(now + Duration::from_nanos(700))
    );
}

/// Deterministic pseudo-random fractions in [0, 1).
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(self.0 >> 8) / f64::from(1_u32 << 24)
    }
}

/// How the synthetic output and loop behave.
#[derive(Clone, Copy)]
struct Model {
    refresh_mhz: u32,
    n: u32,
    /// Feedback carries vblank times (wp_presentation on a monotonic clock).
    vblank_times: bool,
    /// The frame callback goes with the buffer commit (one commit a frame)
    /// rather than being requested at `Schedule::callback_due`.
    callback_with_commit: bool,
}

/// Holds (refreshes per frame) of `frames` frames on a synthetic compositor,
/// driving the real [`Schedule`]: vblanks every period; a commit made at
/// least `d` before a vblank is shown at it; `d` switches between an idle
/// compositor (1.5 ms) and a busy one (a period less 0.5 ms) every 1500
/// frames; feedback arrives 1 ms after the vblank and reports it 0.7 ms
/// late; work before the commit takes 1.5-3.5 ms and every wake-up is
/// 0-0.5 ms late. A requested callback answers 1.6 ms later (idle niri),
/// one sent with the commit 0.3 ms after the frame's vblank.
fn holds(model: Model, frames: usize) -> Vec<u64> {
    let base = Instant::now();
    let mode = FpsMode::RefreshDivisor(RefreshDivisor::new(model.n).unwrap());
    let period = Duration::from_secs_f64(1000.0 / f64::from(model.refresh_mhz));
    let mut schedule = Schedule::new(base, 60);
    schedule.set_period(Some(period));
    schedule.set_pacing(pacing(60, mode, Some(model.refresh_mhz), None), true);
    let mut rng = Lcg(0x2545_f491);
    let mut now = base;
    let mut callback: Option<Instant> = None;
    let mut feedback: Vec<(Instant, Shown, Option<u64>)> = Vec::new();
    let mut last_seq: Option<(u64, u64)> = None;
    let mut seqs = Vec::with_capacity(frames);
    let period_ns = period.as_nanos();
    while seqs.len() < frames {
        let busy = (seqs.len() / 1500) % 2 == 1;
        let latch = if busy {
            period - Duration::from_micros(500)
        } else {
            Duration::from_micros(1500)
        };
        let wake = [
            callback,
            feedback.first().map(|event| event.0),
            (!model.callback_with_commit)
                .then(|| schedule.callback_due())
                .flatten(),
            schedule.permission.then_some(schedule.next_frame),
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("something to wait for");
        now = now.max(wake) + Duration::from_secs_f64(rng.next() * 0.000_5);
        if callback.is_some_and(|at| at <= now) {
            schedule.permission = true;
            callback = None;
        }
        while feedback.first().is_some_and(|event| event.0 <= now) {
            let (_, shown, held) = feedback.remove(0);
            schedule.presented_feedback(
                Some(period),
                held,
                model.vblank_times.then_some(shown),
                now,
            );
        }
        if schedule.ready(now) {
            let frame = schedule.frame_id();
            let started = now;
            now += Duration::from_secs_f64(0.001_5 + rng.next() * 0.002);
            assert!(schedule.completed(started, now, PresentOutcome::Presented));
            let earliest = (now + latch).duration_since(base).as_nanos();
            let mut seq = u64::try_from(earliest.div_ceil(period_ns)).unwrap();
            if let Some((_, previous)) = last_seq {
                seq = seq.max(previous + 1);
            }
            let vblank = base + period * u32::try_from(seq).unwrap();
            let held = last_seq
                .filter(|(previous_frame, _)| previous_frame + 1 == frame)
                .map(|(_, previous)| seq - previous);
            last_seq = Some((frame, seq));
            seqs.push(seq);
            feedback.push((
                vblank + Duration::from_millis(1),
                Shown {
                    frame,
                    vblank: vblank + Duration::from_micros(700),
                    seq,
                },
                held,
            ));
            if model.callback_with_commit {
                callback = Some(vblank + Duration::from_micros(300));
            }
        }
        if !model.callback_with_commit && schedule.take_callback_request(now) {
            callback = Some(now + Duration::from_micros(1600));
        }
    }
    seqs.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

/// Holds other than n after the first 50 frames, and the mean hold.
fn uneven(holds: &[u64], n: u32) -> (usize, f64) {
    let steady = &holds[50..];
    let off = steady.iter().filter(|hold| **hold != u64::from(n)).count();
    let mean = steady.iter().sum::<u64>() as f64 / steady.len() as f64;
    (off, mean)
}

const CASES: [(u32, u32); 4] = [(120_000, 2), (120_000, 3), (144_000, 2), (144_000, 3)];

#[test]
fn divisor_locked_to_vblanks_holds_exactly_n_over_ten_thousand_frames() {
    for (refresh_mhz, n) in CASES {
        let holds = holds(
            Model {
                refresh_mhz,
                n,
                vblank_times: true,
                callback_with_commit: true,
            },
            10_000,
        );
        let (off, mean) = uneven(&holds, n);
        // Six latency switches; each may cost a frame or two.
        assert!(
            off <= 12,
            "{refresh_mhz} mHz / {n}: {off} holds other than {n}, mean {mean:.4}"
        );
        assert!(
            holds[50..].iter().all(|hold| *hold + 1 >= u64::from(n)),
            "{refresh_mhz} mHz / {n}: a hold under n - 1"
        );
        assert!(
            (mean - f64::from(n)).abs() < 0.005,
            "{refresh_mhz} mHz / {n}: mean hold {mean:.4}"
        );
    }
}

#[test]
fn divisor_on_the_timer_floor_drifts_into_longer_holds() {
    // Today's path where feedback has no vblank times (or before this
    // decision): the floor runs n periods from the present return, the phase
    // drifts by the work and the wake-up each frame and crosses the latch
    // edge: holds of n + 1, a mean well above n.
    for (refresh_mhz, n) in CASES {
        let holds = holds(
            Model {
                refresh_mhz,
                n,
                vblank_times: false,
                callback_with_commit: false,
            },
            10_000,
        );
        let (off, mean) = uneven(&holds, n);
        assert!(
            off > 500 && mean > f64::from(n) + 0.05,
            "{refresh_mhz} mHz / {n}: {off} uneven, mean {mean:.4}"
        );
    }
}

/// A stamp made `late` after its vblank, as measured on a driver without a counter:
/// about half of them on time, the rest up to 0.45 of a period late.
fn stamped_late(rng: &mut Lcg, period: Duration) -> Duration {
    let late = rng.next();
    period.mul_f64((late - 0.5).max(0.0) * 0.9)
}

#[test]
fn stamps_number_vblanks_despite_lateness_and_period_error() {
    let reported = Duration::from_nanos(5_555_568);
    // 20 ppm off the reported period.
    let real_ns = 5_555_679_u64;
    let base = Instant::now();
    let mut rng = Lcg(0x2545_f491);
    let mut clock = VblankClock::default();
    let mut vblank = 0_u64;
    let mut offset = None;
    for frame in 0..20_000 {
        // A missed vblank now and then, and a pause of three seconds.
        vblank += match frame % 1_000 {
            999 => 540,
            step if step % 13 == 0 => 4,
            _ => 3,
        };
        let at = base + Duration::from_nanos(vblank * real_ns);
        let seen = clock
            .number(at + stamped_late(&mut rng, reported), None, Some(reported))
            .unwrap();
        // The first accurate stamp fixes the phase and the number.
        if frame < 16 {
            continue;
        }
        let first = *offset.get_or_insert(vblank - seen.seq);
        assert_eq!(vblank - seen.seq, first, "frame {frame}");
        // One stamp after the pause says nothing of its own lateness.
        if (17..999).contains(&(frame % 1_000)) {
            let error = signed_ns(seen.vblank, at).abs();
            assert!(error < 400_000, "frame {frame}: {error} ns off");
        }
    }
}

#[test]
fn stamps_off_the_grid_give_no_number() {
    let period = Duration::from_millis(8);
    let mut at = Instant::now();
    let mut rng = Lcg(0x2545_f491);
    let mut clock = VblankClock::default();
    let mut numbered = 0;
    for frame in 0..1_000 {
        at += period * 2 + period.mul_f64(rng.next());
        if frame >= 16 && clock.number(at, None, Some(period)).is_some() {
            numbered += 1;
        }
    }
    assert!(
        numbered < 100,
        "{numbered} of 984 free-running stamps numbered"
    );
    assert_eq!(clock.number(at, None, None), None, "unknown refresh");
}

#[test]
fn numbers_go_on_between_counters_and_stamps() {
    let start = Instant::now();
    let period = Duration::from_millis(8);
    let mut clock = VblankClock::default();
    let mut number = |refreshes: u32, counter, grid| {
        let at = start + period * refreshes;
        let anchor = clock.number(at, counter, grid).unwrap();
        assert_eq!(anchor.vblank, at);
        anchor.seq
    };
    assert_eq!(number(0, Some(1_000), None), 1_000);
    assert_eq!(number(3, Some(1_003), None), 1_003);
    // The counter is gone, the stamps are on the grid.
    assert_eq!(number(6, None, Some(period)), 1_006);
    // A counter of frames does not override them.
    assert_eq!(number(9, Some(7), Some(period)), 1_009);
    // It counts alone once the refresh is unknown, and numbers never go back.
    assert_eq!(number(12, Some(10), None), 1_012);
    // Two frames never share a number, and a new period counts its own refreshes.
    assert_eq!(number(12, None, Some(period)), 1_013);
    assert_eq!(number(16, None, Some(period * 2)), 1_015);
}
