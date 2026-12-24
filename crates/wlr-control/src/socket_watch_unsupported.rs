//! `socket_watch` where the control socket is not implemented: a connection
//! fails as unsupported, so no socket is ever waited for, only a pause.

use std::{
    io,
    path::Path,
    sync::{Condvar, Mutex},
    time::Duration,
};

/// Ends a wait from another thread. A wake-up between two waits is kept for
/// the next one.
#[derive(Debug, Default)]
pub struct Waker {
    woken: Mutex<bool>,
    changed: Condvar,
}

impl Waker {
    /// # Errors
    ///
    /// None on this platform.
    pub fn new() -> io::Result<Self> {
        Ok(Self::default())
    }

    /// Ends the current wait or the next one.
    pub fn wake(&self) {
        *self.woken.lock().expect("a flag cannot be half-written") = true;
        self.changed.notify_all();
    }

    /// Waits for nothing but a wake-up, at most for `limit`; whether it came.
    pub fn wait(&self, limit: Duration) -> bool {
        let woken = self.woken.lock().expect("a flag cannot be half-written");
        let (mut woken, _) = self
            .changed
            .wait_timeout_while(woken, limit, |woken| !*woken)
            .expect("a flag cannot be half-written");
        std::mem::take(&mut *woken)
    }
}

/// Why a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Another entry is at the socket's path; never here.
    Appeared,
    /// [`Waker::wake`] was called.
    Woken,
    /// The limit passed.
    Elapsed,
}

/// Watches nothing on this platform.
#[derive(Debug)]
pub struct SocketWatch;

impl SocketWatch {
    /// See the Unix variant.
    pub fn new(_socket: &Path) -> Self {
        Self
    }

    /// Waits for a wake-up or `limit`.
    pub fn wait(self, limit: Option<Duration>, waker: &Waker) -> Waited {
        if waker.wait(limit.unwrap_or(Duration::MAX)) {
            Waited::Woken
        } else {
            Waited::Elapsed
        }
    }
}
