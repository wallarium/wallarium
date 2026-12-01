//! Wake-ups for a loop that sleeps in poll(2) on its own file descriptors.
//!
//! Threads without a pollable fd of their own (channel producers) wake the
//! loop through a [`Waker`] after they hand it work.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

#[cfg(target_os = "linux")]
use rustix::event::{EventfdFlags, eventfd};

/// Cloneable handle on one eventfd. Wakes coalesce: any number of
/// [`Waker::wake`] calls before the loop drains the fd cost one wake-up.
#[derive(Clone)]
pub(crate) struct Waker(Arc<EventFd>);

/// The polled fd; off Linux (no eventfd) the read end of a nonblocking
/// close-on-exec socket pair whose other end takes one byte per wake.
#[cfg(target_os = "linux")]
struct EventFd(OwnedFd);
#[cfg(not(target_os = "linux"))]
struct EventFd(OwnedFd, OwnedFd);

#[cfg(target_os = "linux")]
impl EventFd {
    fn open() -> io::Result<Self> {
        Ok(Self(eventfd(
            0,
            EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK,
        )?))
    }

    /// Reads the counter once: that resets it.
    fn drain(&self) {
        let mut counter = [0u8; 8];
        loop {
            match rustix::io::read(&self.0, &mut counter) {
                Err(rustix::io::Errno::INTR) => {}
                _ => return,
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl EventFd {
    fn open() -> io::Result<Self> {
        let (read, write) = std::os::unix::net::UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        Ok(Self(read.into(), write.into()))
    }

    /// One byte per pending wake; a full pair (`EAGAIN`) already holds one.
    fn wake(&self) {
        loop {
            match rustix::io::write(&self.1, &[1]) {
                Err(rustix::io::Errno::INTR) => {}
                _ => return,
            }
        }
    }

    /// Reads until empty: every coalesced byte goes in one drain.
    fn drain(&self) {
        let mut bytes = [0u8; 64];
        loop {
            match rustix::io::read(&self.0, &mut bytes) {
                Ok(read) if read > 0 => {}
                Err(rustix::io::Errno::INTR) => {}
                _ => return,
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl EventFd {
    /// Makes the fd readable until the next drain. Never blocks: the only
    /// nonblocking failure (`EAGAIN`, counter at its maximum) means a wake
    /// is already pending.
    fn wake(&self) {
        loop {
            match rustix::io::write(&self.0, &1u64.to_ne_bytes()) {
                Err(rustix::io::Errno::INTR) => {}
                _ => return,
            }
        }
    }
}

impl std::task::Wake for EventFd {
    fn wake(self: Arc<Self>) {
        EventFd::wake(&self);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        EventFd::wake(self);
    }
}

impl Waker {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self(Arc::new(EventFd::open()?)))
    }

    /// Makes the fd readable until the next [`Waker::drain`].
    pub(crate) fn wake(&self) {
        self.0.wake();
    }

    /// The same wake as a [`std::task::Waker`], for sources outside this
    /// crate (`wlr_platform`) that take the standard type.
    pub(crate) fn task(&self) -> std::task::Waker {
        std::task::Waker::from(Arc::clone(&self.0))
    }

    /// Whether both handles wake the same fd.
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Clears pending wakes. Call before looking at the woken-for state, so a
    /// wake raised after that look is not lost.
    pub(crate) fn drain(&self) {
        self.0.drain();
    }
}

impl AsFd for Waker {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.0.as_fd()
    }
}

/// Wakes on drop: a thread holding it wakes its loop however it ends.
pub(crate) struct WakeOnDrop(pub(crate) Waker);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    fn ready(waker: &Waker) -> bool {
        let mut fds = [PollFd::new(waker, PollFlags::IN)];
        poll(&mut fds, Some(&Timespec::default())).unwrap() == 1
    }

    #[test]
    fn wakes_coalesce_until_drained_and_clones_share_the_fd() {
        let waker = Waker::new().unwrap();
        assert!(!ready(&waker));
        let clone = waker.clone();
        clone.wake();
        clone.wake();
        assert!(ready(&waker));
        waker.drain();
        assert!(!ready(&waker), "one drain clears every coalesced wake");
        drop(WakeOnDrop(clone));
        assert!(ready(&waker));
        waker.drain();
        waker.task().wake();
        assert!(ready(&waker), "the std waker writes the same fd");
    }
}
