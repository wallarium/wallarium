//! `CLOCK_BOOTTIME`: `CLOCK_MONOTONIC` plus the time spent suspended.

use std::time::Duration;

use rustix::time::{ClockId, clock_gettime};

pub(super) fn now() -> Duration {
    duration(clock_gettime(ClockId::Boottime))
}

fn duration(time: rustix::time::Timespec) -> Duration {
    // The kernel keeps both fields in range for this clock; a value out of
    // range would be a kernel bug, read as the origin rather than a panic.
    Duration::new(
        u64::try_from(time.tv_sec).unwrap_or(0),
        u32::try_from(time.tv_nsec).unwrap_or(0),
    )
}
