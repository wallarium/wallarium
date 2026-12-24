//! The manager dispatch loop sleeps in poll(2) until something can change state.
//!
//! What wakes it:
//! * a worker or group-root control socket becomes readable (event or EOF);
//! * a worker or group-root process exits (its pidfd);
//! * the spare display process connects or exits (its handshake socket, its
//!   pidfd), a parked display process exits (its pidfd);
//! * a process of an earlier manager ends (its pidfd);
//! * the shared [`Waker`]: a pushed control request, the accept thread's end,
//!   a changed desktop signal (layout, idle, lock, power supply), a
//!   managed-audio event or actor end, a change of the desktop outputs;
//! * SIGINT/SIGTERM through a self-pipe (and EINTR of the poll itself);
//! * a change in the directory of the manager socket (inotify);
//! * a timeout: the nearest worker, group root or Shared member deadline, the
//!   end of a pending hide delay, the end of a restart backoff or of the
//!   stable run that resets restart failures, the diagnostics refresh, a
//!   request latency deadline, the end of the spare's switching window or
//!   of the parked set's activity window, a wallpaper settling for a
//!   subscriber's picture, or
//!   the poll tick while some state is still
//!   observed by polling (transitions, quarantine, held recovery scopes and
//!   retired spares, unsettled audio, errors).
//!
//! In steady state (every worker `Active` or waiting for its output, audio
//! live, nothing held, no switching window) no timeout is armed: an idle
//! manager does not wake. A waiting spare or a parked process wakes it only
//! by an event or at its window's end.
use std::{
    os::unix::net::UnixStream,
    sync::atomic::{AtomicU64, Ordering},
};

use rustix::event::{PollFd, PollFlags, Timespec};

use super::*;
use crate::wake::Waker;

/// Cadence while some state is observed only by polling. Equal to the old
/// fixed loop period, so transitions are serviced no later than before.
pub(super) const POLL_TICK: Duration = Duration::from_millis(5);

/// Floor between iterations woken by fds. Bounds a spin if some fd stays
/// ready without being consumed (for example a socket error) and costs at
/// most this much latency on bursts; the old loop slept 5 ms every time.
const MIN_SPACING: Duration = Duration::from_millis(1);

/// What else the loop watches besides the server's own fds.
pub(super) struct LoopInputs<'a> {
    pub(super) receiver: &'a ControlReceiver,
    /// Self-pipe read end written by the termination signal actions.
    pub(super) signals: Option<&'a UnixStream>,
    /// The accept thread: its end stops the manager like a closed queue.
    pub(super) accept: Option<&'a thread::JoinHandle<Result<()>>>,
    /// The socket path watch: its inotify fd, or its period while unwatched.
    pub(super) endpoint: Option<&'a mut EndpointWatch>,
}

