//! The one restart policy for every restarted owner: manager outputs and
//! groups, and the browser that `wlr-app` recreates in process (decision
//! `groups/unified-restart-backoff-policy`).
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// First restart delay after a failure; it doubles per failure in a row up
/// to [`MAX_RETRY_DELAY`]: 1, 2, 4, 8 s.
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(1);
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);
/// Failures in a row (no stable run between them) that end automatic restart.
pub(crate) const MAX_FAILURES: u8 = 5;
/// A restarted owner that runs this long resets the failures in a row.
pub(crate) const STABLE_RUN: Duration = Duration::from_secs(60);
/// Failures within this window that end automatic restart even when every
/// run between them was stable: a periodic crash does not restart forever.
pub(crate) const FAILURE_WINDOW: Duration = Duration::from_secs(3600);
pub(crate) const MAX_WINDOW_FAILURES: usize = 10;

/// Delay before the retry that follows `failures` failures in a row.
pub(crate) fn retry_delay(failures: u8) -> Duration {
    let doublings = u32::from(failures.saturating_sub(1)).min(3);
    (RETRY_DELAY * 2u32.pow(doublings)).min(MAX_RETRY_DELAY)
}

/// Failure accounting of one restarted owner.
#[derive(Clone, Debug, Default)]
pub(crate) struct RestartBudget {
    /// Failures in a row since the last stable run.
    pub(crate) failures: u8,
    /// Failure instants within [`FAILURE_WINDOW`].
    pub(crate) recent: VecDeque<Instant>,
    /// Since when the restarted owner runs without interruption.
    pub(crate) running_since: Option<Instant>,
}

impl RestartBudget {
    /// Records a failure at `now`. Returns the delay before the next restart,
    /// or `None` when the limit is exhausted and nothing restarts automatically.
    pub(crate) fn fail(&mut self, now: Instant) -> Option<Duration> {
        self.failures = self.failures.saturating_add(1);
        self.running_since = None;
        self.recent.push_back(now);
        while self
            .recent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > FAILURE_WINDOW)
        {
            self.recent.pop_front();
        }
        (self.failures < MAX_FAILURES && self.recent.len() < MAX_WINDOW_FAILURES)
            .then(|| retry_delay(self.failures))
    }

    /// Observation of the restarted owner: a run of [`STABLE_RUN`] resets
    /// the failures in a row (not the window); an interruption starts over.
    pub(crate) fn observe_running(&mut self, running: bool, now: Instant) {
        if !running {
            self.running_since = None;
            return;
        }
        let since = *self.running_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= STABLE_RUN {
            self.failures = 0;
        }
    }
}
