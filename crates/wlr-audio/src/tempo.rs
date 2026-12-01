//! Playback-rate tempo change that keeps pitch.
//!
//! [`Stretcher`] is WSOLA (waveform-similarity overlap-add): every synthesis hop
//! of [`HOP`] output frames overlap-adds one Hann-windowed grain of [`WINDOW`]
//! input frames. The grain is taken near the nominal analysis position, shifted
//! by up to ±[`SEEK`] frames to the place whose mono sum best continues the
//! previous grain. The nominal positions follow the integer rate exactly, so the
//! audio stays on the [`Timeline`] that [`media_frames`] defines; the search
//! shift is a local, bounded deviation that the clock does not see.
//!
//! Rates are integer hundredths: 100 is 1×, the valid range is
//! [`MIN_RATE`]..=[`MAX_RATE`]. Integer arithmetic keeps the clock exact over
//! hours of playback.

use crate::SAMPLE_RATE;

/// Rate 1×, in hundredths.
pub const RATE_ONE: u16 = 100;
/// Slowest rate, in hundredths (0.25×).
pub const MIN_RATE: u16 = 25;
/// Fastest rate, in hundredths (4×).
pub const MAX_RATE: u16 = 400;

/// Synthesis hop `Hs`: output frames emitted per WSOLA step.
const HOP: usize = 512;
/// Grain length (periodic Hann). `WINDOW = 2 · HOP`, so neighbouring windows sum to one.
const WINDOW: usize = 2 * HOP;
/// Largest shift of a grain from its nominal analysis position, in frames.
const SEEK: usize = 256;
/// Lag and sample stride of the coarse similarity search.
const COARSE_STEP: usize = 4;
/// Frames compared by the similarity search: the overlap of two neighbouring grains.
const OVERLAP: usize = WINDOW - HOP;
/// Linear crossfade from the stretched stream back to pass-through: 8 ms, the
/// same 384-frame ramp as the mixer (decision `audio/isoundlayer-command-rules`).
const CROSSFADE: usize = SAMPLE_RATE as usize * 8 / 1_000;
/// Input frames a hop needs past its nominal position: the farthest grain end.
const LOOKAHEAD: usize = SEEK + WINDOW;
/// Input frames reserved up front so steady-state processing does not grow buffers
/// (lookahead, one 4× analysis hop, and a generous producer block).
const RESERVED_FRAMES: usize = LOOKAHEAD + HOP * MAX_RATE as usize / RATE_ONE as usize + 8_192;

/// Media frames consumed for `output_frames` at `rate` hundredths, rounded down.
#[must_use]
pub fn media_frames(output_frames: u64, rate: u16) -> u64 {
    // u128: output frame counts over days times 400 stay far below 2^64, but
    // the product is not guaranteed to; the quotient always fits.
    let media = u128::from(output_frames) * u128::from(rate) / u128::from(RATE_ONE);
    u64::try_from(media).expect("media frames of a u64 output span at <= 4x fit u64 / 25 * 400")
}

/// Whether audio passes through or goes through WSOLA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Bypass,
    Stretch,
}

/// Pitch-preserving time stretcher over interleaved `f32` PCM.
///
/// At [`RATE_ONE`] the output is bit-identical to the input with no added
/// latency. Each [`Stretcher::process`] call consumes all of `input` and
/// appends what is ready to `output`; [`Stretcher::flush`] drains the tail
/// at end of stream.
///
/// # Output and clock
/// While stretching, output comes in whole hops of 512 frames. After `k` hops at
/// rate `p` the stream has advanced exactly `⌊k · 512 · p / 100⌋` media frames,
/// i.e. [`media_frames`] of the output: a rate change takes effect at the next
/// hop, which is the output frame [`Stretcher::produced_frames`] at the moment
/// the next call starts.
///
/// # Latency
/// Stretching holds input until the farthest grain the next hop might pick has
/// arrived: up to `SEEK + WINDOW` = 1280 input frames (26.7 ms at 48 kHz)
/// past the media position of the next output frame. [`Stretcher::latency_frames`]
/// reports the current amount. Pass-through holds nothing.
///
/// # Rate changes
/// - `p → q`, both stretching: the next hop advances at `q`; grains keep overlapping.
/// - `1 → p`: the first grain starts exactly at the pass-through position with unit
///   gain over its first hop, so the join is sample-continuous; output pauses until
///   the lookahead has arrived.
/// - `p → 1`: the held input from the next media position is released at once,
///   crossfaded over 8 ms from the natural continuation of the last grain.
///
/// [`Stretcher::rate_switch`] names the exact point of the last change: the
/// output frame where the new slope starts and the media frame it starts from.
/// For `p → 1` that is the first frame of the crossfade.
#[derive(Debug)]
pub struct Stretcher {
    channels: usize,
    rate: u16,
    consumed: u64,
    produced: u64,
    mode: Mode,
    /// Incoming input frames to drop: media the stretched stream skipped past at `p → 1`.
    skip: u64,
    /// Held interleaved input; its first frame is media frame `base`.
    input: Vec<f32>,
    /// Mono sum of `input`, frame by frame: the similarity search signal.
    mono: Vec<f32>,
    base: u64,
    /// Nominal analysis position of the next hop (media frame).
    analysis: u64,
    /// Fraction of a media frame carried between hops, in hundredths.
    carry: u64,
    /// Rate of the hop that set `carry`; a different rate restarts the carry.
    hop_rate: u16,
    /// Start of the previous grain; `None` before the first hop.
    previous: Option<u64>,
    /// Overlap-add accumulator, `WINDOW` interleaved frames.
    overlap: Vec<f32>,
    window: Box<[f32]>,
    /// Natural continuation of the last grain, faded out at `p → 1`.
    fade: Vec<f32>,
    /// Frames of `fade` still to mix into pass-through output.
    fade_left: usize,
    /// Rate the output is being made at; differs from `rate` while a change waits.
    effective: u16,
    /// Where the last applied rate change took effect.
    switch: Option<RateSwitch>,
}

