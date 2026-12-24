//! A native present that blocks until the GPU has finished the frame (a driver
//! without explicit sync): the commit comes that long after the present call.

use super::*;

/// Block time of the present, ±0.2 ms: a light, a middle and a heavy frame.
const NATIVES: [(&str, Work); 3] = [
    ("0.2 ms", |_, _| Duration::from_micros(200)),
    ("2.25 ms", |_, sample| {
        Duration::from_nanos(2_050_000 + u64::from(sample % 400_001))
    }),
    ("5.4 ms", |_, sample| {
        Duration::from_nanos(5_200_000 + u64::from(sample % 400_001))
    }),
];
const REFRESHES_MHZ: [u32; 5] = [60_000, 120_000, 144_000, 165_000, 180_000];

/// Shown rate and 99th percentile hold, in refreshes, once the first frames are out.
fn steady(label: &str, scenario: Scenario) -> (f64, u32) {
    let shown = simulate(label, scenario).submissions;
    let shown = &shown[60..];
    let (first, last) = (&shown[0], &shown[shown.len() - 1]);
    let fps = count(shown.len() - 1) / (last.shown - first.shown).as_secs_f64();
    let mut holds: Vec<_> = shown
        .windows(2)
        .map(|pair| pair[1].vblank - pair[0].vblank)
        .collect();
    holds.sort_unstable();
    (fps, holds[holds.len() * 99 / 100])
}

/// Runs every case with and without a vblank counter. `expected` is the rate.
fn assert_rates(
    mode_mhz: u32,
    cap: u32,
    fps_mode: FpsMode,
    expected: f64,
    natives: &[(&str, Work)],
) {
    let period = refresh_period(Some(mode_mhz)).unwrap();
    let refresh = f64::from(mode_mhz) / 1_000.0;
    for has_counter in [true, false] {
        for &(name, native) in natives {
            let label =
                format!("{mode_mhz} mHz {cap} {fps_mode:?}, {name} (counter={has_counter})");
            let (fps, p99) = steady(
                &label,
                Scenario {
                    mode_mhz,
                    reported_refresh_ns: u32::try_from(period.as_nanos()).unwrap(),
                    cap,
                    fps_mode,
                    work: |_, sample| Duration::from_nanos(800_000 + u64::from(sample % 400_001)),
                    native,
                    latch: LATCH,
                    jitter: true,
                    held: true,
                    counter: constant_counter(has_counter),
                    duration: Duration::from_secs(30),
                    ..Scenario::cap_30()
                },
            );
            // Without a counter the timer waits out the variance of the block
            // time, and its phase slips by a refresh now and then.
            let (least, slip) = if has_counter { (0.998, 0) } else { (0.97, 1) };
            assert!(
                (expected * least..=expected * 1.001).contains(&fps),
                "{label}: {fps:.2} fps, expected {expected:.2}"
            );
            let hold = (refresh / expected - 0.001).ceil() as u32;
            assert!(
                p99 <= hold + slip,
                "{label}: p99 hold {p99}, expected {hold}"
            );
        }
    }
}

#[test]
fn a_blocking_present_keeps_the_cap() {
    for mode_mhz in REFRESHES_MHZ {
        for cap in [30, 60] {
            assert_rates(mode_mhz, cap, FpsMode::Cap, f64::from(cap), &NATIVES);
        }
        // Near the refresh rate, one frame in flight limits the heavy frame.
        for cap in [90, 120] {
            let expected = f64::from(cap).min(f64::from(mode_mhz) / 1_000.0);
            assert_rates(mode_mhz, cap, FpsMode::Cap, expected, &NATIVES[..2]);
        }
    }
}

#[test]
fn a_blocking_present_keeps_the_refresh_divisor() {
    for mode_mhz in REFRESHES_MHZ {
        for n in 2..=4 {
            let divisor = FpsMode::RefreshDivisor(RefreshDivisor::new(n).unwrap());
            let expected = f64::from(mode_mhz) / 1_000.0 / f64::from(n);
            assert_rates(mode_mhz, 240, divisor, expected, &NATIVES);
        }
    }
}

