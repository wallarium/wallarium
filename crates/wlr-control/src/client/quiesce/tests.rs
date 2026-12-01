//! The bounded exit wait and the polling exit watch (the other-Unix seam),
//! both run on Linux: the wait with a substitute watch, the polling watch
//! against a real child process.

use std::{
    cell::Cell,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use super::{EXIT_STEP, wait_exit};
use crate::client::ClientError;

#[test]
fn the_wait_ends_with_the_exit_and_never_asks_for_more_than_a_step() {
    let calls = Cell::new(0);
    let deadline = Instant::now() + Duration::from_secs(5);
    wait_exit(
        |wait| {
            assert!(wait <= EXIT_STEP, "{wait:?}");
            calls.set(calls.get() + 1);
            Ok(calls.get() == 3)
        },
        deadline,
    )
    .expect("exited");
    assert_eq!(calls.get(), 3, "stops asking once the exit is seen");
}

#[test]
fn a_process_that_never_exits_is_not_certified_at_the_deadline() {
    let began = Instant::now();
    let deadline = began + Duration::from_millis(150);
    let waits = Cell::new(Duration::ZERO);
    let error = wait_exit(
        |wait| {
            assert!(Instant::now() <= deadline + EXIT_STEP);
            waits.set(waits.get() + wait);
            std::thread::sleep(wait);
            Ok(false)
        },
        deadline,
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::NotQuiesced("manager did not exit before the deadline")
        ),
        "{error:?}"
    );
    assert!(began.elapsed() >= Duration::from_millis(150));
    assert!(
        waits.get() <= Duration::from_millis(150),
        "never waits past the deadline"
    );
}

#[test]
fn a_failing_watch_fails_the_wait() {
    let error = wait_exit(
        |_| Err(ClientError::NotQuiesced("manager pidfd wait failed")),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ClientError::NotQuiesced("manager pidfd wait failed")
    ));
}

#[cfg(unix)]
mod polled {
    use std::os::unix::net::UnixStream;

    use rustix::process::Pid;

    use super::*;
    use crate::client::quiesce::polled::PolledPid;

    /// The polling watch sees a live child as alive for the whole wait, and
    /// as exited only once it is gone (a zombie still counts as alive).
    #[test]
    fn polling_sees_the_exit_only_once_the_process_is_gone() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let mut watch = PolledPid::of(Pid::from_child(&child));
        assert!(!watch.exited_within(Duration::ZERO).expect("check"));
        let began = Instant::now();
        assert!(
            !watch
                .exited_within(Duration::from_millis(60))
                .expect("check")
        );
        assert!(
            began.elapsed() >= Duration::from_millis(60),
            "waited the whole time"
        );
        child.kill().expect("kill");
        // Killed but not reaped: a zombie still holds the PID.
        std::thread::sleep(Duration::from_millis(50));
        assert!(!watch.exited_within(Duration::ZERO).expect("check"));
        child.wait().expect("reap");
        assert!(watch.exited_within(Duration::ZERO).expect("check"));
        // Exits seen during the wait end it early.
        let began = Instant::now();
        assert!(watch.exited_within(Duration::from_secs(5)).expect("check"));
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    /// The polling watch pins the socket's peer by its PID.
    #[test]
    fn polling_pins_the_peer_pid() {
        let (ours, _theirs) = UnixStream::pair().expect("pair");
        let mut watch = PolledPid::pin(&ours).expect("pin");
        assert_eq!(watch, PolledPid::of(rustix::process::getpid()));
        assert!(!watch.exited_within(Duration::ZERO).expect("check"));
    }
}
