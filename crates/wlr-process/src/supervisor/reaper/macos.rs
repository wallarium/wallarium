use std::{
    io,
    sync::{
        atomic::AtomicUsize,
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::Duration,
};

use super::{ExitWatch, PendingReap};

const REAP_POLL: Duration = Duration::from_millis(5);

#[derive(Debug)]
pub(super) struct Backend;

pub(super) type Pending = PendingReap;

impl Backend {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self)
    }

    pub(super) fn prepare(reap: PendingReap, _watch: Option<&mut ExitWatch>) -> Pending {
        reap
    }

    pub(super) fn wake(&self) {
        // Sending the child already wakes the receiver.
    }

    pub(super) fn run(&self, receiver: Receiver<Pending>, pending_count: &AtomicUsize) {
        let mut pending = Vec::new();
        loop {
            if pending.is_empty() {
                let Ok(child) = receiver.recv() else { return };
                pending.push(child);
            } else {
                match receiver.recv_timeout(REAP_POLL) {
                    Ok(child) => pending.push(child),
                    Err(RecvTimeoutError::Timeout) => (),
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            pending.retain_mut(|child| child.still_waiting(pending_count));
        }
    }
}
