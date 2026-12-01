//! No desktop media source or single-write guarantee for optional frames here.

use std::{
    io::{Error, ErrorKind},
    os::unix::net::UnixStream,
    path::Path,
    task::Waker,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::media::Received;

#[path = "media_art.rs"]
mod art;
pub(crate) use art::read_thumbnail;

pub(crate) const DIAGNOSTIC_PREFIX: &str = "manager media";

#[cfg(test)]
type Slot = Arc<Mutex<Option<Received>>>;

pub(crate) struct Source {
    #[cfg(test)]
    slot: Slot,
}

impl Source {
    /// The caller can report this once when it tries to start the source.
    pub(crate) fn start(_directory: &Path, _wake: Waker) -> Result<Self> {
        Err(Error::new(
            ErrorKind::Unsupported,
            "desktop media source is unavailable",
        )
        .into())
    }

    pub(crate) fn discovery_pending(&self, _now: Instant) -> Option<Duration> {
        None
    }

    #[cfg(test)]
    pub(crate) fn snapshot_since(&self, seen: u64) -> Option<Received> {
        self.slot
            .lock()
            .expect("fake media snapshot poisoned")
            .as_ref()
            .filter(|received| received.update.revision > seen)
            .cloned()
    }

    #[cfg(not(test))]
    pub(crate) fn snapshot_since(&self, _seen: u64) -> Option<Received> {
        None
    }

    #[cfg(test)]
    pub(crate) fn fake() -> (Self, Slot) {
        let slot = Slot::default();
        (
            Self {
                slot: Arc::clone(&slot),
            },
            slot,
        )
    }
}

pub(crate) fn check_media_frame(_stream: &UnixStream, _frame: &[u8]) -> Result<()> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "single-write media delivery is unavailable",
    )
    .into())
}
