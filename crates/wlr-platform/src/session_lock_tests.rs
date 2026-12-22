//! The watcher against a compositor played on the other end of a socket pair.

use std::{net::Shutdown, os::unix::net::UnixStream, sync::mpsc, thread::JoinHandle};

use wayland_client::Connection;

use super::{SessionLockError, wayland::watch};
use crate::fake_compositor::{Compositor, WAIT, last_word};

const NOTIFIER: &[(&str, u32)] = &[("hyprland_lock_notifier_v1", 1)];

/// Takes the bind and the subscription; returns the notification object.
fn subscription(compositor: &mut Compositor) -> u32 {
    let notifier = compositor.bind(7);
    let (object, opcode, arguments) = compositor.request();
    assert_eq!((object, opcode), (notifier, 1));
    last_word(&arguments)
}

struct Watch {
    compositor: Compositor,
    stop: UnixStream,
    seen: mpsc::Receiver<bool>,
    thread: JoinHandle<Result<(), SessionLockError>>,
}

fn start() -> Watch {
    let (client, server) = UnixStream::pair().expect("socket pair");
    let (stop, stopped) = UnixStream::pair().expect("stop pair");
    let (published, seen) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let connection = Connection::from_socket(client).expect("client connection");
        watch(&connection, &stopped, |locked| {
            published.send(locked).expect("observer");
        })
    });
    Watch {
        compositor: Compositor::new(server),
        stop,
        seen,
        thread,
    }
}

#[test]
fn session_lock_follows_the_compositor_until_stopped() {
    let mut watch = start();
    watch.compositor.advertise(NOTIFIER);
    let notification = subscription(&mut watch.compositor);
    assert_eq!(watch.seen.recv_timeout(WAIT), Ok(false));
    for locked in [true, false, true] {
        watch
            .compositor
            .event(notification, u32::from(!locked), &[]);
        assert_eq!(watch.seen.recv_timeout(WAIT), Ok(locked));
    }
    watch.stop.shutdown(Shutdown::Both).expect("stop");
    watch.thread.join().unwrap().expect("a stopped watch is Ok");
}

#[test]
fn session_lock_without_the_global_is_unavailable() {
    let mut watch = start();
    watch.compositor.advertise(&[]);
    let ended = watch.thread.join().unwrap();
    assert!(
        matches!(ended, Err(SessionLockError::Unavailable)),
        "{ended:?}"
    );
    assert!(watch.seen.try_recv().is_err(), "nothing was observed");
}

#[test]
fn session_lock_reports_a_lost_compositor() {
    let mut watch = start();
    watch.compositor.advertise(NOTIFIER);
    subscription(&mut watch.compositor);
    drop(watch.compositor);
    let ended = watch.thread.join().unwrap();
    assert!(matches!(ended, Err(SessionLockError::Io(_))), "{ended:?}");
}
