use std::time::{Duration, Instant};

use wlr_control::protocol::{Problem, ProblemCode};

use super::*;
use crate::restart_policy::{
    FAILURE_WINDOW, MAX_FAILURES, MAX_OWED_LAUNCHES, MAX_WINDOW_FAILURES, STABLE_RUN, retry_delay,
};

fn key(name: &str) -> RefusalKey {
    RefusalKey(name.into())
}

fn problem(text: &str) -> Problem {
    crate::manager::problem(ProblemCode::ProcessExited, text)
}

fn stop(kind: StopKind) -> Stop {
    Stop {
        problem: problem("before"),
        kind,
    }
}

const KINDS: [StopKind; 5] = [
    StopKind::Launch,
    StopKind::Late,
    StopKind::Repeats,
    StopKind::Limit,
    StopKind::GpuLost,
];

/// `x`, which has shown, in `state` and with every counter used.
fn in_state(state: State, now: Instant) -> Attempts {
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    attempts.show(number);
    let wanted = &mut attempts.wanted;
    wanted.failures.fail(now);
    wanted.launches.admit(now, false);
    wanted.retry_used = true;
    wanted.sound = Sound::Failed(SoundFault {
        failures: 1,
        last: "underrun".into(),
    });
    wanted.state = state;
    attempts
}

fn states(now: Instant) -> Vec<State> {
    let mut states = vec![State::Ready, State::Paused { until: now }];
    states.extend(KINDS.map(|kind| State::Stopped(stop(kind))));
    states
}

fn is_fresh(attempts: &Attempts) -> bool {
    let wanted = &attempts.wanted;
    wanted.state == State::Ready
        && wanted.failures.failures == 0
        && wanted.failures.recent.is_empty()
        && !wanted.retry_used
        && wanted.sound == Sound::Normal
}

/// One row of the table: the state after an event for each state before it.
fn row(now: Instant, event: impl Fn(&mut Attempts), after: impl Fn(&State) -> State) {
    for before in states(now) {
        let mut attempts = in_state(before.clone(), now);
        event(&mut attempts);
        assert_eq!(attempts.wanted.state, after(&before), "from {before:?}");
    }
}

fn unless_paused(before: &State) -> State {
    match before {
        State::Paused { .. } => State::Ready,
        other => other.clone(),
    }
}

#[test]
fn a_choice_is_a_try_with_nothing_held_against_it() {
    let now = Instant::now();
    for before in states(now) {
        let mut same = in_state(before.clone(), now);
        same.choose(key("x"));
        assert!(is_fresh(&same), "the same from {before:?}");
        assert!(same.previous.is_none());

        let mut other = in_state(before.clone(), now);
        other.choose(key("y"));
        assert!(is_fresh(&other), "another from {before:?}");
        assert_eq!(other.previous.unwrap().state, before, "x keeps its record");
    }
}

#[test]
fn an_edit_tries_another_recipe_and_keeps_the_failures_of_the_hour() {
    let now = Instant::now();
    row(now, |attempts| attempts.edit(key("x"), now), State::clone);
    row(
        now,
        |attempts| attempts.edit(key("y"), now),
        |_| State::Ready,
    );
    let mut attempts = in_state(State::Ready, now);
    attempts.edit(key("y"), now);
    assert_eq!(attempts.wanted.failures.failures, 0);
    assert_eq!(attempts.wanted.failures.recent.len(), 1);
}

