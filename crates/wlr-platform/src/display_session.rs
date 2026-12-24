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
//! is the end, and so is the server of another session under the same name,
//! which often comes within a second ([`Identity`]).
//!
//! Neither is a refusal the end: a protocol error, or an X server that does
//! not accept the authorization. Asking again would repeat it, so the next
//! connection asks nothing and only waits to be closed. Only an X server that
//! refuses the very authorization it has accepted before says something else:
//! it was reset and serves another session now ([`Lost::Replaced`]).

use std::{
    ffi::OsString,
    io::{self, ErrorKind, Read as _, Write as _},
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::event::{PollFd, PollFlags};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use x11rb::reexports::x11rb_protocol::parse_display::{ConnectAddress, parse_display};

use crate::backend::Backend;
use crate::desktop_end::DesktopEnd;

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
    /// The server goes on, but the session it served is over.
    Replaced,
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
    /// The connection and the server it has reached. Never waits: `WouldBlock`
    /// when somebody listens but takes no more connections now.
    fn connect(&self) -> io::Result<(UnixStream, Identity)> {
        let stream = self.stream()?;
        let server = self.identity(&stream)?;
        Ok((stream, server))
    }

    fn stream(&self) -> io::Result<UnixStream> {
        if self.abstract_first {
            match connect(&SocketAddrUnix::new_abstract_name(
                self.path.as_os_str().as_bytes(),
            )?) {
                Err(error) if error.kind() != ErrorKind::WouldBlock => {}
                reached => return reached,
            }
        }
        connect(&SocketAddrUnix::new(&self.path)?)
    }

    /// Which server `stream` has reached here.
    fn identity(&self, stream: &UnixStream) -> io::Result<Identity> {
        let listener = if self.abstract_first {
            match wlr_control::peer_pid(stream) {
                Ok(pid) => Some(pid.as_raw_pid()),
                // It lives outside this PID namespace.
                Err(error) if error.kind() == ErrorKind::InvalidData => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let file = std::fs::metadata(&self.path).ok();
        Ok(Identity {
            listener,
            file: file.map(|file| (file.dev(), file.ino())),
        })
    }
}

fn connect(address: &SocketAddrUnix) -> io::Result<UnixStream> {
    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    let socket = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
    rustix::net::connect(&socket, address)?;
    let stream = UnixStream::from(socket);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// What tells the server of one session from that of the next on a display of
/// the same name.
#[derive(Clone, Copy, Debug)]
struct Identity {
    /// The process that listens, for an X server in sight only. A Wayland socket can
    /// outlive its compositor in the hands of a wrapper, and its file says all.
    listener: Option<i32>,
    /// The socket file: a server binds a new one, with an inode of its own,
    /// even when it takes over a name. That of an X server says little. It can
    /// be deleted from `/tmp` while the server goes on listening on the
    /// abstract socket, or never have existed.
    file: Option<(u64, u64)>,
}

impl Identity {
    fn is(self, first: Self) -> bool {
        // Init listens on behalf of any server, and a process that has ended
        // left its socket to another.
        let tells = |pid: i32| pid != 1 && Path::new(&format!("/proc/{pid}")).exists();
        self.listener == first.listener
            && (self.listener.is_some_and(tells) || self.file == first.file)
    }
}

/// The process that listens on the display of this session, Wayland or X11:
/// the compositor, a wrapper that starts it again after a crash, or the X
/// server. The same one listens as long as the session lasts. None when it is
/// not known: no display of this machine is named, nobody listens there or takes
/// a connection now, or the socket belongs to init or another PID namespace.
#[must_use]
pub fn display_server() -> Option<rustix::process::Pid> {
    DisplaySession::from_env().ok()?.server()
}

/// The display server of this session, held from the start of the service: it
/// alone can tell how the desktop ended (decision `manager/desktop-guard`).
pub struct DisplayWitness {
    socket: Socket,
    protocol: Protocol,
    /// A pidfd of the process that listens.
    server: OwnedFd,
}

impl DisplayWitness {
    /// `None` when [`display_server`] is.
    #[must_use]
    pub fn of_session() -> Option<Self> {
        Self::of(DisplaySession::from_env().ok()?)
    }

    fn of(session: DisplaySession) -> Option<Self> {
        let pid = session.server()?;
        let server = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()?;
        // Still the listener after the PID was pinned, not a later process.
        let (_, again) = session.socket.connect().ok()?;
        let (_, first) = session.first.as_ref()?;
        if !again.is(*first) {
            return None;
        }
        Some(Self {
            socket: session.socket,
            protocol: session.protocol,
            server,
        })
    }

    /// Asks the display server for a sign of life, without waiting for it.
    #[must_use]
    pub fn ask(self: &Arc<Self>) -> DisplayQuestion {
        let asked = self.socket.stream().and_then(|mut stream| {
            stream.set_nonblocking(true)?;
            stream.write_all(match self.protocol {
                Protocol::Wayland => &WAYLAND_SYNC,
                Protocol::X11 { .. } => &X11_SETUP,
            })?;
            Ok(stream)
        });
        DisplayQuestion {
            witness: Arc::clone(self),
            // Nobody takes the question: only the end of the server can tell.
            asked: asked.ok(),
        }
    }
}

/// `wl_display.sync` with a new callback: object 1, request 0, 12 bytes, object 2.
const WAYLAND_SYNC: [u8; 12] = {
    let words = [1u32, 12 << 16, 2];
    let mut bytes = [0; 12];
    let mut at = 0;
    while at < 12 {
        bytes[at] = words[at / 4].to_ne_bytes()[at % 4];
        at += 1;
    }
    bytes
};

/// Connection setup of X11 without an authorization. An answer is all that is
/// asked for, a refusal as good as any.
const X11_SETUP: [u8; 12] = {
    let version = 11u16.to_ne_bytes();
    let order = if cfg!(target_endian = "big") {
        b'B'
    } else {
        b'l'
    };
    [order, 0, version[0], version[1], 0, 0, 0, 0, 0, 0, 0, 0]
};

/// A sign of life that was asked for.
pub struct DisplayQuestion {
    witness: Arc<DisplayWitness>,
    asked: Option<UnixStream>,
}

impl DisplayQuestion {
    /// What became of the desktop, as far as it is known by `deadline`.
    #[must_use]
    pub fn answer(mut self, deadline: Instant) -> DesktopEnd {
        loop {
            // Not `IN`: the kernel keeps the status once the parent of the
            // server has collected it, and says so by a hangup.
            let mut fds = vec![PollFd::new(&self.witness.server, PollFlags::empty())];
            fds.extend(
                self.asked
                    .as_ref()
                    .map(|stream| PollFd::new(stream, PollFlags::IN)),
            );
            let left = deadline.saturating_duration_since(Instant::now());
            let left = rustix::event::Timespec::try_from(left).ok();
            match rustix::event::poll(&mut fds, left.as_ref()) {
                Ok(0) => return DesktopEnd::Unknown,
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => return DesktopEnd::Unknown,
            }
            let ended = !fds[0].revents().is_empty();
            if fds.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
                let answered = self
                    .asked
                    .take()
                    .is_some_and(|mut stream| matches!(stream.read(&mut [0; 1]), Ok(1..)));
                if answered {
                    return DesktopEnd::Whole;
                }
                // It closed the connection without a word: it is on its way out.
                continue;
            }
            if ended {
                return wlr_process::foreign_exit::exit_status(self.witness.server.as_fd())
                    .ok()
                    .flatten()
                    .map_or(DesktopEnd::Unknown, DesktopEnd::of);
            }
        }
    }
}

/// Whether a failed connect says that nobody listens there.
fn nobody_listens(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::NotFound
    )
}

/// The display of a session, with the first connection to it.
pub(crate) struct DisplaySession {
    socket: Socket,
    /// None when the server took no more connections.
    first: Option<(UnixStream, Identity)>,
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
        let first = match socket.connect() {
            Ok(first) => Some(first),
            Err(error) if error.kind() == ErrorKind::WouldBlock => None,
            Err(error) if nobody_listens(&error) => return Err(DisplayError::Gone(error)),
            Err(error) => return Err(DisplayError::Connect(error)),
        };
        Ok(Self {
            socket,
            first,
            protocol,
        })
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// See [`display_server`].
    fn server(&self) -> Option<rustix::process::Pid> {
        let (stream, _) = self.first.as_ref()?;
        wlr_control::peer_pid(stream)
            .ok()
            .filter(|pid| !pid.is_init())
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
        let Self { socket, first, .. } = self;
        let mut first = first;
        let mut session = None;
        let mut refused = false;
        let mut not_before = Instant::now();
        // The display was tried once more during this pause.
        let mut looked = false;
        loop {
            let (stream, server) = match first.take().map_or_else(|| socket.connect(), Ok) {
                Ok(connected) => connected,
                Err(error) if nobody_listens(&error) => return Ended::SessionOver,
                // The server is too busy to take a connection, or this process
                // is out of descriptors: nothing tells when to try again.
                Err(_) => {
                    if paused(stop, RECONNECT_INTERVAL) {
                        continue;
                    }
                    return Ended::Stopped;
                }
            };
            if !server.is(*session.get_or_insert(server)) {
                return Ended::SessionOver;
            }
            let pause = not_before.saturating_duration_since(Instant::now());
            if looked || pause.is_zero() {
                if !paused(stop, pause) {
                    return Ended::Stopped;
                }
            } else {
                // A server that goes away closes its clients before its socket:
                // this connection can have come in between.
                match silent(&stream, stop, Some(pause)) {
                    Ok(Silence::Kept) => {}
                    Ok(Silence::Stopped) => return Ended::Stopped,
                    Err(_) => {
                        // The silence after a refusal is over with it.
                        refused = false;
                        looked = true;
                        continue;
                    }
                }
            }
            looked = false;
            not_before = Instant::now() + RECONNECT_INTERVAL;
            let ended = if refused {
                silent(&stream, stop, None).map(drop)
            } else {
                live(stream)
            };
            // The next connection is made at once: the end must be known
            // before a next session starts.
            refused = match ended {
                Ok(()) => return Ended::Stopped,
                Err(Lost::Closed) => false,
                Err(Lost::Refused) => true,
                Err(Lost::Replaced) => return Ended::SessionOver,
            };
        }
    }
}

/// Sleeps for `duration`; false if `stop` became readable meanwhile.
fn paused(stop: &UnixStream, duration: Duration) -> bool {
    crate::wayland_watch::pause(stop, duration).unwrap_or(false)
}

/// How a wait on a silent connection ended that is still open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Silence {
    /// The time is over.
    Kept,
    /// `stop` became readable.
    Stopped,
}

/// Waits on a connection without a word until the server closes it, for `time`
/// at most.
///
/// # Errors
/// [`Lost::Closed`] once it is closed.
pub(crate) fn silent(
    stream: &UnixStream,
    stop: &UnixStream,
    time: Option<Duration>,
) -> Result<Silence, Lost> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let until = time.map(|time| Instant::now() + time);
    loop {
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        let left = left
            .map(Timespec::try_from)
            .transpose()
            .map_err(|_| Lost::Refused)?;
        // Of the display only its end counts, not what it sends.
        let mut ends = [
            PollFd::new(stop, PollFlags::IN),
            PollFd::new(stream, PollFlags::empty()),
        ];
        match poll(&mut ends, left.as_ref()) {
            Ok(0) => return Ok(Silence::Kept),
            Ok(_) if !ends[0].revents().is_empty() => return Ok(Silence::Stopped),
            Ok(_) => return Err(Lost::Closed),
            Err(rustix::io::Errno::INTR) => {}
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