/// Where a rate change took effect: from output frame `output_frame` on, media
/// advances `rate` hundredths per output frame from media frame `input_frame`.
///
/// Both frames count from creation or the last [`Stretcher::reset`], like
/// [`Stretcher::produced_frames`] and [`Stretcher::consumed_frames`]; the pair
/// is the `Timeline` segment `(output_frame, media origin + input_frame, rate)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateSwitch {
    /// First output frame made at the new rate.
    pub output_frame: u64,
    /// Input (media) frame the stream is at on `output_frame`.
    pub input_frame: u64,
    /// The new rate in hundredths.
    pub rate: u16,
}

impl Stretcher {
    /// A stretcher for `channels` interleaved channels at 1×.
    ///
    /// # Panics
    /// If `channels` is zero.
    #[must_use]
    pub fn new(channels: usize) -> Self {
        assert!(channels > 0, "a stretcher needs at least one channel");
        let window = (0..WINDOW)
            .map(|i| {
                let phase = std::f64::consts::TAU * i as f64 / WINDOW as f64;
                (0.5 - 0.5 * phase.cos()) as f32
            })
            .collect();
        Self {
            channels,
            rate: RATE_ONE,
            consumed: 0,
            produced: 0,
            mode: Mode::Bypass,
            skip: 0,
            input: Vec::with_capacity(RESERVED_FRAMES * channels),
            mono: Vec::with_capacity(RESERVED_FRAMES),
            base: 0,
            analysis: 0,
            carry: 0,
            hop_rate: RATE_ONE,
            previous: None,
            overlap: vec![0.0; WINDOW * channels],
            window,
            fade: vec![0.0; CROSSFADE * channels],
            fade_left: 0,
            effective: RATE_ONE,
            switch: None,
        }
    }

    /// Sets the rate from the next hop on. Rates outside
    /// [`MIN_RATE`]..=[`MAX_RATE`] are a caller bug.
    ///
    /// # Panics
    /// If `rate` is out of range.
    pub fn set_rate(&mut self, rate: u16) {
        assert!(
            (MIN_RATE..=MAX_RATE).contains(&rate),
            "playback rate {rate} outside {MIN_RATE}..={MAX_RATE} hundredths"
        );
        self.rate = rate;
        self.switch = None;
    }

    /// The point where the last rate change took effect, once known.
    ///
    /// A change set by [`Stretcher::set_rate`] is applied at the start of the
    /// next [`Stretcher::process`] or [`Stretcher::flush`], at the hop boundary
    /// [`Stretcher::produced_frames`] stands on then; from that call on this
    /// returns it, even if the call produced no output yet (`1 → p` lookahead).
    /// Cleared by the next [`Stretcher::set_rate`] and by [`Stretcher::reset`];
    /// `None` when the set rate equals the one in effect.
    #[must_use]
    pub fn rate_switch(&self) -> Option<RateSwitch> {
        self.switch
    }

    /// Current rate in hundredths.
    #[must_use]
    pub fn rate(&self) -> u16 {
        self.rate
    }

