use super::*;

fn cut() -> Value {
    json!({"request":9,"generation":3,"output_frame":97440,"epoch":10,"origin":0,"ordinal":204})
}
fn long_observation(frame: u64, at: u64, running: bool) -> Value {
    // Native queue far ahead: extrapolation is not clamped by accepted PCM.
    json!({"generation":3,"frame":frame,"at":at,"running":running,"accepted":frame+480_000})
}
fn observation(frame: u64, at: u64, running: bool) -> Value {
    json!({"generation":3,"frame":frame,"at":at,"running":running,"accepted":frame+4800})
}

#[test]
fn eos_waits_for_clean_server_drain_then_explicitly_freewheels_without_claiming_physical_time() {
    let at = 8_000_000_000;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&observation(97_440, at, true)).unwrap();
    assert_eq!(
        clock.sample(at + 10_000_000).unwrap(),
        Duration::from_millis(10)
    );
    let end = json!({"generation":3,"output_frame":98400});
    clock.draining(&end, 9).unwrap();
    assert_eq!(
        clock.sample(at + 200_000_000).unwrap(),
        Duration::from_millis(10),
        "late clock holds last observed time"
    );
    assert_eq!(clock.late.episodes, 1, "200 ms is late (hold), not lost");
    assert_eq!(
        clock.sample(at + LOST.as_nanos() as u64 + 1).unwrap(),
        Duration::from_millis(10),
        "pending drain holds last observed time after the clock is lost"
    );
    let complete =
        json!({"generation":3,"output_frame":98400,"at":at+200_000_000,"server_tail_drained":true});
    clock.finish(&complete, 9).unwrap();
    assert_eq!(
        clock.sample(at + 210_000_000).unwrap(),
        Duration::from_millis(30)
    );
    clock.finish(&complete, 9).unwrap();
    let mut changed = complete.clone();
    changed["at"] = json!(at + 200_000_001);
    assert!(clock.finish(&changed, 9).is_err());
    assert!(
        clock
            .observe(&observation(98_400, at + 220_000_000, false))
            .is_err()
    );
}

#[test]
fn native_clock_extrapolation_cannot_spend_unaccepted_pcm_or_change_eos_boundary() {
    let at = 8_000_000_000;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    let mut value = observation(97_440, at, true);
    value["accepted"] = json!(97920);
    clock.observe(&value).unwrap();
    assert_eq!(
        clock.sample(at + 50_000_000).unwrap(),
        Duration::from_millis(10)
    );
    let end = json!({"generation":3,"output_frame":97920});
    clock.draining(&end, 9).unwrap();
    assert!(
        clock
            .draining(&json!({"generation":3,"output_frame":97921}), 9)
            .is_err()
    );
    assert!(
        clock
            .finish(
                &json!({"generation":3,"output_frame":97920,"at":at,"server_tail_drained":false}),
                9
            )
            .is_err()
    );
}

#[test]
fn queued_duration_uses_the_current_output_frame_and_the_earliest_queue_end() {
    let at = 8_000_000_000;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&observation(97_920, at, true)).unwrap();
    let now = at + 10_000_000;
    let sample = clock.sample_with_state(now).unwrap();
    assert!(sample.advancing);
    assert_eq!(sample.position, Duration::from_millis(20));
    assert_eq!(sample.queued_duration, Duration::from_millis(90));

    let mut draining = clock;
    draining
        .draining(&json!({"generation":3,"output_frame":98_640}), 9)
        .unwrap();
    let sample = draining.sample_with_state(now).unwrap();
    assert!(sample.advancing);
    assert_eq!(sample.queued_duration, Duration::from_millis(5));
    let sample = draining.sample_with_state(now + 5_000_000).unwrap();
    assert!(!sample.advancing);
    assert_eq!(sample.queued_duration, Duration::ZERO);

    clock
        .draining(&json!({"generation":3,"output_frame":103_000}), 9)
        .unwrap();
    let sample = clock.sample_with_state(now).unwrap();
    assert!(sample.advancing);
    assert_eq!(sample.queued_duration, Duration::from_millis(90));
}

#[test]
fn b_clock_starts_at_actual_output_cut_zero_and_follows_shared_monotonic_time() {
    let at = 8_000_000_000;
    let mut clock = MediaClock::default();
    assert_eq!(clock.sample(at).unwrap(), Duration::ZERO);
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&observation(97_000, at, true)).unwrap();
    assert_eq!(clock.sample(at).unwrap(), Duration::ZERO);
    clock
        .observe(&observation(97_440, at + 10_000_000, true))
        .unwrap();
    assert_eq!(
        clock.sample(at + 20_000_000).unwrap(),
        Duration::from_millis(10)
    );
    clock
        .observe(&observation(97_920, at + 20_000_000, false))
        .unwrap();
    assert_eq!(
        clock.sample(at + 70_000_000).unwrap(),
        Duration::from_millis(10),
        "paused observation cannot freewheel"
    );
}

