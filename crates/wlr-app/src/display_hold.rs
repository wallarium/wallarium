//! `wallarium manager hold-display` (decision `platform/x11-stop-on-display-close`): the X11 session
//! hook of the service launcher holds one connection to the session's X
//! display and returns when the server closes it, so the launcher stops the
//! service at logout in desktops that never start `graphical-session.target`.
//! The connection selects no events: it sleeps in a blocking read, no polling.

use anyhow::{Context, Result, bail, ensure};
use wlr_platform::desktop::valid_display;
use x11rb::{connection::Connection, errors::ConnectionError, rust_connection::RustConnection};

/// Connects to `$DISPLAY` and holds the connection until the server closes it.
pub(crate) fn cli() -> Result<()> {
    let display = std::env::var("DISPLAY").context("hold-display needs DISPLAY")?;
    ensure!(valid_display(&display), "invalid DISPLAY");
    let (connection, _) =
        RustConnection::connect(Some(&display)).context("connecting to the X display")?;
    hold(&connection)
}

/// `Ok` only when the server closed the connection (an I/O error on read:
/// end of stream or reset). Any other failure is an error, so the launcher
/// leaves the service running rather than stop it in a live session.
fn hold(connection: &impl Connection) -> Result<()> {
    loop {
        match connection.wait_for_event() {
            // Nothing is selected; the server may still send events every
            // client gets (MappingNotify). They carry no lifetime meaning.
            Ok(_) => {}
            Err(ConnectionError::IoError(_)) => return Ok(()),
            Err(error) => bail!("X display connection failed: {error}"),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use x11rb::protocol::xproto::{Screen, Setup};
    use x11rb::rust_connection::DefaultStream;
    use x11rb::x11_utils::Serialize;

    use super::*;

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
    fn returns_when_the_server_closes_the_connection() {
        let (connection, server) = connected();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(server);
        });
        hold(&connection).expect("a closed display ends the hold");
        closer.join().expect("closer");
    }

    #[test]
    fn a_stray_event_does_not_end_the_hold() {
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
        hold(&connection).expect("the hold outlives events and ends at close");
        assert!(
            closed.load(Ordering::SeqCst),
            "the hold ended before the close"
        );
        closer.join().expect("closer");
    }
}
