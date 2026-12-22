//! The end of a desktop session: [`hold_display`] keeps one idle connection
//! to the session's display and returns when the server closes it.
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
    use std::io::ErrorKind;
    use wayland_client::{Connection, DispatchError, backend::WaylandError};
    use x11rb::{errors::ConnectionError, rust_connection::RustConnection};

    /// Connects to the display of this session (Wayland or X11, chosen as
    /// for the wallpaper) and returns once the server closed the connection.
    ///
    /// # Errors
    /// The display was unreachable or the connection failed in another way
    /// than being closed: the session may still be alive.
    pub fn hold_display() -> Result<(), DisplayHoldError> {
        match Backend::from_env() {
            Backend::X11 => hold_x11(&RustConnection::connect(None)?.0),
            Backend::Wayland => hold_wayland(&Connection::connect_to_env()?),
        }
    }

    pub(super) fn hold_wayland(connection: &Connection) -> Result<(), DisplayHoldError> {
        struct Nothing;
        // Only wl_display can send events here; a protocol error among them
        // is reported by the dispatch.
        let mut queue = connection.new_event_queue::<Nothing>();
        loop {
            match queue.blocking_dispatch(&mut Nothing) {
                Ok(_) => {}
                // libwayland reports the end of the stream as EPIPE; its own
                // refusals (EINVAL, ENOMEM, …) are I/O errors here too.
                Err(DispatchError::Backend(WaylandError::Io(error)))
                    if matches!(
                        error.kind(),
                        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                    ) =>
                {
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
