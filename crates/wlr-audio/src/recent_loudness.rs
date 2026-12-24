//! Levels of a spectrum against how loud the sound has been lately, as Wallpaper
//! Engine gives them to scenes (decision `audio/scene-levels-follow-recent-loudness`).
//! Web wallpapers get the levels as they are.
use crate::{SpectrumSnapshot, observation_age};
use std::time::Instant;

/// Bands of one resolution, left and right.
pub type Stereo<const N: usize> = [[f32; N]; 2];

/// One analysis window at the three resolutions of a scene. The loud parts of a
/// song are near 1; a sudden beat may go above it for a moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneLevels {
    pub bands16: Stereo<16>,
    pub bands32: Stereo<32>,
    pub bands64: Stereo<64>,
}

/// Loudest recent level of every band, which counts as 1.
#[derive(Debug, Clone)]
pub struct RecentLoudness {
    peaks16: [f32; 16],
    peaks32: [f32; 32],
    peaks64: [f32; 64],
    last: Option<Instant>,
}

impl RecentLoudness {
    /// Seconds in which a peak comes near a louder sound. A beat that is louder
    /// than what went before shows above 1 until then.
    const RISE: f32 = 0.03;
    /// Seconds in which a peak falls to 1/e. Short enough for the beats of a drum at
    /// 120 a minute to stand out one by one.
    const FALL: f32 = 0.5;
    /// A band counts as silent below this part of the loudest one: what leaks into
    /// an empty band is not music.
    const LEAST_PART: f32 = 0.05;
    /// Sound below this level stays small instead of filling the range.
    const LEAST_LEVEL: f32 = 0.005;

    pub fn new() -> Self {
        Self {
            peaks16: [0.; 16],
            peaks32: [0.; 32],
            peaks64: [0.; 64],
            last: None,
        }
    }

    /// Takes the next window. Time is that of the sound, not of the frames that
    /// show it.
    pub fn levels(&mut self, window: &SpectrumSnapshot) -> SceneLevels {
        let passed = match (window.captured_at, self.last) {
            (Some(at), Some(last)) => observation_age(at, last).as_secs_f32(),
            _ => f32::INFINITY,
        };
        self.last = window.captured_at.or(self.last);
        let bands64 = [window.left, window.right];
        SceneLevels {
            bands16: scaled(grouped(&bands64), &mut self.peaks16, passed),
            bands32: scaled(grouped(&bands64), &mut self.peaks32, passed),
            bands64: scaled(bands64, &mut self.peaks64, passed),
        }
    }
}

impl Default for RecentLoudness {
    fn default() -> Self {
        Self::new()
    }
}

/// A coarser band is the mean of the neighbours it covers.
fn grouped<const N: usize>(bands: &Stereo<64>) -> Stereo<N> {
    let size = 64 / N;
    bands.map(|channel| {
        std::array::from_fn(|band| {
            let covered = &channel[band * size..(band + 1) * size];
            covered.iter().sum::<f32>() / size as f32
        })
    })
}

fn scaled<const N: usize>(bands: Stereo<N>, peaks: &mut [f32; N], passed: f32) -> Stereo<N> {
    let rise = 1. - (-passed / RecentLoudness::RISE).exp();
    let keep = (-passed / RecentLoudness::FALL).exp();
    for (band, peak) in peaks.iter_mut().enumerate() {
        // Both channels have one peak, so a sound on one side stays there.
        let level = bands[0][band].max(bands[1][band]);
        *peak = if level > *peak {
            *peak + (level - *peak) * rise
        } else {
            level.max(*peak * keep)
        };
    }
    let loudest = peaks.iter().copied().fold(0., f32::max);
    let least = RecentLoudness::LEAST_LEVEL.max(loudest * RecentLoudness::LEAST_PART);
    bands.map(|channel| std::array::from_fn(|band| channel[band] / peaks[band].max(least)))
}

#[cfg(test)]
#[path = "recent_loudness_tests.rs"]
mod tests;
