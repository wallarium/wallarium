//! One Wayland session across compositor restarts: which socket is its
//! display, and whether a closed connection is the end of it.
//!
//! A closed Wayland connection is not the end by itself. `kwin_wayland_wrapper`
//! owns the listening socket and starts a crashed KWin again on it, and the
//! other programs of the session carry on. So [`WaylandSession::follow`]
//! connects again: while somebody listens on that very socket the session
//! lives, and a connection the new compositor has not accepted yet simply
//! waits in the listener's queue. Nobody listening (a refused connection, the
//! socket file left behind or not) is the end, and so is another socket under
//! the same name: the next session binds its own, often within a second
//! (decision `platform/session-ends-with-display`).

use std::{
    io::{self, ErrorKind},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use wayland_client::Connection;

/// Least lifetime of a connection before the one after the next is made. A
/// compositor that crashes right after every start must not turn its clients
/// into a busy loop.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

/// The first connection to a display, and what tells its session apart.
pub(crate) struct WaylandSession {
    socket: PathBuf,
    identity: (u64, u64),
    connection: Connection,
}

impl WaylandSession {
    /// Connects to the display `WAYLAND_DISPLAY` names, as libwayland
    /// resolves it.
    ///
    /// # Errors
    /// The environment names no socket (`NotFound`) or it cannot be reached.
    pub(crate) fn from_env() -> io::Result<Self> {
        let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        let missing =
            || io::Error::new(ErrorKind::NotFound, "no Wayland socket in the environment");
        let display = PathBuf::from(var("WAYLAND_DISPLAY").ok_or_else(missing)?);
        if display.is_absolute() {
            return Self::connect(display);
        }
        let runtime = var("XDG_RUNTIME_DIR").ok_or_else(missing)?;
        Self::connect(Path::new(&runtime).join(display))
    }

    /// Connects to the compositor that listens on `socket` now.
    ///
    /// # Errors
    /// The socket cannot be reached.
    pub(crate) fn connect(socket: PathBuf) -> io::Result<Self> {
        let identity = identity(&socket)?;
        let connection = client(UnixStream::connect(&socket)?)?;
        Ok(Self {
            socket,
            identity,
            connection,
        })
    }

    /// Runs `live` on this connection and, each time the compositor closed
    /// it, on a new one. `Ok` once `live` ends without an error, `stop`
    /// becomes readable between connections, or the session is over.
    ///
    /// # Errors
    /// `live` failed on a connection the compositor did not simply close (it
    /// refused a request, say), or connecting again failed in a way that does
    /// not tell whether the session is over.
    pub(crate) fn follow<E: From<io::Error>>(
        self,
        stop: &UnixStream,
        mut live: impl FnMut(&Connection) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut connection = self.connection;
        loop {
            let connected = Instant::now();
            let Err(error) = live(&connection) else {
                return Ok(());
            };
            if !connection
                .backend()
                .last_error()
                .is_some_and(|error| crate::wayland_watch::closed(&error))
            {
                return Err(error);
            }
            // At once: the end must be known before a next session starts.
            let stream = match UnixStream::connect(&self.socket) {
                Ok(stream) => stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            // After connecting: an unchanged socket is the one it reached.
            if identity(&self.socket).ok() != Some(self.identity) {
                return Ok(());
            }
            connection = client(stream)?;
            let pause = RECONNECT_INTERVAL.saturating_sub(connected.elapsed());
            if !crate::wayland_watch::pause(stop, pause)? {
                return Ok(());
            }
        }
    }
}

/// Which socket is bound at a path: a compositor binds a new one, with an
/// inode of its own, even when it takes over a name.
fn identity(socket: &Path) -> io::Result<(u64, u64)> {
    let metadata = std::fs::metadata(socket)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn client(stream: UnixStream) -> io::Result<Connection> {
    Connection::from_socket(stream).map_err(io::Error::other)
}
