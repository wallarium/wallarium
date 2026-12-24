//! The end of a desktop session: [`hold_display`] keeps one idle connection
//! to the session's display and returns when that display is gone for good
//! ([`crate::display_session`]).
//!
//! Desktops that never start `graphical-session.target` (sway and other
//! wlroots compositors, Cinnamon, XFCE, MATE) give systemd no sign of a
//! logout; the display connection is one everywhere (decision
//! `platform/session-end-is-a-dead-socket`). Nothing is asked of the server:
//! the caller sleeps in `poll`, without a timeout.

/// Why the display could not be held to its end.
#[derive(Debug, thiserror::Error)]
pub enum DisplayHoldError {
    /// The display could not be reached at first.
    #[cfg(target_os = "linux")]
    #[error("no session to hold")]
    Unreachable(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    /// No display to hold on this OS (decision `platform/cfg-module-boundary`).
    #[error("no Wayland or X11 display on this OS")]
    Unsupported,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::DisplayHoldError;
    use crate::display_session::{DisplayError, DisplaySession, Protocol, silent};
    use crate::x11::{SessionClient, follow_events};
    use std::os::unix::net::UnixStream;

    /// Connects to the display of this session (Wayland or X11, chosen as
    /// for the wallpaper) and returns once that display is gone.
    ///
    /// # Errors
    /// The display was unreachable at first.
    pub fn hold_display() -> Result<(), DisplayHoldError> {
        hold(DisplaySession::from_env())
    }

    /// Holds one connection after another until the session is over.
    pub(super) fn hold(
        session: Result<DisplaySession, DisplayError>,
    ) -> Result<(), DisplayHoldError> {
        let unreachable = |error| DisplayHoldError::Unreachable(error);
        let session = session.map_err(|error| unreachable(error.into()))?;
        // Nobody stops the hold.
        let (_running, stop) = UnixStream::pair().map_err(|error| unreachable(error.into()))?;
        match session.protocol() {
            Protocol::Wayland => {
                session.follow(&stop, |stream| silent(&stream, &stop, None).map(drop))
            }
            // Only a client the server has accepted learns that it was reset
            // for another session.
            Protocol::X11 { display, screen } => {
                let mut client = SessionClient::new(display, screen);
                session.follow(&stop, |stream| {
                    let connection = client.connect(stream)?;
                    // Nothing is selected; the events every client gets
                    // (MappingNotify) carry no lifetime meaning.
                    follow_events(&connection, &stop, |_| {}, || Ok(false))
                })
            }
        };
        Ok(())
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
