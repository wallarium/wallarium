//! Selects sequential or parallel execution from measured frame cost.

use std::time::Duration;

/// Weight of the newest frame's cost in the exponential moving average.
const EMA_ALPHA: f64 = 1.0 / 8.0;
/// Start using the pool when the average exceeds half the frame period.
const ENTER_FRACTION: f64 = 0.5;
/// A single frame this close to missing the period can start the pool early.
const LATE_FRACTION: f64 = 0.9;
/// Leave headroom below the entry threshold before returning to one thread.
const EXIT_FRACTION: f64 = 0.35;
/// Minimum frames in parallel mode before a return to sequential is allowed.
const MIN_PARALLEL_FRAMES: u32 = 120;

#[derive(Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Sequential,
    Parallel,
}

/// Keeps a moving average of frame costs and applies hysteresis to pool use.
#[derive(Debug, Default)]
pub struct FrameBudget {
    mode: Mode,
    ema_nanos: Option<f64>,
    frames_since_switch: u32,
}

impl FrameBudget {
    /// Returns whether the pool is allowed for the current frame.
    ///
    /// With no frame budget, the pool is always allowed.
    pub fn pool_allowed(&self, budget: Option<Duration>) -> bool {
        budget.is_none() || self.mode == Mode::Parallel
    }

    /// Uses this frame's sequential-equivalent cost to select the next mode.
    ///
    /// With no frame budget, returns `true` and leaves the controller state intact.
    pub fn observe(&mut self, cost: Duration, budget: Option<Duration>) -> bool {
        let Some(budget) = budget else {
            return true;
        };
        let cost = cost.as_nanos() as f64;
        let budget_nanos = budget.as_nanos() as f64;
        let ema = self
            .ema_nanos
            .map_or(cost, |ema| ema + EMA_ALPHA * (cost - ema));
        self.ema_nanos = Some(ema);
        self.frames_since_switch = self.frames_since_switch.saturating_add(1);

        let next = match self.mode {
            Mode::Sequential
                if ema > ENTER_FRACTION * budget_nanos || cost > LATE_FRACTION * budget_nanos =>
            {
                Mode::Parallel
            }
            Mode::Parallel
                if ema < EXIT_FRACTION * budget_nanos
                    && self.frames_since_switch >= MIN_PARALLEL_FRAMES =>
            {
                Mode::Sequential
            }
            _ => return self.pool_allowed(Some(budget)),
        };
        self.mode = next;
        self.frames_since_switch = 0;
        self.pool_allowed(Some(budget))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: Option<Duration> = Some(Duration::from_millis(100));

    #[test]
    fn no_budget_always_allows_the_pool() {
        let mut mode = FrameBudget::default();
        for cost in [Duration::ZERO, Duration::from_millis(60), Duration::MAX] {
            assert!(mode.observe(cost, None));
        }
    }

    #[test]
    fn steady_cost_below_half_the_budget_stays_sequential() {
        let mut mode = FrameBudget::default();
        for _ in 0..240 {
            assert!(!mode.observe(Duration::from_millis(49), BUDGET));
        }
    }

    #[test]
    fn switches_on_the_frame_when_the_ema_crosses_half_the_budget() {
        let mut mode = FrameBudget::default();
        assert!(!mode.observe(Duration::from_millis(20), BUDGET));
        // From the seed at index 0, EMA(n) = 70 - 50 * (7/8)^n ms.
        for frame in 1..=8 {
            assert_eq!(
                mode.observe(Duration::from_millis(70), BUDGET),
                frame >= 7,
                "frame {frame}"
            );
        }
    }

    #[test]
    fn one_late_frame_switches_before_the_ema_crosses() {
        let mut mode = FrameBudget::default();
        assert!(!mode.observe(Duration::from_millis(20), BUDGET));
        assert!(mode.observe(Duration::from_millis(91), BUDGET));
    }

    #[test]
    fn costs_between_thresholds_keep_parallel_mode() {
        let mut mode = FrameBudget::default();
        assert!(mode.observe(Duration::from_millis(60), BUDGET));
        for cost in [40, 45].into_iter().cycle().take(240) {
            assert!(mode.observe(Duration::from_millis(cost), BUDGET));
        }
    }

    #[test]
    fn low_cost_switches_only_after_120_frames() {
        let mut mode = FrameBudget::default();
        assert!(mode.observe(Duration::from_millis(60), BUDGET));
        let low = Duration::from_millis(10);
        for frame in 1..120 {
            assert!(mode.observe(low, BUDGET), "frame {frame}");
        }
        assert!(!mode.observe(low, BUDGET));
    }

    #[test]
    fn longer_frame_period_allows_sequential_mode_after_dwell() {
        let mut mode = FrameBudget::default();
        let cost = Duration::from_millis(6);
        assert!(mode.observe(cost, Some(Duration::from_micros(8_330))));
        let slower = Some(Duration::from_micros(33_300));
        for frame in 1..120 {
            assert!(mode.observe(cost, slower), "frame {frame}");
        }
        assert!(!mode.observe(cost, slower));
    }
}
