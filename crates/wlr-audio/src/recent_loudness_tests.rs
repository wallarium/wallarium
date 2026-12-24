use super::*;
use crate::SpectrumState;
use std::time::Duration;

const WINDOW: Duration = Duration::from_nanos(42_666_667);

/// Sound of one level per band and channel, given as time goes on.
struct Song {
    loudness: RecentLoudness,
    at: Instant,
}
impl Song {
    fn new() -> Self {
        Self {
            loudness: RecentLoudness::new(),
            at: Instant::now(),
        }
    }
    fn window(&mut self, left: [f32; 64], right: [f32; 64]) -> SceneLevels {
        self.at += WINDOW;
        let window = SpectrumSnapshot {
            captured_at: Some(self.at),
            left,
            right,
            ..SpectrumSnapshot::zero(SpectrumState::Fresh, 1)
        };
        self.loudness.levels(&window)
    }
    fn hold(&mut self, level: f32, seconds: f32) -> SceneLevels {
        let windows = (seconds / WINDOW.as_secs_f32()).ceil().max(1.) as usize;
        (0..windows)
            .map(|_| self.window([level; 64], [level; 64]))
            .last()
            .unwrap()
    }
}

#[test]
fn the_loud_parts_are_near_one_at_any_volume_and_silence_is_zero() {
    for volume in [1., 0.1, 0.03] {
        let mut song = Song::new();
        song.hold(0.3 * volume, 1.);
        let loud = song.hold(0.3 * volume, 0.1);
        assert!((loud.bands16[0][0] - 1.).abs() < 1e-3, "{volume}: {loud:?}");
        let quiet = song.hold(0.1 * volume, 0.04);
        assert!((quiet.bands64[1][40] - 0.363).abs() < 0.01, "{volume}");
        let silent = song.hold(0., 0.04);
        assert_eq!(silent.bands32, [[0.; 32]; 2]);
    }
}

#[test]
fn weak_noise_and_what_leaks_into_an_empty_band_stay_small() {
    let mut song = Song::new();
    let noise = song.hold(0.001, 20.);
    assert!(noise.bands16[0][3] <= 0.21, "{noise:?}");
    // Bass alone, with a thousandth of it everywhere else.
    let mut bass = [0.0003; 64];
    bass[..4].fill(0.3);
    let mut song = Song::new();
    let levels = (0..400).map(|_| song.window(bass, bass)).last().unwrap();
    assert!((levels.bands16[0][0] - 1.).abs() < 1e-3);
    assert!(levels.bands16[0][1..].iter().all(|level| *level < 0.03));
}

#[test]
fn a_beat_above_what_went_before_shows_above_one_for_a_moment() {
    let mut song = Song::new();
    song.hold(0.1, 2.);
    let beat = song.hold(0.4, 0.04).bands16[0][0];
    assert!((1.05..1.5).contains(&beat), "{beat}");
    let after = song.hold(0.4, 0.3).bands16[0][0];
    assert!((after - 1.).abs() < 0.01, "{after}");
}

#[test]
fn the_first_sound_does_not_jump_above_one() {
    let first = Song::new().hold(0.2, 0.04);
    assert_eq!(first.bands16[0], [1.; 16]);
}

#[test]
fn a_quieter_song_fills_the_range_within_half_a_second() {
    let mut song = Song::new();
    song.hold(0.4, 1.);
    let at_once = song.hold(0.2, 0.04).bands16[0][0];
    assert!((at_once - 0.544).abs() < 0.01, "{at_once}");
    let later = song.hold(0.2, 0.5).bands16[0][0];
    assert!((later - 1.).abs() < 0.01, "{later}");
}

#[test]
fn a_side_that_is_silent_stays_silent() {
    let levels = Song::new().window([0.3; 64], [0.; 64]);
    assert_eq!(levels.bands16, [[1.; 16], [0.; 16]]);
}

/// What the default bounds of an emitter ask for: the lowest two of sixteen bands
/// follow the beat of a bass drum.
#[test]
fn the_lowest_bands_hear_a_bass_drum() {
    let mut analyzer = crate::SpectrumAnalyzer::new(1);
    let mut loudness = RecentLoudness::new();
    let start = Instant::now();
    let (mut beats, mut rests) = (Vec::new(), Vec::new());
    for window in 0..96_u32 {
        let sound = window % 12 < 2;
        let pcm: Vec<f32> = (0..2048)
            .flat_map(|i| {
                let time = (window * 2048 + i) as f32 / 48_000.;
                let drum = (std::f32::consts::TAU * 60. * time).sin();
                [if sound { 0.5 * drum } else { 0. }; 2]
            })
            .collect();
        let at = start + WINDOW * window;
        let snapshot = analyzer.push(&pcm, at).unwrap().unwrap();
        let levels = loudness.levels(&snapshot).bands16[0];
        if sound { &mut beats } else { &mut rests }.push(levels[0]);
    }
    assert!(beats.iter().all(|level| *level > 0.9), "{beats:?}");
    assert!(rests.iter().all(|level| *level < 0.05), "{rests:?}");
}
