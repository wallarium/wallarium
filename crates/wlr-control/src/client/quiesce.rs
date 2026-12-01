//! `quiesce` with the manager process pinned.
//!
//! The unit's ExecStop asks the manager to stop and must not report success
//! until that manager has actually exited. A `quiesced` result alone proves
//! only that the manager saved its intent; the exit is proven by watching
//! the socket's peer, pinned right after connecting, before anything is sent.
//!
//! How the exit is watched is the one platform seam here ([`pin`]); the
//! exchange and the bounded wait ([`wait_exit`]) are the same everywhere:
//!
//! * Linux — a pidfd of the `SO_PEERCRED` peer ([`pidfd`]). The pidfd is
//!   opened after the PID is read, so the PID could in principle have been
//!   reused in between, but only if that process had already exited. The
//!   exchange continues only while the same connection answers (offer, then
//!   result), so the listener was alive after the pidfd was opened, and a
//!   live process's PID is never reused.
//! * macOS — the `LOCAL_PEERPID` peer watched with `kqueue` `EVFILT_PROC`
//!   `NOTE_EXIT` ([`kqueue`], through `wlr_process::exit_watch`). The same
//!   argument as for the pidfd: the registration follows the PID read, and
//!   the exchange continues only while the same connection answers, so a
//!   reused PID could only make the watch follow another process — a missed
//!   deadline, never a false success. **[not verified on a Mac]**
//! * Other Unix — the peer's PID polled with a null signal until it is gone
//!   ([`polled`]). "Gone" (`ESRCH`) can only mean the manager exited: a
//!   reused PID makes the process look alive, so reuse costs a missed
//!   deadline (not certified), never a false success. (Today no other Unix
//!   reads a peer PID, so `connect` fails there first.)
//! * Elsewhere there is no control socket ([`ClientError::Unsupported`]
//!   before anything is pinned).

use std::time::{Duration, Instant};

use super::{Client, ClientError, PendingOffer, ReplyWait};
use crate::{
    framing::FrameError,
    protocol::{Reply, Request, ServerFrame},
    transport::Stream,
};

/// A certified `quiesce`: the manager's `quiesced` result, returned only
/// after the pinned manager process has exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quiescence {
    /// Whether saved state existed.
    pub state_present: bool,
    /// Revision before quiescence.
    pub from_revision: u64,
    /// Revision after quiescence (`from_revision + 1`, or 0 without state).
    pub revision: u64,
}

impl Client {
    /// Stops the manager through `quiesce` and waits for its process to exit,
    /// all before `deadline`.
    ///
    /// The peer is pinned by a pidfd before the hello. Retries before commit
    /// follow the usual rules within `min(retry_budget, time left)`. The hello
    /// reply waits at most [`crate::client::ClientOptions::reply_wait`], capped by
    /// `deadline`. The offer and the result are both awaited until `deadline`.
    /// `accept` is sent once, only before `deadline`.
    /// Success needs both the `quiesced` result with a valid revision
    /// transition and the pinned process's exit.
    ///
    /// # Errors
    ///
    /// [`ClientError::Refused`] (with the manager's code) when the manager
    /// refuses before commit, [`ClientError::FailedAfterAccept`] when it
    /// cannot certify the stop, [`ClientError::NotQuiesced`] when the pinned
    /// process exited before acceptance, was still retiring without a result
    /// at `deadline`, did not exit by `deadline`, or the revisions are
    /// inconsistent, [`ClientError::ResultLost`] when the result cannot
    /// arrive any more (connection closed, the manager gone without it),
    /// plus the errors of [`Client::begin`].
    pub fn quiesce(&self, deadline: Instant) -> Result<Quiescence, ClientError> {
        let left = || deadline.saturating_duration_since(Instant::now());
        let (id, request, frame) = self.encode(Request::Quiesce {})?;
        let (connection, first, mut manager) =
            self.with_retry_within(self.options.retry_budget.min(left()), || {
                if self.options.reply_wait.min(left()).is_zero() {
                    return Err(ClientError::NotQuiesced(
                        "deadline elapsed before the manager offered quiesce",
                    ));
                }
                self.attempt_pinned(id, &request, &frame, ReplyWait::Until(deadline), pin_live)
            })?;
        let offer = match first {
            ServerFrame::Offer {
                id: reply_id,
                offer,
            } if reply_id == id => offer,
            ServerFrame::Offer { .. } | ServerFrame::Result { .. } => {
                return Err(ClientError::Protocol(
                    "quiesce must be answered with a matching offer",
                ));
            }
            _ => {
                return Err(ClientError::Protocol(
                    "unexpected frame in reply to a request",
                ));
            }
        };
        // An accept sent past the deadline would commit a stop this client
        // can no longer certify.
        let write_wait = self.options.write_timeout.min(left());
        if write_wait.is_zero() {
            return Err(ClientError::NotQuiesced(
                "deadline elapsed before accept; nothing committed",
            ));
        }
        connection
            .stream()
            .set_write_timeout(Some(write_wait))
            .map_err(FrameError::Io)?;
        // After `accept` the manager is committed to retire, and its
        // retirement includes durable writes that a loaded disk can stall
        // for seconds: the result is awaited for the whole time left, never
        // a shorter per-reply cap (live 2026-11-23 13:34: a clean Shared stop
        // answered after the client had given up at 12 s and reported the
        // result "lost").
        let reply = match (PendingOffer {
            connection,
            id,
            request,
            offer,
            result_wait: ReplyWait::Until(deadline),
        })
        .accept()
        {
            Ok(reply) => reply,
            // The deadline ran out while the pinned manager still lives: it is
            // retiring, not lost; the stop is simply not certified in time.
            Err(ClientError::ResultLost { cause })
                if matches!(*cause, ClientError::Timeout { .. })
                    && !manager.exited_within(Duration::ZERO)? =>
            {
                return Err(ClientError::NotQuiesced(
                    "manager accepted quiesce and is still retiring at the deadline; not certified",
                ));
            }
            Err(error) => return Err(error),
        };
        let Reply::Quiesced {
            state_present,
            from_revision,
            revision,
        } = reply
        else {
            return Err(ClientError::Protocol("quiesce result is not quiesced"));
        };
        let valid = if state_present {
            from_revision.checked_add(1) == Some(revision)
        } else {
            from_revision == 0 && revision == 0
        };
        if !valid {
            return Err(ClientError::NotQuiesced(
                "invalid quiesce revision transition",
            ));
        }
        wait_exit(|wait| manager.exited_within(wait), deadline)?;
        Ok(Quiescence {
            state_present,
            from_revision,
            revision,
        })
    }
}