/// Something edits a wallpaper that crashes every half a minute: each recipe
/// is another try, but not for ever. The user's own choice starts anew.
#[test]
fn edits_do_not_restart_a_crashing_wallpaper_for_ever() {
    let start = Instant::now();
    let mut now = start;
    let mut attempts = Attempts::new(key("0"));
    let mut processes = 0;
    for edit in 1..120 {
        if *attempts.state() == State::Ready {
            let number = attempts.begin();
            attempts.show(number);
            processes += 1;
            attempts.fail(number, now, problem("crash"), None);
        }
        now += Duration::from_secs(30);
        attempts.edit(key(&edit.to_string()), now);
    }
    assert!(now.duration_since(start) < FAILURE_WINDOW);
    assert_eq!(processes, MAX_WINDOW_FAILURES);
    assert!(attempts.waits_for_recover().is_some());
    assert!(attempts.start().is_err());
    attempts.choose(key("chosen"));
    assert!(is_fresh(&attempts));
}

#[test]
fn start_tries_again_unless_the_wallpaper_waits_for_recover() {
    let now = Instant::now();
    for before in states(now) {
        let mut attempts = in_state(before.clone(), now);
        let waits = matches!(&before, State::Stopped(stop) if stop.kind.needs_recover());
        assert_eq!(attempts.start().is_err(), waits, "{before:?}");
        if waits {
            assert_eq!(attempts.wanted.state, before);
        } else {
            assert_eq!(attempts.wanted.state, State::Ready, "{before:?}");
            assert_eq!(attempts.wanted.failures.failures, 0);
            assert_eq!(attempts.wanted.failures.recent.len(), 1, "of the hour");
        }
    }
}

#[test]
fn a_stop_and_a_neighbour_that_starts_end_a_pause_and_nothing_else() {
    let now = Instant::now();
    row(now, Attempts::stop, unless_paused);
    row(now, Attempts::resume_with_neighbour, unless_paused);
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    attempts.fail(number, now, problem("crash"), None);
    attempts.resume_with_neighbour();
    assert_eq!(attempts.wanted.failures.failures, 1, "the count stays");
}

/// The wallpaper crashes, the user presses stop and start, and only then its
/// end is proven: that failure is not the new try's.
#[test]
fn a_failure_of_an_earlier_try_changes_no_later_one() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    let crashed = attempts.begin();
    attempts.show(crashed);
    attempts.stop();
    attempts.start().unwrap();
    attempts.fail(crashed, now, problem("crash"), None);
    assert!(is_fresh(&attempts));
    // A process that was replaced ends badly, long after another shows.
    attempts.choose(key("y"));
    let shown = attempts.begin();
    attempts.show(shown);
    let before = format!("{attempts:?}");
    attempts.fail(crashed, now, problem("exit 1"), None);
    attempts.show(crashed);
    attempts.observe(crashed, true, now);
    assert!(!attempts.retry(crashed, now));
    let refused = attempts.refuse(crashed, StopKind::Repeats, problem("exit 1"));
    assert_eq!(refused, Refusal::NotRefused);
    assert_eq!(format!("{attempts:?}"), before);
}

#[test]
fn only_a_pause_that_is_over_resumes_and_it_keeps_its_count() {
    let now = Instant::now();
    row(
        now,
        |attempts| {
            attempts.resume(now);
        },
        unless_paused,
    );
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    attempts.fail(number, now, problem("crash"), None);
    let until = attempts.resumes_at().unwrap();
    assert_eq!(until, now + retry_delay(1));
    assert!(!attempts.resume(until - Duration::from_millis(1)));
    assert!(attempts.resume(until));
    assert_eq!(attempts.wanted.failures.failures, 1);
    assert_eq!(attempts.begin(), number, "the same try goes on");
}

#[test]
fn a_launch_nobody_asked_for_needs_ready_and_has_a_limit() {
    let now = Instant::now();
    for before in states(now) {
        let mut attempts = in_state(before.clone(), now);
        let launched = attempts.launch(now, true, problem("limit"));
        assert_eq!(launched, before == State::Ready, "from {before:?}");
        assert_eq!(attempts.wanted.state, before);
    }
    for shows in [false, true] {
        let mut attempts = Attempts::new(key("x"));
        for _ in 0..MAX_OWED_LAUNCHES {
            assert!(attempts.launch(now, shows, problem("limit")));
        }
        assert!(!attempts.launch(now, shows, problem("limit")));
        // What shows is not stopped, it only gets no further process.
        let stopped =
            matches!(attempts.state(), State::Stopped(stop) if stop.kind == StopKind::Launch);
        assert_eq!(stopped, !shows);
    }
}

