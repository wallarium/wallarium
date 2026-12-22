//! The end of a desktop session: [`hold_display`] keeps one idle connection
//! to the session's display and returns when that display is gone.
//!
//! In Wayland a closed connection is not the end by itself, see
//! [`crate::wayland_session`]. An X server takes its session with it, so there
//! the close is the end.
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
    WaylandConnect(#[from] std::io::Error),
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
    use crate::{backend::Backend, wayland_session::WaylandSession};
    use std::os::unix::net::UnixStream;
    use wayland_client::Connection;
    use x11rb::{errors::ConnectionError, rust_connection::RustConnection};

    /// Connects to the display of this session (Wayland or X11, chosen as
    /// for the wallpaper) and returns once that display is gone.
    ///
    /// # Errors
    /// The display was unreachable at first or a connection failed in another
    /// way than being closed: the session may still be alive.
    pub fn hold_display() -> Result<(), DisplayHoldError> {
        match Backend::from_env() {
            Backend::X11 => hold_x11(&RustConnection::connect(None)?.0),
            Backend::Wayland => hold_wayland(WaylandSession::from_env()?),
        }
    }

    /// Holds one connection after another until the session is over.
    pub(super) fn hold_wayland(session: WaylandSession) -> Result<(), DisplayHoldError> {
        // Nobody stops the hold.
        let (_running, stop) = UnixStream::pair()?;
        session.follow(&stop, wait_for_close)
    }

    /// Returns only with the error that ended the connection.
    fn wait_for_close(connection: &Connection) -> Result<(), DisplayHoldError> {
        struct Nothing;
        // Only wl_display can send events here; a protocol error among them
        // is reported by the dispatch.
        let mut queue = connection.new_event_queue::<Nothing>();
        loop {
            queue
                .blocking_dispatch(&mut Nothing)
                .map_err(DisplayHoldError::Wayland)?;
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
