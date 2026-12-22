use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use wlr_control::protocol::PlaybackRate;

use super::SourceClock;
use crate::managed_audio::clock::{MediaClock, MediaTime};
use crate::shared_host::single::ClockPolicy;

fn rate(hundredths: u16) -> PlaybackRate {
    PlaybackRate::from_hundredths(hundredths).expect("test rates are on the schema grid")
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn media_sample(position: Duration, projected_position: Duration) -> MediaTime {
    MediaTime {
        position,
        projected_position,
        placed: true,
        advancing: true,
        queued_duration: ms(50),
    }
}

const HELD: ClockPolicy = ClockPolicy {
    hold_until_audio: true,
    reports_rate: true,
};

fn control() -> (
    crate::manager::WorkerControl,
    std::sync::mpsc::Receiver<serde_json::Value>,
) {
    crate::manager::WorkerControl::for_test(crate::manager::Ticket {
        request: 9,
        connection: 1,
    })
}

/// Backlog 48: the source clock changes speed on the fly as the ordinary
/// presenter's `RateClock` does. The position reached at the change stays,
/// only the tempo after it changes; a rebuilt clock would jump to `rate · t`.
#[test]
fn a_rate_change_on_the_fly_changes_the_tempo_without_moving_the_position() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP);
    assert_eq!(clock.local_elapsed(start + ms(1_000), true), ms(1_000));
    clock.set_rate(start + ms(1_000), rate(400));
    assert_eq!(
        clock.local_elapsed(start + ms(1_000), true),
        ms(1_000),
        "no jump at 4x"
    );
    assert_eq!(
        clock.local_elapsed(start + ms(1_010), true),
        ms(1_040),
        "4x tempo"
    );
    assert_eq!(clock.local_elapsed(start + ms(2_000), true), ms(5_000));
    // A change between samples keeps the old slope up to the change.
    clock.set_rate(start + ms(2_500), rate(25));
    assert_eq!(
        clock.local_elapsed(start + ms(2_500), true),
        ms(7_000),
        "4x up to the change, no jump at 0.25x"
    );
    assert_eq!(
        clock.local_elapsed(start + ms(6_500), true),
        ms(8_000),
        "0.25x tempo"
    );
}

/// A rate change during a desktop pause neither moves the frozen position
/// nor counts the pause at either rate.
#[test]
fn a_rate_change_while_paused_keeps_the_frozen_position() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP).with_rate(rate(200));
    clock.set_paused(start + ms(1_000), true);
    assert_eq!(clock.local_elapsed(start + ms(3_000), true), ms(2_000));
    clock.set_rate(start + ms(4_000), rate(50));
    assert_eq!(clock.local_elapsed(start + ms(5_000), true), ms(2_000));
    clock.set_paused(start + ms(5_000), false);
    assert_eq!(clock.local_elapsed(start + ms(7_000), true), ms(3_000));
}

/// After a rate change the clock is the picture's at a new rate, so the
/// manager hears it again (status `applied_playback_rate`); while hosted sound
/// runs the actor reports instead.
#[test]
fn a_rate_change_is_reported_again_by_the_own_clock_only() {
    let (control, events) = control();
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP);
    clock.report_rate(&control);
    assert_eq!(events.try_recv().expect("first report")["rate"], 100);
    clock.set_rate(start, rate(150));
    clock.report_rate(&control);
    assert_eq!(events.try_recv().expect("new rate reported")["rate"], 150);
    clock.set_rate(start, rate(150));
    clock.report_rate(&control);
    assert!(events.try_recv().is_err(), "the same rate is not a change");
    control.set_controller_audio(true);
    clock.set_rate(start, rate(200));
    clock.report_rate(&control);
    assert!(
        events.try_recv().is_err(),
        "hosted sound reports its own rate"
    );
}

/// A held clock decodes t = 0 without spending it until sound is allowed, then
/// runs from the first allowed sample.
#[test]
fn a_held_clock_keeps_t0_until_audio_is_allowed_then_anchors_release() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, HELD);
    assert_eq!(clock.local_elapsed(start, false), Duration::ZERO);
    assert_eq!(
        clock.local_elapsed(start + ms(30_000), false),
        Duration::ZERO
    );
    assert_eq!(
        clock.local_elapsed(start + ms(40_000), false),
        Duration::ZERO
    );
    assert_eq!(
        clock.local_elapsed(start + ms(40_000), true),
        Duration::ZERO
    );
    assert_eq!(clock.local_elapsed(start + ms(40_034), true), ms(34));
    assert_eq!(clock.local_elapsed(start + ms(40_067), true), ms(67));
    // A group never holds: its time runs from the start.
    let mut group = SourceClock::new(start, ClockPolicy::GROUP);
    assert_eq!(group.local_elapsed(start + ms(30_000), false), ms(30_000));
}