#[test]
fn giving_up_stops_an_empty_output_and_counts_a_failure_beside_a_picture() {
    let now = Instant::now();
    row(
        now,
        |attempts| attempts.give_up(problem("before"), true, now),
        |before| match before {
            State::Stopped(_) => before.clone(),
            State::Ready | State::Paused { .. } => State::Paused {
                until: now + retry_delay(2),
            },
        },
    );
    row(
        now,
        |attempts| attempts.give_up(problem("before"), false, now),
        |_| State::Stopped(stop(StopKind::Launch)),
    );
}

/// Each launch leaves a mark, also beside a picture: the tries come to an end.
#[test]
fn a_launch_that_always_fails_beside_a_picture_ends() {
    let mut now = Instant::now();
    let mut attempts = in_state(State::Ready, now);
    let mut tries = 0;
    while !matches!(attempts.state(), State::Stopped(_)) {
        attempts.resume(now);
        if attempts.launch(now, true, problem("limit")) {
            tries += 1;
            assert!(tries <= MAX_WINDOW_FAILURES, "no end");
            attempts.give_up(problem("spawn"), true, now);
        }
        now += Duration::from_secs(61);
    }
}

/// What a failed Shared process or a lack of memory taught holds until the next
/// try, whoever asks for it, and concerns no other try.
#[test]
fn the_next_try_may_share_and_start_beside_again() {
    let now = Instant::now();
    let learn = |attempts: &mut Attempts, number| {
        attempts.part(number);
        attempts.does_not_fit_beside(number);
    };
    let learnt = |attempts: &Attempts| (attempts.runs_alone(), !attempts.fits_beside());
    let mut attempts = in_state(State::Ready, now);
    let number = attempts.begin();
    learn(&mut attempts, number);
    attempts.fail(number, now, problem("crash"), None);
    attempts.edit(key("x"), now);
    assert_eq!(learnt(&attempts), (true, true), "the same try");
    let next: [fn(&mut Attempts, Instant); 3] = [
        |attempts, _| attempts.choose(key("x")),
        |attempts, now| attempts.edit(key("y"), now),
        |attempts, _| assert!(attempts.start().is_ok()),
    ];
    for next in next {
        let mut attempts = attempts.clone();
        next(&mut attempts, now);
        assert_eq!(learnt(&attempts), (false, false), "another try");
        learn(&mut attempts, number);
        assert_eq!(
            learnt(&attempts),
            (false, false),
            "a late word of the old one"
        );
    }
}

#[test]
fn a_failure_beside_a_successor_counts_and_holds_nothing_back() {
    let now = Instant::now();
    let mut attempts = in_state(State::Ready, now);
    let number = attempts.begin();
    attempts.fail_beside_successor(number, now);
    assert_eq!(*attempts.state(), State::Ready);
    assert_eq!(attempts.wanted.failures.failures, 2);
}

#[test]
fn a_failure_pauses_and_a_stopped_wallpaper_stays_stopped() {
    let now = Instant::now();
    row(
        now,
        |attempts| {
            let number = attempts.wanted.number;
            attempts.fail(number, now, problem("crash"), None);
        },
        |before| match before {
            State::Stopped(_) => before.clone(),
            _ => State::Paused {
                until: now + retry_delay(2),
            },
        },
    );
}

