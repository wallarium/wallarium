//! Fixed-window operation budgets independent of retained session memory.

use std::time::{Duration, Instant};

use crate::WebError;

/// Counts accepted units in windows anchored by the first charge in each window.
#[derive(Debug)]
pub(crate) struct FixedWindow {
    max_units: u64,
    window: Duration,
    started_at: Option<Instant>,
    last_observed: Option<Instant>,
    used_units: u64,
}

impl FixedWindow {
    pub(crate) fn new(max_units: u64, window: Duration) -> Self {
        Self {
            max_units,
            window,
            started_at: None,
            last_observed: None,
            used_units: 0,
        }
    }

    /// Charges accepted units; rejected attempts still advance the observed clock.
    ///
    /// # Errors
    /// Rejects zero-length windows, backward time, overflow and excess units.
    pub(crate) fn charge(&mut self, now: Instant, units: u64) -> Result<(), WebError> {
        if self.window.is_zero() {
            return Err(WebError::Limit("CEF rate window must be nonzero"));
        }
        if self
            .last_observed
            .is_some_and(|last| now.checked_duration_since(last).is_none())
        {
            return Err(WebError::Limit("CEF rate clock moved backward"));
        }
        self.last_observed = Some(now);

        match self.started_at {
            Some(start) if now.duration_since(start) < self.window => {}
            _ => {
                self.started_at = Some(now);
                self.used_units = 0;
            }
        }

        let used_units = self
            .used_units
            .checked_add(units)
            .filter(|total| *total <= self.max_units)
            .ok_or(WebError::Limit("CEF rate budget exceeded"))?;
        self.used_units = used_units;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_limit_and_window_boundary() {
        let start = Instant::now();
        let mut budget = FixedWindow::new(3, Duration::from_secs(10));
        assert!(budget.charge(start, 2).is_ok());
        assert!(budget.charge(start + Duration::from_secs(9), 1).is_ok());
        assert!(matches!(
            budget.charge(start + Duration::from_secs(9), 1),
            Err(WebError::Limit(_))
        ));
        assert!(budget.charge(start + Duration::from_secs(10), 3).is_ok());
        assert!(matches!(
            budget.charge(start + Duration::from_secs(10), 1),
            Err(WebError::Limit(_))
        ));
    }

    #[test]
    fn rejected_charge_does_not_consume_remaining_units() {
        let start = Instant::now();
        let mut budget = FixedWindow::new(5, Duration::from_secs(10));
        assert!(budget.charge(start, 2).is_ok());
        assert!(matches!(
            budget.charge(start + Duration::from_secs(1), 4),
            Err(WebError::Limit(_))
        ));
        assert!(budget.charge(start + Duration::from_secs(2), 3).is_ok());
        assert!(matches!(
            budget.charge(start + Duration::from_secs(2), 1),
            Err(WebError::Limit(_))
        ));
    }

    #[test]
    fn overflow_is_rejected_without_wrapping_or_consuming() {
        let start = Instant::now();
        let mut budget = FixedWindow::new(u64::MAX, Duration::from_secs(10));
        assert!(budget.charge(start, u64::MAX).is_ok());
        assert!(matches!(budget.charge(start, 1), Err(WebError::Limit(_))));
        assert!(budget.charge(start, 0).is_ok());
        assert!(
            budget
                .charge(start + Duration::from_secs(10), u64::MAX)
                .is_ok()
        );
    }

    #[test]
    fn backward_time_within_a_window_is_rejected() {
        let start = Instant::now();
        let later = start + Duration::from_secs(1);
        let mut budget = FixedWindow::new(5, Duration::from_secs(10));
        assert!(budget.charge(start, 2).is_ok());
        assert!(budget.charge(later, 1).is_ok());
        assert!(matches!(budget.charge(start, 0), Err(WebError::Limit(_))));
        assert!(budget.charge(later, 2).is_ok());
    }

    #[test]
    fn rejected_attempt_still_prevents_backward_time() {
        let start = Instant::now();
        let later = start + Duration::from_secs(2);
        let mut budget = FixedWindow::new(2, Duration::from_secs(10));
        assert!(budget.charge(start, 1).is_ok());
        assert!(matches!(budget.charge(later, 2), Err(WebError::Limit(_))));
        assert!(matches!(
            budget.charge(start + Duration::from_secs(1), 0),
            Err(WebError::Limit(_))
        ));
        assert!(budget.charge(later, 1).is_ok());
    }

    #[test]
    fn zero_length_window_is_rejected() {
        let mut budget = FixedWindow::new(1, Duration::ZERO);
        assert!(matches!(
            budget.charge(Instant::now(), 0),
            Err(WebError::Limit(_))
        ));
    }
}