#[test]
fn stale_future_regressing_or_wrong_generation_clock_never_advances_visuals() {
    let at = 8_000_000_000;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&observation(97_440, at, true)).unwrap();
    assert!(clock.sample(at - 1).is_err());
    assert!(clock.sample(at + LOST.as_nanos() as u64 + 1).is_err());
    assert!(clock.observe(&observation(97_439, at + 1, true)).is_err());
    let mut wrong = observation(97_441, at + 1, true);
    wrong["generation"] = json!(4);
    assert!(clock.observe(&wrong).is_err());
    assert!(clock.cut(&cut(), 8).is_err());
    let mut moved = cut();
    moved["output_frame"] = json!(97441);
    assert!(clock.cut(&moved, 9).is_err());
}

#[test]
fn complete_snapshots_apply_atomically_coalesce_and_replay_eos_without_retiming() {
    use super::super::ipc::{Boundary, End, Identity, Observation as WireObservation, Snapshot};
    let at = 8_000_000_000;
    let identity = Identity::new(9, "0123456789abcdef0123456789abcdef").unwrap();
    let mut snapshot = Snapshot {
        identity,
        ordinal: 1,
        cut: None,
        clock: None,
        draining: None,
        ended: None,
    };
    let mut clock = MediaClock::default();
    clock.apply(snapshot).unwrap();
    assert_eq!(
        clock.sample(at).unwrap(),
        Duration::ZERO,
        "B remains zero until its own cut"
    );
    snapshot.ordinal = 2;
    snapshot.cut = Some(CutReceipt::parse(&cut(), 9).unwrap());
    snapshot.clock = Some(WireObservation {
        generation: 3,
        frame: 97440,
        accepted: 98400,
        at,
        running: true,
        detached: false,
        mapping: None,
    });
    clock.apply(snapshot).unwrap();
    let accepted = clock;
    let mut invalid = snapshot;
    invalid.ordinal = 3;
    invalid.clock.as_mut().unwrap().frame -= 1;
    invalid.draining = Some(Boundary {
        generation: 3,
        frame: 98400,
    });
    assert!(clock.apply(invalid).is_err());
    assert_eq!(
        clock, accepted,
        "malformed later state cannot partially seal or change the cut"
    );
    let mut conflicting = snapshot;
    conflicting.clock.as_mut().unwrap().at += 1;
    assert!(
        clock.apply(conflicting).is_err(),
        "same ordinal cannot change content"
    );
    snapshot.ordinal = 8;
    snapshot.clock = None;
    snapshot.draining = Some(Boundary {
        generation: 3,
        frame: 98400,
    });
    snapshot.ended = Some(End {
        boundary: snapshot.draining.unwrap(),
        at: at + 200_000_000,
    });
    clock.apply(snapshot).unwrap();
    let mut repeated = snapshot;
    repeated.ordinal += 1;
    clock.apply(repeated).unwrap();
    assert_eq!(
        clock.sample(at + 210_000_000).unwrap(),
        Duration::from_millis(30)
    );
    clock.finish(&snapshot.ended.unwrap().value(), 9).unwrap();
    assert_eq!(
        clock.sample(at + 220_000_000).unwrap(),
        Duration::from_millis(40),
        "fallback cannot restart freewheel age"
    );
    let ended = clock;
    snapshot.ordinal = 1;
    clock.apply(snapshot).unwrap();
    assert_eq!(clock, ended, "stale replay must not change terminal state");
}

#[test]
fn reliable_cut_and_eos_can_overtake_queued_direct_prefix_without_retracting_state() {
    use super::super::ipc::{Identity, Snapshot};
    let identity = Identity::new(9, "0123456789abcdef0123456789abcdef").unwrap();
    let mut snapshot = Snapshot {
        identity,
        ordinal: 1,
        cut: None,
        clock: None,
        draining: None,
        ended: None,
    };
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.apply(snapshot).unwrap();
    assert_eq!(clock.sample(8_000_000_000).unwrap(), Duration::ZERO);
    let end = json!({"generation":3,"output_frame":98400,"at":8_000_000_000u64,"server_tail_drained":true});
    clock.finish(&end, 9).unwrap();
    snapshot.ordinal += 1;
    clock.apply(snapshot).unwrap();
    assert_eq!(
        clock.sample(8_010_000_000).unwrap(),
        Duration::from_millis(30)
    );
    snapshot.ordinal += 1;
    snapshot.cut = Some(CutReceipt::parse(&cut(), 9).unwrap());
    clock.apply(snapshot).unwrap();
    snapshot.ordinal += 1;
    snapshot.cut = None;
    let before = clock;
    assert!(
        clock.apply(snapshot).is_err(),
        "a direct endpoint cannot retract an already published cut"
    );
    assert_eq!(clock, before);
}

