//! The end of a desktop session: [`hold_display`] keeps one idle connection
//! to the session's display and returns when that display is gone.
//!
//! A closed Wayland connection is not the end by itself. `kwin_wayland_wrapper`
//! owns the listening socket and starts a crashed KWin again on it, and the
//! other programs of the session carry on. So the holder connects again: while
//! somebody listens the session lives, and a connection the new compositor has
//! not accepted yet simply waits in the listener's queue. Nobody listening (a
//! refused connection, the socket file left behind or not) is the end. An X
//! server takes its session with it, so there the close is the end.
//!
//! Desktops that never start `graphical-session.target` (sway and other
//! wlroots compositors, Cinnamon, XFCE, MATE) give systemd no sign of a
//! logout; the display connection is one everywhere (decision
//! `platform/session-ends-with-display`). Nothing is asked of the server:
//! the caller sleeps in a blocking read, no polling.

/// Why the display could not be held to its end.
#[derive(Debug, thiserror::Error)]
pub enum DisplayHoldError {
    /// The Wayland display could not be reached.
    #[cfg(target_os = "linux")]
    #[error("connecting to the Wayland display")]
    WaylandConnect(#[from] wayland_client::ConnectError),
    /// The Wayland connection failed without being closed.
    #[cfg(target_os = "linux")]
    #[error("Wayland display connection failed")]
    Wayland(#[source] wayland_client::DispatchError),
    /// The X display could not be reached.
    #[cfg(target_os = "linux")]
    #[error("connecting to the X display")]
    X11Connect(#[from] x11rb::errors::ConnectError),
    /// The X connection failed without being closed.
    #[cfg(target_os = "linux")]
    #[error("X display connection failed")]
    X11(#[source] x11rb::errors::ConnectionError),
    /// No display to hold on this OS (decision `platform/cfg-module-boundary`).
    #[error("no Wayland or X11 display on this OS")]
    Unsupported,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::DisplayHoldError;
    use crate::backend::Backend;
    use std::time::{Duration, Instant};
    use wayland_client::{ConnectError, Connection, DispatchError};
    use x11rb::{errors::ConnectionError, rust_connection::RustConnection};

    /// Least time between two connections. A compositor that crashes right
    /// after every start must not turn the holder into a busy loop.
    const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

    /// Connects to the display of this session (Wayland or X11, chosen as
    /// for the wallpaper) and returns once that display is gone.
    ///
    /// # Errors
    /// The display was unreachable at first or a connection failed in another
    /// way than being closed: the session may still be alive.
    pub fn hold_display() -> Result<(), DisplayHoldError> {
        match Backend::from_env() {
            Backend::X11 => hold_x11(&RustConnection::connect(None)?.0),
            Backend::Wayland => hold_wayland(Connection::connect_to_env),
        }
    }

    /// Holds one connection after another until `connect` finds no compositor.
    pub(super) fn hold_wayland(
        connect: impl Fn() -> Result<Connection, ConnectError>,
    ) -> Result<(), DisplayHoldError> {
        let mut connection = connect()?;
        loop {
            let connected = Instant::now();
            wait_for_close(&connection)?;
            std::thread::sleep(RECONNECT_INTERVAL.saturating_sub(connected.elapsed()));
            connection = match connect() {
                Ok(connection) => connection,
                Err(ConnectError::NoCompositor) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
        }
    }

    /// `Ok` once the compositor closed the connection.
    fn wait_for_close(connection: &Connection) -> Result<(), DisplayHoldError> {
        struct Nothing;
        // Only wl_display can send events here; a protocol error among them
        // is reported by the dispatch.
        let mut queue = connection.new_event_queue::<Nothing>();
        loop {
            match queue.blocking_dispatch(&mut Nothing) {
                Ok(_) => {}
                Err(DispatchError::Backend(error)) if crate::wayland_watch::closed(&error) => {
                    return Ok(());
                }
                Err(error) => return Err(DisplayHoldError::Wayland(error)),
            }
        }
    }

    pub(super) fn hold_x11(
        connection: &impl x11rb::connection::Connection,
    ) -> Result<(), DisplayHoldError> {
        loop {
            match connection.wait_for_event() {
                // Nothing is selected; the server may still send events every
                // client gets (MappingNotify). They carry no lifetime meaning.
                Ok(_) => {}
                Err(ConnectionError::IoError(_)) => return Ok(()),
                Err(error) => return Err(DisplayHoldError::X11(error)),
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::hold_display;

/// No Wayland or X11 display on this OS.
///
/// # Errors
/// Always [`DisplayHoldError::Unsupported`].
#[cfg(not(target_os = "linux"))]
pub fn hold_display() -> Result<(), DisplayHoldError> {
    Err(DisplayHoldError::Unsupported)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "display_hold_tests.rs"]
mod tests;
