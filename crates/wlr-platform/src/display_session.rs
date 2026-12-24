//! One desktop session across restarts of its display server: which socket is
//! its display, and whether a lost connection is the end of it. One rule for
//! Wayland and X11 (decision `platform/session-end-is-a-dead-socket`).
//!
//! A closed connection is not the end by itself. `kwin_wayland_wrapper` owns
//! the listening socket and starts a crashed KWin again on it, and the other
//! programs of the session carry on. So [`DisplaySession::follow`] connects
//! again: while somebody listens on that very socket the session lives, and a
//! connection nobody has accepted yet simply waits in the listener's queue.
//! Nobody listening (a refused connection, the socket file left behind or not)
//! is the end, and so is another socket under the same name: the next session
//! binds its own, often within a second.
//!
//! Neither is a refusal the end: a protocol error, or an X server that does
//! not accept the authorization. Asking again would repeat it, so the next
//! connection asks nothing and only waits to be closed.

use std::{
    ffi::OsString,
    io::{self, ErrorKind},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            fs::MetadataExt,
            net::{SocketAddr, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use x11rb::reexports::x11rb_protocol::parse_display::{ConnectAddress, parse_display};

use crate::backend::Backend;

/// Least lifetime of a connection before the one after the next is made. A
/// compositor that crashes right after every start must not turn its clients
/// into a busy loop.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

/// Why there is no session to follow.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DisplayError {
    /// The environment names no display of this machine.
    #[error("the environment names no {name} display of this machine", name = .0.name())]
    Unnamed(Backend),
    /// Nobody listens on the named display: its session is over.
    #[error("nobody listens on the session's display")]
    Gone(#[source] io::Error),
    /// The display could not be tried; whether it lives is not known.
    #[error("connecting to the session's display")]
    Connect(#[source] io::Error),
}

/// What is spoken on the display's socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Wayland,
    X11 { display: u16, screen: usize },
}

/// How a connection ended that nobody asked to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lost {
    /// The server closed it.
    Closed,
    /// The server refused what was asked on it, or it failed on this side.
    Refused,
}

/// How following a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The follower was told to stop, or needs no further connection.
    Stopped,
    /// The display is gone for good.
    SessionOver,
}

/// Where the display listens.
struct Socket {
    path: PathBuf,
    /// An X server may listen on the abstract socket of the same name too, or
    /// only there. X clients try it first.
    abstract_first: bool,
}

impl Socket {
    fn connect(&self) -> io::Result<UnixStream> {
        if self.abstract_first {
            let name = SocketAddr::from_abstract_name(self.path.as_os_str().as_bytes())?;
            if let Ok(stream) = UnixStream::connect_addr(&name) {
                return Ok(stream);
            }
        }
        UnixStream::connect(&self.path)
    }

    /// Which socket file is bound at the path: a server binds a new one, with
    /// an inode of its own, even when it takes over a name. `None` without a
    /// file, as for an X server that listens only on the abstract socket.
    fn identity(&self) -> Option<(u64, u64)> {
        let metadata = std::fs::metadata(&self.path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    }
}

/// Whether a failed connect says that nobody listens there.
fn nobody_listens(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    )
}

/// The first connection to a display, and what tells its session apart.
pub(crate) struct DisplaySession {
    socket: Socket,
    identity: Option<(u64, u64)>,
    stream: UnixStream,
    protocol: Protocol,
}

impl DisplaySession {
    /// Connects to the display of this session, Wayland or X11, chosen as for
    /// the wallpaper.
    ///
    /// # Errors
    /// See [`DisplayError`].
    pub(crate) fn from_env() -> Result<Self, DisplayError> {
        match Backend::from_env() {
            Backend::Wayland => Self::wayland_from_env(),
            Backend::X11 => {
                let display = std::env::var("DISPLAY").unwrap_or_default();
                let (path, protocol) =
                    x11_socket(&display).ok_or(DisplayError::Unnamed(Backend::X11))?;
                Self::connect(path, protocol)
            }
        }
    }

    /// Connects to the display `WAYLAND_DISPLAY` names, as libwayland
    /// resolves it.
    ///
    /// # Errors
    /// See [`DisplayError`].
    pub(crate) fn wayland_from_env() -> Result<Self, DisplayError> {
        let path = wayland_socket(|name| std::env::var_os(name))
            .ok_or(DisplayError::Unnamed(Backend::Wayland))?;
        Self::connect(path, Protocol::Wayland)
    }

