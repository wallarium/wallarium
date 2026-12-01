//! Returning hardware frames to the helper that decoded them.
//!
//! Every [`crate::VideoDmabufFrame`] carries a [`Release`]. Dropping it writes
//! the frame id back on the helper's socket, so the helper may reuse the VA
//! surface. The link also counts frames still out, which the owner uses to tell
//! a helper waiting for releases (backpressure) from a stalled one.

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The owner's side of one helper's socket, shared by its frames.
#[derive(Debug)]
pub(crate) struct ReleaseLink {
    socket: UnixStream,
    outstanding: AtomicUsize,
}

impl ReleaseLink {
    pub(crate) fn new(socket: UnixStream) -> Arc<Self> {
        Arc::new(Self {
            socket,
            outstanding: AtomicUsize::new(0),
        })
    }

    /// Frames published and not yet dropped.
    pub(crate) fn outstanding(&self) -> usize {
        self.outstanding.load(Ordering::Acquire)
    }

    /// The release of one published frame.
    pub(crate) fn frame(self: &Arc<Self>, id: u64) -> Release {
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        Release {
            id,
            link: Arc::clone(self),
        }
    }
}

/// Returns one frame on drop.
#[derive(Debug)]
pub(crate) struct Release {
    id: u64,
    link: Arc<ReleaseLink>,
}

impl Drop for Release {
    fn drop(&mut self) {
        // A helper that already exited has nothing to release; the write fails
        // and the descriptors this frame held close with it. The socket buffer
        // holds tens of thousands of ids, and the helper reads them before each
        // frame, so an 8-byte write is not split in practice; a lost id only
        // makes the helper wait, which the owner's stall deadline turns into a
        // fallback.
        // NOSIGNAL: a closed peer is EPIPE, never SIGPIPE; DONTWAIT: drop never blocks.
        let _ = rustix::net::send(
            &self.link.socket,
            &self.id.to_le_bytes(),
            rustix::net::SendFlags::NOSIGNAL | rustix::net::SendFlags::DONTWAIT,
        );
        self.link.outstanding.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn dropping_frames_writes_their_ids_and_counts_down() {
        let (owner, mut helper) = UnixStream::pair().unwrap();
        let link = ReleaseLink::new(owner);
        let first = link.frame(7);
        let second = link.frame(9);
        assert_eq!(link.outstanding(), 2);
        drop(second);
        drop(first);
        assert_eq!(link.outstanding(), 0);
        let mut ids = [0; 16];
        helper.read_exact(&mut ids).unwrap();
        assert_eq!(u64::from_le_bytes(ids[..8].try_into().unwrap()), 9);
        assert_eq!(u64::from_le_bytes(ids[8..].try_into().unwrap()), 7);
    }

    #[test]
    fn a_gone_helper_does_not_fail_the_drop() {
        let (owner, helper) = UnixStream::pair().unwrap();
        drop(helper);
        let link = ReleaseLink::new(owner);
        drop(link.frame(1));
        assert_eq!(link.outstanding(), 0);
    }
}