#[test]
fn delayed_clock_anchor_is_rejected_instead_of_biasing_all_later_observations() {
    let before = std::time::Instant::now();
    assert!(
        Domain::from_bracket(before, 8_000_000_000, before + Duration::from_millis(150)).is_err()
    );
    assert!(Domain::from_bracket(before, 8_000_000_000, before - Duration::from_nanos(1)).is_err());
    let after = before + Duration::from_millis(1);
    let domain = Domain::from_bracket(before, 8_000_000_000, after).unwrap();
    assert_eq!(domain.at(after).unwrap(), 8_000_000_000);
    assert_eq!(
        domain.at(after + Duration::from_millis(10)).unwrap(),
        8_010_000_000
    );
    assert!(Domain::from_bracket(before, 8_000_000_000, after + Duration::from_nanos(1)).is_err());
}

#[test]
fn freshness_bound_follows_the_publisher_contract_not_a_frame_cadence() {
    // Worst ordinary age: evidence up to one SERVICE_BOUND old at publication,
    // then one publication period, actor tick and reader wake.
    assert_eq!(FRESH_NS, 120_000_000);
    assert!(FRESH_NS >= 2 * SERVICE_BOUND.as_nanos() as u64 + 10_000_000);
    // A 15 fps cap (66.7 ms) or any frame cadence is irrelevant: sampling a
    // fresh observation at any instant inside the bound advances normally.
    let at = 8_000_000_000;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&long_observation(97_440, at, true)).unwrap();
    for frame in 1..=7 {
        let now = at + frame * 16_666_666;
        let expected = Duration::from_nanos(frame * 16_666_666);
        let got = clock.sample(now).unwrap();
        assert!(
            got.abs_diff(expected) < Duration::from_micros(30),
            "{got:?} vs {expected:?}"
        );
    }
    // 15 fps samples: inside the bound time advances, past it visuals hold
    // without a fault; the frame interval itself never decides staleness.
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&long_observation(97_440, at, true)).unwrap();
    let first = clock.sample(at + 66_666_666).unwrap();
    assert!(first.abs_diff(Duration::from_nanos(66_666_666)) < Duration::from_micros(30));
    assert_eq!(clock.sample(at + 133_333_332).unwrap(), first);
    assert_eq!(clock.late.episodes, 1);
}

#[test]
fn worst_case_publisher_contract_is_never_late() {
    // Evidence up to SERVICE_BOUND old at publication (the actor's filter),
    // a period of SERVICE_BOUND plus one late actor tick, and a 5 ms reader
    // wake: the oldest ordinary observation is 110 ms, inside FRESH_NS.
    let service = SERVICE_BOUND.as_nanos() as u64;
    let tick = 5_000_000;
    let start = 8_000_000_000_u64;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    let mut published = Vec::new();
    let mut at = start;
    let mut step = 0_u64;
    while at < start + 10_000_000_000 {
        // Evidence age at publication cycles through 0..=SERVICE_BOUND.
        let age = (step * 7_000_000) % (service + 1);
        published.push((at + age + tick, at));
        at += service + tick;
        step += 1;
    }
    let mut next = 0;
    let mut position = Duration::ZERO;
    let mut now = start + service;
    while now < at {
        while next < published.len() && published[next].0 <= now {
            let evidence = published[next].1;
            let frame = 97_440 + (evidence - start) * 48_000 / 1_000_000_000;
            clock
                .observe(&long_observation(frame, evidence, true))
                .unwrap();
            next += 1;
        }
        let sampled = clock.sample(now).unwrap();
        assert!(sampled >= position);
        position = sampled;
        now += 1_000_000;
    }
    assert_eq!(
        clock.late.episodes,
        0,
        "max age {} ms",
        clock.late.max_age / 1_000_000
    );
}

