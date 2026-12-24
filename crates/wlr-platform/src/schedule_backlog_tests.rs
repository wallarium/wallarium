use super::*;

fn apply_mode(schedule: &mut Schedule, cap: u32, refresh_mhz: u32) -> Duration {
    let period = refresh_period(Some(refresh_mhz));
    schedule.set_period(period);
    schedule.set_pacing(pacing(cap, FpsMode::Cap, Some(refresh_mhz), None));
    period.unwrap()
}

#[test]
fn cap_lock_divisor_allows_one_percent_clock_tolerance() {
    for (feedback_mhz, cap, divisor, expected_fps) in [
        (121_000, 30, 4, 30.25),
        (60_540, 30, 2, 30.27),
        (144_000, 30, 5, 28.8),
        (120_050, 60, 2, 60.025),
        (72_000, 30, 3, 24.0),
        (120_000, 30, 4, 30.0),
    ] {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, cap, Backend::Feedback);
        apply_mode(&mut schedule, cap, 120_000);
        let period = refresh_period(Some(feedback_mhz)).unwrap();
        schedule.presented_feedback(Some(period), None, None, now);

        let (n, locked_period) = schedule
            .lock_pacing()
            .expect("expected divisor lock pacing");
        let label = format!("{feedback_mhz} mHz feedback at cap {cap}");
        assert_eq!((n, locked_period), (u64::from(divisor), period), "{label}");
        let fps = (locked_period * divisor).as_secs_f64().recip();
        assert!((fps - expected_fps).abs() < 0.001, "{label}: {fps} fps");
    }
}

#[test]
fn cap_lock_divisor_respects_the_nanosecond_boundary() {
    let period = Duration::from_nanos(8_250_000);
    let cap = Duration::from_millis(25);
    assert_eq!(cap_lock_divisor(cap, period), 3);
    assert_eq!(cap_lock_divisor(cap + Duration::from_nanos(1), period), 4);
}

#[test]
fn nearby_slower_feedback_keeps_the_cap_lock_target() {
    let first_start = Instant::now();
    let mut schedule = Schedule::new(first_start, 1, Backend::Feedback);
    apply_mode(&mut schedule, 1, 120_000);
    let period = refresh_period(Some(116_000)).unwrap();
    let work = Duration::from_micros(100);
    let latch = Duration::from_micros(1_500);
    let first_commit = first_start + work;
    let first_vblank = first_commit + latch;
    assert!(schedule.completed(first_start, first_commit, PresentOutcome::Presented));
    schedule.presented_feedback(
        Some(period),
        None,
        Some(Shown {
            frame: 0,
            vblank: first_vblank,
            seq: 1,
        }),
        first_vblank + Duration::from_millis(1),
    );

    // The mode uses 120 vblanks, while the feedback clock needs only 115.
    let latch_cutoff = first_vblank + period * 115 - latch;
    assert_eq!(schedule.lock_pacing(), Some((115, period)));
    schedule.permission = true;
    let next_start = schedule.next_frame;
    assert!(schedule.ready(next_start));
    assert!(next_start >= first_start + period * 115 - period / 2);
    assert!(next_start + work <= latch_cutoff, "missed the 115th vblank");
}

#[test]
fn held_deadline_is_reanchored_when_the_mode_is_seen_after_a_commit() {
    let first = Instant::now();
    let mut schedule = Schedule::new(first, 30, Backend::Feedback);
    let old_period = apply_mode(&mut schedule, 30, 120_000);
    schedule.held_commit = true;
    assert!(schedule.completed(first, first, PresentOutcome::Presented));
    let vblank = first + old_period / 2;
    schedule.presented_feedback(
        Some(old_period),
        None,
        Some(Shown {
            frame: 0,
            vblank,
            seq: 1,
        }),
        vblank + Duration::from_millis(1),
    );

    schedule.permission = true;
    schedule.prepared(first, first + Duration::from_millis(6));
    let render_at = schedule.render_start().unwrap();
    let committed = schedule.commit_deadline().unwrap();
    assert!(
        render_at + Duration::from_millis(6) < committed,
        "frame must wait in present"
    );
    // The refresh changes during the hold. Output dispatch cannot report it until present returns.
    assert!(schedule.completed(committed, committed, PresentOutcome::Presented));
    let new_period = apply_mode(&mut schedule, 30, 60_050);

    let interval = schedule.commit_deadline().unwrap() - committed;
    assert_eq!(
        interval,
        new_period * 2,
        "mode change must use the new cadence"
    );
}