/// The hold reads the worker's sound permission: a managed held source starts
/// its time when the manager allows sound; without management nothing holds.
#[test]
fn a_held_source_starts_with_the_sound_permission() {
    let (control, _events) = control();
    let start = Instant::now();
    let mut clock = SourceClock::new(start, HELD).with_rate(rate(200));
    assert_eq!(
        clock.visual(Some(&control), start + ms(5_000)),
        Duration::ZERO
    );
    control.audio_permission().store(true, Ordering::Release);
    assert_eq!(
        clock.visual(Some(&control), start + ms(6_000)),
        Duration::ZERO
    );
    assert_eq!(clock.visual(Some(&control), start + ms(6_500)), ms(1_000));
    let mut unmanaged = SourceClock::new(start, HELD);
    assert_eq!(unmanaged.visual(None, start), Duration::ZERO);
    assert_eq!(unmanaged.visual(None, start + ms(16)), ms(16));
}

#[test]
fn desktop_pause_excludes_local_elapsed_and_resume_does_not_catch_up() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP);
    let pause = start + ms(10);
    clock.set_paused(pause, true);
    assert_eq!(clock.elapsed(start + ms(5_000)), ms(10));
    clock.set_paused(start + ms(8_000), true);
    let resume = start + ms(15_000);
    clock.set_paused(resume, false);
    assert_eq!(clock.elapsed(resume), ms(10));
    assert_eq!(clock.elapsed(resume + ms(3)), ms(13));
    clock.set_paused(resume + ms(3), false);
    assert_eq!(clock.elapsed(resume + ms(4)), ms(14));
}

/// A pause of 100 ms and one of an hour both leave the picture at its previous
/// position. A new source gets its own clock and starts at zero.
#[test]
fn short_and_long_pauses_are_excluded_without_resetting_the_source_epoch() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP);
    assert_eq!(clock.local_elapsed(start + ms(10_000), true), ms(10_000));

    let short_pause = start + ms(11_000);
    let short_resume = short_pause + ms(100);
    assert_eq!(clock.local_elapsed(short_pause, true), ms(11_000));
    clock.set_paused(short_pause, true);
    assert_eq!(clock.local_elapsed(short_resume, true), ms(11_000));
    clock.set_paused(short_resume, false);
    assert_eq!(clock.local_elapsed(short_resume, true), ms(11_000));

    let long_pause = short_resume + ms(100);
    let long_resume = long_pause + Duration::from_secs(3_600);
    assert_eq!(clock.local_elapsed(long_pause, true), ms(11_100));
    clock.set_paused(long_pause, true);
    assert_eq!(clock.local_elapsed(long_resume, true), ms(11_100));
    clock.set_paused(long_resume, false);
    assert_eq!(clock.local_elapsed(long_resume, true), ms(11_100));

    let next_start = long_resume + ms(100);
    assert_eq!(clock.local_elapsed(next_start, true), ms(11_200));
    let mut next = SourceClock::new(next_start, ClockPolicy::GROUP);
    assert_eq!(next.local_elapsed(next_start, true), Duration::ZERO);
    assert_eq!(next.local_elapsed(next_start + ms(1_000), true), ms(1_000));
}

/// Train G merge of the detach with the playback rate: once the group's
/// hosted sound is detached, the root reports the rate its own clock runs
/// at, once, or `applied_playback_rate` vanishes from the group status.
#[test]
fn a_detached_group_sound_hands_the_rate_report_to_the_own_clock() {
    let (control, events) = control();
    control.set_controller_audio(true);
    let mut clock = SourceClock::new(Instant::now(), ClockPolicy::GROUP).with_rate(rate(150));
    control
        .command_for_test(&serde_json::json!({"command":"audio-detach","reason":"test"}))
        .expect("detach");
    clock.visual(Some(&control), Instant::now());
    let event = events.try_recv().expect("the own clock reports its rate");
    assert_eq!(event["event"], "playback-rate");
    assert_eq!(event["rate"], 150);
    clock.visual(Some(&control), Instant::now());
    assert!(events.try_recv().is_err(), "reported once");
}

