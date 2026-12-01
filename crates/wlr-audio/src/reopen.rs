//! The one reopen policy of a lost native audio stream, for every owner that
//! reopens one: video and scene sound (`wlr-video`), browser PCM and the
//! managed output actor (`wlr-app`) (decision `audio/one-reopen-policy`).
//!
//! A reopen waits [`FIRST_DELAY`], doubling per reopen in a row up to
//! [`MAX_DELAY`]: 250, 500, 1000, 2000 ms. The first loss to an underrun
//! reopens at once: the consumer was late, the server is fine. A stream that
//! plays [`HEALTHY_RESET`] without interruption starts the count over.
use std::time::{Duration, Instant};

/// Delay before the first reopen of a stream lost to anything but an underrun.
pub const FIRST_DELAY: Duration = Duration::from_millis(250);
/// Longest delay between reopens; the owner keeps reopening at this pace.
pub const MAX_DELAY: Duration = Duration::from_secs(2);
/// Uninterrupted playing this long proves a reopened stream healthy.
pub const HEALTHY_RESET: Duration = Duration::from_secs(1);

/// Delay before the next reopen after `attempts` reopens in a row.
#[must_use]
pub fn delay(attempts: u32) -> Duration {
    FIRST_DELAY
        .saturating_mul(1 << attempts.min(3))
        .min(MAX_DELAY)
}

/// Delay before reopening a stream lost now after `attempts` reopens in a
/// row; `underrun` when it was lost to an underrun.
#[must_use]
pub fn retry_delay(underrun: bool, attempts: u32) -> Duration {
    if underrun && attempts == 0 {
        Duration::ZERO
    } else {
        delay(attempts)
    }
}

/// Reopen accounting of one stream owner.
#[derive(Debug, Clone, Default)]
pub struct ReopenBackoff {
    /// Reopens begun since the stream last played [`HEALTHY_RESET`].
    attempts: u32,
    /// Since when the current stream plays without interruption.
    playing_since: Option<Instant>,
}

impl ReopenBackoff {
    /// Reopens begun since the stream last played healthy.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Delay before reopening a stream lost now (see [`retry_delay`]).
    #[must_use]
    pub fn delay(&self, underrun: bool) -> Duration {
        retry_delay(underrun, self.attempts)
    }

    /// A reopen begins: the next loss waits longer.
    pub fn attempt(&mut self) {
        self.attempts = self.attempts.saturating_add(1);
        self.playing_since = None;
    }

    /// The stream stopped playing: the healthy run starts over.
    pub fn interrupted(&mut self) {
        self.playing_since = None;
    }

    /// One look at the stream at `now`. Returns `true` when it has played
    /// [`HEALTHY_RESET`] without interruption, which resets the count.
    pub fn observe_playing(&mut self, playing: bool, now: Instant) -> bool {
        if !playing {
            self.interrupted();
            return false;
        }
        let since = *self.playing_since.get_or_insert(now);
        let healthy = now.saturating_duration_since(since) >= HEALTHY_RESET;
        if healthy {
            self.attempts = 0;
        }
        healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn reopens_double_from_250_ms_to_2_s_and_continue() {
        assert_eq!(
            (0..6).map(delay).collect::<Vec<_>>(),
            [250, 500, 1000, 2000, 2000, 2000].map(ms)
        );
        assert_eq!(delay(u32::MAX), MAX_DELAY);
    }

    #[test]
    fn only_the_first_underrun_in_a_row_reopens_at_once() {
        assert_eq!(retry_delay(true, 0), Duration::ZERO);
        assert_eq!(retry_delay(false, 0), ms(250));
        assert_eq!(retry_delay(true, 1), ms(500));
        assert_eq!(retry_delay(false, 3), ms(2000));
    }

    #[test]
    fn one_uninterrupted_healthy_second_resets_the_count() {
        let now = Instant::now();
        let mut backoff = ReopenBackoff::default();
        for _ in 0..4 {
            backoff.attempt();
        }
        assert_eq!(backoff.delay(true), MAX_DELAY);
        assert!(!backoff.observe_playing(true, now));
        assert!(!backoff.observe_playing(false, now + ms(900)));
        assert!(!backoff.observe_playing(true, now + ms(1000)));
        assert!(!backoff.observe_playing(true, now + ms(1999)));
        assert_eq!(backoff.attempts(), 4);
        assert!(backoff.observe_playing(true, now + ms(2000)));
        assert_eq!(backoff.attempts(), 0);
        assert_eq!(backoff.delay(true), Duration::ZERO);
        // A reopen restarts the healthy run of the new stream.
        backoff.attempt();
        assert!(!backoff.observe_playing(true, now + ms(2500)));
        assert!(backoff.observe_playing(true, now + ms(3500)));
    }
}
