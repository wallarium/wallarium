use std::sync::mpsc;

use super::*;

#[test]
fn join_until_detaches_a_stuck_thread_at_the_deadline() {
    let (release, blocked) = mpsc::channel::<()>();
    let (report, outcome) = mpsc::channel();
    let bound = Duration::from_millis(30);
    let worker = thread::spawn(move || {
        let _ = blocked.recv();
    });
    thread::spawn(move || {
        let start = Instant::now();
        let detached = join_until(worker, start + bound).is_none();
        let _ = report.send((detached, start.elapsed()));
    });

    let limit = bound + Duration::from_secs(1);
    let result = outcome.recv_timeout(limit);
    drop(release);
    let (detached, elapsed) = result.expect("the join is bounded");
    assert!(detached);
    assert!((bound..limit).contains(&elapsed), "{elapsed:?}");
}

#[test]
fn join_until_returns_the_finished_threads_value() {
    let worker = thread::spawn(|| 42);
    assert_eq!(
        join_until(worker, Instant::now() + Duration::from_secs(1))
            .expect("the worker finished")
            .expect("the worker returned normally"),
        42
    );
}
