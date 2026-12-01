//! A clock that keeps counting while the machine sleeps, for durations a
//! person lives through (how long an idle or lock pause lasted, decision
//! `platform/suspend-inclusive-clock`). [`std::time::Instant`] stops during
//! suspend on Linux (`CLOCK_MONOTONIC`) and macOS (`CLOCK_UPTIME_RAW`), so a
//! pause with a sleep inside would read as the awake part alone.
//!
//! Per OS:
//! - Linux: `CLOCK_BOOTTIME`.
//! - macOS: `CLOCK_MONOTONIC`, which clock_gettime(3) documents as continuing
//!   to increment while the system is asleep [not verified on a Mac].
//! - Elsewhere: [`std::time::Instant`] from the first reading; whether it
//!   counts sleep is the platform's (not promised). Never an error: a duration
//!   that misses a sleep is a worse journal line, not a wrong decision.
//!
//! Not for deadlines the event loop waits on: those stay on `Instant`.

use std::time::Duration;

#[cfg(target_os = "linux")]
#[path = "clock/linux.rs"]
mod imp;
#[cfg(target_os = "macos")]
#[path = "clock/macos.rs"]
mod imp;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[path = "clock/fallback.rs"]
mod imp;

/// One reading of the suspend-inclusive clock: time since its arbitrary origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BootInstant(Duration);

impl BootInstant {
    /// The clock now.
    #[must_use]
    pub fn now() -> Self {
        Self(imp::now())
    }

    /// A reading `offset` after the clock's origin: fixed points for tests
    /// and fakes, never a real time.
    #[must_use]
    pub const fn from_offset(offset: Duration) -> Self {
        Self(offset)
    }

    /// Time from `earlier` to `self`; zero when `earlier` is later.
    #[must_use]
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    /// `self` moved forward by `duration`, `None` on overflow.
    #[must_use]
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_clock_never_runs_backwards_and_saturates() {
        let first = BootInstant::now();
        let second = BootInstant::now();
        assert!(second >= first);
        assert_eq!(first.saturating_duration_since(second), Duration::ZERO);
        let later = first.checked_add(Duration::from_secs(3)).unwrap();
        assert_eq!(
            later.saturating_duration_since(first),
            Duration::from_secs(3)
        );
    }

    /// On Linux the reading is `CLOCK_BOOTTIME`, which is never behind
    /// `CLOCK_MONOTONIC` (the latter misses suspended time).
    #[cfg(target_os = "linux")]
    #[test]
    fn boot_clock_on_linux_is_boottime_not_monotonic() {
        let monotonic = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let boot = BootInstant::now();
        let monotonic = Duration::new(
            u64::try_from(monotonic.tv_sec).unwrap(),
            u32::try_from(monotonic.tv_nsec).unwrap(),
        );
        assert!(boot >= BootInstant::from_offset(monotonic));
    }
}
