//! Both holds against a server played on the other end of a socket pair.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use x11rb::protocol::xproto::{Screen, Setup};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::x11_utils::Serialize;

use super::{
    DisplayHoldError,
    linux::{hold_wayland, hold_x11},
};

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

fn wayland() -> (wayland_client::Connection, UnixStream) {
    let (client, server) = UnixStream::pair().expect("socket pair");
    let connection = wayland_client::Connection::from_socket(client).expect("client connection");
    (connection, server)
}

#[test]
fn display_hold_wayland_returns_when_the_compositor_closes_the_connection() {
    let (connection, mut server) = wayland();
    let closer = std::thread::spawn(move || {
        // wl_display.delete_id (opcode 1) of an unused id: no lifetime meaning.
        for word in [1_u32, 12 << 16 | 1, 40] {
            server.write_all(&word.to_ne_bytes()).expect("event");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(server);
    });
    hold_wayland(&connection).expect("a closed display ends the hold");
    closer.join().expect("closer");
}

#[test]
fn display_hold_wayland_a_protocol_error_is_not_the_end_of_the_session() {
    let (connection, mut server) = wayland();
    // wl_display.error (opcode 0): object 1, code 0, empty message.
    for word in [1_u32, 24 << 16, 1, 0, 1, 0] {
        server.write_all(&word.to_ne_bytes()).expect("event");
    }
    let ended = hold_wayland(&connection);
    assert!(
        matches!(ended, Err(DisplayHoldError::Wayland(_))),
        "{ended:?}"
    );
}
