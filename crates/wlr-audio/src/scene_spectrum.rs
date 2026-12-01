//! Pinned legacy-grid Scene spectrum; independent from the Web Hann/log64 policy.
//!
//! One rectangular FFT per channel and window feeds all three engine resolutions,
//! as upstream `PulseAudioPlaybackRecorder::update` does (a0ddce58, lines 256–282):
//! band `b` of 64 reads bin `2b`; the 32/16 destinations keep the last band of
//! their group (`b >> 1`, `b >> 2`), i.e. bins `4j+2` and `8j+6`. Each resolution has
//! its own gain curve `2 − e^((1 − b/(N−1)) − 0.5)` over the 64-band index `b`.
use crate::{AudioError, SpectrumState};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// PulseAudio performs conversion for this stereo Scene capture profile.
pub const SCENE_RATE: u32 = 44_100;
const WINDOW: usize = 1024;
/// Bands of the widest resolution; one shared log-power per band.
const BANDS64: usize = 64;

/// Upstream gain of 64-band index `band` for an `N`-band destination; the
/// exponent is evaluated in f32 and `exp` in f64, then narrowed, as upstream.
fn gain(band: usize, last: f32) -> f32 {
    let exponent = (1.0_f32 - band as f32 / last) * 1.0 - 0.5;
    (2.0 - std::f64::consts::E.powf(f64::from(exponent))) as f32
}

/// Per-resolution gains for each 64-band index whose value survives grouping.
struct Gains {
    g16: [f32; 16],
    g32: [f32; 32],
    g64: [f32; 64],
}
impl Gains {
    fn new() -> Self {
        Self {
            g16: std::array::from_fn(|j| gain(4 * j + 3, 15.)),
            g32: std::array::from_fn(|j| gain(2 * j + 1, 31.)),
            g64: std::array::from_fn(|j| gain(j, 63.)),
        }
    }
}

/// Typed Scene 16/32/64-band stereo destinations, before service-clock smoothing.
#[derive(Debug, Clone, Copy)]
pub struct SceneSpectrumSnapshot {
    /// Availability is independent of silence.
    pub state: SpectrumState,
    /// Reconnection epoch.
    pub generation: u64,
    /// Complete FFT window high-water mark within this epoch.
    pub sequence: u64,
    /// Sequence at the most recent hole/reset, retained in later fresh snapshots.
    pub reset_after: u64,
    /// Estimated final captured sample time; never advanced by consumers.
    pub captured_at: Option<Instant>,
    /// Legacy-grid destinations for the left channel.
    pub left: [f32; 16],
    /// Legacy-grid destinations for the right channel.
    pub right: [f32; 16],
    /// Thirty-two-band destinations for the left channel.
    pub left32: [f32; 32],
    /// Thirty-two-band destinations for the right channel.
    pub right32: [f32; 32],
    /// Sixty-four-band destinations for the left channel.
    pub left64: [f32; 64],
    /// Sixty-four-band destinations for the right channel.
    pub right64: [f32; 64],
    /// Linear channel RMS before FFT.
    pub rms: [f32; 2],
    /// Linear channel peak before FFT.
    pub peak: [f32; 2],
}
impl SceneSpectrumSnapshot {
    /// Empty lifecycle snapshot without retained signal.
    pub fn zero(state: SpectrumState, generation: u64) -> Self {
        Self {
            state,
            generation,
            sequence: 0,
            reset_after: 0,
            captured_at: None,
            left: [0.; 16],
            right: [0.; 16],
            left32: [0.; 32],
            right32: [0.; 32],
            left64: [0.; 64],
            right64: [0.; 64],
            rms: [0.; 2],
            peak: [0.; 2],
        }
    }
    /// Expire backend data without extending its capture timestamp.
    pub fn at(mut self, now: Instant) -> Self {
        if self.state == SpectrumState::Fresh
            && self
                .captured_at
                .is_none_or(|at| crate::observation_age(now, at) > Duration::from_millis(500))
        {
            self.state = SpectrumState::Stale;
            self.left.fill(0.);
            self.right.fill(0.);
            self.left32.fill(0.);
            self.right32.fill(0.);
            self.left64.fill(0.);
            self.right64.fill(0.);
            self.rms.fill(0.);
            self.peak.fill(0.);
        }
        self
    }
}

