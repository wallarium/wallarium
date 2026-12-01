//! Scene spectrum analyzer cost per complete 1024-frame stereo window.
//!
//! Run in release: `cargo run --release -p wlr-audio --example scene_spectrum_bench`.
//! Deterministic broadband input; prints the median of several timed rounds.
use std::time::{Duration, Instant};
use wlr_audio::SceneSpectrumAnalyzer;

const WINDOW_FRAMES: usize = 1024;
const WINDOWS_PER_ROUND: usize = 2_000;
const ROUNDS: usize = 9;

fn main() {
    // Linear congruential noise plus a tone: every bin carries non-zero power.
    let mut state = 0x2545_f491_u32;
    let pcm: Vec<f32> = (0..WINDOW_FRAMES * WINDOWS_PER_ROUND)
        .flat_map(|i| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (state >> 8) as f32 / (1 << 24) as f32 - 0.5;
            let tone = (i as f32 * 0.07).sin() * 0.3;
            [noise * 0.2 + tone, noise * 0.1 - tone]
        })
        .collect();
    let mut analyzer = SceneSpectrumAnalyzer::new(1);
    let now = Instant::now();
    // Warm caches and the FFT plan before timing.
    let _ = analyzer.push(&pcm[..WINDOW_FRAMES * 2 * 50], now);
    let mut rounds: Vec<Duration> = (0..ROUNDS)
        .map(|_| {
            let start = Instant::now();
            let mut checksum = 0.;
            for window in pcm.as_chunks::<{ WINDOW_FRAMES * 2 }>().0 {
                let snapshot = analyzer
                    .push(window, now)
                    .expect("finite stereo benchmark input")
                    .expect("each push completes exactly one window");
                checksum += snapshot.left[3];
            }
            std::hint::black_box(checksum);
            start.elapsed()
        })
        .collect();
    rounds.sort();
    let median = rounds[ROUNDS / 2];
    println!(
        "scene spectrum: {:.0} ns per stereo window (median of {ROUNDS} rounds x {WINDOWS_PER_ROUND} windows; min {:.0} ns)",
        median.as_nanos() as f64 / WINDOWS_PER_ROUND as f64,
        rounds[0].as_nanos() as f64 / WINDOWS_PER_ROUND as f64,
    );
}
