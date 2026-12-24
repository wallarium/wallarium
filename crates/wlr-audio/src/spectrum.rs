//! Explicit stereo FFT policy independent of capture devices and browser callbacks.

use crate::{AudioError, CHANNELS, SAMPLE_RATE};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::{
    f32::consts::PI,
    sync::Arc,
    time::{Duration, Instant},
};

/// Analysis window covers 42.67 ms at the fixed 48 kHz sample rate.
pub(crate) const WINDOW: usize = 2048;
/// Maximum age before a published spectrum is replaced with stale zeros.
const FRESH_FOR: Duration = Duration::from_millis(500);

/// Availability is separate from silence; stale and unavailable always contain zero bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpectrumState {
    /// A valid monitor produced the current recent sample window.
    Fresh,
    /// No validated output monitor or server is connected.
    Unavailable,
    /// A previously connected monitor has not published a recent window.
    Stale,
    /// The owner explicitly stopped capture.
    Stopped,
}

/// Immutable, bounded stereo analysis results; no raw captured samples leave the worker.
#[derive(Debug, Clone, Copy)]
pub struct SpectrumSnapshot {
    /// Connection/freshness status; silence can be Fresh with zero values.
    pub state: SpectrumState,
    /// Source generation changes on monitor replacement or reconnect.
    pub generation: u64,
    /// Number of complete FFT windows published in this generation.
    pub sequence: u64,
    /// Monotonic capture timestamp of the final sample in the analysis window.
    pub captured_at: Option<Instant>,
    /// Sixty-four low-to-high-frequency bands for the left channel: linear, from 0, near 1 at full scale.
    pub left: [f32; 64],
    /// Sixty-four low-to-high-frequency bands for the right channel, as `left`.
    pub right: [f32; 64],
    /// Linear RMS amplitude of each channel, before spectral windowing.
    pub rms: [f32; 2],
    /// Linear absolute peak of each channel, before spectral windowing.
    pub peak: [f32; 2],
}
impl SpectrumSnapshot {
    /// Zero snapshot for an absent, stale or stopped monitor.
    pub fn zero(state: SpectrumState, generation: u64) -> Self {
        Self {
            state,
            generation,
            sequence: 0,
            captured_at: None,
            left: [0.; 64],
            right: [0.; 64],
            rms: [0.; 2],
            peak: [0.; 2],
        }
    }
    /// Flatten as 64 left then 64 right bands, each at most 1, for the WE web
    /// audio-listener shape.
    pub fn stereo_bands(&self) -> [f32; 128] {
        let mut bins = [0.; 128];
        bins[..64].copy_from_slice(&self.left);
        bins[64..].copy_from_slice(&self.right);
        bins.map(|level| level.min(1.))
    }
    /// Preserve state metadata but suppress old values after the explicit freshness budget.
    pub fn at(mut self, now: Instant) -> Self {
        if self.state == SpectrumState::Fresh
            && self
                .captured_at
                .is_none_or(|time| crate::observation_age(now, time) > FRESH_FOR)
        {
            self.state = SpectrumState::Stale;
            self.left.fill(0.);
            self.right.fill(0.);
            self.rms.fill(0.);
            self.peak.fill(0.);
        }
        self
    }
}

/// Edges of the 64 bands in FFT bins ([`BIN_HZ`] each): band `b` adds up the
/// amplitudes between edges `b` and `b + 1`, where bin `k` fills `k - 1..k`, so
/// neighbouring bands share a bin by parts and none is empty.
///
/// Wallpaper Engine publishes neither its bands nor its scale. These edges are
/// what its pink-noise response, measured twice by wallpaper authors, implies
/// for summed linear amplitudes (decision `audio/web-spectrum-bands-from-pink-noise`):
/// one bin per band in the bass, about 55 bins at the top, 20 kHz in all.
const BAND_EDGES: [f32; 65] = [
    0., 0.98, 1.98, 2.96, 3.98, 4.98, 6., 7., 8.03, 9.08, 10.17, 11.28, 12.39, 13.56, 14.75, 15.99,
    17.27, 18.6, 19.98, 21.44, 22.96, 24.51, 26.12, 27.78, 29.49, 31.26, 33.13, 35.07, 37.04,
    39.09, 41.81, 45.41, 49.13, 53.51, 58.09, 63.49, 69.22, 75.97, 83.28, 91.54, 100.51, 110.63,
    121.95, 134.44, 147.94, 163.22, 179.81, 198.21, 218.55, 240.5, 264.84, 291.19, 320.16, 351.26,
    385.2, 421.6, 460.47, 502.19, 546.5, 593.41, 642.54, 694., 747.08, 801.74, 857.42,
];
/// Width of one FFT bin.
const BIN_HZ: f32 = SAMPLE_RATE as f32 / WINDOW as f32;