const DIVISORS: [(u32, u32); 5] = [
    (120_000, 2),
    (144_000, 2),
    (144_000, 3),
    (180_000, 2),
    (180_000, 3),
];

/// A divisor whose native present blocks for `native`, with the commit floor checked.
fn blocked(label: &str, (mode_mhz, n): (u32, u32), counter: bool, native: Work) -> Simulation {
    let period = refresh_period(Some(mode_mhz)).unwrap();
    let result = simulate(
        label,
        Scenario {
            mode_mhz,
            reported_refresh_ns: u32::try_from(period.as_nanos()).unwrap(),
            cap: 240,
            fps_mode: FpsMode::RefreshDivisor(RefreshDivisor::new(n).unwrap()),
            work: |_, _| Duration::from_millis(1),
            native,
            latch: LATCH,
            jitter: true,
            held: true,
            counter: constant_counter(counter),
            duration: Duration::from_secs(30),
            ..Scenario::cap_30()
        },
    );
    result.assert_commit_floors(|_, _| Some((n, period)));
    result
}

/// Every 13th frame blocks longer, from a fraction of a refresh to several. The
/// frames after it are not caught up: commits stay (n - 1/2) periods apart and
/// frames are not held for less than n refreshes.
#[test]
fn a_rare_heavy_frame_is_not_caught_up() {
    let heavy: [Work; 5] = [
        |frame, _| Duration::from_millis(if frame % 13 == 12 { 4 } else { 1 }),
        |frame, _| Duration::from_millis(if frame % 13 == 12 { 5 } else { 1 }),
        |frame, _| Duration::from_millis(if frame % 13 == 12 { 7 } else { 1 }),
        |frame, _| Duration::from_millis(if frame % 13 == 12 { 9 } else { 1 }),
        |frame, _| Duration::from_millis(if frame % 13 == 12 { 14 } else { 1 }),
    ];
    for (mode_mhz, n) in DIVISORS {
        for (has_counter, native) in [true, false]
            .into_iter()
            .flat_map(|counter| heavy.map(|native| (counter, native)))
        {
            let block = native(12, 0);
            let label = format!("{mode_mhz} mHz / {n}, rare {block:?} (counter={has_counter})");
            let result = blocked(&label, (mode_mhz, n), has_counter, native);
            // A block that ends right at the edge of the planned window can leave
            // the lock's estimate of it wrong for a frame.
            let holds: Vec<_> = result
                .submissions
                .windows(2)
                .map(|pair| pair[1].vblank - pair[0].vblank)
                .collect();
            let short = holds.iter().filter(|hold| **hold < n).count();
            assert!(
                holds.iter().all(|hold| hold + 1 >= n) && short * 100 <= holds.len(),
                "{label}: {short} short holds, {}",
                result.metrics
            );
        }
    }
}

/// Every second frame blocks for more than a refresh longer. No plan can be even
/// then, but a commit still counts its distance from the last commit, not from the
/// release of the frame that blocked.
#[test]
fn alternating_blocks_keep_the_commit_floor() {
    for (mode_mhz, n) in DIVISORS {
        for has_counter in [true, false] {
            let label = format!("{mode_mhz} mHz / {n}, alternating (counter={has_counter})");
            blocked(&label, (mode_mhz, n), has_counter, |frame, _| {
                Duration::from_millis(if frame % 2 == 0 { 7 } else { 1 })
            });
        }
    }
}

