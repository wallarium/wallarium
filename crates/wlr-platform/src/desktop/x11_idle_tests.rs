//! X11 idle through XSync: the pure state from the counter query and the
//! alarm events, and the SYNC value conversions, without an X server.
use super::*;

const IDLE: sync::Alarm = 0x0020_0001;
const ACTIVE: sync::Alarm = 0x0020_0002;
const TIMEOUT: i64 = 600_000;

/// One step: the query answer (sequence, counter) or an alarm event
/// (sequence, alarm id).
#[derive(Clone, Copy, Debug)]
enum Step {
    Query(u64, i64),
    Alarm(u64, sync::Alarm),
}

#[test]
fn x11_idle_tracker_follows_the_query_and_newer_alarms_only() {
    use Step::{Alarm, Query};
    let cases: &[(&str, &[Step], Option<bool>)] = &[
        ("nothing answered yet", &[], None),
        (
            "an alarm before the query answer is not a state",
            &[Alarm(3, IDLE)],
            None,
        ),
        (
            "counter below the timeout",
            &[Query(10, 5_000)],
            Some(false),
        ),
        ("counter at the timeout", &[Query(10, TIMEOUT)], Some(true)),
        (
            "already idle at start, then input",
            &[Query(10, TIMEOUT + 1), Alarm(12, ACTIVE)],
            Some(false),
        ),
        (
            "goes idle after the query",
            &[Query(10, 0), Alarm(11, IDLE)],
            Some(true),
        ),
        (
            "an event from before the query is older than its answer",
            &[Query(10, 0), Alarm(9, IDLE)],
            Some(false),
        ),
        (
            "an event generated right after the query counts",
            &[Query(10, 0), Alarm(10, IDLE)],
            Some(true),
        ),
        (
            "idle, active, idle again",
            &[
                Query(10, 0),
                Alarm(11, IDLE),
                Alarm(30, ACTIVE),
                Alarm(90, IDLE),
            ],
            Some(true),
        ),
        (
            "another alarm changes nothing",
            &[Query(10, 0), Alarm(11, 0x0030_0000)],
            Some(false),
        ),
    ];
    for (name, steps, expected) in cases {
        let mut tracker = Tracker::new(IDLE, ACTIVE);
        for step in *steps {
            match *step {
                Query(sequence, counter) => tracker.queried(sequence, counter, TIMEOUT),
                Alarm(sequence, alarm) => tracker.alarm(sequence, alarm),
            }
        }
        assert_eq!(tracker.idle(), *expected, "{name}");
    }
}

#[test]
fn x11_idle_sync_values_round_trip_and_the_timeout_is_clamped() {
    for value in [
        0,
        1,
        -1,
        600_000,
        i64::from(u32::MAX) + 7,
        i64::MIN,
        i64::MAX,
    ] {
        assert_eq!(super::value(int64(value)), value, "{value}");
    }
    assert_eq!(int64(-1).hi, -1);
    assert_eq!(int64(-1).lo, u32::MAX);
    assert_eq!(
        int64((5 << 32) | 9).hi,
        5,
        "the high half is the upper 32 bits"
    );
    assert_eq!(timeout_ms(Duration::from_secs(600)), 600_000);
    assert_eq!(timeout_ms(Duration::ZERO), 2, "the active alarm needs room");
    assert_eq!(timeout_ms(Duration::MAX), i64::MAX);
}

#[test]
fn x11_idle_finds_the_idletime_counter_by_exact_name() {
    let counter = |counter, name: &[u8]| sync::Systemcounter {
        counter,
        resolution: int64(1),
        name: name.to_vec(),
    };
    let counters = [
        counter(1, b"SERVERTIME"),
        counter(2, b"DEVICEIDLETIME 3"),
        counter(3, b"IDLETIME"),
    ];
    assert_eq!(idletime(&counters), Some(3));
    assert_eq!(idletime(&counters[..2]), None);
    assert_eq!(idletime(&[counter(4, b"IDLETIMEX")]), None);
}
