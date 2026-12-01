//! The one conversion between [`SAMPLE_RATE`] frame counts and time.
//!
//! Both directions round down. Time of any `u64` frame count fits a
//! [`Duration`]; the frames of a long `Duration` may not fit `u64`, so that
//! direction is either checked or saturating, never truncated by `as`.
use std::time::Duration;

use crate::SAMPLE_RATE;

const RATE: u64 = SAMPLE_RATE as u64;
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Time of `frames` frames, rounded down to the nanosecond; exact for every `u64`.
#[must_use]
pub fn frame_time(frames: u64) -> Duration {
    let nanos = (frames % RATE) * NANOS_PER_SEC / RATE;
    Duration::new(
        frames / RATE,
        u32::try_from(nanos).expect("a sub-second remainder is below 10^9 ns"),
    )
}

/// Whole frames in `time`, rounded down; `None` when they exceed `u64`.
#[must_use]
pub fn checked_frames(time: Duration) -> Option<u64> {
    // `Duration::MAX` has fewer than 2^65 ns; times 48 000 stays far below 2^128.
    u64::try_from(time.as_nanos() * u128::from(RATE) / u128::from(NANOS_PER_SEC)).ok()
}

/// Whole frames in `time`, rounded down, saturating at `u64::MAX`.
#[must_use]
pub fn saturating_frames(time: Duration) -> u64 {
    checked_frames(time).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_time_is_exact_over_the_whole_u64_range() {
        assert_eq!(frame_time(0), Duration::ZERO);
        assert_eq!(frame_time(1), Duration::from_nanos(20_833));
        assert_eq!(frame_time(48_001), Duration::new(1, 20_833));
        // u64::MAX frames are about 3.8e14 s: more nanoseconds than u64 holds.
        let last = frame_time(u64::MAX);
        assert_eq!(last.as_secs(), u64::MAX / RATE);
        assert_eq!(
            last.as_nanos(),
            u128::from(u64::MAX) * u128::from(NANOS_PER_SEC) / u128::from(RATE)
        );
    }

    #[test]
    fn frames_of_a_time_round_down_and_never_wrap() {
        assert_eq!(checked_frames(Duration::from_nanos(20_833)), Some(0));
        assert_eq!(checked_frames(Duration::from_nanos(20_834)), Some(1));
        assert_eq!(checked_frames(Duration::from_secs(1)), Some(48_000));
        assert_eq!(
            checked_frames(Duration::from_secs(604_800 * 100)),
            Some(604_800 * 100 * RATE)
        );
        assert_eq!(checked_frames(Duration::MAX), None);
        assert_eq!(saturating_frames(Duration::MAX), u64::MAX);
        // A frame is 62 500 / 3 ns: whole-nanosecond times are exact for
        // multiples of three frames and one frame short otherwise.
        for frames in [0, 3, 480, 48_000, 3 << 40, u64::MAX] {
            assert_eq!(checked_frames(frame_time(frames)), Some(frames));
        }
        for frames in [1, 479, 48_001] {
            assert_eq!(checked_frames(frame_time(frames)), Some(frames - 1));
        }
    }
}
