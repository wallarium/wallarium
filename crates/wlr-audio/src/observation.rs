//! Age of cross-thread timing evidence.
use std::time::{Duration, Instant};

/// Age of an observation stamped at `at`, as seen by a reader at `now`, saturated at zero.
///
/// A reader usually samples `now` before it loads the latest published observation,
/// while the producer thread may stamp and publish a newer one in between. Such an
/// observation is newer than `now`: it is the freshest possible evidence (age zero),
/// not a missing, stale or invalid one. Callers that must reject future timestamps
/// as a broken invariant compare the instants explicitly instead.
pub fn observation_age(now: Instant, at: Instant) -> Duration {
    now.saturating_duration_since(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn past_observation_age_is_elapsed_time() {
        let now = Instant::now();
        assert_eq!(
            observation_age(now, now - Duration::from_millis(7)),
            Duration::from_millis(7)
        );
        assert_eq!(observation_age(now, now), Duration::ZERO);
    }

    #[test]
    fn observation_newer_than_reader_is_age_zero() {
        let now = Instant::now();
        assert_eq!(
            observation_age(now, now + Duration::from_millis(1)),
            Duration::ZERO
        );
    }
}