#[test]
fn late_running_observation_holds_visual_time_then_resumes_without_jump_back() {
    let at = 8_000_000_000;
    let lost = LOST.as_nanos() as u64;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&long_observation(97_440, at, true)).unwrap();
    let fresh = clock.sample(at + FRESH_NS).unwrap();
    assert_eq!(fresh, Duration::from_millis(120));
    // Late: neither fails nor freewheels past the last validated position.
    for late in [FRESH_NS + 1, 150_000_000, 500_000_000, lost] {
        assert_eq!(clock.sample(at + late).unwrap(), fresh, "late {late}");
    }
    assert_eq!(clock.late.episodes, 1);
    // A fresh observation resumes from the real audio position.
    let resumed_at = at + lost;
    clock
        .observe(&long_observation(97_440 + 96_000, resumed_at, true))
        .unwrap();
    assert_eq!(clock.sample(resumed_at).unwrap(), Duration::from_secs(2));
    assert!(!clock.late.in_episode);
    // Lost: a running endpoint silent past the bound is a source fault.
    let error = clock.sample(resumed_at + lost + 1).unwrap_err();
    assert!(format!("{error:#}").contains("native media observation stale"));
}

#[test]
fn paused_observation_is_suspended_not_stale_and_resume_keeps_sync() {
    let at = 8_000_000_000;
    let lost = LOST.as_nanos() as u64;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    clock.observe(&observation(97_440, at, true)).unwrap();
    assert_eq!(
        clock.sample(at + 20_000_000).unwrap(),
        Duration::from_millis(20)
    );
    // Policy pause: the native stream is corked and the publisher reports
    // running=false. Age of a paused observation never advances or ages out
    // the visual clock inside the lost bound, at any sampling cadence.
    let paused_at = at + 30_000_000;
    clock
        .observe(&observation(97_440 + 1_440, paused_at, false))
        .unwrap();
    for late in [0, 66_666_666, 300_000_000, 1_000_000_000, lost] {
        assert_eq!(
            clock.sample(paused_at + late).unwrap(),
            Duration::from_millis(30),
            "paused sample at +{late}"
        );
    }
    assert_eq!(clock.late.episodes, 0, "pause is not a late clock");
    // Resume: the next running observation continues from the paused frame.
    let resumed_at = paused_at + lost;
    clock
        .observe(&observation(97_440 + 1_440, resumed_at, true))
        .unwrap();
    assert_eq!(
        clock.sample(resumed_at + 10_000_000).unwrap(),
        Duration::from_millis(40)
    );
}

#[test]
fn reduce_and_pause_transitions_with_ordinary_publication_jitter_never_fail() {
    // Deterministic replay of the publisher contract: observations every
    // 50-55 ms whose evidence is up to 5 ms old, a reader wake of 5 ms, frame
    // sampling at 60 fps, 15 fps (reduce) and while paused, with transitions.
    let start = 8_000_000_000_u64;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    let mut frame = 97_440_u64;
    let mut running = true;
    let mut next_publication = start;
    let mut published_at = start;
    let mut position = Duration::ZERO;
    let mut now = start;
    let mut step = 0_u64;
    while now < start + 30_000_000_000 {
        // Mode changes every 2 s: run 60 fps, reduce 15 fps, pause, run again.
        let mode = (now - start) / 2_000_000_000 % 4;
        let paused = mode == 2;
        let frame_ns = if mode == 1 { 66_666_666 } else { 16_666_666 };
        while next_publication <= now {
            let jitter = (step * 7_919) % 5_000_000;
            let evidence = next_publication - jitter;
            if running {
                frame += (evidence - published_at) * 48_000 / 1_000_000_000;
            }
            running = !paused;
            published_at = evidence;
            let mut value = observation(frame, evidence, running);
            value["accepted"] = json!(frame + 4_800);
            clock.observe(&value).unwrap();
            next_publication += 50_000_000 + jitter;
            step += 1;
        }
        // Reader wake delay before the sample may see the publication.
        let sampled = clock.sample(now + 5_000_000).unwrap();
        assert!(sampled >= position, "visual time went backwards");
        position = sampled;
        now += frame_ns;
    }
    assert_eq!(clock.late.episodes, 0, "ordinary jitter is never late");
    // Audio frames published track sampled visual time within one period.
    let audio = Duration::from_nanos((frame - 97_440) * 1_000_000_000 / 48_000);
    assert!(
        audio.abs_diff(position) <= Duration::from_millis(60),
        "audio {audio:?} visual {position:?}"
    );
}

