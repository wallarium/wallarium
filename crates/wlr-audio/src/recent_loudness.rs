//! Levels of a spectrum against how loud the sound has been lately, as Wallpaper
//! Engine gives them to scenes (decision `audio/scene-levels-follow-recent-loudness`).
//! Web wallpapers get the levels as they are.
use crate::{SAMPLE_RATE, SpectrumSnapshot, observation_age, spectrum::WINDOW};
use std::time::Instant;

/// Bands of one resolution, left and right.
pub type Stereo<const N: usize> = [[f32; N]; 2];

/// One analysis window at the three resolutions of a scene. The loud parts of a
/// song are near 1; a sound that is suddenly louder climbs above it until the
/// loudness catches up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneLevels {
    pub bands16: Stereo<16>,
    pub bands32: Stereo<32>,
    pub bands64: Stereo<64>,
}

const GROUPS: usize = 8;
const GROUP: usize = 64 / GROUPS;

/// The level that counts as 1 in each group of eight neighbouring bands, and the
/// levels given last.
#[derive(Debug, Clone)]
pub struct RecentLoudness {
    groups: [f32; GROUPS],
    given: Stereo<64>,
    last: Option<Instant>,
}

impl RecentLoudness {
    /// The loudness that silence returns to, so the first sound is not blown up.
    const AT_REST: f32 = 0.28;
    /// Units a second it rises and falls at, where 1 is a full-scale sine.
    const RISE: f32 = 0.29;
    const FALL: f32 = 0.15;
    /// A quiet group counts as this part of the loudest one: what leaks into an
    /// empty group is not music.
    const LEAST_PART: f32 = 0.4;
    /// Sound below this level stays small instead of filling the range.
    const LEAST_LEVEL: f32 = 0.005;
    /// Units a second a level itself moves at, up and down. The original moves one
    /// unit in each of its thirty updates a second.
    const STEP: f32 = 30.;

    pub fn new() -> Self {
        Self {
            groups: [Self::AT_REST; GROUPS],
            given: [[0.; 64]; 2],
            last: None,
        }
    }

    /// Takes the next window. Time is that of the sound, not of the frames that
    /// show it.
    pub fn levels(&mut self, window: &SpectrumSnapshot) -> SceneLevels {
        // A capture that catches up stamps its windows almost alike; the sound in
        // them is still a window long each.
        let window_long = WINDOW as f32 / SAMPLE_RATE as f32;
        let passed = match (window.captured_at, self.last) {
            (Some(at), Some(last)) => observation_age(at, last).as_secs_f32(),
            _ => window_long,
        }
        .max(window_long);
        self.last = window.captured_at.or(self.last);
        let bands = [window.left, window.right];
        self.groups = followed(self.groups, &bands, passed);
        let step = Self::STEP * passed;
        for (given, channel) in self.given.iter_mut().zip(&bands) {
            for (band, given) in given.iter_mut().enumerate() {
                let level = channel[band] / self.groups[band / GROUP];
                *given = level.clamp(*given - step, *given + step);
            }
        }
        let bands64 = self.given;
        SceneLevels {
            bands16: loudest_of(&bands64),
            bands32: loudest_of(&bands64),
            bands64,
        }
    }
}

impl Default for RecentLoudness {
    fn default() -> Self {
        Self::new()
    }
}

/// The loudness of each group after `passed` seconds of `bands`. Both channels
/// have one loudness, so a sound on one side stays there.
fn followed(groups: [f32; GROUPS], bands: &Stereo<64>, passed: f32) -> [f32; GROUPS] {
    let peaks: [f32; GROUPS] = std::array::from_fn(|group| {
        let covered = group * GROUP..(group + 1) * GROUP;
        bands
            .iter()
            .flat_map(|channel| &channel[covered.clone()])
            .copied()
            .fold(0., f32::max)
    });
    let loudest = peaks.iter().copied().fold(0., f32::max);
    std::array::from_fn(|group| {
        let target = if loudest == 0. {
            RecentLoudness::AT_REST
        } else {
            peaks[group]
                .max(loudest * RecentLoudness::LEAST_PART)
                .max(RecentLoudness::LEAST_LEVEL)
        };
        target.clamp(
            groups[group] - RecentLoudness::FALL * passed,
            groups[group] + RecentLoudness::RISE * passed,
        )
    })
}

/// A coarser band is the loudest of the neighbours it covers.
fn loudest_of<const N: usize>(bands: &Stereo<64>) -> Stereo<N> {
    let size = 64 / N;
    bands.map(|channel| {
        std::array::from_fn(|band| {
            channel[band * size..(band + 1) * size]
                .iter()
                .copied()
                .fold(0., f32::max)
        })
    })
}

#[cfg(test)]
#[path = "recent_loudness_tests.rs"]
mod tests;