/// A clock that does not drive the picture (a Web page runs on the
/// browser's time) reports no rate, neither at startup nor from a sample.
#[test]
fn a_clock_without_the_picture_reports_no_rate() {
    let (control, events) = control();
    let policy = ClockPolicy {
        hold_until_audio: true,
        reports_rate: false,
    };
    let mut clock = SourceClock::new(Instant::now(), policy);
    clock.report_rate(&control);
    clock.visual(Some(&control), Instant::now());
    clock.set_rate(Instant::now(), rate(150));
    clock.report_rate(&control);
    assert!(events.try_recv().is_err(), "no playback-rate event");
}

#[test]
fn hosted_visual_uses_the_pcm_prediction_and_never_rewinds() {
    let now = Instant::now();
    let position = ms(7_000);
    for speed in [100, 50] {
        let mut clock = SourceClock::new(now, ClockPolicy::GROUP).with_rate(rate(speed));
        let predicted = position + ms(15);
        assert_eq!(
            clock.hosted_visual(media_sample(position, predicted)),
            predicted
        );

        assert_eq!(
            clock.hosted_visual(media_sample(position + ms(2), position + ms(2))),
            predicted
        );
        assert_eq!(
            clock.hosted_visual(media_sample(predicted + ms(1), predicted + ms(1))),
            predicted + ms(1),
            "observed sound caught up to the prediction"
        );
    }
}

#[test]
fn hosted_visual_does_not_project_before_sound_starts() {
    let (control, _events) = control();
    control.set_controller_audio(true);
    let now = Instant::now();
    let mut clock = SourceClock::new(now, HELD);
    assert_eq!(
        clock.visual(Some(&control), now + ms(1_000)),
        Duration::ZERO
    );
}

#[test]
fn hosted_visual_projects_only_while_pcm_is_advancing() {
    let mut audio = MediaClock::default();
    let at = 8_000_000_000;
    audio
        .cut(
            &serde_json::json!({"request":9,"generation":1,"output_frame":480,"epoch":1,"origin":0,"ordinal":1}),
            9,
        )
        .expect("cut at the first frame of this source");
    let now = Instant::now();
    for (frame, accepted, running, age_ms, expected) in [
        (480, 2_400, true, 0, ms(0)), // Playing the previous source up to the cut.
        (960, 2_400, false, 0, ms(10)), // Native underrun or pause.
        (960, 1_440, true, 10, ms(20)), // The observation has exhausted its PCM.
        (960, 1_680, true, 10, ms(25)), // At 20 ms, with 5 ms of PCM left.
        (960, 3_840, true, 10, ms(40)), // 50 ms of PCM, 20 ms to commit.
        (960, 2_400, true, 500, ms(0)), // Late evidence holds the last accepted time.
    ] {
        let mut audio = audio;
        audio
            .observe(&serde_json::json!({"generation":1,"frame":frame,"at":at,
                "accepted":accepted,"running":running}))
            .expect("native clock observation");
        let sample = audio
            .sample_with_lead(at + age_ms * 1_000_000, ms(20))
            .expect("media sample");
        let mut clock = SourceClock::new(now, ClockPolicy::GROUP);
        assert_eq!(
            clock.hosted_visual(sample),
            expected,
            "frame {frame}, queued end {accepted}, running {running}, age {age_ms} ms"
        );
    }
}

#[test]
fn paused_hosted_visual_keeps_its_anchor_even_with_a_future_deadline() {
    let now = Instant::now();
    let anchor = ms(7_000);
    let mut clock = SourceClock::new(now, ClockPolicy::GROUP);
    clock.set_paused(now, true);
    assert_eq!(
        clock.hosted_visual(media_sample(anchor, anchor + ms(20))),
        anchor
    );
    assert_eq!(
        clock.hosted_visual(media_sample(anchor + ms(5), anchor + ms(25))),
        anchor
    );
}

#[test]
fn desktop_pause_hosted_clock_excludes_only_observed_advance_without_double_subtraction() {
    for paused_advance in [Duration::ZERO, ms(5_000)] {
        let mut clock = SourceClock::new(Instant::now(), ClockPolicy::GROUP);
        let anchor = ms(10_000);
        assert_eq!(clock.hosted_elapsed(anchor, false), anchor);
        assert_eq!(clock.hosted_elapsed(anchor, true), anchor);
        assert_eq!(clock.hosted_elapsed(anchor + paused_advance, true), anchor);
        assert_eq!(clock.hosted_elapsed(anchor + paused_advance, false), anchor);
        assert_eq!(
            clock.hosted_elapsed(anchor + paused_advance + ms(16), false),
            anchor + ms(16),
            "already-frozen PCM loses no extra wall-time; advancing PCM cannot jump visuals"
        );
    }
}

