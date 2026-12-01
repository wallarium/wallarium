//! macOS exit watch: the socket's peer (`LOCAL_PEERPID`) registered for
//! `kqueue` `EVFILT_PROC`/`NOTE_EXIT` through `wlr_process::exit_watch`, the
//! one audited kqueue wrapper (decision `platform/macos-launchd-service`).
//!
//! The manager is not our child, so its PID is not pinned the way an unreaped
//! child's is; the argument of the module above covers it: the registration
//! follows the PID read, and the exchange goes on only while the same
//! connection answers, so a watched stranger can only delay the certificate.
//! `ESRCH` at registration reads as "exited" and [`super::pin_live`] refuses
//! before anything is sent. **[not verified on a Mac]**

use std::time::Duration;

use wlr_process::exit_watch::ExitWatch;

use crate::{client::ClientError, framing::FrameError, transport};

/// The process listening on the manager socket, registered with a kqueue.
pub(super) struct KqueueWatch {
    watch: ExitWatch,
}

impl KqueueWatch {
    /// Pins the peer of a connected, peer-checked stream.
    pub(super) fn pin(stream: &transport::Stream) -> Result<Self, ClientError> {
        let pid = transport::peer_pid(stream).map_err(|error| ClientError::Frame(error.into()))?;
        let watch =
            ExitWatch::of_pid(pid).map_err(|error| ClientError::Frame(FrameError::Io(error)))?;
        Ok(Self { watch })
    }

    /// Whether the process exits within `wait` (sticky once it has).
    pub(super) fn exited_within(&mut self, wait: Duration) -> Result<bool, ClientError> {
        self.watch
            .wait(wait)
            .map_err(|error| ClientError::Frame(FrameError::Io(error)))
    }
}