    /// Channel count.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Consumes all of `input` (whole frames) and appends ready output frames.
    ///
    /// # Panics
    /// If `input` is not a whole number of frames.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        assert!(
            input.len().is_multiple_of(self.channels),
            "input of {} samples is not whole {}-channel frames",
            input.len(),
            self.channels
        );
        self.apply_rate();
        self.switch_mode(output);
        let frames = input.len() / self.channels;
        let skipped = usize::try_from(self.skip).map_or(frames, |skip| skip.min(frames));
        self.skip -= skipped as u64;
        let input = &input[skipped * self.channels..];
        match self.mode {
            Mode::Bypass => self.pass_through(input, output),
            Mode::Stretch => {
                self.hold(input);
                self.run_hops(output, None);
                self.compact();
            }
        }
        self.consumed += frames as u64;
    }

    /// Appends the buffered tail at end of stream; the stretcher is then empty.
    ///
    /// Stretched output keeps whole hops until the nominal position passes the
    /// last input frame (silence fills the missing lookahead), so a stream of
    /// `n` input frames yields `⌊n · 100 / p⌋` output frames within one hop.
    pub fn flush(&mut self, output: &mut Vec<f32>) {
        self.apply_rate();
        self.switch_mode(output);
        if self.mode == Mode::Stretch {
            let end = self.held_end();
            self.run_hops(output, Some(end));
        }
        self.restart_at(self.consumed);
    }

    /// Drops buffered audio and analysis state (cut, rebase, restart). Keeps the rate.
    pub fn reset(&mut self) {
        self.consumed = 0;
        self.produced = 0;
        self.restart_at(0);
        self.effective = self.rate;
        self.switch = None;
    }

    /// Input frames consumed since creation or the last [`Stretcher::reset`].
    #[must_use]
    pub fn consumed_frames(&self) -> u64 {
        self.consumed
    }

    /// Output frames produced since creation or the last [`Stretcher::reset`].
    #[must_use]
    pub fn produced_frames(&self) -> u64 {
        self.produced
    }

    /// Consumed input frames not yet represented in output: consumed frames past
    /// the media position of the next output frame. Zero in pass-through; below
    /// 1280 (`SEEK + WINDOW`) after every [`Stretcher::process`] while stretching.
    #[must_use]
    pub fn latency_frames(&self) -> u64 {
        match self.mode {
            Mode::Bypass => 0,
            Mode::Stretch => self.consumed.saturating_sub(self.analysis),
        }
    }

    /// Records the switch point of a rate change waiting since `set_rate`: the
    /// next output frame and the media frame it continues from.
    fn apply_rate(&mut self) {
        if self.rate == self.effective {
            return;
        }
        self.effective = self.rate;
        let input_frame = match self.mode {
            Mode::Bypass => self.consumed + self.skip,
            Mode::Stretch => self.analysis,
        };
        self.switch = Some(RateSwitch {
            output_frame: self.produced,
            input_frame,
            rate: self.rate,
        });
    }

    /// Empties every buffer and puts the next output at media frame `media`.
    fn restart_at(&mut self, media: u64) {
        self.mode = if self.rate == RATE_ONE {
            Mode::Bypass
        } else {
            Mode::Stretch
        };
        self.skip = 0;
        self.input.clear();
        self.mono.clear();
        self.base = media;
        self.analysis = media;
        self.carry = 0;
        self.hop_rate = self.rate;
        self.previous = None;
        self.overlap.fill(0.0);
        self.fade_left = 0;
    }

    /// Enters the mode the rate asks for, at the hop boundary between calls.
    fn switch_mode(&mut self, output: &mut Vec<f32>) {
        match (self.mode, self.rate == RATE_ONE) {
            (Mode::Bypass, false) => {
                // Pending skip means the media position is already past `consumed`.
                // An unfinished `p → 1` fade is dropped: the first grain is unit-gain
                // and continuous with the pass-through position.
                let media = self.consumed + self.skip;
                let skip = self.skip;
                self.restart_at(media);
                self.skip = skip;
            }
            (Mode::Stretch, true) => self.leave_stretch(output),
            _ => {}
        }
    }

    /// `p → 1`: releases held input from the next media position, fading out
    /// the last grain's natural continuation.
    fn leave_stretch(&mut self, output: &mut Vec<f32>) {
        let channels = self.channels;
        if let Some(previous) = self.previous {
            let start = self.offset(previous + HOP as u64) * channels;
            self.fade
                .copy_from_slice(&self.input[start..start + CROSSFADE * channels]);
            self.fade_left = CROSSFADE;
        }
        let end = self.held_end();
        let skip = self.analysis.saturating_sub(end);
        self.mode = Mode::Bypass;
        if skip == 0 {
            let start = self.offset(self.analysis) * channels;
            // Taking the buffer moves it out without allocating; it is put back below.
            let held = std::mem::take(&mut self.input);
            self.pass_through(&held[start..], output);
            self.input = held;
        }
        let fade_left = self.fade_left;
        self.restart_at(self.analysis);
        self.fade_left = fade_left;
        self.skip = skip;
    }

    /// Pass-through, mixing in any pending `p → 1` fade.
    fn pass_through(&mut self, input: &[f32], output: &mut Vec<f32>) {
        let channels = self.channels;
        let frames = input.len() / channels;
        let faded = self.fade_left.min(frames);
        let first = CROSSFADE - self.fade_left;
        for (index, (new, old)) in input[..faded * channels]
            .chunks_exact(channels)
            .zip(self.fade[first * channels..].chunks_exact(channels))
            .enumerate()
        {
            let gain = ((first + index) as f32 + 0.5) / CROSSFADE as f32;
            output.extend(
                new.iter()
                    .zip(old)
                    .map(|(new, old)| new * gain + old * (1.0 - gain)),
            );
        }
        self.fade_left -= faded;
        output.extend_from_slice(&input[faded * channels..]);
        self.produced += frames as u64;
    }

    fn hold(&mut self, input: &[f32]) {
        self.input.extend_from_slice(input);
        self.mono.extend(
            input
                .chunks_exact(self.channels)
                .map(|frame| frame.iter().sum::<f32>()),
        );
    }

    /// One past the last held media frame.
    fn held_end(&self) -> u64 {
        self.base + self.mono.len() as u64
    }

    /// Index into the held buffers of media frame `frame`.
    fn offset(&self, frame: u64) -> usize {
        usize::try_from(frame - self.base).expect("held input spans fewer than usize frames")
    }

    /// Runs every hop whose lookahead is held. With `flush_end`, runs hops while the
    /// nominal position is before that frame, padding the lookahead with silence.
    fn run_hops(&mut self, output: &mut Vec<f32>, flush_end: Option<u64>) {
        loop {
            let lookahead = if self.previous.is_some() {
                LOOKAHEAD
            } else {
                WINDOW
            };
            let needed = self.analysis + lookahead as u64;
            match flush_end {
                Some(end) if self.analysis >= end => break,
                Some(_) => {
                    let missing = needed.saturating_sub(self.held_end());
                    let missing = usize::try_from(missing).expect("lookahead fits usize");
                    self.input
                        .resize(self.input.len() + missing * self.channels, 0.0);
                    self.mono.resize(self.mono.len() + missing, 0.0);
                }
                None if self.held_end() < needed => break,
                None => {}
            }
            self.hop(output);
        }
    }

    fn hop(&mut self, output: &mut Vec<f32>) {
        let channels = self.channels;
        let start = match self.previous {
            None => self.analysis,
            Some(previous) => self.search(previous + HOP as u64),
        };
        let offset = self.offset(start) * channels;
        let grain = &self.input[offset..offset + WINDOW * channels];
        // The first grain after a (re)start has unit gain over its first hop, so
        // output begins at full level and continues pass-through without a seam.
        let flat = if self.previous.is_none() { HOP } else { 0 };
        for (index, ((sum, frame), weight)) in self
            .overlap
            .chunks_exact_mut(channels)
            .zip(grain.chunks_exact(channels))
            .zip(self.window.iter())
            .enumerate()
        {
            let weight = if index < flat { 1.0 } else { *weight };
            for (sum, sample) in sum.iter_mut().zip(frame) {
                *sum += weight * sample;
            }
        }
        output.extend_from_slice(&self.overlap[..HOP * channels]);
        self.overlap.copy_within(HOP * channels.., 0);
        self.overlap[OVERLAP * channels..].fill(0.0);
        self.previous = Some(start);
        self.produced += HOP as u64;

        // Exact hundredths: a run of k hops at one rate advances ⌊k·HOP·p/100⌋,
        // the media position the Timeline segment starting at that rate gives.
        if self.hop_rate != self.rate {
            self.hop_rate = self.rate;
            self.carry = 0;
        }
        let advance = HOP as u64 * u64::from(self.rate) + self.carry;
        self.analysis += advance / u64::from(RATE_ONE);
        self.carry = advance % u64::from(RATE_ONE);
    }

    /// Grain start within ±`SEEK` of the nominal position whose first `OVERLAP`
    /// frames best match the continuation `template` of the previous grain.
    /// Coarse pass on every fourth lag and sample, then every lag around the best.
    fn search(&self, template: u64) -> u64 {
        let nominal = self.analysis;
        let low = nominal.saturating_sub(SEEK as u64).max(self.base);
        let high = nominal + SEEK as u64;
        let template = &self.mono[self.offset(template)..][..OVERLAP];
        let score = |start: u64, step: usize| {
            let candidate = &self.mono[self.offset(start)..][..OVERLAP];
            similarity(template, candidate, step)
        };

        let mut best = nominal;
        let mut best_score = score(nominal, COARSE_STEP);
        for start in (low..=high).step_by(COARSE_STEP) {
            let value = score(start, COARSE_STEP);
            if value > best_score {
                best = start;
                best_score = value;
            }
        }
        let reach = COARSE_STEP as u64 - 1;
        let coarse = best;
        best_score = score(coarse, 1);
        for start in coarse.saturating_sub(reach).max(low)..=(coarse + reach).min(high) {
            let value = score(start, 1);
            if value > best_score {
                best = start;
                best_score = value;
            }
        }
        best
    }

    /// Drops held input no future hop or fade can reach.
    fn compact(&mut self) {
        let mut keep = self.analysis.saturating_sub(SEEK as u64);
        if let Some(previous) = self.previous {
            keep = keep.min(previous + HOP as u64);
        }
        let keep = keep.clamp(self.base, self.held_end());
        let drop = self.offset(keep);
        if drop > 0 {
            self.input.drain(..drop * self.channels);
            self.mono.drain(..drop);
            self.base = keep;
        }
    }
}

