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

/// Owed launches in a row (none of them settled) after which an output gets
/// no further process until the user changes it.
pub(crate) const MAX_OWED_LAUNCHES: u8 = 10;

/// Delay before the retry that follows `failures` failures in a row.
pub(crate) fn retry_delay(failures: u8) -> Duration {
    let doublings = u32::from(failures.saturating_sub(1)).min(3);
    (RETRY_DELAY * 2u32.pow(doublings)).min(MAX_RETRY_DELAY)
}

/// Accounting of the processes started for one output because a launch was
/// owed: a changed wallpaper, a merge, a detach, a rollback. A restart after
/// a failure is counted by [`RestartBudget`].
#[derive(Clone, Debug, Default)]
pub(crate) struct LaunchBudget {
    starts: u8,
    last: Option<Instant>,
}

impl LaunchBudget {
    /// Counts a start at `now`; `false` when the limit is reached. An output
    /// that `shows` and needed no process for [`STABLE_RUN`] has settled.
    pub(crate) fn admit(&mut self, now: Instant, shows: bool) -> bool {
        let settled = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) >= STABLE_RUN);
        if shows && settled {
            self.starts = 0;
        }
        if self.starts >= MAX_OWED_LAUNCHES {
            return false;
        }
        self.starts += 1;
        self.last = Some(now);
        true
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn exhausted(&self) -> bool {
        self.starts >= MAX_OWED_LAUNCHES
    }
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

    /// The failures of the last hour alone allow another try at `now`.
    pub(crate) fn window_allows(&self, now: Instant) -> bool {
        let recent = self
            .recent
            .iter()
            .filter(|at| now.saturating_duration_since(**at) <= FAILURE_WINDOW);
        recent.count() < MAX_WINDOW_FAILURES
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A minute of picture without a new process settles an output. A
    /// shorter one does not, nor does a minute without a picture.
    #[test]
    fn a_minute_of_picture_starts_the_launch_count_anew() {
        let start = Instant::now();
        let spent = || {
            let mut budget = LaunchBudget::default();
            for _ in 0..MAX_OWED_LAUNCHES {
                assert!(budget.admit(start, true));
            }
            assert!(!budget.admit(start, true), "the limit");
            budget
        };
        let almost = STABLE_RUN - Duration::from_millis(1);
        assert!(!spent().admit(start + almost, true));
        assert!(!spent().admit(start + 10 * STABLE_RUN, false));

        let mut settled = spent();
        let later = start + STABLE_RUN;
        for launch in 0..MAX_OWED_LAUNCHES {
            assert!(settled.admit(later, true), "launch {launch}");
        }
        assert!(!settled.admit(later, true), "a whole new count, not more");
    }
}
