//! SceneScript tick cadence and `frametime` under a playback rate, on
//! simulated time: no worker or real-time waits.

use std::time::{Duration, Instant};

use wlr_control::protocol::PlaybackRate;

use super::{Clock, TickCadence, TickSample, frametime};

const INTERVAL: Duration = Duration::from_millis(1000 / 30);

fn rate(hundredths: u16) -> PlaybackRate {
    PlaybackRate::from_hundredths(hundredths).expect("test rates are on the schema grid")
}

fn wall_ticks(
    rate: PlaybackRate,
    frame_interval: Duration,
    services: impl IntoIterator<Item = Duration>,
) -> Vec<f64> {
    tick_times(rate, frame_interval, [], services)
}

/// Simulates an idle worker at each frame or routine wakeup.
fn tick_times(
    rate: PlaybackRate,
    frame_interval: Duration,
    frames: impl IntoIterator<Item = Duration>,
    services: impl IntoIterator<Item = Duration>,
) -> Vec<f64> {
    let mut ticks = Vec::new();
    let mut cadence = TickCadence::new(frame_interval);
    let start = Instant::now();
    let mut samples: Vec<_> = frames
        .into_iter()
        .map(|at| TickSample::Presentation(start + at))
        .chain(
            services
                .into_iter()
                .map(|at| TickSample::Routine(start + at)),
        )
        .collect();
    samples.sort_by_key(|sample| sample.at());
    for sample in samples {
        let runtime = crate::playback_rate::media_span(rate, sample.at() - start).as_secs_f64();
        if cadence.due(Clock::Wall, runtime, sample) {
            cadence.sent(Clock::Wall, runtime, sample);
            ticks.push(runtime);
        }
    }
    ticks
}

#[test]
fn live_ticks_keep_their_wall_cadence_at_every_rate() {
    let frame = Duration::from_secs(1) / 120;
    let ticks = |rate| wall_ticks(rate, frame, (0..120).map(|k| frame * k));
    let counts = [25, 100, 400].map(|hundredths| ticks(rate(hundredths)).len());
    assert_eq!(counts[0], counts[1], "0.25x vs 1x");
    assert_eq!(counts[2], counts[1], "4x vs 1x");
    assert_eq!(counts[1], 120, "one tick per 120 Hz frame");
    // At 2x the runtime of the ticks covers twice the scene time.
    let normal = ticks(PlaybackRate::NORMAL);
    let double = ticks(rate(200));
    let last = |ticks: &[f64]| *ticks.last().expect("ticks");
    assert!((last(&double) - 2.0 * last(&normal)).abs() < 1e-9);
}

#[test]
fn live_ticks_follow_a_144_hz_output() {
    let frame = Duration::from_secs(1) / 144;
    let ticks = wall_ticks(PlaybackRate::NORMAL, frame, (0..144).map(|k| frame * k));
    assert_eq!(ticks.len(), 144);
}

#[test]
fn a_30_fps_cap_limits_ticks_with_144_hz_service() {
    let frame = Duration::from_secs(1) / 30;
    let service = Duration::from_secs(1) / 144;
    let ticks = wall_ticks(PlaybackRate::NORMAL, frame, (0..144).map(|k| service * k));
    assert_eq!(ticks.len(), 30);
}

#[test]
fn a_15_fps_reduce_limits_ticks_with_34_ms_audio_service() {
    let frame = Duration::from_secs(1) / 15;
    let audio = Duration::from_millis(34);
    let ticks = wall_ticks(PlaybackRate::NORMAL, frame, (0..30).map(|k| audio * k));
    assert!((14..=15).contains(&ticks.len()), "{} ticks", ticks.len());
}

#[test]
fn alternating_early_and_late_frames_each_tick() {
    let frame = Duration::from_millis(10);
    let services = (0..100).map(|k| frame * k - frame / 10 * (k % 2));
    let ticks = wall_ticks(PlaybackRate::NORMAL, frame, services);
    assert_eq!(ticks.len(), 100);
}

#[test]
fn live_tick_follows_present_slots_under_jitter() {
    let interval = Duration::from_millis(10);
    let normal = PlaybackRate::NORMAL;
    let frames =
        [0, 11_000, 20_000, 28_500, 44_500, 50_000, 200_000, 210_000].map(Duration::from_micros);
    let mut services = frames.to_vec();
    // The sound wakeup at 34 ms, a poll just after the late frame, and
    // polls during the first resumed interval leave the tick times intact.
    services.extend([29_000, 34_000, 45_500, 201_000, 205_000].map(Duration::from_micros));
    services.sort_unstable();
    assert_eq!(
        wall_ticks(normal, interval, services),
        frames.map(|frame| frame.as_secs_f64()),
        "every jittered frame gets a tick and resuming admits a single tick"
    );

    // A 100 Hz cap on 144 Hz rounds each target to the nearest refresh.
    // Successive frames hold for one or two refreshes, with callback jitter.
    let refresh = Duration::from_secs(1) / 144;
    let frames: Vec<_> = (0..100)
        .map(|slot| {
            let at = refresh * ((slot * 144 + 50) / 100);
            match slot % 3 {
                1 => at - refresh / 5,
                2 => at + refresh / 5,
                _ => at,
            }
        })
        .collect();
    let ticks = tick_times(normal, interval, frames.iter().copied(), []);
    let expected: Vec<_> = frames.iter().map(Duration::as_secs_f64).collect();
    assert_eq!(
        ticks, expected,
        "the exact cap admits every refresh-rounded slot"
    );

    let services = (1..30).map(|k| Duration::from_millis(34 * k));
    assert_eq!(
        tick_times(normal, interval, frames, services),
        ticks,
        "34 ms audio wakeups add no ticks to the capped cadence"
    );
}

