//! Host-independent audio boundary types; the application owns capture and playback.

use std::time::{Duration, Instant};

use crate::WebError;

/// Number of low-to-high frequency bands in each Wallpaper Engine audio channel.
pub const AUDIO_BANDS: usize = 64;
/// Maximum age accepted by this bridge, stricter than the host monitor's 500 ms policy.
pub const SPECTRUM_MAX_AGE: Duration = Duration::from_millis(250);
/// Maximum stereo PCM frames returned by one host poll (10 ms at 48 kHz).
pub const PCM_CHUNK_FRAMES: usize = 480;

/// Audio delivery state, independent of viewport resize generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioState {
    /// Fresh host spectrum may be delivered to the current renderer context.
    Running,
    /// Discard pending spectrum and deliver silence instead of replaying old samples.
    Paused,
}

/// One owned browser PCM chunk, with interleaved left/right samples at 48 kHz.
#[derive(Debug)]
pub struct OwnedPcm {
    /// Finite normalized samples in left/right order, at most 480 stereo frames.
    pub samples: Vec<f32>,
    /// Stream-relative sample-count timeline, starting at zero in each generation.
    /// CEF's Unix-epoch millisecond callback PTS is not the host playback clock.
    pub timestamp: Duration,
    /// Increasing sequence of the host-visible chunks within this session.
    pub sequence: u64,
    /// Changes when CEF starts a new audio stream; unrelated to viewport generation.
    pub generation: u64,
}

/// Integer sample-count conversion remains exact beyond the old4.45-day multiply limit.
pub(crate) fn pcm_timestamp(frames: u64) -> Duration {
    let nanos = u128::from(frames) * 1_000_000_000 / 48000;
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}
pub(crate) fn pcm_nanos(frames: u64) -> Result<u64, WebError> {
    u64::try_from(pcm_timestamp(frames).as_nanos())
        .map_err(|_| WebError::Limit("CEF PCM wire timestamp exceeds u64 nanoseconds"))
}

pub(crate) const SPECTRUM_CONTROL_BYTES: usize = 540;

// Bubblewrap does not create/configure a time-offset namespace. All descendants use
// the same kernel CLOCK_MONOTONIC, so queue delay cannot refresh a sample's deadline.
#[cfg(target_os = "linux")]
pub(crate) fn monotonic_nanos() -> u64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (time.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(time.tv_nsec as u64)
}

pub(crate) fn spectrum_control(
    samples: &[f32; 128],
    generation: u64,
    deadline: Duration,
    state: AudioState,
    available: bool,
) -> [u8; SPECTRUM_CONTROL_BYTES] {
    let mut data = [0; SPECTRUM_CONTROL_BYTES];
    data[..4].copy_from_slice(b"WLAS");
    data[4..8].copy_from_slice(&1u32.to_le_bytes());
    data[8..16].copy_from_slice(&generation.to_le_bytes());
    data[16..24].copy_from_slice(&(deadline.as_nanos() as u64).to_le_bytes());
    let flags = u32::from(state == AudioState::Running) | (u32::from(available) << 1);
    data[24..28].copy_from_slice(&flags.to_le_bytes());
    for (output, value) in data[28..].as_chunks_mut::<4>().0.iter_mut().zip(samples) {
        output.copy_from_slice(&value.to_le_bytes());
    }
    data
}

pub(crate) fn validated_spectrum(
    samples: &[f32; 128],
    captured_at: Instant,
    now: Instant,
) -> Result<Option<Duration>, WebError> {
    if samples
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        return Err(WebError::Browser(
            "spectrum must contain finite nonnegative levels".into(),
        ));
    }
    let age = now
        .checked_duration_since(captured_at)
        .ok_or(WebError::Limit("spectrum capture time is in the future"))?;
    Ok(SPECTRUM_MAX_AGE
        .checked_sub(age)
        .filter(|time| !time.is_zero()))
}

pub(crate) fn spectrum_deadline(
    samples: &[f32; 128],
    captured_at: Instant,
    kernel_anchor: u64,
    instant_anchor: Instant,
) -> Result<Option<u64>, WebError> {
    Ok(validated_spectrum(samples, captured_at, instant_anchor)?
        .map(|remaining| kernel_anchor.saturating_add(remaining.as_nanos() as u64)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pcm_sample_timeline_crosses_old_four_day_limit_without_saturation_or_wrap() {
        let old_limit = u64::MAX / 1_000_000_000;
        for frames in [old_limit - 1, old_limit, old_limit + 1, old_limit + 48000] {
            let expected = u128::from(frames) * 1_000_000_000 / 48000;
            assert_eq!(pcm_timestamp(frames).as_nanos(), expected);
            assert_eq!(
                u128::from(pcm_nanos(frames).expect("valid multi-day timestamp")),
                expected
            );
        }
        let last = (u128::from(u64::MAX) * 48000 / 1_000_000_000) as u64;
        assert!(pcm_nanos(last).is_ok());
        assert!(pcm_nanos(last + 1).is_err());
        assert_eq!(
            pcm_timestamp(u64::MAX).as_nanos(),
            u128::from(u64::MAX) * 1_000_000_000 / 48000
        );
    }
    #[test]
    fn spectrum_rejects_future_nonfinite_and_expired_samples() {
        let now = Instant::now();
        assert!(validated_spectrum(&[0.0; 128], now + Duration::from_millis(1), now).is_err());
        assert!(
            validated_spectrum(&[0.0; 128], now - SPECTRUM_MAX_AGE, now)
                .expect("expiry")
                .is_none()
        );
        let mut invalid = [0.0; 128];
        invalid[64] = f32::NAN;
        assert!(validated_spectrum(&invalid, now, now).is_err());
        invalid[64] = -1.0;
        assert!(validated_spectrum(&invalid, now, now).is_err());
        invalid[64] = 1.25; // Official WE levels may occasionally exceed one.
        assert!(
            validated_spectrum(&invalid, now, now)
                .expect("positive peak")
                .is_some()
        );
    }
    #[test]
    fn conservative_clock_anchors_do_not_freshen_240ms_old_samples_after_100ms_delay() {
        let first = Instant::now();
        let captured = first - Duration::from_millis(240);
        let kernel = 10_000_000_000;
        assert_eq!(
            spectrum_deadline(
                &[0.5; 128],
                captured,
                kernel,
                first + Duration::from_millis(100)
            )
            .expect("delayed Instant anchor"),
            None,
            "age340ms must remain expired"
        );
        let deadline = spectrum_deadline(&[0.5; 128], captured, kernel, first)
            .expect("remaining10ms")
            .expect("not yet expired");
        assert_eq!(deadline, kernel + 10_000_000);
        assert!(
            deadline < kernel + 100_000_000,
            "later preparation/clock reads cannot add100ms freshness"
        );
    }
}