#[test]
fn a_refusal_goes_back_to_the_previous_record_and_remembers_what_it_refused() {
    let now = Instant::now();
    for before in states(now) {
        for kind in KINDS {
            let mut attempts = in_state(before.clone(), now);
            attempts.choose(key("y"));
            attempts.begin();
            // Another choice before the first is over changes nothing in what
            // the output goes back to, nor does a stop.
            attempts.choose(key("z"));
            attempts.stop();
            let number = attempts.begin();
            let refusal = attempts.refuse(number, kind, problem("no first frame"));
            assert_eq!(refusal, Refusal::WentBack);
            assert_eq!(attempts.wanted.of, key("x"));
            assert_eq!(attempts.wanted.state, before);
            assert_eq!(attempts.wanted.failures.failures, 1, "with its count");
            let stop = attempts.refused(&key("z")).unwrap();
            assert_eq!(
                (stop.kind, &stop.problem),
                (kind, &problem("no first frame"))
            );
            assert_eq!(attempts.refused(&key("y")), None);
        }
    }
}

/// The old wallpaper dies while the next one prepares: that is its own
/// failure, and it is there when the output goes back.
#[test]
fn the_previous_wallpaper_counts_its_own_failure() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    let old = attempts.begin();
    attempts.show(old);
    attempts.choose(key("y"));
    let next = attempts.begin();
    attempts.fail(old, now, problem("crash"), None);
    assert_eq!(*attempts.state(), State::Ready, "y goes on");
    attempts.refuse(next, StopKind::Repeats, problem("no"));
    assert_eq!(
        *attempts.state(),
        State::Paused {
            until: now + retry_delay(1)
        }
    );
}

#[test]
fn a_refusal_with_nothing_to_go_back_to_stops_the_wallpaper() {
    for kind in KINDS {
        for chosen in [false, true] {
            let mut attempts = Attempts::new(key("x"));
            attempts.begin();
            if chosen {
                // x never showed either.
                attempts.choose(key("y"));
            }
            let number = attempts.begin();
            let refusal = attempts.refuse(number, kind, problem("no"));
            assert_eq!(refusal, Refusal::Stopped);
            assert!(matches!(attempts.state(), State::Stopped(stop) if stop.kind == kind));
        }
    }
}

/// A shared process that fails before its first frame refuses only what is new
/// in it: a member that already shows its wallpaper keeps its record.
#[test]
fn a_wallpaper_that_has_shown_is_not_refused() {
    let now = Instant::now();
    row(
        now,
        |attempts| {
            let number = attempts.begin();
            let refusal = attempts.refuse(number, StopKind::Repeats, problem("no"));
            assert_eq!(refusal, Refusal::NotRefused);
        },
        State::clone,
    );
}

/// What the settings file needs: a wallpaper that was refused is not tried
/// again by comparing the wanted with the shown, however long it goes on.
#[test]
fn a_refused_wallpaper_is_remembered_until_it_is_chosen() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("shown"));
    let shown = attempts.begin();
    attempts.show(shown);
    attempts.choose(key("bad"));
    let bad = attempts.begin();
    attempts.refuse(bad, StopKind::Repeats, problem("no"));
    // The shown one crashes, restarts, runs on, and others come and go.
    attempts.fail(shown, now, problem("crash"), None);
    assert!(attempts.resume(now + Duration::from_secs(1)));
    attempts.show(shown);
    attempts.observe(shown, true, now + Duration::from_secs(2));
    attempts.observe(shown, true, now + Duration::from_secs(2) + STABLE_RUN);
    attempts.choose(key("temporary"));
    let temporary = attempts.begin();
    attempts.show(temporary);
    attempts.stop();
    attempts.start().unwrap();
    assert_eq!(
        attempts.refused(&key("bad")).map(|stop| stop.kind),
        Some(StopKind::Repeats)
    );
    attempts.choose(key("bad"));
    assert_eq!(attempts.refused(&key("bad")), None);
}

#[test]
fn the_retry_after_the_previous_wallpaper_is_off_is_one_until_it_shows() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    attempts.choose(key("y"));
    let number = attempts.begin();
    assert!(attempts.retry(number, now));
    assert!(attempts.resume(now));
    assert!(!attempts.retry(number, now));
    attempts.show(number);
    assert!(attempts.retry(number, now));
}

