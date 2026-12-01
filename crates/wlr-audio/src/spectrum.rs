//! Explicit stereo FFT policy independent of capture devices and browser callbacks.

use crate::{AudioError, CHANNELS, SAMPLE_RATE};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::{
    f32::consts::PI,
    sync::Arc,
    time::{Duration, Instant},
};

/// Analysis window covers 42.67 ms at the fixed 48 kHz sample rate.
const WINDOW: usize = 2048;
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
    /// Sixty-four logarithmic low-to-high-frequency bands for the left channel.
    pub left: [f32; 64],
    /// Sixty-four logarithmic low-to-high-frequency bands for the right channel.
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
    /// Flatten as 64 left then 64 right bands for the WE web audio-listener shape.
    pub fn stereo_bands(&self) -> [f32; 128] {
        let mut bins = [0.; 128];
        bins[..64].copy_from_slice(&self.left);
        bins[64..].copy_from_slice(&self.right);
        bins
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

/// Explicit 20 Hz–20 kHz logarithmic edges; not a claim of WE's undocumented FFT math.
pub fn band_edges() -> [f32; 65] {
    std::array::from_fn(|i| 20. * 1000_f32.powf(i as f32 / 64.))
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
        let edges = band_edges();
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
            for (bin, value) in self.transform.iter().enumerate().take(WINDOW / 2).skip(1) {
                let hz = bin as f32 * SAMPLE_RATE as f32 / WINDOW as f32;
                if let Some(band) = edges
                    .windows(2)
                    .position(|edge| hz >= edge[0] && hz < edge[1])
                {
                    bands[band] =
                        bands[band].max((value.norm() * 4. / WINDOW as f32).clamp(0., 1.));
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn silence_tone_stereo_normalization_and_freshness() {
        let now = Instant::now();
        let mut analyzer = SpectrumAnalyzer::new(7);
        let silence = analyzer.push(&vec![0.; WINDOW * 2], now).unwrap().unwrap();
        assert_eq!(silence.left, [0.; 64]);
        assert_eq!(silence.right, [0.; 64]);
        let mut samples = Vec::new();
        for i in 0..WINDOW {
            samples.push(0.5 * (2. * PI * 32. * i as f32 / WINDOW as f32).sin());
            samples.push(0.25 * (2. * PI * 128. * i as f32 / WINDOW as f32).sin());
        }
        let tone = analyzer.push(&samples, now).unwrap().unwrap();
        let left = 33;
        let right = 46;
        let edges = band_edges();
        assert!((edges[0] - 20.).abs() < 0.001);
        assert!((edges[64] - 20_000.).abs() < 0.1);
        assert!(edges[33] < 750. && edges[34] > 750.);
        assert!(edges[46] < 3000. && edges[47] > 3000.);
        assert!((tone.left[left] - 0.5).abs() < 0.001);
        assert!((tone.right[right] - 0.25).abs() < 0.001);
        assert!((tone.rms[0] - 0.5 / 2_f32.sqrt()).abs() < 0.001);
        assert!(tone.left[right] < 0.001 && tone.right[left] < 0.001);
        assert_eq!(tone.stereo_bands()[64 + right], tone.right[right]);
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