#[cfg(target_os = "macos")]
mod kqueue;
#[cfg(target_os = "linux")]
mod pidfd;
// Built on Linux too, for its tests: the polling watch works on any Unix.
#[cfg(all(unix, any(test, not(any(target_os = "linux", target_os = "macos")))))]
mod polled;

/// The manager process as this platform watches it; it answers
/// `exited_within(&mut self, wait)` (wait at most `wait`, true once it has
/// exited, sticky).
#[cfg(target_os = "linux")]
type Pinned = pidfd::Pidfd;
#[cfg(target_os = "macos")]
type Pinned = kqueue::KqueueWatch;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
type Pinned = polled::PolledPid;
#[cfg(not(unix))]
type Pinned = NoWatch;

/// Pins the peer of a connected, peer-checked stream (the platform seam).
#[cfg(target_os = "linux")]
fn pin(stream: &Stream) -> Result<Pinned, ClientError> {
    pidfd::Pidfd::pin(stream)
}

/// See the Linux variant.
#[cfg(target_os = "macos")]
fn pin(stream: &Stream) -> Result<Pinned, ClientError> {
    kqueue::KqueueWatch::pin(stream)
}

/// See the Linux variant.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn pin(stream: &Stream) -> Result<Pinned, ClientError> {
    polled::PolledPid::pin(stream)
}

/// No stream exists on this platform (`connect` is unsupported).
#[cfg(not(unix))]
fn pin(stream: &Stream) -> Result<Pinned, ClientError> {
    match *stream {}
}

/// Never constructed: [`pin`] cannot be reached without a stream.
#[cfg(not(unix))]
enum NoWatch {}

#[cfg(not(unix))]
impl NoWatch {
    fn exited_within(&mut self, _wait: Duration) -> Result<bool, ClientError> {
        match *self {}
    }
}

/// [`pin`], refused when the pinned process has already exited: nothing
/// has been sent yet, and a stop of a dead manager cannot be certified.
fn pin_live(stream: &Stream) -> Result<Pinned, ClientError> {
    let mut pinned = pin(stream)?;
    if pinned.exited_within(Duration::ZERO)? {
        return Err(ClientError::NotQuiesced(
            "manager exited before quiesce acceptance",
        ));
    }
    Ok(pinned)
}

/// Longest single wait of the exit watch; [`wait_exit`] re-checks the
/// deadline after each.
const EXIT_STEP: Duration = Duration::from_millis(100);

/// Waits until `exited_within` reports the exit, never past `deadline`:
/// each call waits at most [`EXIT_STEP`] and the time left.
fn wait_exit(
    mut exited_within: impl FnMut(Duration) -> Result<bool, ClientError>,
    deadline: Instant,
) -> Result<(), ClientError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if exited_within(left.min(EXIT_STEP))? {
            return Ok(());
        }
        if left.is_zero() {
            return Err(ClientError::NotQuiesced(
                "manager did not exit before the deadline",
            ));
        }
    }
}

#[cfg(test)]
mod tests;