/// Work of an exact cap includes the rendering, a held frame's only the block.
/// After a mode change to a divisor the old durations must not release frames early.
#[test]
fn a_mode_change_from_an_exact_cap_to_a_divisor_keeps_the_interval() {
    let from = refresh_period(Some(144_000)).unwrap();
    let to = refresh_period(Some(180_000)).unwrap();
    let scenario = |mode_change| Scenario {
        mode_mhz: 144_000,
        reported_refresh_ns: u32::try_from(from.as_nanos()).unwrap(),
        cap: 60,
        work: |_, _| Duration::from_millis(4),
        native: |_, _| Duration::from_millis(1),
        latch: LATCH,
        held: true,
        duration: Duration::from_secs(4),
        mode_change,
        ..Scenario::cap_30()
    };
    // Just after a vblank, with no frame on its way to the screen.
    let label = "144 to 180 Hz at cap 60";
    let change = simulate(label, scenario(None)).submissions[120].shown + Duration::from_millis(2);
    let result = simulate(label, scenario(Some((change, 180_000))));
    let after = result
        .submissions
        .partition_point(|frame| frame.completed < change);
    let intervals: Vec<_> = result.submissions[after..after + 12]
        .windows(2)
        .map(|pair| pair[1].completed - pair[0].completed)
        .collect();
    assert!(
        intervals
            .iter()
            .all(|interval| *interval >= to * 3 - Duration::from_millis(1)),
        "{label}: {intervals:?}"
    );
}

/// Stamps of a driver without a counter: half on time, the others late by up to
/// 0.45 of a refresh at 180 Hz.
fn late_stamps(_: u64, sample: u32) -> Duration {
    Duration::from_nanos(u64::from((sample % 5_000_001).saturating_sub(2_500_000)))
}

#[test]
fn hardware_stamps_without_a_vblank_counter_hold_every_frame_evenly() {
    for (mode_mhz, n) in [
        (60_000, 2),
        (120_000, 2),
        (144_000, 3),
        (180_000, 2),
        (180_000, 3),
        (180_000, 6),
    ] {
        let period = refresh_period(Some(mode_mhz)).unwrap();
        for ((name, native), counts_frames) in NATIVES
            .into_iter()
            .flat_map(|native| [(native, false), (native, true)])
        {
            let label =
                format!("{mode_mhz} mHz / {n}, {name}, late stamps, counts_frames={counts_frames}");
            let result = simulate(
                &label,
                Scenario {
                    mode_mhz,
                    reported_refresh_ns: u32::try_from(period.as_nanos()).unwrap(),
                    cap: 240,
                    fps_mode: FpsMode::RefreshDivisor(RefreshDivisor::new(n).unwrap()),
                    work: |_, sample| Duration::from_nanos(800_000 + u64::from(sample % 400_001)),
                    native,
                    latch: LATCH,
                    jitter: true,
                    held: true,
                    counter: |_| false,
                    counts_frames,
                    stamps: Some(late_stamps),
                    duration: Duration::from_secs(30),
                    ..Scenario::cap_30()
                },
            );
            result.assert_commit_floors(|_, _| Some((n, period)));
            assert!(
                result.metrics.off_share <= 0.002,
                "{label}: {}",
                result.metrics
            );
        }
    }
}

/// A variable refresh shows a frame as soon as it is committed. If the output still
/// reports a fixed refresh, the stamps follow the commits and the cap must hold.
#[test]
fn stamps_that_follow_the_commits_keep_the_cap() {
    let refresh_ns = 5_555_556;
    let period = Duration::from_nanos(u64::from(refresh_ns));
    for block in [Duration::from_micros(200), Duration::from_millis(5)] {
        let base = Instant::now();
        let mut schedule = Schedule::new(base, 60, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(60, FpsMode::Cap, Some(180_000), None));
        schedule.held_commit = true;
        let mut feedback = PresentationFeedback::default();
        feedback.new_target();
        let mut now = base;
        let mut seed = 0x2545_f491;
        let frames = 3_000;
        for frame in 0..frames {
            let jitter = Duration::from_nanos(u64::from(lcg(&mut seed) % 500_001));
            let release = schedule.commit_deadline().unwrap().max(now) + jitter;
            let commit = release + block;
            let tag = feedback.tag(frame);
            feedback.committed(frame, true);
            assert!(schedule.completed(release, commit, PresentOutcome::Presented));
            now = commit + LATCH;
            let (seq, vblank) = feedback.vblank(tag, 0, refresh_ns, Some(now), true);
            feedback.presented(tag, seq, refresh_ns, vblank);
            feedback.take().unwrap().apply(&mut schedule, now);
        }
        let fps = f64::from(u32::try_from(frames).unwrap()) / (now - base).as_secs_f64();
        // The lock may run ahead by the 1 % clock tolerance of a cap.
        assert!((57.0..=60.6).contains(&fps), "{block:?}: {fps:.2} fps");
    }
}