/// Runs dispatch iterations until `stop`, an accepted quiesce, the end of the
/// session, or the end of the listener. Every iteration publishes the snapshot if it changed.
pub(super) fn run(
    server: &mut Server,
    inputs: &mut LoopInputs<'_>,
    publisher: &mut control::Publisher,
    stop: &wlr_platform::StopToken,
    iterations: &AtomicU64,
) -> Result<()> {
    debug_assert!(
        server.waker.same(&inputs.receiver.waker),
        "in-process sources must wake the queue's fd"
    );
    let mut diagnostics_due: Option<Instant> = None;
    while !stop.is_stopped() {
        let started = Instant::now();
        server.clear_pointer_analyses();
        iterations.fetch_add(1, Ordering::Relaxed);
        let mut failed = false;
        // Asked before the event is taken below: once it is seen here, the
        // changes that waited have been told by the end of the pass.
        let session_over = server.session_over();
        // Only for its events: monitors for the registry, and the end of the
        // changes that waited when the session ended. Whether a display can be
        // used is asked of the watch itself, so no step below depends on this
        // one coming first.
        if let Err(error) = server.poll_outputs() {
            server.last_error = Some(crate::manager::problem(
                wlr_control::protocol::ProblemCode::InternalError,
                &bounded(&error),
            ));
            failed = true;
        }
        if session_over {
            publisher.publish(server);
            break;
        }
        server.poll_previous(stop);
        // Before a request: it is prepared on what the settings asked for last.
        if let Err(error) = server.poll_settings(stop) {
            server.last_error = Some(crate::manager::problem(
                wlr_control::protocol::ProblemCode::InternalError,
                &bounded(&error),
            ));
            failed = true;
        }
        let consumed = match inputs.receiver.try_next_control() {
            Ok(Some(dispatch)) => {
                if let Some(dispatch) = dispatch {
                    server.dispatch(dispatch, stop);
                }
                true
            }
            Ok(None) => false,
            Err(_) => bail!("manager listener ended"),
        };
        publisher.publish(server);
        if stop.is_stopped() || server.quiesce.is_some() {
            break;
        }
        if let Err(error) = server.poll() {
            // A local persistence/worker fault must not tear down unrelated outputs.
            server.last_error = Some(crate::manager::problem(
                wlr_control::protocol::ProblemCode::InternalError,
                &bounded(&error),
            ));
            failed = true;
        }
        if let Err(error) = server.poll_desktop_policy() {
            server.last_error = Some(crate::manager::problem(
                wlr_control::protocol::ProblemCode::DesktopPolicyFailed,
                &bounded(&error),
            ));
            failed = true;
        }
        server.poll_media();
        server.observe_the_desktop(Instant::now());
        if let Some(endpoint) = inputs.endpoint.as_deref_mut() {
            endpoint.check();
        }
        publisher.publish(server);
        if inputs.accept.is_some_and(thread::JoinHandle::is_finished) {
            bail!("manager listener ended");
        }
        let now = Instant::now();
        // The publisher skips diagnostics-only changes for up to the refresh
        // interval; one wake after the last activity flushes them.
        diagnostics_due = if diagnostics_due.is_some_and(|due| started >= due) {
            None
        } else {
            Some(now + control::DIAGNOSTICS_REFRESH)
        };
        let due = if consumed {
            // More requests may be queued: keep draining, one per iteration.
            Some(now)
        } else {
            let mut due = earliest(server.next_poll(now), diagnostics_due);
            // A deadline already due when this iteration began and still
            // reported was not consumed (for example its handler failed):
            // retry on the poll tick instead of spinning on it.
            if due.is_some_and(|due| due <= started) {
                due = Some(now + POLL_TICK);
            }
            if failed {
                // Errors are retried on the old cadence.
                due = earliest(due, Some(now + POLL_TICK));
            }
            earliest(
                due,
                inputs
                    .endpoint
                    .as_deref()
                    .and_then(EndpointWatch::next_check),
            )
        };
        if wait(server, inputs, due)? {
            let spacing = started.elapsed();
            if spacing < MIN_SPACING {
                thread::sleep(MIN_SPACING - spacing);
            }
        }
    }
    Ok(())
}

fn earliest(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}