#[test]
fn live_tick_cap_50_on_60hz_ticks_every_presented_frame() {
    assert_cap_ticks_every_presented_frame(50);
}

#[test]
fn live_tick_cap_40_on_60hz_ticks_every_presented_frame() {
    assert_cap_ticks_every_presented_frame(40);
}

fn assert_cap_ticks_every_presented_frame(cap: u32) {
    const REFRESH_HZ: u32 = 60;
    let second = Duration::from_secs(1);
    let frames = (0..cap).map(|slot| {
        // Each cap slot lands on the refresh at or just before its target.
        let refresh = slot * REFRESH_HZ / cap;
        second * refresh / REFRESH_HZ
    });
    let expected: Vec<_> = frames.clone().map(|frame| frame.as_secs_f64()).collect();
    let sound_wakeups = (1..30).map(|wake| Duration::from_millis(34 * wake));
    let ticks = tick_times(PlaybackRate::NORMAL, second / cap, frames, sound_wakeups);
    assert_eq!(ticks.len(), cap as usize);
    assert_eq!(ticks, expected, "only presented frames tick at {cap} fps");
}

#[test]
fn live_tick_resumes_without_catch_up_and_services_without_frames() {
    let interval = Duration::from_millis(10);
    let frames = [0, 10, 200, 210].map(Duration::from_millis);
    let services = [201, 205, 215, 225, 235, 240, 245].map(Duration::from_millis);
    assert_eq!(
        tick_times(PlaybackRate::NORMAL, interval, frames, services),
        [0, 10, 200, 210, 235, 245].map(|ms| Duration::from_millis(ms).as_secs_f64()),
        "resuming spends one slot, and routine ticks continue when frames stop"
    );
}

#[test]
fn a_stall_skips_missed_ticks_and_resumes_one_per_frame() {
    let frame = Duration::from_secs(1) / 144;
    let mut cadence = TickCadence::new(frame);
    let start = Instant::now();
    cadence.sent(Clock::Wall, 0.0, start);
    let resumed = start + Duration::from_millis(200);
    for k in 0..5 {
        let now = resumed + frame * k;
        let runtime = (now - start).as_secs_f64();
        assert!(cadence.due(Clock::Wall, runtime, now), "frame {k}");
        cadence.sent(Clock::Wall, runtime, now);
        let extra_service = frame / 2;
        let later_runtime = runtime + extra_service.as_secs_f64();
        assert!(!cadence.due(Clock::Wall, later_runtime, now));
        assert!(
            !cadence.due(Clock::Wall, later_runtime, now + extra_service),
            "no extra tick after frame {k}"
        );
    }
}

#[test]
fn changing_the_frame_interval_repaces_from_the_last_tick() {
    let fast = Duration::from_secs(1) / 144;
    let slow = Duration::from_secs(1) / 15;
    let start = Instant::now();
    let mut cadence = TickCadence::new(fast);
    cadence.sent(Clock::Wall, 0.0, start);
    cadence.set_interval(slow);
    assert!(!cadence.due(Clock::Wall, fast.as_secs_f64(), start + fast));
    assert!(cadence.due(Clock::Wall, slow.as_secs_f64(), start + slow));
    cadence.sent(Clock::Wall, slow.as_secs_f64(), start + slow);
    cadence.set_interval(fast);
    assert!(cadence.due(
        Clock::Wall,
        (slow + fast).as_secs_f64(),
        start + slow + fast
    ));
}

#[test]
fn a_stopped_scene_clock_does_not_tick_and_a_new_epoch_ticks_at_once() {
    let mut cadence = TickCadence::new(INTERVAL);
    let now = Instant::now();
    assert!(cadence.due(Clock::Wall, 5.0, now), "the first tick");
    cadence.sent(Clock::Wall, 5.0, now);
    assert!(
        !cadence.due(Clock::Wall, 5.0, now + Duration::from_secs(10)),
        "scene time did not move (paused or held clock)"
    );
    assert!(!cadence.due(Clock::Wall, 9.0, now));
    assert!(cadence.due(Clock::Wall, 1.0, now), "new epoch");
}

#[test]
fn fixed_capture_keeps_its_half_interval_of_scene_time() {
    let mut cadence = TickCadence::new(INTERVAL);
    let now = Instant::now();
    let clock = Clock::Fixed(0);
    let half = INTERVAL / 2;
    assert!(cadence.due(clock, 0.0, now));
    cadence.sent(clock, 0.0, now);
    assert!(!cadence.due(clock, (half - Duration::from_nanos(1)).as_secs_f64(), now));
    assert!(cadence.due(clock, half.as_secs_f64(), now));
}

#[test]
fn frametime_keeps_the_scene_step_up_to_one_wall_second_at_the_rate() {
    // 4x presented at 1 FPS: every tick is four seconds of scene time apart.
    assert_eq!(frametime(Some(10.0), 14.0, INTERVAL, rate(400)), 4.0);
    // At 1x a long step is still bounded by one second.
    assert_eq!(
        frametime(Some(10.0), 14.0, INTERVAL, PlaybackRate::NORMAL),
        1.0
    );
    // Slower rates keep the one second bound, never less.
    assert_eq!(frametime(Some(10.0), 12.0, INTERVAL, rate(25)), 1.0);
    assert_eq!(frametime(Some(10.0), 10.25, INTERVAL, rate(25)), 0.25);
    // Backwards scene time is no step; the first tick reports the interval.
    assert_eq!(frametime(Some(10.0), 9.0, INTERVAL, rate(400)), 0.0);
    assert_eq!(
        frametime(None, 3.0, INTERVAL, rate(400)),
        INTERVAL.as_secs_f64()
    );
}
