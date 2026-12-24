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

fn stopped(kind: StopKind) -> State {
    State::Stopped(Stop {
        problem: problem("before"),
        kind,
    })
}

const KINDS: [StopKind; 3] = [StopKind::Launch, StopKind::TimedOut, StopKind::Repeats];

/// `x` in `state`, with every counter used.
fn in_state(state: State, now: Instant) -> Attempts {
    let mut attempts = Attempts::new(key("x"));
    attempts.wanted.failures.fail(now);
    attempts.wanted.launches.admit(now, false);
    attempts.wanted.retry_used = true;
    attempts.wanted.sound = Sound::Failed(SoundFault {
        failures: 1,
        last: "underrun".into(),
    });
    attempts.wanted.state = state;
    attempts
}

fn states(now: Instant) -> Vec<State> {
    let mut states = vec![State::Ready, State::Paused { until: now }];
    states.extend(KINDS.map(stopped));
    states
}

fn is_fresh(attempt: &Attempt) -> bool {
    attempt.state == State::Ready
        && attempt.failures.failures == 0
        && attempt.failures.recent.is_empty()
        && !attempt.retry_used
        && attempt.sound == Sound::Normal
}

/// One row of the table: the state after an event for each state before it.
fn row(now: Instant, event: impl Fn(&mut Attempts), after: impl Fn(&State) -> State) {
    for before in states(now) {
        let mut attempts = in_state(before.clone(), now);
        event(&mut attempts);
        assert_eq!(attempts.wanted.state, after(&before), "from {before:?}");
    }
}

fn unchanged(state: &State) -> State {
    state.clone()
}

#[test]
fn a_choice_is_a_fresh_try_from_every_state() {
    let now = Instant::now();
    for before in states(now) {
        let mut same = in_state(before.clone(), now);
        same.choose(key("x"));
        assert!(is_fresh(&same.wanted), "the same from {before:?}");
        assert!(same.previous.is_none());

        let mut other = in_state(before.clone(), now);
        other.choose(key("y"));
        assert!(is_fresh(&other.wanted), "another from {before:?}");
        assert_eq!(other.state_of(&key("x")), before, "x keeps its record");
    }
}

#[test]
fn start_tries_again_unless_the_wallpaper_waits_for_recover() {
    let now = Instant::now();
    for before in states(now) {
        let mut attempts = in_state(before.clone(), now);
        let refused = attempts.start().is_err();
        let waits = matches!(
            before,
            State::Stopped(Stop {
                kind: StopKind::TimedOut | StopKind::Repeats,
                ..
            })
        );
        assert_eq!(refused, waits, "{before:?}");
        if waits {
            assert_eq!(attempts.wanted.state, before);
        } else {
            assert!(is_fresh(&attempts.wanted), "{before:?}");
        }
    }
}

#[test]
fn a_stop_ends_a_pause_and_no_stopped_state() {
    row(Instant::now(), Attempts::stop, |before| match before {
        State::Paused { .. } => State::Ready,
        other => other.clone(),
    });
}

/// The user sees a crash, presses stop and then start: nothing is left to
/// decide.
#[test]
fn a_crash_then_stop_then_start_is_a_fresh_try() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    attempts.fail(now, problem("crash"), None);
    attempts.stop();
    assert!(!attempts.resume(now + Duration::from_secs(60)));
    attempts.start().unwrap();
    assert!(is_fresh(&attempts.wanted));
}

#[test]
fn only_a_pause_that_is_over_resumes_and_it_keeps_its_count() {
    let now = Instant::now();
    row(
        now,
        |attempts| {
            attempts.resume(now);
        },
        |before| match before {
            State::Paused { .. } => State::Ready,
            other => other.clone(),
        },
    );
    let mut attempts = Attempts::new(key("x"));
    attempts.fail(now, problem("crash"), None);
    let until = attempts.resumes_at().unwrap();
    assert_eq!(until, now + retry_delay(1));
    assert!(!attempts.resume(until - Duration::from_millis(1)));
    assert!(attempts.resume(until));
    assert_eq!(attempts.wanted.failures.failures, 1);
}

#[test]
fn a_launch_nobody_asked_for_needs_ready_and_has_a_limit() {
    let now = Instant::now();
    row(
        now,
        |attempts| {
            attempts.launch(now, false, problem("limit"));
        },
        unchanged,
    );
    for before in states(now).into_iter().skip(1) {
        let mut attempts = in_state(before.clone(), now);
        assert!(
            !attempts.launch(now, true, problem("limit")),
            "from {before:?}"
        );
    }
    let mut attempts = Attempts::new(key("x"));
    for _ in 0..MAX_OWED_LAUNCHES {
        assert!(attempts.launch(now, false, problem("limit")));
    }
    assert!(!attempts.launch(now, false, problem("limit")));
    assert_eq!(
        attempts.wanted.state,
        State::Stopped(Stop {
            problem: problem("limit"),
            kind: StopKind::Launch
        })
    );
}

#[test]
fn a_failure_pauses_or_stops_and_a_stopped_wallpaper_stays_stopped() {
    let now = Instant::now();
    row(
        now,
        |attempts| attempts.fail(now, problem("crash"), None),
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
            // Another choice before the first is over changes nothing in what
            // the output goes back to.
            attempts.choose(key("z"));
            let refusal = attempts.refuse(kind, problem("no first frame"), true);
            assert_eq!(refusal, Refusal::WentBack);
            assert_eq!(attempts.wanted.of, key("x"));
            assert_eq!(attempts.wanted.state, before);
            assert_eq!(attempts.wanted.failures.failures, 1, "with its count");
            assert_eq!(
                attempts.state_of(&key("z")),
                State::Stopped(Stop {
                    problem: problem("no first frame"),
                    kind
                })
            );
            assert_eq!(attempts.state_of(&key("y")), State::Ready);
        }
    }
}

