//! The watcher against a compositor played on the other end of a socket pair.

use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::mpsc,
    thread::JoinHandle,
    time::Duration,
};

use wayland_client::Connection;

use super::{SessionLockError, wayland::watch};

const WAIT: Duration = Duration::from_secs(10);
const DISPLAY: u32 = 1;

/// The server end: just enough of the wire format for one global.
struct Compositor(UnixStream);

impl Compositor {
    /// Reads one request: (object, opcode, arguments).
    fn request(&mut self) -> (u32, u32, Vec<u8>) {
        let mut head = [0; 8];
        self.0.read_exact(&mut head).expect("request header");
        let object = u32::from_ne_bytes(head[..4].try_into().unwrap());
        let word = u32::from_ne_bytes(head[4..].try_into().unwrap());
        let mut arguments = vec![0; usize::try_from(word >> 16).unwrap() - 8];
        self.0.read_exact(&mut arguments).expect("request body");
        (object, word & 0xffff, arguments)
    }

    fn event(&mut self, object: u32, opcode: u32, arguments: &[u8]) {
        let size = u32::try_from(arguments.len() + 8).unwrap();
        let mut message = Vec::new();
        for word in [object, size << 16 | opcode] {
            message.extend(word.to_ne_bytes());
        }
        message.extend(arguments);
        self.0.write_all(&message).expect("event");
    }

    /// Answers the registry roundtrip, advertising `global` as name 7.
    fn advertise(&mut self, global: Option<&str>) {
        let mut registry = 0;
        loop {
            let (object, opcode, arguments) = self.request();
            assert_eq!(object, DISPLAY);
            let id = last_word(&arguments);
            if opcode == 1 {
                registry = id;
                continue;
            }
            // wl_display.sync: the globals, then the callback.
            if let Some(global) = global {
                let mut name = global.as_bytes().to_vec();
                name.push(0);
                let length = u32::try_from(name.len()).unwrap();
                name.resize(name.len().next_multiple_of(4), 0);
                let mut arguments = 7_u32.to_ne_bytes().to_vec();
                arguments.extend(length.to_ne_bytes());
                arguments.extend(name);
                arguments.extend(1_u32.to_ne_bytes());
                self.event(registry, 0, &arguments);
            }
            self.event(id, 0, &0_u32.to_ne_bytes());
            return;
        }
    }

    /// Takes the bind and the subscription; returns the notification object.
    fn subscription(&mut self) -> u32 {
        let (_, opcode, arguments) = self.request();
        assert_eq!((opcode, &arguments[..4]), (0, &7_u32.to_ne_bytes()[..]));
        let notifier = last_word(&arguments);
        let (object, opcode, arguments) = self.request();
        assert_eq!((object, opcode), (notifier, 1));
        last_word(&arguments)
    }
}

fn last_word(arguments: &[u8]) -> u32 {
    u32::from_ne_bytes(*arguments.last_chunk().expect("an argument"))
}

struct Watch {
    compositor: Compositor,
    stop: UnixStream,
    seen: mpsc::Receiver<bool>,
    thread: JoinHandle<Result<(), SessionLockError>>,
}

fn start() -> Watch {
    let (client, server) = UnixStream::pair().expect("socket pair");
    server.set_read_timeout(Some(WAIT)).expect("read timeout");
    let (stop, stopped) = UnixStream::pair().expect("stop pair");
    let (published, seen) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let connection = Connection::from_socket(client).expect("client connection");
        watch(&connection, &stopped, |locked| {
            published.send(locked).expect("observer");
        })
    });
    Watch {
        compositor: Compositor(server),
        stop,
        seen,
        thread,
    }
}

#[test]
fn session_lock_follows_the_compositor_until_stopped() {
    let mut watch = start();
    watch
        .compositor
        .advertise(Some("hyprland_lock_notifier_v1"));
    let notification = watch.compositor.subscription();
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
    watch.compositor.advertise(None);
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
    watch
        .compositor
        .advertise(Some("hyprland_lock_notifier_v1"));
    watch.compositor.subscription();
    drop(watch.compositor);
    let ended = watch.thread.join().unwrap();
    assert!(matches!(ended, Err(SessionLockError::Io(_))), "{ended:?}");
}
