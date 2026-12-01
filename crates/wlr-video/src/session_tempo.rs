//! Playback rate of a Video with sound.
//!
//! [`crate::VideoAudioSession`] assembles PCM by its media cursor; this adapter
//! stretches it with [`wlr_audio::tempo::Stretcher`] (pitch kept) before it is
//! submitted, and keeps the piecewise map from output frames (the PTS the
//! stream reports as played) back to media frames. Everything above it —
//! decoders, loop cycles, the standby of the next cycle — stays in media
//! frames; the picture follows the audible media position as before.
//!
//! At 1x and before any other rate the adapter is not engaged and the session
//! submits exactly what it did without it.

use wlr_audio::tempo::{RATE_ONE, Segment, Stretcher, media_frames};

/// Interleaved stereo, as the session assembles it.
const CHANNELS: usize = 2;

#[derive(Debug)]
pub(crate) struct SessionTempo {
    stretcher: Stretcher,
    /// Output and media frame of the last reset: the stretcher counts from it.
    origin: (u64, u64),
    /// Output frames accepted by the stream since the reset.
    submitted: u64,
    /// Stretched PCM not yet accepted (the stream was full).
    staged: Vec<f32>,
    /// Output -> media map; the first segment starts at `origin`.
    segments: Vec<Segment>,
    /// Requested rate in hundredths.
    rate: u16,
    /// Once a rate other than 1x was requested, output frames are no longer
    /// media frames until a reset at 1x.
    engaged: bool,
}

impl Default for SessionTempo {
    fn default() -> Self {
        Self {
            stretcher: Stretcher::new(CHANNELS),
            origin: (0, 0),
            submitted: 0,
            staged: Vec::new(),
            segments: vec![Segment {
                output: 0,
                media: 0,
                rate: RATE_ONE,
            }],
            rate: RATE_ONE,
            engaged: false,
        }
    }
}

impl SessionTempo {
    /// Requested rate in hundredths.
    pub(crate) fn rate(&self) -> u16 {
        self.rate
    }

    /// Plays at `rate` hundredths from the next stretched hop on; `cursor` is
    /// the next media frame the session submits. The first rate other than
    /// 1x engages the adapter there: output so far was media frames, so the
    /// map keeps that identity before `cursor`.
    ///
    /// # Panics
    /// `rate` outside `MIN_RATE..=MAX_RATE` (the caller validates).
    pub(crate) fn set_rate(&mut self, rate: u16, cursor: u64) {
        if !self.engaged && rate != RATE_ONE {
            self.stretcher.reset();
            self.origin = (cursor, cursor);
            self.submitted = 0;
            self.staged.clear();
            self.segments = vec![
                Segment {
                    output: 0,
                    media: 0,
                    rate: RATE_ONE,
                },
                Segment {
                    output: cursor,
                    media: cursor,
                    rate,
                },
            ];
            self.engaged = true;
        }
        self.stretcher.set_rate(rate);
        self.rate = rate;
    }

    /// Whether submissions go through the stretcher and the map.
    pub(crate) fn engaged(&self) -> bool {
        self.engaged
    }

    /// A new stream position (activation, seek, recovery): media frame
    /// `media` is also output frame `media`, so a reset at 1x makes the
    /// session's PTS media frames again. Held and staged audio is dropped.
    pub(crate) fn reset(&mut self, media: u64) {
        self.stretcher.reset();
        self.origin = (media, media);
        self.submitted = 0;
        self.staged.clear();
        self.segments = vec![Segment {
            output: media,
            media,
            rate: self.rate,
        }];
        self.engaged = self.rate != RATE_ONE;
    }

    /// Whether stretched audio waits for room in the stream.
    pub(crate) fn has_staged(&self) -> bool {
        !self.staged.is_empty()
    }

    /// Stretches `media` (interleaved stereo, the next media frames) into the
    /// staged output and records where a rate change took effect.
    pub(crate) fn stretch(&mut self, media: &[f32]) {
        self.stretcher.process(media, &mut self.staged);
        if let Some(switch) = self.stretcher.rate_switch() {
            let segment = Segment {
                output: self.origin.0 + switch.output_frame,
                media: self.origin.1 + switch.input_frame,
                rate: switch.rate,
            };
            if self.segments.last() != Some(&segment) {
                self.segments.retain(|old| old.output < segment.output);
                self.segments.push(segment);
            }
        }
    }

    /// The first at most `frames` staged output frames and the output frame
    /// (PTS) they start at: pieces no larger than the 1x path submits, so a
    /// nearly full stream still takes them.
    pub(crate) fn staged(&self, frames: usize) -> (&[f32], u64) {
        let end = self.staged.len().min(frames * CHANNELS);
        (&self.staged[..end], self.origin.0 + self.submitted)
    }

    /// The stream accepted the first `samples` staged samples.
    pub(crate) fn accepted(&mut self, samples: usize) {
        self.submitted += (samples / CHANNELS) as u64;
        self.staged.drain(..samples);
    }

    /// Media frame heard at output frame `output`.
    pub(crate) fn media_at(&self, output: u64) -> u64 {
        let segment = self
            .segments
            .iter()
            .rev()
            .find(|segment| segment.output <= output)
            .or_else(|| self.segments.first())
            .copied()
            .expect("the map always holds a segment");
        segment.media + media_frames(output.saturating_sub(segment.output), segment.rate)
    }

    /// Drops segments that ended before output frame `output` (heard).
    pub(crate) fn forget_before(&mut self, output: u64) {
        let keep_from = self
            .segments
            .iter()
            .rposition(|segment| segment.output <= output)
            .unwrap_or(0);
        self.segments.drain(..keep_from);
    }

    /// Media time that passes in `wall` time at the requested rate (the
    /// video-only fallback clock).
    pub(crate) fn media_span(&self, wall: std::time::Duration) -> std::time::Duration {
        let nanos = wall.as_nanos() * u128::from(self.rate) / u128::from(RATE_ONE);
        std::time::Duration::new(
            u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX),
            (nanos % 1_000_000_000) as u32,
        )
    }
}
