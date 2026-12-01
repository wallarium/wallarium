use std::time::Duration;

use wlr_content::ProjectKind;
use wlr_control::protocol::{PlaybackRate, PlaybackRateSupport};

use super::*;

fn rate(hundredths: u16) -> PlaybackRate {
    PlaybackRate::from_hundredths(hundredths).expect("test rates are on the schema grid")
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn normal_speed_media_is_the_wall_clock_exactly() {
    let mut clock = RateClock::from_zero(PlaybackRate::NORMAL);
    // Uneven samples, including nanoseconds and a repeated wall time.
    for wall in [0, 1, 16_666_667, 16_666_667, 33_333_334, 1_000_000_007] {
        let wall = Duration::from_nanos(wall);
        assert_eq!(clock.sample(wall), wall);
    }
}

#[test]
fn rate_changes_keep_the_position_and_change_only_the_slope() {
    // Wall 0..1 s at 1×, 1..2 s at 4×, 2..6 s at 0.25×: media 1, 5, 6 s.
    let mut clock = RateClock::from_zero(PlaybackRate::NORMAL);
    let mut wall = Duration::ZERO;
    let mut previous = Duration::ZERO;
    let mut largest_step = Duration::ZERO;
    let mut checkpoints = Vec::new();
    for (hundredths, until) in [(100, 1_000), (400, 2_000), (25, 6_000)] {
        clock.set_rate(rate(hundredths));
        while wall < ms(until) {
            wall += ms(10);
            let media = clock.sample(wall);
            assert!(media >= previous, "media went backwards at {wall:?}");
            largest_step = largest_step.max(media - previous);
            previous = media;
        }
        checkpoints.push(clock.media());
    }
    assert_eq!(checkpoints, [ms(1_000), ms(5_000), ms(6_000)]);
    // The largest step is one 10 ms sample at 4×: no jump at either change.
    assert_eq!(largest_step, ms(40));
}

#[test]
fn fractional_rates_carry_the_remainder_instead_of_drifting() {
    // 0.29× sampled every 7 ns for 7 s of wall time: 7·0.29 = 2.03 ns per
    // sample, so dropping the fraction would lose 0.03 ns each time.
    let mut clock = RateClock::from_zero(rate(29));
    let mut wall = Duration::ZERO;
    for _ in 0..1_000_000 {
        wall += Duration::from_nanos(7);
        clock.sample(wall);
    }
    assert_eq!(clock.media(), Duration::from_nanos(2_030_000));
    // One long sample after many short ones lands on the exact product.
    let mut long = RateClock::from_zero(rate(29));
    assert_eq!(
        long.sample(Duration::from_secs(3_600)),
        Duration::from_secs(1_044)
    );
}

#[test]
fn a_held_clock_does_not_advance_and_resumes_without_catching_up() {
    let mut clock = RateClock::new(rate(200));
    assert_eq!(
        clock.sample(ms(500)),
        Duration::ZERO,
        "first sample anchors"
    );
    assert_eq!(clock.sample(ms(600)), ms(200));
    clock.hold();
    assert_eq!(
        clock.sample(ms(5_000)),
        ms(200),
        "held time is not media time"
    );
    assert_eq!(clock.sample(ms(5_100)), ms(400));
    // Backwards wall time advances nothing and is not counted twice later.
    assert_eq!(clock.sample(ms(5_000)), ms(400));
    assert_eq!(clock.sample(ms(5_150)), ms(500));
}

#[test]
fn spans_convert_between_wall_and_media_time() {
    assert_eq!(media_span(rate(200), ms(500)), ms(1_000));
    assert_eq!(media_span(rate(25), ms(400)), ms(100));
    assert_eq!(wall_span(rate(200), ms(100)), ms(50));
    assert_eq!(wall_span(rate(25), ms(100)), ms(400));
    // Rounded up: a sleep until a media deadline never ends before it.
    assert_eq!(
        wall_span(rate(300), Duration::from_nanos(1)),
        Duration::from_nanos(1)
    );
    assert_eq!(
        wall_span(rate(300), Duration::from_nanos(4)),
        Duration::from_nanos(2)
    );
    // Budgets sized in wall time grow with speed and never shrink below it.
    assert_eq!(at_least_wall(rate(400), ms(2_000)), ms(8_000));
    assert_eq!(at_least_wall(rate(25), ms(2_000)), ms(2_000));
    assert_eq!(at_least_wall(PlaybackRate::NORMAL, ms(2_000)), ms(2_000));
}

#[test]
fn scene_and_video_accept_their_ranges_and_web_is_refused_with_a_code() {
    assert_eq!(
        support(ProjectKind::Scene),
        PlaybackRateSupport::Supported {
            min: 0.25,
            max: 4.0,
            step: 0.01
        }
    );
    assert_eq!(
        support(ProjectKind::Video),
        PlaybackRateSupport::Supported {
            min: 0.25,
            max: 2.0,
            step: 0.01
        }
    );
    assert!(matches!(
        support(ProjectKind::Web),
        PlaybackRateSupport::Unsupported { code, .. } if code == "web-unsupported"
    ));
    let cases = [
        (ProjectKind::Scene, 400, None),
        (ProjectKind::Scene, 25, None),
        (ProjectKind::Video, 200, None),
        (ProjectKind::Video, 201, Some("out-of-range")),
        (ProjectKind::Web, 150, Some("web-unsupported")),
        // Normal speed is the absence of a rate: every kind accepts it.
        (ProjectKind::Web, 100, None),
    ];
    for (kind, hundredths, code) in cases {
        let result = check(rate(hundredths), kind);
        assert_eq!(
            result.as_ref().err().map(|refusal| refusal.code),
            code,
            "{kind:?} at {hundredths}: {result:?}"
        );
    }
    let refusal = check(rate(150), ProjectKind::Web).expect_err("web refuses");
    assert!(
        refusal.to_string().contains("web-unsupported"),
        "the message names the code: {refusal}"
    );
}

#[test]
fn a_rate_set_between_samples_keeps_the_old_slope_up_to_the_change() {
    let mut clock = RateClock::from_zero(PlaybackRate::NORMAL);
    assert_eq!(clock.sample(ms(1_000)), ms(1_000));
    // Changed at 1.5 s: 1× up to it, 4× after it.
    clock.set_rate_at(ms(1_500), rate(400));
    assert_eq!(clock.media(), ms(1_500));
    assert_eq!(clock.sample(ms(2_000)), ms(3_500));
    // A held clock does not count the time before its next anchor.
    clock.hold();
    clock.set_rate_at(ms(9_000), rate(25));
    assert_eq!(clock.sample(ms(10_000)), ms(3_500));
    assert_eq!(clock.sample(ms(10_400)), ms(3_600));
}
