use super::*;

#[test]
#[should_panic(expected = "released before the pacing deadline")]
fn simulation_rejects_a_presenter_that_commits_before_its_deadline() {
    simulate_with_presenter(
        "presenter ignores the deadline",
        Scenario {
            work: |_, _| Duration::from_millis(6),
            held: true,
            counter: |_| false,
            ..Scenario::cap_30()
        },
        SimulatedPresenter {
            held: true,
            ignore_commit_deadline: true,
            ..SimulatedPresenter::default()
        },
    );
}

#[test]
fn first_commit_after_counter_loss_without_a_fresh_plan_uses_the_mode_floor() {
    let label = "S4a: counter loss with an expired anchor";
    let result = simulate(
        label,
        Scenario {
            reported_refresh_ns: 6_944_444,
            work: |frame, _| Duration::from_micros(if frame == 1 { 6_000 } else { 500 }),
            counter: |frame| frame == 0,
            callbacks: CallbackTiming::Paused {
                from: Duration::from_millis(20),
                until: Duration::from_secs(2),
            },
            duration: Duration::from_secs(4),
            ..Scenario::cap_30()
        },
    );
    let period = period_120_hz();
    let minimum = period * 4 - period / 2;
    result.assert_commit_floors(|_, _| Some((4, period)));
    let resumed = &result.submissions[1];
    let next = &result.submissions[2];
    // At resume, pacing still follows the stale counter's 144 Hz clock.
    // Its timer floor is too short, so seq=0 must move the pending attempt.
    assert_eq!(resumed.started, Duration::from_secs(2), "{label}");
    assert_eq!(next.started - resumed.completed, minimum, "{label}");
}

#[test]
fn coalesced_counter_loss_preserves_an_intermediate_period_change() {
    let scenario = Scenario::cap_30();
    let refresh_ns = scenario.reported_refresh_ns;
    let period = period_120_hz();
    let work = Duration::from_millis(6);
    let base = Instant::now();

    for (coalesced, intermediate_refresh_ns, clock_changed) in [
        (false, refresh_ns * 2, true),
        (true, 0, false), // Unknown refresh falls back to the same mode period.
        (true, refresh_ns * 2, true),
    ] {
        let mut schedule = Schedule::new(base, scenario.cap, Backend::Feedback);
        set_simulated_rate(&mut schedule, &scenario, scenario.mode_mhz, scenario.cap);
        let mut feedback = PresentationFeedback::default();
        feedback.committed(0, true);
        let mut last_commit = base + work;
        assert!(schedule.completed(base, last_commit, PresentOutcome::Presented));
        let first_vblank = last_commit + Duration::from_millis(2);
        feedback.presented(feedback.tag(0), 1, refresh_ns, Some(first_vblank));
        feedback.take().unwrap().apply(&mut schedule, first_vblank);

        // Two more frames commit before their presentation feedback is dispatched.
        for frame in 1..=2 {
            schedule.permission = true;
            let start = schedule.next_frame;
            assert!(schedule.ready(start));
            last_commit = start + work;
            feedback.committed(frame, true);
            assert!(schedule.completed(start, last_commit, PresentOutcome::Presented));
        }
        let floor = last_commit + period * 4 - period / 2;
        let locked_deadline = schedule.next_frame;
        assert!(
            locked_deadline < floor,
            "the lock deadline must precede the floor"
        );

        let delivered_at = last_commit + period;
        feedback.presented(feedback.tag(1), 0, intermediate_refresh_ns, None);
        if !coalesced {
            feedback.take().unwrap().apply(&mut schedule, delivered_at);
        }
        feedback.presented(feedback.tag(2), 0, refresh_ns, None);
        feedback.take().unwrap().apply(&mut schedule, delivered_at);

        let expected = if clock_changed {
            floor
        } else {
            locked_deadline
        };
        assert_eq!(
            schedule.next_frame, expected,
            "coalesced={coalesced}, intermediate refresh={intermediate_refresh_ns} ns"
        );
    }
}

#[test]
fn delayed_feedback_cannot_compress_held_commits_on_a_nearby_clock() {
    let scenario = Scenario::cap_30();
    let base = Instant::now();
    let mut schedule = Schedule::new(base, scenario.cap, Backend::Feedback);
    set_simulated_rate(&mut schedule, &scenario, scenario.mode_mhz, scenario.cap);
    schedule.held_commit = true;
    let mut feedback = PresentationFeedback::default();
    feedback.new_target();

    let reported_ns = 8_666_667;
    let period = reported_period(reported_ns, scenario.mode_mhz);
    let first_vblank = base + Duration::from_millis(4);
    feedback.committed(0, true);
    assert!(schedule.completed(base, base, PresentOutcome::Presented));
    feedback.presented(feedback.tag(0), 1, reported_ns, Some(first_vblank));
    feedback
        .take()
        .unwrap()
        .apply(&mut schedule, first_vblank + Duration::from_millis(1));

    // Frame 1 misses its planned commit by 5 ms. Feedback for it is still in flight
    // when frame 2 is due, so the lock predicts from frame 1's original vblank target.
    let second_start = schedule.commit_deadline().unwrap();
    schedule.permission = true;
    assert!(schedule.ready(second_start));
    let second = second_start + Duration::from_millis(5);
    feedback.committed(1, true);
    schedule.prepared(second_start, second);
    assert!(schedule.completed(second, second, PresentOutcome::Presented));
    let third = schedule.commit_deadline().unwrap();
    schedule.permission = true;
    assert!(schedule.ready(third));
    assert!(schedule.completed(third, third, PresentOutcome::Presented));

    let minimum = period * 4 - period / 2;
    for (earlier, later) in [(base, second), (second, third)] {
        assert!(
            later - earlier >= minimum,
            "commit gap {:?} < {minimum:?}",
            later - earlier
        );
    }
}

#[test]
fn held_commits_on_a_mismatched_clock_follow_the_requested_cap() {
    for (label, mode_mhz, refresh_ns, divisor, min_fps) in [
        ("59.7 Hz feedback", 120_000, 16_750_419, 2, 29.8),
        ("60.54 Hz feedback", 120_000, 16_518_005, 2, 30.26),
        // Five feedback periods take 33.34 ms, above the 33 ms cap boundary (29.99 fps).
        ("149.95 Hz feedback", 119_450, 6_668_890, 5, 29.98),
    ] {
        let scenario = Scenario {
            mode_mhz,
            reported_refresh_ns: refresh_ns,
            work: |_, _| Duration::from_millis(6),
            held: true,
            latch: LATCH,
            ..Scenario::cap_30()
        };
        let cap = u128::from(scenario.cap);
        let period = reported_period(refresh_ns, scenario.mode_mhz);
        let result = simulate(label, scenario);
        result.assert_commit_floors(|_, _| Some((divisor, period)));
        let submissions = &result.submissions;
        let elapsed = submissions.last().unwrap().completed - submissions[0].completed;
        let intervals = u32::try_from(submissions.len() - 1).unwrap();
        assert!(
            elapsed.as_nanos() * cap * 100 >= u128::from(intervals) * 99 * 1_000_000_000,
            "{label}: exceeded cap / 0.99 over the run"
        );
        assert!(result.metrics.fps >= min_fps, "{label}: {}", result.metrics);
    }
}
