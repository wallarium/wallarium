//! A compositor played by a test: the server end of one client connection, just
//! enough of the wire format for a few globals, and a listening socket that
//! outlives it like the one of KWin's wrapper.

use std::{
    io::{Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::display_session::{DisplaySession, Protocol};

pub(crate) const WAIT: Duration = Duration::from_secs(10);
const DISPLAY: u32 = 1;

/// The server end of one connection.
pub(crate) struct Compositor(pub(crate) UnixStream);

impl Compositor {
    pub(crate) fn new(stream: UnixStream) -> Self {
        stream.set_read_timeout(Some(WAIT)).expect("read timeout");
        Self(stream)
    }

    /// Reads one request: (object, opcode, arguments).
    pub(crate) fn request(&mut self) -> (u32, u32, Vec<u8>) {
        let mut head = [0; 8];
        self.0.read_exact(&mut head).expect("request header");
        let object = u32::from_ne_bytes(head[..4].try_into().unwrap());
        let word = u32::from_ne_bytes(head[4..].try_into().unwrap());
        let mut arguments = vec![0; usize::try_from(word >> 16).unwrap() - 8];
        self.0.read_exact(&mut arguments).expect("request body");
        (object, word & 0xffff, arguments)
    }

    pub(crate) fn event(&mut self, object: u32, opcode: u32, arguments: &[u8]) {
        let size = u32::try_from(arguments.len() + 8).unwrap();
        let mut message = Vec::new();
        for word in [object, size << 16 | opcode] {
            message.extend(word.to_ne_bytes());
        }
        message.extend(arguments);
        self.0.write_all(&message).expect("event");
    }

    /// Answers the first registry round with `globals` (interface, version),
    /// named from 7 up.
    pub(crate) fn advertise(&mut self, globals: &[(&str, u32)]) {
        let mut registry = 0;
        loop {
            let (object, opcode, arguments) = self.request();
            assert_eq!(object, DISPLAY);
            let id = last_word(&arguments);
            if opcode == 1 {
                registry = id;
                continue;
            }
            for (name, (interface, version)) in (7_u32..).zip(globals) {
                let mut arguments = name.to_ne_bytes().to_vec();
                arguments.extend(string(interface));
                arguments.extend(version.to_ne_bytes());
                self.event(registry, 0, &arguments);
            }
            self.done(id);
            return;
        }
    }

    /// `wl_callback.done` of a `wl_display.sync`.
    pub(crate) fn done(&mut self, callback: u32) {
        self.event(callback, 0, &0_u32.to_ne_bytes());
    }

    /// Takes the bind of global `name`; returns the new object.
    pub(crate) fn bind(&mut self, name: u32) -> u32 {
        let (_, opcode, arguments) = self.request();
        assert_eq!((opcode, &arguments[..4]), (0, &name.to_ne_bytes()[..]));
        last_word(&arguments)
    }

    /// `wl_display.error`: the compositor refuses the client.
    pub(crate) fn refuse(&mut self) {
        let mut arguments = Vec::new();
        for word in [DISPLAY, 0] {
            arguments.extend(word.to_ne_bytes());
        }
        arguments.extend(string("refused"));
        self.event(DISPLAY, 0, &arguments);
    }
}

pub(crate) fn last_word(arguments: &[u8]) -> u32 {
    u32::from_ne_bytes(*arguments.last_chunk().expect("an argument"))
}

/// A string argument: its length with the end byte, padded to a word.
pub(crate) fn string(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    let length = u32::try_from(bytes.len()).unwrap();
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let mut argument = length.to_ne_bytes().to_vec();
    argument.extend(bytes);
    argument
}

/// The listening socket of a session, in a directory of its own.
pub(crate) struct Display {
    directory: PathBuf,
    listener: UnixListener,
}

impl Display {
    pub(crate) fn new(test: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("wlr-{test}-{}", std::process::id()));
        std::fs::create_dir(&directory).expect("test directory");
        let listener = UnixListener::bind(directory.join("wayland-0")).expect("listening socket");
        listener.set_nonblocking(true).expect("nonblocking");
        Self {
            directory,
            listener,
        }
    }

    pub(crate) fn session(&self) -> DisplaySession {
        self.session_of(Protocol::Wayland)
    }

    pub(crate) fn session_of(&self, protocol: Protocol) -> DisplaySession {
        DisplaySession::connect(self.path(), protocol).expect("the display")
    }

    /// Where the display listens.
    pub(crate) fn path(&self) -> PathBuf {
        self.directory.join("wayland-0")
    }

    /// The compositor accepts the next client.
    pub(crate) fn accept(&self) -> Compositor {
        Compositor::new(self.accept_stream())
    }

    pub(crate) fn accept_stream(&self) -> UnixStream {
        let deadline = Instant::now() + WAIT;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).expect("blocking");
                    return stream;
                }
                Err(error) => assert!(Instant::now() < deadline, "no client: {error}"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// No client connects within `time`.
    pub(crate) fn assert_quiet(&self, time: Duration) {
        std::thread::sleep(time);
        assert!(self.listener.accept().is_err(), "a client connected");
    }

    /// Listens on the abstract socket of the same name from now on, and the
    /// socket file is deleted.
    pub(crate) fn only_abstract(&mut self) {
        let socket = self.directory.join("wayland-0");
        let name = SocketAddr::from_abstract_name(socket.as_os_str().as_bytes()).expect("a name");
        self.listener = UnixListener::bind_addr(&name).expect("abstract socket");
        self.listener.set_nonblocking(true).expect("nonblocking");
        std::fs::remove_file(socket).expect("the socket file");
    }

    /// A display whose queue has room for one connection.
    pub(crate) fn with_little_room(test: &str) -> Self {
        let display = Self::new(test);
        rustix::net::listen(&display.listener, 0).expect("a short queue");
        display
    }

    /// Nobody listens any more; the socket file stays.
    pub(crate) fn end_session(&mut self) {
        let other = self.directory.join("other");
        self.listener = UnixListener::bind(other).expect("another socket");
        self.listener.set_nonblocking(true).expect("nonblocking");
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Waits until `check` returns a value.
pub(crate) fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
