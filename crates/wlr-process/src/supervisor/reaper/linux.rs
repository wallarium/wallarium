use std::{
    io,
    os::fd::OwnedFd,
    sync::{atomic::AtomicUsize, mpsc::Receiver},
    thread,
    time::Duration,
};

use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll},
    io::Errno,
};

use super::{ExitWatch, PENDING_LIMIT, PendingReap};

const REAP_RETRY: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub(super) struct Backend {
    wake: OwnedFd,
}

pub(super) struct Pending {
    reap: PendingReap,
    pidfd: Option<OwnedFd>,
}

impl Backend {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            wake: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
        })
    }

    pub(super) fn prepare(reap: PendingReap, watch: Option<&mut ExitWatch>) -> Pending {
        Pending {
            reap,
            pidfd: watch.and_then(ExitWatch::take_pidfd),
        }
    }

    pub(super) fn wake(&self) {
        loop {
            match rustix::io::write(&self.wake, &1u64.to_ne_bytes()) {
                Ok(_) | Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                result => {
                    result.expect("reaper wake descriptor is an owned nonblocking eventfd");
                }
            }
        }
    }

    pub(super) fn run(&self, receiver: Receiver<Pending>, pending_count: &AtomicUsize) {
        let retry =
            Timespec::try_from(REAP_RETRY).expect("the reap retry interval fits a timespec");
        let immediate = Timespec::default();
        let mut pending = Vec::new();
        let mut ready = Vec::new();
        loop {
            let before = pending.len();
            pending.extend(receiver.try_iter().take(PENDING_LIMIT));
            let timeout = if pending.len() - before == PENDING_LIMIT {
                // Service exited children before draining the next batch.
                Some(&immediate)
            } else if pending.iter().any(|child| child.pidfd.is_none()) {
                // Watch setup can fail after spawn. Retain such a child even if
                // the synchronous cleanup also failed.
                Some(&retry)
            } else {
                None
            };
            let mut fds = Vec::with_capacity(pending.len() + 1);
            fds.push(PollFd::new(&self.wake, PollFlags::IN));
            fds.extend(
                pending
                    .iter()
                    .filter_map(|child| child.pidfd.as_ref())
                    .map(|pidfd| PollFd::new(pidfd, PollFlags::IN)),
            );
            match poll(&mut fds, timeout) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(_) => {
                    drop(fds);
                    // A failed poll says nothing about readiness. Sweep all
                    // children and keep their watches for when poll recovers.
                    pending.retain_mut(|child| child.reap.still_waiting(pending_count));
                    thread::sleep(REAP_RETRY);
                    continue;
                }
            }
            if fds[0].revents().contains(PollFlags::IN) {
                // A write racing with this read either goes into this count or
                // leaves the descriptor readable for the next poll.
                let _ = rustix::io::read(&self.wake, &mut [0u8; 8]);
            }
            ready.clear();
            let mut exit_fds = fds[1..].iter();
            ready.extend(pending.iter().map(|child| {
                child.pidfd.is_none()
                    || !exit_fds
                        .next()
                        .expect("a poll entry for each pidfd")
                        .revents()
                        .is_empty()
            }));
            drop(fds);

            let mut ready = ready.iter().copied();
            pending.retain_mut(|child| {
                if !ready
                    .next()
                    .expect("a readiness result for each pending child")
                {
                    return true;
                }
                if child.reap.still_waiting(pending_count) {
                    // An unexpected wait failure on a readable pidfd must not
                    // spin in poll. Retry this child on the fallback interval.
                    child.pidfd = None;
                    true
                } else {
                    false
                }
            });
        }
    }
}
