//! Exit watch without a process handle (Unix other than Linux and macOS): the peer's
//! PID is checked with a null signal, sleeping between checks.
//!
//! `ESRCH` means no process has that PID, so the manager — alive when the
//! PID was read, since the same connection kept answering — has exited. Any
//! other answer counts as alive: a zombie not yet reaped by its parent, and
//! a PID already reused by another process (`EPERM` for a foreign user).
//! Both only delay the certificate up to the deadline; neither can certify
//! an exit that did not happen.

use std::{thread, time::Duration};

use rustix::process::Pid;

use crate::{client::ClientError, transport};

/// Pause between two checks while the process is alive.
const POLL_STEP: Duration = Duration::from_millis(20);

/// The process listening on the manager socket, by PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PolledPid {
    pid: Pid,
}

impl PolledPid {
    /// Pins the peer of a connected, peer-checked stream by its PID.
    pub(super) fn pin(stream: &transport::Stream) -> Result<Self, ClientError> {
        let pid = transport::peer_pid(stream).map_err(|error| ClientError::Frame(error.into()))?;
        Ok(Self { pid })
    }

    /// A watch of `pid` (tests pin a child process directly).
    #[cfg(test)]
    pub(super) fn of(pid: Pid) -> Self {
        Self { pid }
    }

    /// Whether the process is gone now or after sleeping in steps of at most
    /// [`POLL_STEP`] for up to `wait`.
    pub(super) fn exited_within(&mut self, wait: Duration) -> Result<bool, ClientError> {
        let mut left = wait;
        loop {
            if self.gone() {
                return Ok(true);
            }
            if left.is_zero() {
                return Ok(false);
            }
            let step = left.min(POLL_STEP);
            thread::sleep(step);
            left -= step;
        }
    }

    fn gone(&self) -> bool {
        rustix::process::test_kill_process(self.pid) == Err(rustix::io::Errno::SRCH)
    }
}