/// Sleeps until an fd is ready or `due`. Returns whether an fd (or a signal)
/// woke it. Wakes are drained before returning, before the iteration looks
/// at the state they announce.
fn wait(server: &Server, inputs: &LoopInputs<'_>, due: Option<Instant>) -> Result<bool> {
    let now = Instant::now();
    if due.is_some_and(|due| due <= now) {
        return Ok(false);
    }
    let waker: &Waker = &inputs.receiver.waker;
    let mut fds = vec![PollFd::new(waker, PollFlags::IN)];
    if let Some(signals) = inputs.signals {
        fds.push(PollFd::new(signals, PollFlags::IN));
    }
    if let Some(endpoint) = inputs.endpoint.as_deref().and_then(EndpointWatch::fd) {
        fds.push(PollFd::from_borrowed_fd(endpoint, PollFlags::IN));
    }
    for worker in server.workers() {
        // EOF stays readable forever: a closed stream has nothing more to say.
        if !worker.closed {
            fds.push(PollFd::new(&worker.stream, PollFlags::IN));
        }
        // An observed exit has been reaped; its pidfd stays readable.
        if worker.exit.is_none() {
            fds.push(PollFd::from_borrowed_fd(
                worker.owned.exit_fd(),
                PollFlags::IN,
            ));
        }
    }
    fds.extend(
        server
            .recovery
            .spare_fds()
            .chain(server.recovery.parked_fds())
            .chain(server.previous.iter().flat_map(previous::Previous::fds))
            .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN)),
    );
    let timeout = due.map(|due| {
        let remaining = due.saturating_duration_since(now);
        Timespec {
            tv_sec: remaining.as_secs().try_into().unwrap_or(i64::MAX),
            tv_nsec: remaining.subsec_nanos().into(),
        }
    });
    let woke = match rustix::event::poll(&mut fds, timeout.as_ref()) {
        Ok(ready) => ready > 0,
        Err(rustix::io::Errno::INTR) => true,
        Err(error) => return Err(error).context("waiting for manager events"),
    };
    drop(fds);
    waker.drain();
    if let Some(mut signals) = inputs.signals {
        let mut bytes = [0u8; 64];
        while matches!(signals.read(&mut bytes), Ok(count) if count > 0) {}
    }
    Ok(woke)
}

impl Server {
    /// Every owned worker whose socket or exit the loop watches.
    pub(super) fn workers(&self) -> impl Iterator<Item = &Worker> {
        self.active
            .values()
            .chain(self.candidates.values())
            .chain(self.quarantine.iter())
            .chain(self.groups.values().map(|group| &group.worker))
            .chain(self.group_candidates.values().map(|group| &group.worker))
    }

    /// When the loop must run again although no fd became ready: `None` in
    /// steady state, a known deadline, or the poll tick while some state is
    /// observed only by polling.
    pub(super) fn next_poll(&self, now: Instant) -> Option<Instant> {
        if self.media_retry {
            return Some(now);
        }
        let tick = Some(now + POLL_TICK);
        // A make-before-break candidate is transient: its phases, prepare
        // deadline and memory watch are observed by polling.
        if !self.candidates.is_empty()
            || !self.group_candidates.is_empty()
            || !self.quarantine.is_empty()
            || self.recovery.retiring()
            || self.audio.values().any(|slot| !slot.settled())
        {
            return tick;
        }
        // A pending hide delay takes effect without any new snapshot; a
        // restart backoff or stable run ends without any event.
        let mut due = earliest(self.desktop.next_change(), self.restart_deadline(now));
        due = earliest(due, self.latency.next_poll(now));
        due = earliest(due, self.rejections.cleanup_deadline());
        due = earliest(due, self.recovery.spare_deadline());
        due = earliest(due, self.recovery.parked_deadline());
        due = earliest(due, self.picture_deadline());
        due = earliest(
            due,
            self.desktop_keeper
                .as_ref()
                .and_then(desktop_guard::DesktopKeeper::deadline),
        );
        if self.store_owed || self.launch_can_start_unasked() {
            // What a launch waits for ends with an event that wakes the loop, as
            // a rule. One without it, such as a Store that cannot be written, is
            // asked about again.
            due = earliest(due, Some(now + crate::restart_policy::RETRY_DELAY));
        }
        due = earliest(
            due,
            self.previous
                .as_ref()
                .and_then(previous::Previous::deadline),
        );
        for worker in self.active.values() {
            if !matches!(worker.stage, Stage::Active | Stage::Waiting) {
                return tick;
            }
            due = earliest(due, worker.deadline);
        }
        for group in self.groups.values() {
            if group.worker.stage != Stage::Active {
                return tick;
            }
            due = earliest(due, group.worker.deadline);
        }
        if self.group_members_in_transition() {
            return tick;
        }
        // A member waiting for its output may still carry a gate deadline.
        earliest(due, self.group_member_deadline())
    }
}

#[cfg(test)]
#[path = "../tests/manager/event_loop.rs"]
pub(super) mod tests;
