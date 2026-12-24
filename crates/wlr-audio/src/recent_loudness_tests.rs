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
fn a_steady_tone_is_one_at_any_volume_and_silence_is_zero() {
    for level in [0.5, 0.25, 0.05, 0.005] {
        let mut song = Song::new();
        let tone = song.hold(level, 4.).bands16;
        assert!((tone[0][0] - 1.).abs() < 1e-3, "{level}: {tone:?}");
        assert_eq!(song.hold(0., 0.04).bands32, [[0.; 32]; 2]);
    }
}

#[test]
fn noise_too_weak_to_hear_is_not_blown_up() {
    let noise = Song::new().hold(0.0005, 20.);
    assert!(noise.bands16[0][3] <= 0.101, "{noise:?}");
}

/// The original brings a tone of 0.02 beside one of 0.2 to 1 as well; here what is
/// below 0.4 of the loudest stays below 1 (decision
/// `audio/scene-levels-follow-recent-loudness`).
#[test]
fn each_group_has_its_own_loudness_but_an_empty_one_is_not_filled() {
    let mut song = Song::new();
    let mut tones = [0.; 64];
    (tones[4], tones[18], tones[37]) = (0.2, 0.1, 0.08);
    tones[60] = 0.004;
    let levels = (0..200).map(|_| song.window(tones, tones)).last().unwrap();
    for band in [4, 18, 37] {
        assert!((levels.bands64[0][band] - 1.).abs() < 1e-3, "{band}");
    }
    assert!((levels.bands64[0][60] - 0.05).abs() < 1e-3);
}

#[test]
fn a_jump_in_volume_climbs_by_steps_until_the_loudness_catches_up() {
    let mut song = Song::new();
    song.hold(0.05, 3.);
    let step = RecentLoudness::STEP * WINDOW.as_secs_f32();
    let mut before = 1.;
    let mut highest = 0_f32;
    for _ in 0..40 {
        let level = song.hold(0.5, 0.04).bands16[0][0];
        assert!((level - before).abs() < step + 1e-3, "{before} {level}");
        highest = highest.max(level);
        before = level;
    }
    // 4.7 to 5.3 on the original.
    assert!((4. ..5.5).contains(&highest), "{highest}");
    assert!((before - 1.).abs() < 1e-3, "{before}");
}

#[test]
fn a_beat_after_a_song_has_faded_is_over_soon_after_it_ends() {
    let mut song = Song::new();
    song.hold(0.3, 2.);
    song.hold(0.001, 3.);
    song.hold(0.4, 0.08);
    let after: Vec<f32> = (0..4)
        .map(|_| song.hold(0.001, 0.04).bands16[0][0])
        .collect();
    // Back at the level of the faint sound itself, one window later.
    assert!(after[1..].iter().all(|level| *level < 0.21), "{after:?}");
}

#[test]
fn windows_stamped_alike_by_a_late_capture_count_in_full() {
    let bands = [0.5; 64];
    let mut regular = Song::new();
    let mut late = Song::new();
    for _ in 0..4 {
        let expected = regular.window(bands, bands);
        late.at -= WINDOW;
        let caught_up = late.window(bands, bands);
        let error = caught_up.bands16[0][0] - expected.bands16[0][0];
        assert!(error.abs() < 1e-3, "{error}");
    }
}

#[test]
fn the_first_sound_is_measured_against_the_loudness_at_rest() {
    let first = Song::new().hold(0.14, 0.04).bands16[0][0];
    assert!((first - 0.5).abs() < 0.02, "{first}");
    let mut song = Song::new();
    song.hold(0.01, 3.);
    song.hold(0., 1.);
    let again = song.hold(0.14, 0.04).bands16[0][0];
    assert!((again - 0.5).abs() < 0.06, "{again}");
}

#[test]
fn a_side_that_is_silent_stays_silent() {
    let levels = Song::new().window([0.28; 64], [0.; 64]);
    assert_eq!(levels.bands16, [[1.; 16], [0.; 16]]);
}

#[test]
fn a_coarser_band_is_the_loudest_it_covers() {
    let mut bands = [0.; 64];
    bands[5] = 0.28;
    let levels = Song::new().window(bands, bands);
    assert_eq!(levels.bands32[0][2], 1.);
    assert_eq!(levels.bands16[0][1], 1.);
    assert_eq!(levels.bands16[0][0], 0.);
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
    assert!(rests.iter().all(|level| *level < 0.2), "{rests:?}");
}

/// The tones that told on the original which bands an emitter listens to.
#[test]
fn tones_of_60_and_140_hz_sound_in_the_first_and_the_second_band() {
    for (hz, band) in [(60., 0), (140., 1)] {
        let mut analyzer = crate::SpectrumAnalyzer::new(1);
        let mut loudness = RecentLoudness::new();
        let start = Instant::now();
        let mut levels = [0.; 16];
        for window in 0..70_u32 {
            let pcm: Vec<f32> = (0..2048)
                .flat_map(|i| {
                    let time = f64::from(window * 2048 + i) / 48_000.;
                    [0.3 * (std::f64::consts::TAU * hz * time).sin() as f32; 2]
                })
                .collect();
            let snapshot = analyzer.push(&pcm, start + WINDOW * window).unwrap();
            levels = loudness.levels(&snapshot.unwrap()).bands16[0];
        }
        assert!((levels[band] - 1.).abs() < 0.05, "{hz}: {levels:?}");
        assert!(levels[1 - band] < 0.1, "{hz}: {levels:?}");
    }
}