/// The sound stops a moment after the picture. Excluding that moment would put
/// the picture behind the sound by as much again with every pause.
#[test]
fn desktop_pauses_do_not_add_up_the_moment_the_sound_stops_later() {
    for (speed, skew) in [(100, ms(80)), (400, ms(320))] {
        let mut clock = SourceClock::new(Instant::now(), ClockPolicy::GROUP).with_rate(rate(speed));
        let mut sound = ms(10_000);
        for _ in 0..20 {
            assert_eq!(clock.hosted_elapsed(sound, false), sound);
            assert_eq!(clock.hosted_elapsed(sound, true), sound);
            assert_eq!(clock.hosted_elapsed(sound + skew, true), sound);
            sound += skew;
            assert_eq!(clock.hosted_elapsed(sound, false), sound);
            sound += ms(1_000);
        }
    }
}

#[test]
fn detached_hosted_sound_continues_the_picture_from_its_last_position() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP);
    // Hosted time lags wall time (underrun holds), e.g. 7 s after 10 s.
    let hosted = ms(7_000);
    assert_eq!(clock.hosted_elapsed(hosted, false), hosted);
    clock.last_hosted = Some(hosted);
    let detach = start + ms(10_000);
    assert_eq!(
        clock.local_elapsed(detach, true),
        hosted,
        "no jump at detach"
    );
    assert_eq!(clock.local_elapsed(detach + ms(16), true), hosted + ms(16));
    // Desktop pauses still exclude local time after the detach.
    clock.set_paused(detach + ms(1_000), true);
    clock.set_paused(detach + ms(4_000), false);
    assert_eq!(
        clock.local_elapsed(detach + ms(5_000), true),
        hosted + ms(2_000)
    );
    // Without hosted sound ever, local time is unchanged.
    let mut local = SourceClock::new(start, ClockPolicy::GROUP);
    assert_eq!(local.local_elapsed(start + ms(3_000), true), ms(3_000));
}

/// The detached picture goes on at the source's rate, which can still change.
#[test]
fn a_detached_picture_runs_at_the_rate_and_follows_a_change() {
    let start = Instant::now();
    let mut clock = SourceClock::new(start, ClockPolicy::GROUP).with_rate(rate(200));
    let hosted = ms(7_000);
    clock.last_hosted = Some(clock.hosted_elapsed(hosted, false));
    assert_eq!(clock.local_elapsed(start + ms(10_000), true), hosted);
    assert_eq!(
        clock.local_elapsed(start + ms(10_500), true),
        hosted + ms(1_000)
    );
    clock.set_rate(start + ms(10_500), rate(50));
    assert_eq!(
        clock.local_elapsed(start + ms(11_500), true),
        hosted + ms(1_500)
    );
}

/// A parked picture shown again stands where it stood until its new sound
/// starts, and that sound starts there: its time already is the picture's.
#[test]
fn a_shown_picture_continues_with_a_sound_that_starts_where_it_stood() {
    let start = Instant::now();
    let stood = ms(600_000);
    let sample = |position| media_sample(position, position);
    let waiting = MediaTime {
        placed: false,
        ..sample(ms(0))
    };
    let mut clock = SourceClock::new(start, HELD);
    clock.follow_request(7);
    assert_eq!(clock.hosted_visual(waiting), ms(0));
    assert_eq!(clock.hosted_visual(sample(stood)), stood);
    clock.set_paused(start + stood, true);
    clock.follow_request(9);
    assert_eq!(clock.hosted_visual(waiting), stood);
    clock.set_paused(start + stood + ms(5_000), false);
    assert_eq!(clock.hosted_visual(waiting), stood);
    assert_eq!(clock.hosted_visual(sample(stood)), stood);
    assert_eq!(
        clock.hosted_visual(sample(stood + ms(1_000))),
        stood + ms(1_000)
    );
    // Its sound is lost: local time goes on from there.
    let lost = start + stood + ms(9_000);
    assert_eq!(clock.local_elapsed(lost, true), stood + ms(1_000));
    assert_eq!(clock.local_elapsed(lost + ms(50), true), stood + ms(1_050));
    // Shown once more with sound, after local time drove the picture.
    clock.follow_request(11);
    assert_eq!(clock.hosted_visual(waiting), stood + ms(1_050));
    // The sound of another output's process takes over at its own position,
    // behind this picture, which follows it instead of standing still.
    assert_eq!(clock.hosted_visual(sample(ms(40_000))), ms(40_000));
    assert_eq!(clock.hosted_visual(sample(ms(39_990))), ms(40_000));
}