/// The GPU needs 4 to 8 ms for a frame, by its clock at the moment. Waiting for it
/// in the present would move the commits by as much.
#[test]
fn a_gpu_of_changing_speed_does_not_move_the_commits() {
    for (mode_mhz, n) in [(120_000, 2), (144_000, 3), (180_000, 3), (180_000, 6)] {
        let period = refresh_period(Some(mode_mhz)).unwrap();
        for has_stamps in [true, false] {
            let label = format!("{mode_mhz} mHz / {n}, changing GPU (stamps={has_stamps})");
            let result = simulate(
                &label,
                Scenario {
                    mode_mhz,
                    reported_refresh_ns: u32::try_from(period.as_nanos()).unwrap(),
                    cap: 240,
                    fps_mode: FpsMode::RefreshDivisor(RefreshDivisor::new(n).unwrap()),
                    work: |_, sample| Duration::from_nanos(800_000 + u64::from(sample % 400_001)),
                    gpu: |frame, sample| {
                        let clock = if (frame / 7) % 2 == 0 { 4 } else { 7 };
                        Duration::from_millis(clock) + Duration::from_nanos(sample.into()) / 4_300
                    },
                    latch: LATCH,
                    jitter: true,
                    held: true,
                    counter: |_| false,
                    stamps: has_stamps.then_some(late_stamps),
                    duration: Duration::from_secs(30),
                    ..Scenario::cap_30()
                },
            );
            let steady = &result.submissions[60..];
            let mut intervals: Vec<_> = steady
                .windows(2)
                .map(|pair| pair[1].completed - pair[0].completed)
                .collect();
            intervals.sort_unstable();
            let p99 = intervals[intervals.len() * 99 / 100];
            let slack = Duration::from_micros(2_000);
            assert!(p99 <= period * n + slack, "{label}: p99 {p99:?}");
            let off = if has_stamps { 0.002 } else { 0.08 };
            assert!(
                result.metrics.off_share <= off,
                "{label}: {}",
                result.metrics
            );
        }
    }
}

/// The compositor misses a vblank now and then. The next frame is on time again, so
/// the commits stay even and the rate stays at the cap.
#[test]
fn a_hitch_of_the_compositor_does_not_move_the_next_frames() {
    let period = refresh_period(Some(180_000)).unwrap();
    let base = Instant::now();
    let mut schedule = Schedule::new(base, 60, Backend::Feedback);
    schedule.set_period(Some(period));
    schedule.set_pacing(pacing(60, FpsMode::Cap, Some(180_000), None));
    schedule.held_commit = true;
    let mut now = base;
    let mut shown = Vec::new();
    for frame in 0..1_000_u64 {
        let commit = schedule.commit_deadline().unwrap().max(now);
        assert!(schedule.completed(commit, commit, PresentOutcome::Presented));
        let ready = (commit + LATCH).duration_since(base).as_nanos();
        let hitch = u128::from(frame % 200 == 199);
        let seq = u64::try_from(ready.div_ceil(period.as_nanos()) + hitch).unwrap();
        now = base + period * u32::try_from(seq).unwrap();
        let vblank = crate::schedule::Shown {
            frame,
            vblank: now,
            seq,
        };
        schedule.presented_feedback(Some(period), None, Some(vblank), now);
        shown.push(seq);
    }
    let holds = shown[60..].windows(2).map(|pair| pair[1] - pair[0]);
    let uneven: Vec<_> = holds.filter(|hold| *hold != 3).collect();
    assert_eq!(uneven, [4, 2, 4, 2, 4, 2, 4, 2, 4]);
}
