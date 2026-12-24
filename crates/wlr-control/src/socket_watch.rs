//! Waits for a manager's socket to appear without connecting again and again
//! ([`PathWatch`]).

use std::{
    path::Path,
    time::{Duration, Instant},
};

pub use crate::path_watch::Waker;
use crate::path_watch::{self, PathWatch};

/// Why a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Another socket is at the path. Its listener follows at once, if it is
    /// not there yet.
    Appeared,
    /// [`Waker::wake`] was called.
    Woken,
    /// The limit passed.
    Elapsed,
}

/// Watches for a new socket at a path. Made **before** an attempt to connect,
/// it does not miss a socket that appears during the attempt.
#[derive(Debug)]
pub struct SocketWatch(PathWatch);

impl SocketWatch {
    /// Watches where `socket` appears; neither it nor its directory need exist.
    pub fn new(socket: &Path) -> Self {
        Self(PathWatch::of_entry(socket))
    }

    /// Waits for another socket at the path, a wake-up, or `limit`.
    pub fn wait(mut self, limit: Option<Duration>, waker: &Waker) -> Waited {
        let deadline = limit.map(|limit| Instant::now() + limit);
        loop {
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            match self.0.wait(left, waker) {
                path_watch::Waited::Changed if self.0.found_file() => return Waited::Appeared,
                // The old socket went away, or a link leads nowhere yet.
                path_watch::Waited::Changed => {}
                path_watch::Waited::Woken => return Waited::Woken,
                path_watch::Waited::Elapsed => return Waited::Elapsed,
            }
        }
    }
}
