//! The hold against a display server played by the test on a listening socket.

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use super::{DisplayHoldError, linux};
use crate::display_session::{DisplaySession, Protocol};
use crate::fake_x_server::{Answer, XServer};

fn hold_socket(socket: PathBuf, protocol: Protocol) -> Result<(), DisplayHoldError> {
    linux::hold(DisplaySession::connect(socket, protocol))
}

/// How long a hold that must go on is watched for returning.
const STILL_HELD: Duration = Duration::from_millis(300);
const WAIT: Duration = Duration::from_secs(10);

/// A display in a directory of its own, and a hold on it.
struct Held {
    directory: PathBuf,
    listener: UnixListener,
    /// The first connection of the hold.
    first: UnixStream,
    ended: Receiver<Result<(), DisplayHoldError>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn hold(test: &str) -> Held {
    hold_at(test, Protocol::Wayland, |socket| socket)
}

/// `display` names the path the hold is given for the listening socket.
fn hold_at(test: &str, protocol: Protocol, display: impl FnOnce(PathBuf) -> PathBuf) -> Held {
    let directory =
        std::env::temp_dir().join(format!("wlr-display-hold-{test}-{}", std::process::id()));
    std::fs::create_dir(&directory).expect("test directory");
    let socket = directory.join("wayland-0");
    let listener = UnixListener::bind(&socket).expect("listening socket");
    let (sender, ended) = mpsc::channel();
    let display = display(socket);
    std::thread::spawn(move || {
        let _ = sender.send(hold_socket(display, protocol));
    });
    let (first, _) = listener.accept().expect("the hold connects");
    Held {
        directory,
        listener,
        first,
        ended,
    }
}

impl Held {
    /// Closes the first connection as a compositor that crashed.
    fn crash(&mut self) {
        let (closed, _) = UnixStream::pair().expect("socket pair");
        self.first = closed;
    }

    /// The listener closes too; its socket file stays, as after a crash.
    fn end_session(&mut self) {
        let other = self.directory.join("other");
        self.listener = UnixListener::bind(other).expect("another socket");
        assert!(self.directory.join("wayland-0").exists());
        self.crash();
    }

    fn assert_held(&self) {
        assert!(
            self.ended.recv_timeout(STILL_HELD).is_err(),
            "the hold ended in a live session"
        );
    }

    fn assert_ended(&self) {
        let ended = self.ended.recv_timeout(WAIT).expect("the hold ends");
        assert!(ended.is_ok(), "{ended:?}");
    }
}

#[test]
fn display_hold_wayland_ends_when_nobody_listens_on_the_socket() {
    let mut held = hold("ends");
    // wl_display.delete_id (opcode 1) of an unused id: no lifetime meaning.
    for word in [1_u32, 12 << 16 | 1, 40] {
        held.first.write_all(&word.to_ne_bytes()).expect("event");
    }
    held.assert_held();
    held.end_session();
    held.assert_ended();
}

/// KWin's wrapper keeps the listening socket while it starts KWin again.
#[test]
fn display_hold_wayland_survives_a_compositor_restarted_on_the_same_socket() {
    let mut held = hold("restart");
    held.crash();
    // The new compositor does not accept yet: the connection is queued.
    held.assert_held();
    held.listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let deadline = std::time::Instant::now() + WAIT;
    held.first = loop {
        match held.listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) => assert!(
                std::time::Instant::now() < deadline,
                "the hold does not connect again: {error}"
            ),
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    held.assert_held();
    held.end_session();
    held.assert_ended();
}

/// The wrapper goes away with a connection nobody accepted.
#[test]
fn display_hold_wayland_ends_when_the_listener_closes_a_waiting_connection() {
    let mut held = hold("queued");
    held.crash();
    held.assert_held();
    held.end_session();
    held.assert_ended();
}

/// A quick login takes the name of the display before the hold looks again.
#[test]
fn display_hold_wayland_ends_when_a_new_session_takes_the_name() {
    let mut held = hold("renamed");
    let socket = held.directory.join("wayland-0");
    std::fs::remove_file(&socket).expect("the old session removes its socket");
    let next = UnixListener::bind(&socket).expect("the socket of the next session");
    held.crash();
    held.assert_ended();
    drop(next);
}

/// `WAYLAND_DISPLAY` may name a link: the socket behind it tells the sessions apart.
#[test]
fn display_hold_wayland_ends_when_the_socket_behind_a_link_is_a_new_one() {
    let mut held = hold_at("linked", Protocol::Wayland, |socket| {
        let link = socket.with_file_name("link");
        std::os::unix::fs::symlink(&socket, &link).expect("link to the socket");
        link
    });
    let socket = held.directory.join("wayland-0");
    std::fs::remove_file(&socket).expect("the old session removes its socket");
    let next = UnixListener::bind(&socket).expect("the socket of the next session");
    held.crash();
    held.assert_ended();
    drop(next);
}

const X11: Protocol = Protocol::X11 {
    display: 0,
    screen: 0,
};

/// Killed by another client (`xkill`): the server and its session go on.
#[test]
fn display_hold_x11_ends_with_the_server_and_not_with_its_connection() {
    let mut held = hold_at("x11", X11, |socket| socket);
    let first = held.first.try_clone().expect("the server's end");
    let server = XServer::serve(first, Answer::Accept, &[]);
    server.stray_event();
    held.assert_held();
    held.crash();
    drop(server);
    let (second, _) = held.listener.accept().expect("the hold connects again");
    let server = XServer::serve(second, Answer::Accept, &[]);
    held.assert_held();
    held.end_session();
    drop(server);
    held.assert_ended();
}

#[test]
fn display_hold_x11_ends_when_the_server_is_reset_for_another_session() {
    let held = hold_at("x11-reset", X11, |socket| socket);
    let first = held.first.try_clone().expect("the server's end");
    drop(XServer::serve(first, Answer::Accept, &[]));
    let (second, _) = held.listener.accept().expect("the hold connects again");
    drop(XServer::serve(second, Answer::Refuse, &[]));
    held.assert_ended();
}

#[test]
fn display_hold_an_unreachable_display_is_an_error() {
    let socket = std::env::temp_dir().join("wlr-display-hold-absent/wayland-0");
    let ended = hold_socket(socket, Protocol::Wayland);
    assert!(
        matches!(ended, Err(DisplayHoldError::Unreachable(_))),
        "{ended:?}"
    );
}
