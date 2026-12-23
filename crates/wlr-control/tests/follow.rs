//! `follow`: a subscription through a service that is not there yet, comes,
//! goes and is replaced.

#![cfg(target_os = "linux")]

mod common;

use std::{
    ops::ControlFlow,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use common::{TempDir, TestServer, status};
use wlr_control::{
    client::ClientOptions,
    follow::{Followed, follow},
    protocol::{Capability, Contract, ErrorBody, ErrorCode, Event, Request, ServerFrame},
};

const WAIT: Duration = Duration::from_secs(10);

fn server_at(socket: &std::path::Path, seq: u64) -> TestServer {
    TestServer::spawn_at(socket, 1, move |_, peer| {
        peer.handshake_over(
            Contract::CORE,
            &[Capability::Subscribe, Capability::Pictures],
        );
        assert_eq!(peer.request().1, Request::Subscribe { pictures: true });
        peer.send(&ServerFrame::Event(Event::Snapshot {
            seq,
            status: status(seq),
        }));
    })
}

#[test]
fn it_waits_for_a_service_and_outlives_it() {
    let dir = TempDir::new();
    // Not even the directory exists yet.
    let socket = dir.path().join("wallarium/manager.sock");
    let (tx, seen) = mpsc::channel();
    let path = socket.clone();
    let follower = thread::spawn(move || {
        follow(
            &path,
            &ClientOptions::new("test/1"),
            true,
            |followed| match tx.send(followed) {
                Ok(()) => ControlFlow::Continue(()),
                Err(_) => ControlFlow::Break(()),
            },
        )
        .unwrap();
    });
    let next = || seen.recv_timeout(WAIT).expect("the follower reports");
    assert_eq!(next(), Followed::Stopped);
    assert!(
        seen.recv_timeout(Duration::from_millis(700)).is_err(),
        "an absent service is reported once"
    );
    std::fs::create_dir(dir.path().join("wallarium")).unwrap();
    for seq in [1, 2] {
        let came = Instant::now();
        let server = server_at(&socket, seq);
        assert!(matches!(next(), Followed::Running { .. }), "{seq}");
        assert!(came.elapsed() < Duration::from_secs(2), "without a period");
        assert!(
            matches!(next(), Followed::Event(event) if event["type"] == "snapshot" && event["seq"] == seq)
        );
        assert_eq!(server.finish(), 1);
        std::fs::remove_file(&socket).unwrap();
        assert_eq!(next(), Followed::Stopped);
    }
    drop(seen);
    let _last = server_at(&socket, 3);
    follower.join().unwrap();
}

/// A hello refused once may have come late on a busy machine; refused again it
/// met a manager from before the core. Even that one is asked again.
#[test]
fn a_refused_hello_is_not_the_last_word() {
    let dir = TempDir::new();
    let socket = dir.path().join("manager.sock");
    let server = TestServer::spawn_at(&socket, 4, |index, peer| {
        if index != 1 && index != 2 {
            assert!(peer.read().is_some());
            peer.send(&ServerFrame::Error {
                id: None,
                error: ErrorBody::new(ErrorCode::InvalidRequest, "no complete hello"),
            });
            return;
        }
        peer.handshake_over(
            Contract::CORE,
            &[Capability::Subscribe, Capability::Pictures],
        );
        let _ = peer.request();
        peer.send(&ServerFrame::Event(Event::Lagged {}));
    });
    let mut seen = Vec::new();
    follow(&socket, &ClientOptions::new("test/1"), true, |followed| {
        let kind = match followed {
            Followed::Running { .. } => "running",
            Followed::Event(_) => "event",
            Followed::Stopped => "stopped",
            Followed::Incompatible => "incompatible",
        };
        seen.push(kind);
        if seen.len() == 4 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .unwrap();
    assert_eq!(
        seen,
        ["running", "event", "running", "event"],
        "one refusal is not reported"
    );
    server.finish();
}

/// A directory that cannot be watched is looked at on a period instead of
/// being tried again and again.
#[test]
fn it_finds_a_service_where_nothing_can_be_watched() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        return; // every directory can be watched
    }
    let dir = TempDir::new();
    let closed = dir.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let socket = closed.join("manager.sock");
    // Entering is allowed, watching needs the right to read.
    let mode = |bits| std::fs::set_permissions(&closed, PermissionsExt::from_mode(bits)).unwrap();
    mode(0o300);
    let (tx, seen) = mpsc::channel();
    let path = socket.clone();
    // Left to itself: it follows until the test process ends.
    thread::spawn(move || {
        follow(
            &path,
            &ClientOptions::new("test/1"),
            true,
            |followed| match tx.send(followed) {
                Ok(()) => ControlFlow::Continue(()),
                Err(_) => ControlFlow::Break(()),
            },
        )
        .unwrap();
    });
    assert_eq!(seen.recv_timeout(WAIT).unwrap(), Followed::Stopped);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    // The next look, a period later: `accept` returns only then.
    let looked = thread::spawn(move || drop(listener.accept().unwrap()));
    let limit = Instant::now() + 2 * WAIT;
    while !looked.is_finished() {
        assert!(Instant::now() < limit, "not looked at again");
        thread::sleep(Duration::from_millis(20));
    }
}