#[test]
fn failures_in_a_row_stop_and_a_minute_of_running_forgives_them() {
    let start = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    for _ in 1..MAX_FAILURES {
        attempts.fail(number, start, problem("crash"), None);
        assert!(matches!(attempts.state(), State::Paused { .. }));
    }
    let mut ran = attempts.clone();
    attempts.fail(number, start, problem("last"), None);
    let stop = attempts.waits_for_recover().unwrap();
    assert_eq!(
        (stop.kind, &stop.problem),
        (StopKind::Limit, &problem("last"))
    );
    ran.resume(start + Duration::from_secs(60));
    ran.observe(number, true, start);
    ran.observe(number, true, start + STABLE_RUN);
    ran.fail(number, start + STABLE_RUN, problem("crash"), None);
    assert!(matches!(ran.state(), State::Paused { .. }));
}

/// A wallpaper that dies a second after each good minute: the count of the
/// hour stops it, not the count in a row.
#[test]
fn a_crash_every_sixty_first_second_ends_within_the_hour() {
    let start = Instant::now();
    let mut now = start;
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    let mut crashes = 0;
    while !matches!(attempts.state(), State::Stopped(_)) {
        assert!(crashes < MAX_WINDOW_FAILURES, "restarted forever");
        attempts.observe(number, true, now);
        now += STABLE_RUN + Duration::from_secs(1);
        attempts.observe(number, true, now);
        assert_eq!(attempts.wanted.failures.failures, 0, "forgiven in a row");
        attempts.fail(number, now, problem("crash"), None);
        crashes += 1;
        if let Some(until) = attempts.resumes_at() {
            now = until;
            assert!(attempts.resume(now));
        }
    }
    assert_eq!(crashes, MAX_WINDOW_FAILURES);
    assert!(now.duration_since(start) < FAILURE_WINDOW);
}

#[test]
fn a_series_with_a_sound_fault_gets_one_series_without_sound() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    // One fault of the sound among others is enough.
    attempts.fail(number, now, problem("sound"), Some("underrun".into()));
    for _ in 1..MAX_FAILURES {
        attempts.fail(number, now, problem("crash"), None);
    }
    assert!(
        matches!(attempts.sound(), Sound::Silent(fault) if fault.failures == 1),
        "{attempts:?}"
    );
    assert_eq!(attempts.resumes_at(), Some(now), "at once");
    for _ in 0..MAX_FAILURES {
        assert!(!matches!(attempts.state(), State::Stopped(_)));
        attempts.fail(number, now, problem("crash"), None);
    }
    assert!(matches!(attempts.state(), State::Stopped(_)));
}

#[test]
fn a_good_minute_forgets_a_sound_fault_and_a_new_volume_the_silence_too() {
    let now = Instant::now();
    let fault = SoundFault {
        failures: 1,
        last: "underrun".into(),
    };
    for (before, after) in [
        (Sound::Failed(fault.clone()), Sound::Normal),
        (Sound::Silent(fault.clone()), Sound::Silent(fault)),
    ] {
        let mut attempts = Attempts::new(key("x"));
        let number = attempts.begin();
        attempts.wanted.failures.fail(now);
        attempts.wanted.sound = before;
        attempts.observe(number, true, now);
        attempts.observe(number, true, now + STABLE_RUN);
        assert_eq!(*attempts.sound(), after);
        attempts.sound_changed();
        assert_eq!(*attempts.sound(), Sound::Normal);
    }
    row(now, Attempts::sound_changed, State::clone);
}

#[test]
fn each_kind_of_stop_says_who_lifts_it_and_whether_the_next_service_keeps_it() {
    assert_eq!(
        KINDS.map(|kind| (kind.needs_recover(), kind.outlives_service())),
        [
            (false, false),
            (true, false),
            (true, true),
            (true, true),
            (false, true)
        ]
    );
}