/// Correlation of `template` with `candidate`, normalised by the candidate's
/// energy so loud passages do not win by level alone; every `step`-th sample.
fn similarity(template: &[f32], candidate: &[f32], step: usize) -> f32 {
    let (correlation, energy) = template
        .iter()
        .step_by(step)
        .zip(candidate.iter().step_by(step))
        .fold((0.0_f32, 0.0_f32), |(correlation, energy), (t, x)| {
            (correlation + t * x, energy + x * x)
        });
    correlation / (energy + 1e-9).sqrt()
}

/// One linear piece of the output→media map: from output frame `output`
/// on, media advances `rate` hundredths per output frame from `media`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    /// First output frame of the segment.
    pub output: u64,
    /// Media frame at `output`.
    pub media: u64,
    /// Slope in hundredths.
    pub rate: u16,
}

/// Piecewise-linear map from output frames to media frames.
///
/// Segments start at increasing output frames. A query before the first
/// segment start is answered by the first segment (clamped to its start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    segments: Vec<Segment>,
}

impl Timeline {
    /// A map that starts at `output` → `media` with slope `rate`.
    #[must_use]
    pub fn new(output: u64, media: u64, rate: u16) -> Self {
        Self {
            segments: vec![Segment {
                output,
                media,
                rate,
            }],
        }
    }

