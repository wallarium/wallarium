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
