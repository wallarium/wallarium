//! How long recent attempts took from their start to their commit.

use std::time::Duration;

/// Attempts the estimates look at.
const WINDOW: usize = 8;

/// Durations of the last [`WINDOW`] presented attempts. They do not depend on how
/// frames are paced, only on the point of the frame an attempt starts at.
#[derive(Debug, Default)]
pub(crate) struct AttemptWork {
    recent: [Duration; WINDOW],
    count: usize,
}

impl AttemptWork {
    pub(crate) fn record(&mut self, work: Duration) {
        self.recent[self.count % WINDOW] = work;
        self.count = self.count.wrapping_add(1);
    }

    pub(crate) fn median(&self) -> Duration {
        let len = self.count.min(WINDOW);
        let mut recent = self.recent;
        let recent = &mut recent[..len];
        recent.sort_unstable();
        recent.get(len / 2).copied().unwrap_or_default()
    }

    /// Work every attempt of a full window needed; zero until there are that
    /// many, so a slow first frame counts for nothing.
    pub(crate) fn least(&self) -> Duration {
        self.recent.into_iter().min().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn least_work_needs_a_full_window() {
        let mut attempts = AttemptWork::default();
        // A slow first frame, then 5 ms each.
        for work in [500, 5, 5, 5, 5, 5, 5, 5] {
            assert_eq!(attempts.least(), Duration::ZERO);
            attempts.record(Duration::from_millis(work));
        }
        assert_eq!(attempts.least(), Duration::from_millis(5));
        // One faster frame bounds the next eight.
        attempts.record(Duration::from_millis(1));
        assert_eq!(attempts.least(), Duration::from_millis(1));
    }
}