    /// Starts a new slope at output frame `output`, continuous with the map.
    /// Segments at or after `output` are replaced.
    pub fn set_rate_at(&mut self, output: u64, rate: u16) {
        let media = self.media_at(output);
        self.segments.retain(|segment| segment.output < output);
        self.segments.push(Segment {
            output,
            media,
            rate,
        });
    }

    /// Restarts the map at `output` → `media` (cut, rebase); history is dropped.
    pub fn restart(&mut self, output: u64, media: u64, rate: u16) {
        self.segments.clear();
        self.segments.push(Segment {
            output,
            media,
            rate,
        });
    }

    /// Drops segments that end before output frame `output` (heard audio).
    pub fn forget_before(&mut self, output: u64) {
        let keep_from = self
            .segments
            .iter()
            .rposition(|segment| segment.output <= output)
            .unwrap_or(0);
        self.segments.drain(..keep_from);
    }

    /// Media frame at output frame `output`.
    #[must_use]
    pub fn media_at(&self, output: u64) -> u64 {
        let segment = self.segment_at(output);
        segment.media + media_frames(output.saturating_sub(segment.output), segment.rate)
    }

    /// Slope in effect at output frame `output`.
    #[must_use]
    pub fn rate_at(&self, output: u64) -> u16 {
        self.segment_at(output).rate
    }

    /// The segment that starts after `output`, if a change is pending.
    #[must_use]
    pub fn next_after(&self, output: u64) -> Option<Segment> {
        self.segments
            .iter()
            .copied()
            .find(|segment| segment.output > output)
    }

    /// The segments in order.
    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    fn segment_at(&self, output: u64) -> Segment {
        self.segments
            .iter()
            .rev()
            .find(|segment| segment.output <= output)
            .or_else(|| self.segments.first())
            .copied()
            .expect("a timeline always holds a segment")
    }
}

#[cfg(test)]
mod tests;