#[test]
fn skipped_held_frame_retries_from_the_last_commit_on_the_new_clock() {
    for mode_update in [true, false] {
        let first = Instant::now();
        let mut schedule = Schedule::new(first, 1, Backend::Feedback);
        let fast = apply_mode(&mut schedule, 1, 120_000);
        let slow = refresh_period(Some(60_000)).unwrap();
        schedule.held_commit = true;
        assert!(schedule.completed(first, first, PresentOutcome::Presented));
        // The no-counter path guards 120 periods on the slower reported clock.
        schedule.presented_feedback(Some(slow), None, None, first + slow);
        schedule.permission = true;
        let skipped = schedule.commit_deadline().unwrap();
        assert!(schedule.ready(skipped));
        assert!(!schedule.completed(skipped, skipped, PresentOutcome::Skipped));

        let updated_at = skipped + Duration::from_millis(1);
        let (divisor, period) = if mode_update {
            (60, apply_mode(&mut schedule, 1, 60_000))
        } else {
            schedule.presented_feedback(Some(fast), None, None, updated_at);
            (120, fast)
        };
        let retry_at = schedule.render_start().unwrap();
        assert!(
            retry_at >= skipped + Duration::from_millis(16),
            "retry lost acquire backoff"
        );
        assert!(
            retry_at <= updated_at + Duration::from_millis(100),
            "mode_update={mode_update}: stale retry waits {:?} after the update",
            retry_at - updated_at,
        );
        let committed = retry_at.max(schedule.commit_deadline().unwrap());
        assert!(schedule.ready(retry_at));
        assert!(schedule.completed(committed, committed, PresentOutcome::Presented));
        assert!(committed - first >= period * divisor - period / 2);
    }
}

#[test]
fn skipped_timer_divisor_retries_at_the_new_mode_spacing_with_backoff() {
    for (divisor, old_mhz, new_mhz) in [
        (8, 30_000, 120_000),
        (8, 120_000, 30_000),
        (2, 30_000, 240_000),
    ] {
        let started = Instant::now();
        let skipped_at = started + Duration::from_millis(4);
        let mut schedule = Schedule::new(started, 240, Backend::Callbacks);
        let mode = FpsMode::RefreshDivisor(RefreshDivisor::new(divisor).unwrap());
        let old = pacing(240, mode, Some(old_mhz), None);
        schedule.set_period(refresh_period(Some(old_mhz)));
        schedule.set_pacing(old);
        assert!(!schedule.completed(started, skipped_at, PresentOutcome::Skipped));
        assert_eq!(schedule.wait(skipped_at, Duration::MAX), old.spacing());

        let new = pacing(240, mode, Some(new_mhz), None);
        schedule.set_period(refresh_period(Some(new_mhz)));
        schedule.set_pacing(new);
        let retry_delay = new.spacing().max(Duration::from_millis(16));
        let retry_at = skipped_at + retry_delay;
        let label = format!("divisor {divisor}, {old_mhz} -> {new_mhz} mHz");
        assert_eq!(
            schedule.wait(skipped_at, Duration::MAX),
            retry_delay,
            "{label}"
        );
        for early_preparation in [false, true] {
            schedule.early_preparation = early_preparation;
            assert!(
                !schedule.ready(retry_at - Duration::from_nanos(1)),
                "{label}"
            );
            assert!(schedule.ready(retry_at), "{label}");
        }
    }
}
