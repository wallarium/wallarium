//! Playback rate of the managed output.
//!
//! The actor stretches the mixed PCM after the reserve and maps output frames
//! to media frames with a [`Timeline`]; everything above the stretcher
//! (decoders, reserve, mixer) stays in media frames. Rates are integer
//! hundredths, [`wlr_audio::tempo::MIN_RATE`]..=[`wlr_audio::tempo::MAX_RATE`].
use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};

use anyhow::{Result, ensure};
use wlr_audio::tempo::{MAX_RATE, MIN_RATE, RATE_ONE, Timeline, media_frames};

/// A rate the actor accepts: inside the contract range.
pub(super) fn validate(rate: u16) -> Result<u16> {
    ensure!(
        (MIN_RATE..=MAX_RATE).contains(&rate),
        "playback rate {rate} outside {MIN_RATE}..={MAX_RATE} hundredths"
    );
    Ok(rate)
}

/// The actor's target rate for its producer workers: only wall-clock
/// budgets in media frames read it (the next loop cycle's decoder lead,
/// decision `audio/loop-boundary-last-block-swap`); it never changes PCM.
#[derive(Clone, Debug)]
pub(super) struct RateHint(Arc<AtomicU16>);

impl RateHint {
    pub(super) fn new(rate: u16) -> Self {
        Self(Arc::new(AtomicU16::new(rate)))
    }
    pub(super) fn get(&self) -> u16 {
        // A lone advisory value: no other memory is published with it.
        self.0.load(Ordering::Relaxed)
    }
    pub(super) fn set(&self, rate: u16) {
        self.0.store(rate, Ordering::Relaxed);
    }
}

impl Default for RateHint {
    fn default() -> Self {
        Self::new(RATE_ONE)
    }
}

/// `nanos` of wall-clock time as media time at `rate` hundredths.
pub(super) fn scale_nanos(nanos: u64, rate: u16) -> Result<u64> {
    Ok(u64::try_from(
        u128::from(nanos) * u128::from(rate) / u128::from(RATE_ONE),
    )?)
}

/// The first output frame at which `timeline` reaches media frame `media`
/// (seek after a restart, decision `audio/stall-degradation-wallclock`). Media before the map's start maps
/// to its first output frame.
pub(super) fn output_at(timeline: &Timeline, media: u64) -> Result<u64> {
    let segments = timeline.segments();
    let segment = segments
        .iter()
        .rev()
        .find(|segment| segment.media <= media)
        .or_else(|| segments.first())
        .copied()
        .expect("a timeline always holds a segment");
    let offset = media.saturating_sub(segment.media);
    // Smallest k with floor(k * rate / 100) >= offset.
    let output = u128::from(offset) * u128::from(RATE_ONE);
    let output = output.div_ceil(u128::from(segment.rate));
    let output = segment
        .output
        .checked_add(u64::try_from(output)?)
        .ok_or_else(|| anyhow::anyhow!("output frame of media {media} overflows"))?;
    debug_assert!(timeline.media_at(output) >= media);
    Ok(output)
}

/// The output→media map published with a clock observation (`ipc`): media
/// frame and slope at the observed frame, and a pending change of slope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mapping {
    /// Media frame at the observation's `frame`.
    pub media: u64,
    /// Slope at `frame`, in hundredths.
    pub rate: u16,
    /// The one change still ahead of the audible frame, if any.
    pub next: Option<Change>,
}

/// A change of slope at output frame `frame`, continuous at media `media`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub frame: u64,
    pub media: u64,
    pub rate: u16,
}

impl Mapping {
    /// Media frame at output frame `frame`, counted from the observed
    /// `from` (the frame `self.media` belongs to). Never ahead of the actor's
    /// exact [`Timeline::media_at`]: each floor only drops a fraction.
    pub(crate) fn media_at(self, from: u64, frame: u64) -> u64 {
        match self.next {
            Some(next) if frame >= next.frame => {
                next.media + media_frames(frame - next.frame, next.rate)
            }
            _ => self.media + media_frames(frame.saturating_sub(from), self.rate),
        }
    }

    pub(crate) fn validate(self, frame: u64) -> Result<Self> {
        validate(self.rate)?;
        if let Some(next) = self.next {
            validate(next.rate)?;
            ensure!(
                next.frame > frame && next.media >= self.media,
                "clock rate change behind its observation"
            );
        }
        Ok(self)
    }
}
