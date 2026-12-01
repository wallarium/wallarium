//! Whether the session is locked, from logind's `Session.LockedHint`.
//!
//! niri sets the hint (`SetLockedHint`) whenever an ext-session-lock client
//! locks or unlocks the screen, and logind announces it with
//! `PropertiesChanged` on the session object. The watcher connects to the
//! system bus through [`wlr_platform::dbus`] and calls `GetSession`,
//! `AddMatch` and `Properties.Get`. A matching signal triggers another
//! `Get` for the hint, so the watcher can ignore the signal body (`a{sv}` of any types).
//! Without a bus or a session the state is unknown, which sets no reason;
//! the thread retries every 30 s. Dropping the monitor requests stop and
//! waits briefly for the thread.
use std::{
    io::ErrorKind,
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    task::Waker,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::Result;
use rustix::event::{PollFd, PollFlags, Timespec};
#[cfg(target_os = "linux")]
use wlr_platform::dbus::bus_path;
use wlr_platform::dbus::{Connection, METHOD_RETURN, Message, Next, SIGNAL};

/// The system bus socket when `DBUS_SYSTEM_BUS_ADDRESS` names none.
#[cfg(target_os = "linux")]
const SYSTEM_BUS: &str = "/var/run/dbus/system_bus_socket";
/// Wait before reconnecting after a missing bus, session or a failure.
pub(crate) const RETRY: Duration = Duration::from_secs(30);
/// Largest message accepted; logind's replies and signals are a few hundred
/// bytes, a bigger one ends the connection.
pub(crate) const MAX_MESSAGE: usize = 64 * 1024;

const LOGIN1: &str = "org.freedesktop.login1";
const SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// Latest observation; `locked: None` (no bus, no session, lost connection)
/// sets no reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) revision: u64,
    pub(crate) locked: Option<bool>,
    /// `starting`, `logind`, `no-bus`, `no-session`, `failed` or `stopped`.
    pub(crate) watch: &'static str,
}

#[cfg(target_os = "linux")]
pub(crate) fn system_bus() -> PathBuf {
    std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .and_then(|address| bus_path(&address))
        .unwrap_or_else(|| PathBuf::from(SYSTEM_BUS))
}

