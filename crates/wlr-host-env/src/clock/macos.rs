//! `CLOCK_MONOTONIC`: on macOS it keeps counting while the system sleeps
//! (unlike `CLOCK_UPTIME_RAW`, which `Instant` uses) [not verified on a Mac].

use std::time::Duration;

use rustix::time::{ClockId, clock_gettime};

pub(super) fn now() -> Duration {
    let time = clock_gettime(ClockId::Monotonic);
    // In range by the clock's contract; out of range reads as the origin.
    Duration::new(
        u64::try_from(time.tv_sec).unwrap_or(0),
        u32::try_from(time.tv_nsec).unwrap_or(0),
    )
}
