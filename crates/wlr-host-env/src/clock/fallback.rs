//! No known suspend-inclusive clock: `Instant` since the first reading.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub(super) fn now() -> Duration {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed()
}