/// The session to watch: `XDG_SESSION_ID` when set (the session niri runs
/// in), else logind's `auto`, which falls back to the user's display session
/// for a process outside any session (a systemd user service).
#[cfg(target_os = "linux")]
pub(crate) fn session_id() -> String {
    std::env::var("XDG_SESSION_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "auto".into())
}

/// Why a connection attempt or session ended.
pub(crate) enum End {
    Stop,
    /// Published as the watch state; the thread retries after [`RETRY`].
    Retry(&'static str),
}

/// A `PropertiesChanged` of the watched session's `Session` interface. The
/// match rule already filters; this guards against other traffic.
pub(crate) fn is_change(message: &Message, session: Option<&str>) -> bool {
    message.kind == SIGNAL
        && session.is_some()
        && message.path.as_deref() == session
        && message.interface.as_deref() == Some(PROPERTIES)
        && message.member.as_deref() == Some("PropertiesChanged")
}

/// One connection: authenticates, finds the session, subscribes and then
/// publishes every change until stop or failure.
fn connect_and_watch(
    bus: &Path,
    session_id: &str,
    stop: &UnixStream,
    publish: &dyn Fn(Option<bool>, &'static str),
) -> End {
    let Ok(stream) = UnixStream::connect(bus) else {
        return End::Retry("no-bus");
    };
    let mut connection = Connection::new(stream, stop, MAX_MESSAGE);
    match session(&mut connection, session_id, publish) {
        Ok(end) => end,
        Err(_) => End::Retry("failed"),
    }
}

fn session(
    connection: &mut Connection<'_>,
    session_id: &str,
    publish: &dyn Fn(Option<bool>, &'static str),
) -> std::io::Result<End> {
    if connection.authenticate()?.is_none() {
        return Ok(End::Stop);
    }
    let bus = "org.freedesktop.DBus";
    let Some(reply) = connection.call(
        LOGIN1,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "GetSession",
        &[session_id],
        &mut |_| {},
    )?
    else {
        return Ok(End::Stop);
    };
    if reply.kind != METHOD_RETURN {
        // No logind, or no such session (`NoSuchSession`, `ServiceUnknown`).
        return Ok(End::Retry("no-session"));
    }
    let path = reply.object_path()?;
    let rule = format!(
        "type='signal',sender='{LOGIN1}',path='{path}',interface='{PROPERTIES}',member='PropertiesChanged',arg0='{SESSION_INTERFACE}'"
    );
    let Some(added) = connection.call(
        bus,
        "/org/freedesktop/DBus",
        bus,
        "AddMatch",
        &[&rule],
        &mut |_| {},
    )?
    else {
        return Ok(End::Stop);
    };
    if added.kind != METHOD_RETURN {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "D-Bus: AddMatch refused",
        ));
    }
    // Subscribed before the first read: no change falls between the two.
    loop {
        let mut changed = false;
        let Some(reply) = connection.call(
            LOGIN1,
            &path,
            PROPERTIES,
            "Get",
            &[SESSION_INTERFACE, "LockedHint"],
            &mut |message| changed |= is_change(&message, Some(&path)),
        )?
        else {
            return Ok(End::Stop);
        };
        if reply.kind != METHOD_RETURN {
            // The session went away (logout); look it up again later.
            return Ok(End::Retry("no-session"));
        }
        publish(Some(reply.variant_bool()?), "logind");
        while !changed {
            match connection.next(None)? {
                Next::Stop => return Ok(End::Stop),
                Next::Timeout => {}
                Next::Message(message) => changed = is_change(&message, Some(&path)),
            }
        }
    }
}

/// Publishes one observation of a watched boolean and its watch state.
pub(crate) type Publish<'a> = &'a dyn Fn(Option<bool>, &'static str);

/// Waits `timeout` or until stop; true on stop.
fn stopped(stop: &UnixStream, timeout: Duration) -> bool {
    let mut fds = [PollFd::new(stop, PollFlags::IN)];
    let Ok(timeout) = Timespec::try_from(timeout) else {
        return true;
    };
    match rustix::event::poll(&mut fds, Some(&timeout)) {
        Ok(_) => !fds[0].revents().is_empty(),
        Err(rustix::io::Errno::INTR) => false,
        Err(_) => true,
    }
}

/// Owns the session-lock thread; dropping it stops the thread.
pub(crate) struct Monitor {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<Snapshot>>,
}

impl Monitor {
    /// Watches `session_id` over the system bus socket at `bus`; `wake` is
    /// woken after every change of the snapshot.
    #[cfg(target_os = "linux")]
    pub(crate) fn start(bus: PathBuf, session_id: String, wake: Waker) -> Result<Self> {
        Self::spawn(bus, session_id, RETRY, Some(wake))
    }

    /// No logind off Linux: the lock source is absent, not "unlocked"
    /// (decision `platform/wlr-app-non-linux-seams`).
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn start(bus: PathBuf, session_id: String, wake: Waker) -> Result<Self> {
        let _ = (bus, session_id, wake);
        anyhow::bail!("session lock source is logind (Linux) only")
    }

    /// Watches `session_id` over the bus socket at `bus`; reconnects after
    /// `retry`. `wake` is woken after every change of the snapshot.
    pub(crate) fn spawn(
        bus: PathBuf,
        session_id: String,
        retry: Duration,
        wake: Option<Waker>,
    ) -> Result<Self> {
        Self::watch("session-lock", retry, wake, move |stop, publish| {
            connect_and_watch(&bus, &session_id, stop, publish)
        })
    }

    /// Runs `connect` on a thread named `name` until it returns
    /// [`End::Stop`]; after an [`End::Retry`] its state is published with
    /// an unknown value and `connect` runs again `retry` later. `wake` is
    /// woken after every change of the snapshot. The logind watcher and the
    /// screensaver watcher (`desktop/screensaver.rs`) share it.
    pub(crate) fn watch(
        name: &str,
        retry: Duration,
        wake: Option<Waker>,
        mut connect: impl FnMut(&UnixStream, Publish<'_>) -> End + Send + 'static,
    ) -> Result<Self> {
        let (stop, read_stop) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(Snapshot {
            revision: 0,
            locked: None,
            watch: "starting",
        }));
        let published = Arc::clone(&latest);
        let join = thread::Builder::new().name(name.into()).spawn(move || {
            let publish = |locked: Option<bool>, watch: &'static str| {
                let mut latest = published.lock().expect("session-lock snapshot poisoned");
                if latest.locked != locked || latest.watch != watch {
                    latest.revision = latest.revision.saturating_add(1);
                    latest.locked = locked;
                    latest.watch = watch;
                    drop(latest);
                    if let Some(wake) = &wake {
                        wake.wake_by_ref();
                    }
                }
            };
            loop {
                match connect(&read_stop, &publish) {
                    End::Stop => break,
                    End::Retry(watch) => publish(None, watch),
                }
                if stopped(&read_stop, retry) {
                    break;
                }
            }
            publish(None, "stopped");
        })?;
        Ok(Self {
            stop,
            join: Some(join),
            latest,
        })
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        *self.latest.lock().expect("session-lock snapshot poisoned")
    }

    pub(crate) fn request_close(&mut self) -> Option<JoinHandle<()>> {
        let join = self.join.take()?;
        // The socket wakes D-Bus I/O and retries. The initial connect can
        // block before the thread starts polling this stop socket.
        let _ = self.stop.shutdown(Shutdown::Both);
        Some(join)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(join) = self.request_close() {
            crate::thread_stop::observer_detached(
                "session lock",
                join,
                Instant::now() + crate::thread_stop::OBSERVER_CLOSE_BOUND,
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/session_lock.rs"]
pub(crate) mod tests;