/// On a playback-rate change, the renderer follows the published map, changes
/// slope exactly at `next.frame` and stays continuous there. The EOS freewheel
/// keeps the audible slope.
#[test]
fn a_mapped_observation_changes_slope_at_the_published_frame() {
    let at = 8_000_000_000;
    let frame = 97_440 + 4_800;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    let mut value = long_observation(frame, at, true);
    value["media"] = json!(9_600);
    value["rate"] = json!(200);
    value["next"] = json!({"frame": frame + 2_400, "media": 14_400, "rate": 50});
    clock.observe(&value).unwrap();
    // 2x until O_s: 25 ms of output is 50 ms of media.
    assert_eq!(
        clock.sample(at + 25_000_000).unwrap(),
        Duration::from_millis(250)
    );
    assert_eq!(
        clock.sample(at + 50_000_000).unwrap(),
        Duration::from_millis(300)
    );
    // 0.5x after O_s: 40 ms of output is 20 ms of media.
    assert_eq!(
        clock.sample(at + 90_000_000).unwrap(),
        Duration::from_millis(320)
    );
    // The map without a pending change: one slope.
    let mut value = long_observation(frame + 4_800, at + 100_000_000, true);
    value["media"] = json!(15_600);
    value["rate"] = json!(50);
    clock.observe(&value).unwrap();
    assert_eq!(
        clock.sample(at + 120_000_000).unwrap(),
        Duration::from_millis(335)
    );
    // EOS: the freewheel runs at the audible 0.5x.
    let end = json!({"generation":3,"output_frame":frame + 6_720,"at":at + 140_000_000,"server_tail_drained":true});
    clock.finish(&end, 9).unwrap();
    assert_eq!(
        clock.sample(at + 140_000_000).unwrap(),
        Duration::from_millis(345)
    );
    assert_eq!(
        clock.sample(at + 240_000_000).unwrap(),
        Duration::from_millis(395)
    );
}

#[test]
fn commit_projection_crosses_the_queued_rate_change_and_stops_at_the_pcm_tail() {
    let at = 8_000_000_000;
    let frame = 97_440 + 4_800;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    let mut value = observation(frame, at, true);
    value["accepted"] = json!(frame + 960);
    value["media"] = json!(9_600);
    value["rate"] = json!(200);
    value["next"] = json!({"frame": frame + 480, "media": 10_560, "rate": 50});
    clock.observe(&value).unwrap();

    let now = at + 5_000_000;
    for (lead_ms, expected_us) in [
        (4, 218_000),
        (10, 222_500),
        (15, 225_000), // Exactly at the accepted tail.
        (20, 225_000), // Commit 5 ms after the accepted tail.
    ] {
        let sample = clock
            .sample_with_lead(now, Duration::from_millis(lead_ms))
            .unwrap();
        assert_eq!(sample.position, Duration::from_millis(210));
        assert_eq!(
            sample.projected_position,
            Duration::from_micros(expected_us),
            "lead {lead_ms} ms"
        );
    }
    assert_eq!(
        clock.sample(now + 1_000_000).unwrap(),
        Duration::from_millis(212),
        "prediction does not advance the observed clock"
    );
    let exhausted = clock
        .sample_with_lead(at + 25_000_000, Duration::from_millis(5))
        .unwrap();
    assert_eq!(exhausted.position, Duration::from_millis(225));
    assert_eq!(exhausted.projected_position, exhausted.position);
}

/// A detached (wall-clock) observation goes through the same map.
#[test]
fn a_detached_mapped_observation_runs_at_its_rate() {
    let at = 8_000_000_000;
    let frame = 97_440 + 4_800;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    let mut value = json!({"generation":3,"frame":frame,"at":at,"running":true,"accepted":frame,"detached":true});
    value["media"] = json!(19_200);
    value["rate"] = json!(400);
    clock.observe(&value).unwrap();
    // Past accepted PCM and at 4x: 100 ms of wall clock is 400 ms of media.
    assert_eq!(
        clock.sample(at + 100_000_000).unwrap(),
        Duration::from_millis(800)
    );
}

#[test]
fn an_invalid_map_is_rejected() {
    let frame = 97_440;
    let mut clock = MediaClock::default();
    clock.cut(&cut(), 9).unwrap();
    for (key, mapping) in [
        ("rate only", json!({"rate": 200})),
        ("out of range", json!({"media": 0, "rate": 401})),
        ("below range", json!({"media": 0, "rate": 24})),
        (
            "change behind",
            json!({"media": 0, "rate": 200, "next": {"frame": frame, "media": 0, "rate": 100}}),
        ),
    ] {
        let mut value = long_observation(frame, 8_000_000_000, true);
        for (name, field) in mapping.as_object().unwrap() {
            value[name] = field.clone();
        }
        assert!(clock.observe(&value).is_err(), "{key} accepted");
    }
}