#[test]
fn a_refusal_with_nothing_to_go_back_to_stops_the_wallpaper() {
    for kind in KINDS {
        for chosen in [false, true] {
            let mut attempts = Attempts::new(key("x"));
            if chosen {
                attempts.choose(key("y"));
            }
            let refusal = attempts.refuse(kind, problem("no"), false);
            assert_eq!(refusal, Refusal::Stopped);
            assert!(matches!(&attempts.wanted.state, State::Stopped(stop) if stop.kind == kind));
            assert!(attempts.previous.is_none());
        }
    }
}

/// What the settings file needs: a wallpaper that was refused is not tried
/// again by comparing the wanted with the shown, however long it goes on.
#[test]
fn a_refused_wallpaper_is_not_tried_again_until_it_is_chosen() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("shown"));
    attempts.choose(key("bad"));
    attempts.refuse(StopKind::Repeats, problem("no"), true);
    // The shown one crashes, restarts, runs on, and others come and go.
    attempts.fail(now, problem("crash"), None);
    assert!(attempts.resume(now + Duration::from_secs(1)));
    attempts.show();
    attempts.observe(true, now + Duration::from_secs(2));
    attempts.observe(true, now + Duration::from_secs(2) + STABLE_RUN);
    attempts.choose(key("temporary"));
    attempts.show();
    attempts.stop();
    attempts.start().unwrap();
    assert!(matches!(
        attempts.state_of(&key("bad")),
        State::Stopped(Stop {
            kind: StopKind::Repeats,
            ..
        })
    ));
    attempts.choose(key("bad"));
    assert_eq!(attempts.state_of(&key("bad")), State::Ready);
}

#[test]
fn the_retry_after_the_previous_wallpaper_is_off_is_one_until_it_shows() {
    let now = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    attempts.choose(key("y"));
    assert!(attempts.retry(now));
    assert!(attempts.resume(now));
    assert!(!attempts.retry(now));
    attempts.show();
    assert!(attempts.retry(now));
}

#[test]
fn failures_in_a_row_stop_and_a_minute_of_running_forgives_them() {
    let start = Instant::now();
    let mut attempts = Attempts::new(key("x"));
    for _ in 1..MAX_FAILURES {
        attempts.fail(start, problem("crash"), None);
        assert!(matches!(attempts.wanted.state, State::Paused { .. }));
    }
    let mut ran = attempts.clone();
    attempts.fail(start, problem("last"), None);
    assert!(matches!(
        &attempts.wanted.state,
        State::Stopped(stop) if stop.kind == StopKind::Repeats && stop.problem == problem("last")
    ));
    ran.resume(start + Duration::from_secs(60));
    ran.observe(true, start);
    ran.observe(true, start + STABLE_RUN);
    ran.fail(start + STABLE_RUN, problem("crash"), None);
    assert!(matches!(ran.wanted.state, State::Paused { .. }));
}

/// A wallpaper that dies a second after each good minute: the count of the
/// hour stops it, not the count in a row.
#[test]
fn a_crash_every_sixty_first_second_ends_within_the_hour() {
    let mut now = Instant::now();
    let start = now;
    let mut attempts = Attempts::new(key("x"));
    let mut crashes = 0;
    while !matches!(attempts.wanted.state, State::Stopped(_)) {
        assert!(crashes < MAX_WINDOW_FAILURES, "restarted forever");
        attempts.observe(true, now);
        now += STABLE_RUN + Duration::from_secs(1);
        attempts.observe(true, now);
        assert_eq!(attempts.wanted.failures.failures, 0, "forgiven in a row");
        attempts.fail(now, problem("crash"), None);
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
    // One fault of the sound among others is enough.
    attempts.fail(now, problem("sound"), Some("underrun".into()));
    for _ in 1..MAX_FAILURES {
        attempts.fail(now, problem("crash"), None);
    }
    assert!(
        matches!(&attempts.wanted.sound, Sound::Silent(fault) if fault.failures == 1),
        "{attempts:?}"
    );
    assert_eq!(attempts.resumes_at(), Some(now), "at once");
    for _ in 0..MAX_FAILURES {
        assert!(!matches!(attempts.wanted.state, State::Stopped(_)));
        attempts.fail(now, problem("crash"), None);
    }
    assert!(matches!(attempts.wanted.state, State::Stopped(_)));

    let mut louder = Attempts::new(key("x"));
    louder.fail(now, problem("sound"), Some("underrun".into()));
    louder.sound_changed();
    assert_eq!(louder.wanted.sound, Sound::Normal);
}

#[test]
fn a_good_minute_forgets_a_sound_fault_but_not_the_silence() {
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
        attempts.wanted.failures.fail(now);
        attempts.wanted.sound = before;
        attempts.observe(true, now);
        attempts.observe(true, now + STABLE_RUN);
        assert_eq!(attempts.wanted.sound, after);
    }
}

#[test]
fn only_a_repeat_outlives_the_service_and_only_a_failed_launch_needs_no_recover() {
    assert_eq!(
        KINDS.map(|kind| (kind.needs_recover(), kind.outlives_service())),
        [(false, false), (true, false), (true, true)]
    );
}