/// A wallpaper that takes the graphics device down takes it from everyone.
#[test]
fn a_second_loss_of_the_graphics_device_within_the_hour_stops_the_wallpaper() {
    let start = Instant::now();
    let lost = || {
        let mut attempts = Attempts::new(key("x"));
        let number = attempts.begin();
        attempts.show(number);
        attempts.lose_gpu(number, start, false, problem("lost"), problem("twice"));
        assert!(
            matches!(attempts.state(), State::Paused { .. }),
            "one retry"
        );
        attempts.resume(start + Duration::from_secs(1));
        (attempts, number)
    };
    let stops = |attempts: &Attempts| matches!(attempts.state(), State::Stopped(stop) if stop.kind == StopKind::GpuLost && stop.problem == problem("twice"));

    let (mut attempts, number) = lost();
    let minute = start + 2 * STABLE_RUN;
    attempts.observe(number, true, start + Duration::from_secs(1));
    attempts.observe(number, true, minute);
    attempts.lose_gpu(number, minute, false, problem("lost"), problem("twice"));
    assert!(stops(&attempts), "a good minute does not forgive it");

    let (mut attempts, number) = lost();
    let later = start + FAILURE_WINDOW + Duration::from_secs(1);
    attempts.lose_gpu(number, later, false, problem("lost"), problem("twice"));
    assert!(!stops(&attempts), "an hour does");

    let next: [(fn(&mut Attempts, Instant), bool); 3] = [
        (|attempts, now| attempts.edit(key("y"), now), true),
        (|attempts, _| assert!(attempts.start().is_ok()), true),
        (|attempts, _| attempts.choose(key("x")), false),
    ];
    for (next, stopped) in next {
        let (mut attempts, _) = lost();
        next(&mut attempts, minute);
        let number = attempts.begin();
        attempts.lose_gpu(number, minute, false, problem("lost"), problem("twice"));
        assert_eq!(stops(&attempts), stopped, "only a choice forgets it");
        if stopped {
            // The button works each time, and each time gives one try.
            assert!(attempts.start().is_ok());
            assert_eq!(*attempts.state(), State::Ready);
            let number = attempts.begin();
            attempts.lose_gpu(number, minute, false, problem("lost"), problem("twice"));
            assert!(stops(&attempts), "the next loss stops it again");
        }
    }
}

/// Some drivers lose the device at each wake-up: that is not the wallpaper.
#[test]
fn losing_the_graphics_device_to_a_sleep_does_not_count() {
    let start = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    let number = attempts.begin();
    attempts.show(number);
    for (minute, through_sleep, stops) in [
        (0, true, false),
        (10, true, false),
        (20, false, false),
        (30, true, false),
        (40, false, true),
    ] {
        let now = start + Duration::from_secs(60 * minute);
        attempts.observe(number, true, now);
        attempts.observe(number, true, now + STABLE_RUN);
        let now = now + STABLE_RUN;
        attempts.lose_gpu(
            number,
            now,
            through_sleep,
            problem("lost"),
            problem("twice"),
        );
        assert_eq!(
            matches!(attempts.state(), State::Stopped(_)),
            stops,
            "minute {minute}"
        );
        attempts.resume(now + Duration::from_secs(1));
    }
}

#[test]
fn a_process_knows_that_the_machine_slept_while_it_ran() {
    let boot = |seconds| BootInstant::from_offset(Duration::from_secs(seconds));
    let started = Started {
        awake: Instant::now(),
        boot: boot(100),
    };
    let after = |awake, asleep| Started {
        awake: started.awake + Duration::from_secs(awake),
        boot: boot(100 + awake + asleep),
    };
    assert!(!started.slept_until(after(3600, 0)));
    assert!(started.slept_until(after(3600, 30)));
    assert!(
        !after(1, 30).slept_until(after(3600, 30)),
        "slept before it"
    );
}