/// Fixed rectangular 1024-frame stereo FFT, with no allocation during push/reset.
pub struct SceneSpectrumAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    samples: Vec<[f32; 2]>,
    transform: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    // Boxed: keeps the analyzer small next to the Web profile in one capture enum.
    gains: Box<Gains>,
    offset: usize,
    sequence: u64,
    reset_after: u64,
    generation: u64,
}
impl std::fmt::Debug for SceneSpectrumAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneSpectrumAnalyzer")
            .field("generation", &self.generation)
            .field("sequence", &self.sequence)
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}
impl SceneSpectrumAnalyzer {
    /// Allocate one generation's bounded FFT storage.
    pub fn new(generation: u64) -> Self {
        let fft = FftPlanner::new().plan_fft_forward(WINDOW);
        let scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
        Self {
            fft,
            samples: vec![[0.; 2]; WINDOW],
            transform: vec![Complex::default(); WINDOW],
            scratch,
            gains: Box::new(Gains::new()),
            offset: 0,
            sequence: 0,
            reset_after: 0,
            generation,
        }
    }
    /// Discard partial PCM after a hole, preserving the sequence high-water mark.
    pub fn reset_history(&mut self) -> SceneSpectrumSnapshot {
        self.offset = 0;
        self.reset_after = self.sequence;
        self.samples.fill([0.; 2]);
        self.transform.fill(Complex::default());
        self.scratch.fill(Complex::default());
        let mut value = SceneSpectrumSnapshot::zero(SpectrumState::Unavailable, self.generation);
        value.sequence = self.sequence;
        value.reset_after = self.reset_after;
        value
    }
    /// Consume finite interleaved stereo, returning the latest complete window.
    /// `captured_at` estimates the last frame in this slice; completed windows subtract
    /// trailing frames at 44100Hz, including irregular partial chunks.
    /// # Errors
    /// Rejects non-stereo/non-finite input or an exhausted sequence counter.
    pub fn push(
        &mut self,
        pcm: &[f32],
        captured_at: Instant,
    ) -> Result<Option<SceneSpectrumSnapshot>, AudioError> {
        if !pcm.len().is_multiple_of(2) || pcm.iter().any(|v| !v.is_finite()) {
            return Err(AudioError::Input("invalid Scene stereo analysis samples"));
        }
        let frames = pcm.len() / 2;
        let mut latest = None;
        for (index, frame) in pcm.as_chunks::<2>().0.iter().enumerate() {
            self.samples[self.offset] = [frame[0].clamp(-1., 1.), frame[1].clamp(-1., 1.)];
            self.offset += 1;
            if self.offset == WINDOW {
                self.offset = 0;
                let trailing = frame_duration(frames - index - 1, SCENE_RATE)?;
                let at = captured_at
                    .checked_sub(trailing)
                    .ok_or(AudioError::Input("Scene capture timestamp underflow"))?;
                latest = Some(self.analyze(at)?);
            }
        }
        Ok(latest)
    }
    fn analyze(&mut self, at: Instant) -> Result<SceneSpectrumSnapshot, AudioError> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(AudioError::Input("Scene spectrum sequence overflow"))?;
        let mut out = SceneSpectrumSnapshot::zero(SpectrumState::Fresh, self.generation);
        out.sequence = self.sequence;
        out.reset_after = self.reset_after;
        out.captured_at = Some(at);
        for channel in 0..2 {
            let mut square = 0.;
            let mut peak = 0_f32;
            for (sample, value) in self.samples.iter().zip(&mut self.transform) {
                let v = sample[channel];
                square += v * v;
                peak = peak.max(v.abs());
                *value = Complex::new(v, 0.);
            }
            out.rms[channel] = (square / WINDOW as f32).sqrt();
            out.peak[channel] = peak;
            self.fft
                .process_with_scratch(&mut self.transform, &mut self.scratch);
            let (b16, b32, b64) = if channel == 0 {
                (&mut out.left, &mut out.left32, &mut out.left64)
            } else {
                (&mut out.right, &mut out.right32, &mut out.right64)
            };
            // One log-power per 64-band bin; coarser resolutions reuse it.
            for band in 0..BANDS64 {
                let level = log_power(self.transform[2 * band].norm_sqr());
                b64[band] = legacy_level(level, self.gains.g64[band]);
                if band % 2 == 1 {
                    b32[band >> 1] = legacy_level(level, self.gains.g32[band >> 1]);
                }
                if band % 4 == 3 {
                    b16[band >> 2] = legacy_level(level, self.gains.g16[band >> 2]);
                }
            }
        }
        Ok(out)
    }
}
/// Upstream `0.35·log10(power)`; zero, negative and non-finite power give 0.
fn log_power(power: f32) -> f32 {
    if !power.is_finite() || power <= 0. {
        return 0.;
    }
    0.35 * power.log10()
}
/// Upstream `fmin(1, level·gain)`, additionally clamped to 0 (decision `audio/spectrum-single-fft-per-channel`).
fn legacy_level(level: f32, gain: f32) -> f32 {
    (level * gain).clamp(0., 1.)
}
pub(crate) fn frame_duration(frames: usize, rate: u32) -> Result<Duration, AudioError> {
    let frames =
        u64::try_from(frames).map_err(|_| AudioError::Input("capture frame count overflow"))?;
    let rate = u64::from(rate);
    Ok(Duration::new(
        frames / rate,
        ((frames % rate) * 1_000_000_000 / rate) as u32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tone(left: f64, right: f64, k: usize, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let s = (2. * std::f64::consts::PI * k as f64 * i as f64 / 1024.).sin();
                [(left * s) as f32, (right * s) as f32]
            })
            .collect()
    }
    fn oracle(pcm: &[f32], channel: usize, j: usize) -> f64 {
        let k = 8 * j + 6;
        let (mut re, mut im) = (0., 0.);
        for (i, frame) in pcm.as_chunks::<2>().0.iter().enumerate() {
            let angle = 2. * std::f64::consts::PI * k as f64 * i as f64 / 1024.;
            re += f64::from(frame[channel].clamp(-1., 1.)) * angle.cos();
            im -= f64::from(frame[channel].clamp(-1., 1.)) * angle.sin();
        }
        let p = re * re + im * im;
        if p <= 0. {
            0.
        } else {
            (0.35 * p.log10() * (2. - (0.5 - (4 * j + 3) as f64 / 15.).exp())).clamp(0., 1.)
        }
    }
    /// Independent f64 DFT of the upstream bin/gain for band `j` of an `n`-band spectrum.
    fn oracle_n(pcm: &[f32], channel: usize, n: usize, j: usize) -> f64 {
        let group = 64 / n;
        let band = group * j + group - 1;
        let k = 2 * band;
        let (mut re, mut im) = (0., 0.);
        for (i, frame) in pcm.as_chunks::<2>().0.iter().enumerate() {
            let angle = 2. * std::f64::consts::PI * k as f64 * i as f64 / 1024.;
            re += f64::from(frame[channel].clamp(-1., 1.)) * angle.cos();
            im -= f64::from(frame[channel].clamp(-1., 1.)) * angle.sin();
        }
        let p = re * re + im * im;
        if p <= 0. {
            return 0.;
        }
        let gain = 2. - ((1. - band as f64 / (n - 1) as f64) - 0.5).exp();
        (0.35 * p.log10() * gain).clamp(0., 1.)
    }
    fn bands(s: &SceneSpectrumSnapshot, channel: usize, n: usize) -> &[f32] {
        match (channel, n) {
            (0, 16) => &s.left,
            (1, 16) => &s.right,
            (0, 32) => &s.left32,
            (1, 32) => &s.right32,
            (0, 64) => &s.left64,
            _ => &s.right64,
        }
    }
    fn argmax(values: &[f32]) -> usize {
        values
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0
    }
    #[test]
    fn known_frequency_tone_peaks_in_expected_band_at_every_resolution() {
        let now = Instant::now();
        // 818.26 Hz = bin 38 at 44100/1024: 64-band 19, 32-band 9 (4·9+2), 16-band 4 (8·4+6).
        // 4392.77 Hz = bin 102: 64-band 51, 32-band 25, 16-band 12. 258.4 Hz = bin 6.
        // 1000 Hz is off-grid (bin 23.2): rectangular leakage peaks at the nearest
        // sampled bin of each grid (24, 22, 22) despite the rising gain curve.
        for (hz, expected) in [
            (44100. * 38. / 1024., [4, 9, 19]),
            (44100. * 102. / 1024., [12, 25, 51]),
            (44100. * 6. / 1024., [0, 1, 3]),
            (1000., [2, 5, 12]),
        ] {
            let pcm: Vec<f32> = (0..1024)
                .flat_map(|i| {
                    let s =
                        (0.05 * (2. * std::f64::consts::PI * hz * i as f64 / 44100.).sin()) as f32;
                    [s, s * 0.5]
                })
                .collect();
            let got = SceneSpectrumAnalyzer::new(1)
                .push(&pcm, now)
                .unwrap()
                .unwrap();
            for (n, want) in [16, 32, 64].into_iter().zip(expected) {
                for channel in 0..2 {
                    let values = bands(&got, channel, n);
                    assert_eq!(values.len(), n);
                    assert_eq!(argmax(values), want, "hz={hz} n={n} channel={channel}");
                    assert!(values[want] > 0.15, "hz={hz} n={n} {values:?}");
                }
            }
        }
    }
    #[test]
    fn every_resolution_matches_independent_f64_dft_of_upstream_grid() {
        let now = Instant::now();
        // Broadband deterministic input exercises every bin and gain.
        let mut state = 7_u32;
        let pcm: Vec<f32> = (0..1024)
            .flat_map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let v = ((state >> 8) as f32 / (1 << 24) as f32 - 0.5) * 0.3;
                [v, -0.5 * v]
            })
            .collect();
        let got = SceneSpectrumAnalyzer::new(1)
            .push(&pcm, now)
            .unwrap()
            .unwrap();
        for n in [16, 32, 64] {
            for channel in 0..2 {
                for (j, value) in bands(&got, channel, n).iter().enumerate() {
                    let want = oracle_n(&pcm, channel, n, j);
                    assert!(
                        (f64::from(*value) - want).abs() < 0.0001,
                        "n={n} channel={channel} j={j}: {value} vs {want}"
                    );
                }
            }
        }
        // Coarser resolutions are the shared 64-band log-power with their own gain:
        // band j of 16 reads the same bin as band 2j+1 of 32 and 4j+3 of 64.
        let g = Gains::new();
        for j in 0..16 {
            let level = got.left64[4 * j + 3] / g.g64[4 * j + 3];
            if got.left64[4 * j + 3] < 1. && got.left64[4 * j + 3] > 0. {
                assert!((got.left[j] - (level * g.g16[j]).clamp(0., 1.)).abs() < 1e-6);
            }
        }
        assert_eq!(oracle_n(&pcm, 0, 16, 3), oracle(&pcm, 0, 3));
    }
    #[test]
    fn gains_follow_upstream_curve_per_resolution() {
        let g = Gains::new();
        // 2 − e^((1 − b/(N−1)) − 0.5) over the surviving 64-band index b.
        assert!((f64::from(g.g64[0]) - (2. - 0.5_f64.exp())).abs() < 1e-6);
        assert!((f64::from(g.g64[63]) - (2. - (-0.5_f64).exp())).abs() < 1e-6);
        assert!((f64::from(g.g32[0]) - (2. - (0.5 - 1. / 31.0_f64).exp())).abs() < 1e-6);
        assert!((f64::from(g.g16[15]) - (2. - (0.5 - 63. / 15.0_f64).exp())).abs() < 1e-6);
        assert!(g.g64.windows(2).all(|w| w[0] < w[1]));
    }
    #[test]
    fn ordinary_amplitude_selected_tones_match_independent_f64_dft_stereo() {
        let now = Instant::now();
        assert_eq!(44100_f64 * 6. / 1024., 258.3984375);
        assert_eq!(44100_f64 * 14. / 1024., 602.9296875);
        for (j, amplitude) in [(0, 0.08), (1, 0.12), (7, 0.03), (15, 0.2)] {
            let pcm = tone(amplitude, amplitude * 0.5, 8 * j + 6, 1024);
            let got = SceneSpectrumAnalyzer::new(9)
                .push(&pcm, now)
                .unwrap()
                .unwrap();
            for (channel, bands) in [got.left, got.right].iter().enumerate() {
                for (band, value) in bands.iter().enumerate() {
                    assert!(
                        (f64::from(*value) - oracle(&pcm, channel, band)).abs() < 0.0001,
                        "j={j} channel={channel} band={band}"
                    );
                }
            }
            assert!(got.left[j] > 0.5, "ordinary-amplitude legacy-selected tone");
            assert_eq!((got.generation, got.sequence), (9, 1));
        }
        let got = SceneSpectrumAnalyzer::new(1)
            .push(&tone(0.1, 0., 6, 1024), now)
            .unwrap()
            .unwrap();
        assert_eq!(got.right, [0.; 16]);
        assert!(got.left[0] > 0.5);
    }
    #[test]
    fn old_35hz_fixture_is_not_the_selected_grid_positive_oracle() {
        let now = Instant::now();
        let pcm: Vec<f32> = (0..1024)
            .flat_map(|i| {
                let value =
                    (0.1 * (2. * std::f64::consts::PI * 35.15625 * i as f64 / 44100.).sin()) as f32;
                [value, value]
            })
            .collect();
        let got = SceneSpectrumAnalyzer::new(1)
            .push(&pcm, now)
            .unwrap()
            .unwrap();
        for (j, left) in got.left.iter().enumerate() {
            assert!((f64::from(*left) - oracle(&pcm, 0, j)).abs() < 0.0001);
        }
        assert!(
            (got.left[0] + got.left[1]) * 0.5 < 0.5,
            "old low-frequency stimulus must not force authored threshold"
        );
        let unit = tone(1., 1., 6, 1024);
        let positive = SceneSpectrumAnalyzer::new(1)
            .push(&unit, now)
            .unwrap()
            .unwrap();
        assert_eq!(positive.left[0], 1.);
        assert!((f64::from(positive.left[0]) - oracle(&unit, 0, 0)).abs() < 0.0001);
    }
    #[test]
    fn silence_power_clamp_and_invalid_input_are_finite() {
        let g = Gains::new();
        for power in [0., -1., f32::NAN, f32::INFINITY] {
            assert_eq!(log_power(power), 0.);
        }
        assert_eq!(legacy_level(log_power(0.001), g.g16[0]), 0.);
        assert_eq!(legacy_level(log_power(1e10), g.g16[15]), 1.);
        assert_eq!(legacy_level(log_power(1e10), g.g64[63]), 1.);
        let now = Instant::now();
        let mut a = SceneSpectrumAnalyzer::new(1);
        assert!(a.push(&[f32::NAN, 0.], now).is_err());
        assert!(a.push(&[0.], now).is_err());
        let s = a.push(&vec![0.; 2048], now).unwrap().unwrap();
        assert_eq!(s.left, [0.; 16]);
        assert_eq!((s.left32, s.right32), ([0.; 32], [0.; 32]));
        assert_eq!((s.left64, s.right64), ([0.; 64], [0.; 64]));
        assert_eq!(s.sequence, 1);
        let clipped = a.push(&tone(2., 2., 6, 1024), now).unwrap().unwrap();
        assert!(
            clipped
                .left
                .iter()
                .chain(&clipped.left32)
                .chain(&clipped.left64)
                .all(|v| v.is_finite() && (0. ..=1.).contains(v))
        );
        assert!(clipped.peak.iter().all(|v| *v <= 1.));
    }
    #[test]
    fn irregular_chunks_timestamps_holes_and_generations() {
        let now = Instant::now();
        let pcm = tone(0.1, 0.05, 6, 1024);
        let expected = SceneSpectrumAnalyzer::new(7)
            .push(&pcm, now)
            .unwrap()
            .unwrap();
        let mut a = SceneSpectrumAnalyzer::new(7);
        let mut start = 0;
        let mut got = None;
        for frames in [1, 17, 441, 32, 533] {
            let end = start + frames * 2;
            let at = now
                .checked_sub(frame_duration((pcm.len() - end) / 2, SCENE_RATE).unwrap())
                .unwrap();
            got = a.push(&pcm[start..end], at).unwrap().or(got);
            start = end;
        }
        let got = got.unwrap();
        assert_eq!(got.left, expected.left);
        assert_eq!(got.right, expected.right);
        assert_eq!(got.captured_at, Some(now));
        assert!(a.push(&pcm[..100], now).unwrap().is_none());
        let reset = a.reset_history();
        assert_eq!(reset.sequence, 1);
        assert_eq!(reset.reset_after, 1);
        assert!(reset.captured_at.is_none());
        assert_eq!(reset.state, SpectrumState::Unavailable);
        assert!(a.push(&vec![0.; 1000], now).unwrap().is_none());
        let silence = a.push(&vec![0.; 1048], now).unwrap().unwrap();
        assert_eq!(silence.left, [0.; 16]);
        assert_eq!(silence.sequence, 2);
        assert_eq!(silence.reset_after, 1);
        assert_eq!(
            silence.at(now + Duration::from_millis(501)).state,
            SpectrumState::Stale
        );
        let new = SceneSpectrumAnalyzer::new(8)
            .push(&pcm, now)
            .unwrap()
            .unwrap();
        assert_eq!((new.generation, new.sequence), (8, 1));
        let mut trailing = pcm;
        trailing.extend_from_slice(&[0.; 20]);
        let last = SceneSpectrumAnalyzer::new(1)
            .push(&trailing, now)
            .unwrap()
            .unwrap();
        assert_eq!(
            last.captured_at,
            now.checked_sub(frame_duration(10, SCENE_RATE).unwrap())
        );
    }
    #[test]
    fn capture_published_after_reader_clock_stays_fresh() {
        // The reader samples `now` before loading the snapshot; the capture thread
        // may stamp and publish a window in between.
        let now = Instant::now();
        let mut snapshot = SceneSpectrumSnapshot::zero(SpectrumState::Fresh, 3);
        snapshot.sequence = 5;
        snapshot.captured_at = Some(now + Duration::from_millis(1));
        snapshot.left[2] = 0.5;
        snapshot.right64[63] = 0.25;
        snapshot.rms = [0.1, 0.2];
        let read = snapshot.at(now);
        assert_eq!(read.state, SpectrumState::Fresh);
        assert_eq!(read.left[2], 0.5);
        assert_eq!(read.right64[63], 0.25);
        assert_eq!(read.rms, [0.1, 0.2]);
        assert_eq!(
            read.captured_at, snapshot.captured_at,
            "time is not rewritten"
        );
    }
}
