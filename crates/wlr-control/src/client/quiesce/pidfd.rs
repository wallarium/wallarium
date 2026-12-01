//! Linux exit watch: a pidfd of the socket's peer, readable once it exits.

use std::time::Duration;

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::OwnedFd,
    process::{PidfdFlags, pidfd_open},
};

use crate::{client::ClientError, framing::FrameError, transport};

/// The process listening on the manager socket, held by a pidfd.
pub(super) struct Pidfd {
    pidfd: OwnedFd,
}

impl Pidfd {
    /// Pins the peer of a connected, peer-checked stream.
    pub(super) fn pin(stream: &transport::Stream) -> Result<Self, ClientError> {
        let pid = transport::peer_pid(stream).map_err(|error| ClientError::Frame(error.into()))?;
        let pidfd = pidfd_open(pid, PidfdFlags::empty())
            .map_err(|errno| ClientError::Frame(FrameError::Io(errno.into())))?;
        Ok(Self { pidfd })
    }

    /// Whether the process exits within `wait` (callers pass at most 100 ms).
    pub(super) fn exited_within(&mut self, wait: Duration) -> Result<bool, ClientError> {
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: i64::from(wait.min(Duration::from_millis(100)).subsec_nanos()),
        };
        let mut fds = [PollFd::new(&self.pidfd, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => Ok(false),
            Ok(_) if fds[0].revents().contains(PollFlags::IN) => Ok(true),
            Ok(_) => Err(ClientError::NotQuiesced("manager pidfd wait failed")),
            Err(errno) => Err(ClientError::Frame(FrameError::Io(errno.into()))),
        }
    }
}