/// The band a steady tone of `hz` is loudest in, if the bands reach it.
pub fn band_of(hz: f32) -> Option<usize> {
    let centre = hz / BIN_HZ - 0.5;
    let edge = BAND_EDGES.partition_point(|edge| *edge <= centre);
    (1..BAND_EDGES.len()).contains(&edge).then(|| edge - 1)
}

/// Adds up `amplitude` of every bin over the band between two [`BAND_EDGES`].
fn band_level(edges: [f32; 2], amplitude: impl Fn(usize) -> f32) -> f32 {
    let [low, high] = edges;
    (low as usize + 1..=high.ceil() as usize)
        .map(|bin| {
            let share = high.min(bin as f32) - low.max(bin as f32 - 1.);
            amplitude(bin) * share
        })
        .sum()
}

/// Preallocated Hann-windowed stereo analyzer with coherent-amplitude normalization.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    samples: Vec<[f32; 2]>,
    offset: usize,
    scratch: Vec<Complex<f32>>,
    transform: Vec<Complex<f32>>,
    sequence: u64,
    generation: u64,
}
impl std::fmt::Debug for SpectrumAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpectrumAnalyzer")
            .field("offset", &self.offset)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}
impl SpectrumAnalyzer {
    /// Allocate the fixed FFT/window state once per capture generation.
    pub fn new(generation: u64) -> Self {
        let fft = FftPlanner::new().plan_fft_forward(WINDOW);
        let scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
        Self {
            fft,
            window: (0..WINDOW)
                .map(|i| 0.5 - 0.5 * (2. * PI * i as f32 / WINDOW as f32).cos())
                .collect(),
            samples: vec![[0.; 2]; WINDOW],
            offset: 0,
            scratch,
            transform: vec![Complex::default(); WINDOW],
            sequence: 0,
            generation,
        }
    }
    /// Discard partial PCM and FFT history after a capture discontinuity without allocating.
    ///
    /// Preserves this generation and its sequence high-water mark so consumers can
    /// immediately accept the next complete window. Reconnection uses a new analyzer
    /// with a new generation instead. Returns zero unavailable data for publication.
    pub fn reset_history(&mut self) -> SpectrumSnapshot {
        self.offset = 0;
        self.samples.fill([0.; 2]);
        self.transform.fill(Complex::default());
        self.scratch.fill(Complex::default());
        let mut snapshot = SpectrumSnapshot::zero(SpectrumState::Unavailable, self.generation);
        snapshot.sequence = self.sequence;
        snapshot
    }
    /// Consume finite stereo samples, publishing only the latest complete fixed-size window.
    ///
    /// No allocations occur after construction. Values outside [-1,1] are clamped.
    ///
    /// # Errors
    /// Rejects non-stereo lengths and non-finite input before changing analysis state.
    pub fn push(
        &mut self,
        interleaved: &[f32],
        captured_at: Instant,
    ) -> Result<Option<SpectrumSnapshot>, AudioError> {
        if !interleaved.len().is_multiple_of(CHANNELS) || interleaved.iter().any(|v| !v.is_finite())
        {
            return Err(AudioError::Input("invalid stereo analysis samples"));
        }
        let mut latest = None;
        for frame in interleaved.as_chunks::<2>().0 {
            self.samples[self.offset] = [frame[0].clamp(-1., 1.), frame[1].clamp(-1., 1.)];
            self.offset += 1;
            if self.offset == WINDOW {
                self.offset = 0;
                latest = Some(self.analyze(captured_at));
            }
        }
        Ok(latest)
    }
    fn analyze(&mut self, captured_at: Instant) -> SpectrumSnapshot {
        self.sequence += 1;
        let mut result = SpectrumSnapshot::zero(SpectrumState::Fresh, self.generation);
        result.sequence = self.sequence;
        result.captured_at = Some(captured_at);
        for channel in 0..2 {
            let mut square = 0.;
            let mut peak = 0_f32;
            for (i, sample) in self.samples.iter().enumerate() {
                let value = sample[channel];
                square += value * value;
                peak = peak.max(value.abs());
                self.transform[i] = Complex::new(value * self.window[i], 0.);
            }
            result.rms[channel] = (square / WINDOW as f32).sqrt();
            result.peak[channel] = peak;
            self.fft
                .process_with_scratch(&mut self.transform, &mut self.scratch);
            let bands = if channel == 0 {
                &mut result.left
            } else {
                &mut result.right
            };
            // Hann coherent gain=1/2; a bin-centered unit sine therefore has amplitude1.
            let amplitude = |bin: usize| self.transform[bin].norm_sqr().sqrt() * 4. / WINDOW as f32;
            for (band, edges) in bands.iter_mut().zip(BAND_EDGES.array_windows()) {
                *band = band_level(*edges, amplitude);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The response of Wallpaper Engine's 64 web bands to pink noise as measured
    /// by the authors of 923576681 and of 865127070 (the same table is in
    /// 1081733658), who divide the spectrum by it.
    const MEASURED: [[f32; 64]; 2] = [
        [
            1.055, 0.761, 0.611, 0.522, 0.476, 0.443, 0.395, 0.382, 0.379, 0.359, 0.341, 0.314,
            0.330, 0.326, 0.326, 0.330, 0.337, 0.328, 0.323, 0.334, 0.336, 0.328, 0.337, 0.332,
            0.343, 0.340, 0.350, 0.341, 0.353, 0.454, 0.571, 0.562, 0.643, 0.643, 0.723, 0.737,
            0.831, 0.861, 0.939, 0.972, 1.051, 1.125, 1.181, 1.206, 1.287, 1.347, 1.420, 1.493,
            1.523, 1.629, 1.669, 1.752, 1.783, 1.864, 1.902, 1.945, 2.004, 2.043, 2.070, 2.090,
            2.100, 2.103, 2.065, 2.036,
        ],
        [
            1.176, 0.852, 0.688, 0.638, 0.545, 0.507, 0.468, 0.442, 0.420, 0.415, 0.413, 0.406,
            0.399, 0.382, 0.383, 0.375, 0.366, 0.376, 0.398, 0.394, 0.379, 0.394, 0.385, 0.391,
            0.381, 0.402, 0.402, 0.400, 0.398, 0.511, 0.662, 0.663, 0.742, 0.746, 0.848, 0.857,
            0.964, 0.998, 1.063, 1.106, 1.182, 1.257, 1.323, 1.374, 1.495, 1.531, 1.619, 1.709,
            1.771, 1.849, 1.924, 2.014, 2.079, 2.158, 2.220, 2.266, 2.321, 2.357, 2.399, 2.404,
            2.428, 2.392, 2.403, 2.361,
        ],
    ];

    fn window(sample: impl Fn(usize) -> [f32; 2]) -> SpectrumSnapshot {
        let pcm: Vec<f32> = (0..WINDOW).flat_map(sample).collect();
        SpectrumAnalyzer::new(1)
            .push(&pcm, Instant::now())
            .unwrap()
            .unwrap()
    }
    /// A sine of `amplitude` centred on FFT bin `bin`.
    fn sine(amplitude: f32, bin: usize, i: usize) -> f32 {
        amplitude * (2. * PI * ((bin * i) % WINDOW) as f32 / WINDOW as f32).sin()
    }
    /// The mean response to deterministic pink noise (power density 1/f, RMS 0.1).
    fn pink_response() -> [f32; 64] {
        const WINDOWS: usize = 256;
        let length = WINDOW * WINDOWS;
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut noise = vec![Complex::default(); length];
        // From 10 Hz up, so that nothing below the first band leaks into it.
        let audible = noise.iter_mut().enumerate().take(length / 2);
        for (k, value) in audible.skip(WINDOWS / 2) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let phase = 2. * PI * (state >> 40) as f32 / (1_u64 << 24) as f32;
            *value = Complex::from_polar((k as f32).sqrt().recip(), phase);
        }
        FftPlanner::new()
            .plan_fft_inverse(length)
            .process(&mut noise);
        let rms = (noise.iter().map(|v| v.re * v.re).sum::<f32>() / length as f32).sqrt();
        let mut analyzer = SpectrumAnalyzer::new(1);
        let mut mean = [0.; 64];
        for part in noise.chunks(WINDOW) {
            let pcm: Vec<f32> = part.iter().flat_map(|v| [v.re * 0.1 / rms; 2]).collect();
            let snapshot = analyzer.push(&pcm, Instant::now()).unwrap().unwrap();
            for (mean, level) in mean.iter_mut().zip(snapshot.left) {
                *mean += level / WINDOWS as f32;
            }
        }
        mean
    }

    #[test]
    fn pink_noise_response_has_the_shape_measured_on_wallpaper_engine() {
        let response = pink_response();
        for measured in MEASURED {
            let scale = response.iter().sum::<f32>() / measured.iter().sum::<f32>();
            for (band, (level, measured)) in response.iter().zip(measured).enumerate() {
                let ratio = level / (measured * scale);
                assert!((0.85..=1.15).contains(&ratio), "band {band}: {ratio}");
            }
        }
    }
    #[test]
    fn every_frequency_reaches_exactly_the_bands_that_hold_it() {
        assert!(
            BAND_EDGES
                .array_windows()
                .all(|[low, high]| high - low > 0.9),
            "every band is about a bin or wider"
        );
        for bin in 1..=857 {
            let tone = window(|i| [sine(0.25, bin, i); 2]);
            let expected = band_of(bin as f32 * BIN_HZ).expect("within the bands");
            assert!(tone.left[expected] > 0.12, "bin {bin}: {:?}", tone.left);
            // The Hann window spreads a centred tone over three bins.
            for (band, level) in tone.left.iter().enumerate() {
                let near =
                    BAND_EDGES[band] < bin as f32 + 1. && BAND_EDGES[band + 1] > bin as f32 - 2.;
                assert!(near || *level < 0.001, "bin {bin} in band {band}: {level}");
            }
        }
        assert_eq!(band_of(5.), None);
        assert_eq!(band_of(21_000.), None);
        assert_eq!(band_of(60.), Some(2));
        assert_eq!(band_of(1000.), Some(30));
    }
    #[test]
    fn levels_are_linear_from_silence_to_one() {
        assert_eq!(window(|_| [0.; 2]).stereo_bands(), [0.; 128]);
        // Bin 3 fills almost a band alone, bin 770 lies inside a wide one with
        // both halves that the Hann window gives its neighbours.
        for (bin, factor) in [(3, 0.98 + 0.5 * 0.02), (770, 2.)] {
            let band = band_of(bin as f32 * BIN_HZ).unwrap();
            for amplitude in [0.01, 0.1, 0.4] {
                let level = window(|i| [sine(amplitude, bin, i); 2]).left[band];
                assert!(
                    (level - amplitude * factor).abs() < 0.03 * amplitude,
                    "bin {bin} at {amplitude}: {level}"
                );
            }
        }
        // As loud as samples go: a full-scale square wave.
        let loud = window(|i| [if i % 64 < 32 { 1. } else { -1. }; 2]);
        let loudest = band_of(750.).unwrap();
        assert!(loud.left[loudest] > 1., "{}", loud.left[loudest]);
        assert_eq!(loud.stereo_bands()[loudest], 1., "the web gets no more");
    }
    #[test]
    fn channels_are_separate_and_mono_fills_both() {
        let stereo = window(|i| [sine(0.5, 32, i), sine(0.25, 128, i)]);
        let (low, high) = (band_of(750.).unwrap(), band_of(3000.).unwrap());
        assert!(stereo.left[low] > 0.5 && stereo.right[high] > 0.45);
        assert!(stereo.left[high] < 0.001 && stereo.right[low] < 0.001);
        assert_eq!(stereo.stereo_bands()[64 + high], stereo.right[high]);
        assert!((stereo.rms[0] - 0.5 / 2_f32.sqrt()).abs() < 0.001);
        let mono = window(|i| [sine(0.5, 32, i); 2]);
        assert_eq!(mono.left, mono.right);
        assert_eq!(mono.left, stereo.left);
    }
    #[test]
    fn old_window_goes_stale() {
        let now = Instant::now();
        let pcm: Vec<f32> = (0..WINDOW).flat_map(|i| [sine(0.5, 32, i); 2]).collect();
        let tone = SpectrumAnalyzer::new(7).push(&pcm, now).unwrap().unwrap();
        let stale = tone.at(now + Duration::from_millis(501));
        assert_eq!(stale.state, SpectrumState::Stale);
        assert_eq!(stale.left, [0.; 64]);
    }
    #[test]
    fn capture_published_after_reader_clock_stays_fresh() {
        let now = Instant::now();
        let mut snapshot = SpectrumSnapshot::zero(SpectrumState::Fresh, 3);
        snapshot.captured_at = Some(now + Duration::from_millis(1));
        snapshot.left[10] = 0.5;
        let read = snapshot.at(now);
        assert_eq!(read.state, SpectrumState::Fresh);
        assert_eq!(read.left[10], 0.5);
    }
    #[test]
    fn invalid_samples_do_not_pollute_next_window() {
        let mut analyzer = SpectrumAnalyzer::new(0);
        assert!(analyzer.push(&[f32::NAN, 0.], Instant::now()).is_err());
        assert!(analyzer.push(&[0.], Instant::now()).is_err());
        assert_eq!(
            analyzer
                .push(&vec![0.; WINDOW * 2], Instant::now())
                .unwrap()
                .unwrap()
                .sequence,
            1
        );
    }
    #[test]
    fn discontinuity_preserves_high_water_and_discards_partial_tone() {
        let now = Instant::now();
        let mut analyzer = SpectrumAnalyzer::new(7);
        // Seed only the counter: real PCM produces both windows surrounding the gap.
        analyzer.sequence = 999;
        let tone: Vec<f32> = (0..WINDOW)
            .flat_map(|i| {
                let value = 0.5 * (2. * PI * 32. * i as f32 / WINDOW as f32).sin();
                [value, value]
            })
            .collect();
        let before = analyzer.push(&tone, now).unwrap().unwrap();
        assert_eq!(before.sequence, 1000);
        assert!(before.rms[0] > 0.3);
        assert!(analyzer.push(&tone[..WINDOW], now).unwrap().is_none());
        let buffers = (
            analyzer.samples.as_ptr(),
            analyzer.transform.as_ptr(),
            analyzer.scratch.as_ptr(),
        );
        let gap = analyzer.reset_history();
        assert_eq!(gap.generation, before.generation);
        assert_eq!(gap.sequence, before.sequence);
        assert_eq!(gap.state, SpectrumState::Unavailable);
        assert_eq!(gap.stereo_bands(), [0.; 128]);
        assert_eq!(gap.rms, [0.; 2]);
        assert_eq!(gap.peak, [0.; 2]);
        assert!(gap.captured_at.is_none());
        assert_eq!(
            buffers,
            (
                analyzer.samples.as_ptr(),
                analyzer.transform.as_ptr(),
                analyzer.scratch.as_ptr()
            )
        );
        // Half a post-gap window must not combine with pre-gap samples.
        let silence = vec![0.; WINDOW];
        assert!(analyzer.push(&silence, now).unwrap().is_none());
        let after = analyzer.push(&silence, now).unwrap().unwrap();
        assert_eq!(after.state, SpectrumState::Fresh);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.sequence, 1001);
        assert_eq!(after.stereo_bands(), [0.; 128]);
        assert_eq!(after.rms, [0.; 2]);
        assert_eq!(after.peak, [0.; 2]);
        // The common forwarding guard retains its high-water mark on Unavailable.
        let observed = before.sequence.max(gap.sequence);
        assert!(after.sequence >= observed);
        assert_eq!(after.captured_at, Some(now));
        let mut reconnected = SpectrumAnalyzer::new(8);
        let restarted = reconnected
            .push(&vec![0.; WINDOW * 2], now)
            .unwrap()
            .unwrap();
        assert_eq!((restarted.generation, restarted.sequence), (8, 1));
    }
}