    /// Connects to the server that listens on the socket `path` now.
    ///
    /// # Errors
    /// [`DisplayError::Gone`] or [`DisplayError::Connect`].
    pub(crate) fn connect(path: PathBuf, protocol: Protocol) -> Result<Self, DisplayError> {
        let socket = Socket {
            path,
            abstract_first: matches!(protocol, Protocol::X11 { .. }),
        };
        let identity = socket.identity();
        let stream = socket.connect().map_err(|error| {
            if nobody_listens(&error) {
                DisplayError::Gone(error)
            } else {
                DisplayError::Connect(error)
            }
        })?;
        Ok(Self {
            socket,
            identity,
            stream,
            protocol,
        })
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Runs `live` on this connection and, each time it was lost, on a new
    /// one. `live` returns without an error when it was stopped or needs no
    /// further connection. After a refusal the next connection stays silent
    /// until the server closes it; then `live` gets another one.
    pub(crate) fn follow(
        self,
        stop: &UnixStream,
        mut live: impl FnMut(UnixStream) -> Result<(), Lost>,
    ) -> Ended {
        let mut stream = self.stream;
        let mut refused = false;
        loop {
            let connected = Instant::now();
            let ended = if refused {
                silent(&stream, stop)
            } else {
                live(stream)
            };
            let Err(lost) = ended else {
                return Ended::Stopped;
            };
            refused = lost == Lost::Refused;
            // At once: the end must be known before a next session starts.
            stream = loop {
                match self.socket.connect() {
                    Ok(stream) => break stream,
                    Err(error) if nobody_listens(&error) => return Ended::SessionOver,
                    // Out of descriptors, say: nothing tells when to try again.
                    Err(_) => {
                        if !crate::wayland_watch::pause(stop, RECONNECT_INTERVAL).unwrap_or(false) {
                            return Ended::Stopped;
                        }
                    }
                }
            };
            // After connecting: an unchanged socket is the one it reached.
            if self.socket.identity() != self.identity {
                return Ended::SessionOver;
            }
            let pause = RECONNECT_INTERVAL.saturating_sub(connected.elapsed());
            if !crate::wayland_watch::pause(stop, pause).unwrap_or(false) {
                return Ended::Stopped;
            }
        }
    }
}

/// Waits on a connection without a word until the server closes it.
///
/// # Errors
/// [`Lost::Closed`] once it is closed; none when `stop` became readable.
pub(crate) fn silent(stream: &UnixStream, stop: &UnixStream) -> Result<(), Lost> {
    use rustix::event::{PollFd, PollFlags, poll};
    loop {
        // Of the display only its end counts, not what it sends.
        let mut ends = [
            PollFd::new(stop, PollFlags::IN),
            PollFd::new(stream, PollFlags::empty()),
        ];
        match poll(&mut ends, None) {
            Ok(_) if !ends[0].revents().is_empty() => return Ok(()),
            Ok(_) if !ends[1].revents().is_empty() => return Err(Lost::Closed),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return Err(Lost::Refused),
        }
    }
}

/// The socket `WAYLAND_DISPLAY` names.
fn wayland_socket(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name| var(name).filter(|value| !value.is_empty());
    let display = PathBuf::from(var("WAYLAND_DISPLAY")?);
    if display.is_absolute() {
        return Some(display);
    }
    Some(Path::new(&var("XDG_RUNTIME_DIR")?).join(display))
}

/// The socket of a local X display. None for a display reached over the
/// network, such as `localhost:10.0` of `ssh -X`: it is not the display of a
/// session on this machine.
fn x11_socket(display: &str) -> Option<(PathBuf, Protocol)> {
    let parsed = parse_display(Some(display)).ok()?;
    let path = parsed
        .connect_instruction()
        .find_map(|address| match address {
            ConnectAddress::Socket(path) => Some(PathBuf::from(path)),
            _ => None,
        })?;
    let protocol = Protocol::X11 {
        display: parsed.display,
        screen: parsed.screen.into(),
    };
    Some((path, protocol))
}

#[cfg(test)]
#[path = "display_session_tests.rs"]
mod tests;
