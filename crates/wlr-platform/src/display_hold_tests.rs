//! Both holds against a server played by the test: on a socket pair, and for
//! the reconnecting Wayland hold on a listening socket.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use x11rb::protocol::xproto::{Screen, Setup};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::x11_utils::Serialize;

use super::{
    DisplayHoldError,
    linux::{hold_wayland, hold_x11},
};
use crate::wayland_session::WaylandSession;

fn hold_socket(socket: PathBuf) -> Result<(), DisplayHoldError> {
    hold_wayland(WaylandSession::connect(socket)?)
}

/// A fake X server on one end of a socket pair: reads the setup request,
/// answers with a minimal one-screen setup and returns the server end.
fn connected() -> (RustConnection, UnixStream) {
    let (client, mut server) = UnixStream::pair().expect("socket pair");
    let accept = std::thread::spawn(move || {
        let mut request = [0_u8; 12];
        server.read_exact(&mut request).expect("setup request");
        let setup = Setup {
            status: 1,
            protocol_major_version: 11,
            resource_id_mask: 0x001f_ffff,
            roots: vec![Screen::default()],
            ..Setup::default()
        };
        let mut reply = setup.serialize();
        let words = u16::try_from((reply.len() - 8) / 4).expect("setup length");
        reply[6..8].copy_from_slice(&words.to_ne_bytes());
        server.write_all(&reply).expect("setup reply");
        server
    });
    let (stream, _) = DefaultStream::from_unix_stream(client).expect("client stream");
    let connection = RustConnection::connect_to_stream(stream, 0).expect("fake X setup");
    (connection, accept.join().expect("fake server"))
}

#[test]
fn display_hold_x11_returns_when_the_server_closes_the_connection() {
    let (connection, server) = connected();
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(server);
    });
    hold_x11(&connection).expect("a closed display ends the hold");
    closer.join().expect("closer");
}

#[test]
fn display_hold_x11_a_stray_event_does_not_end_the_hold() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (connection, mut server) = connected();
    let closed = std::sync::Arc::new(AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&closed);
    let closer = std::thread::spawn(move || {
        // MappingNotify (34): every client receives it unselected.
        let mut event = [0_u8; 32];
        event[0] = 34;
        server.write_all(&event).expect("event");
        std::thread::sleep(std::time::Duration::from_millis(50));
        flag.store(true, Ordering::SeqCst);
        drop(server);
    });
    hold_x11(&connection).expect("the hold outlives events and ends at close");
    assert!(
        closed.load(Ordering::SeqCst),
        "the hold ended before the close"
    );
    closer.join().expect("closer");
}

/// How long a hold that must go on is watched for returning.
const STILL_HELD: Duration = Duration::from_millis(300);
const WAIT: Duration = Duration::from_secs(10);

/// A Wayland display in a directory of its own, and a hold on it.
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
    hold_at(test, |socket| socket)
}

/// `display` names the path the hold is given for the listening socket.
fn hold_at(test: &str, display: impl FnOnce(PathBuf) -> PathBuf) -> Held {
    let directory =
        std::env::temp_dir().join(format!("wlr-display-hold-{test}-{}", std::process::id()));
    std::fs::create_dir(&directory).expect("test directory");
    let socket = directory.join("wayland-0");
    let listener = UnixListener::bind(&socket).expect("listening socket");
    let (sender, ended) = mpsc::channel();
    let display = display(socket);
    std::thread::spawn(move || {
        let _ = sender.send(hold_socket(display));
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
    let mut held = hold_at("linked", |socket| {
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

#[test]
fn display_hold_wayland_a_protocol_error_is_not_the_end_of_the_session() {
    let mut held = hold("refused");
    // wl_display.error (opcode 0): object 1, code 0, empty message.
    for word in [1_u32, 24 << 16, 1, 0, 1, 0] {
        held.first.write_all(&word.to_ne_bytes()).expect("event");
    }
    let ended = held.ended.recv_timeout(WAIT).expect("the hold ends");
    assert!(
        matches!(ended, Err(DisplayHoldError::Wayland(_))),
        "{ended:?}"
    );
}

#[test]
fn display_hold_wayland_an_unreachable_display_is_an_error() {
    let ended = hold_socket(std::env::temp_dir().join("wlr-display-hold-absent/wayland-0"));
    assert!(
        matches!(ended, Err(DisplayHoldError::WaylandConnect(_))),
        "{ended:?}"
    );
}
