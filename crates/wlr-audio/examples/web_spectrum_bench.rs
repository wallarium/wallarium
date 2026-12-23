//! Web spectrum analyzer: cost per stereo window and delay of a drum hit.
//!
//! Run in release: `cargo run --release -p wlr-audio --example web_spectrum_bench`.
//! Deterministic input; the delay is in the sample clock, without the capture's own.
use std::time::{Duration, Instant};
use wlr_audio::SpectrumAnalyzer;

const WINDOW_FRAMES: usize = 2048;
const WINDOWS_PER_ROUND: usize = 1_000;
const ROUNDS: usize = 9;
const RATE: f32 = 48_000.;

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
    let mut analyzer = SpectrumAnalyzer::new(1);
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
                checksum += snapshot.left[30];
            }
            std::hint::black_box(checksum);
            start.elapsed()
        })
        .collect();
    rounds.sort();
    println!(
        "web spectrum: {:.0} ns per stereo window (median of {ROUNDS} rounds x {WINDOWS_PER_ROUND} windows)",
        rounds[ROUNDS / 2].as_nanos() as f64 / WINDOWS_PER_ROUND as f64,
    );
    for hz in [50., 100., 1000.] {
        let mut delays: Vec<f32> = (0..64)
            .map(|phase| hit_delay(hz, phase * WINDOW_FRAMES / 64))
            .collect();
        delays.sort_by(f32::total_cmp);
        println!(
            "hit at {hz} Hz: half of its peak after {:.1} ms (median), {:.1} ms (worst)",
            delays[32], delays[63],
        );
    }
}

/// Milliseconds from a hit that decays over 150 ms, `offset` frames into a
/// window, to the end of the first window that shows half of its peak level.
fn hit_delay(hz: f32, offset: usize) -> f32 {
    let mut analyzer = SpectrumAnalyzer::new(1);
    let now = Instant::now();
    let levels: Vec<f32> = (0..8)
        .map(|window| {
            let pcm: Vec<f32> = (0..WINDOW_FRAMES)
                .flat_map(|i| {
                    let t = (window * WINDOW_FRAMES + i) as f32 - offset as f32;
                    let t = t / RATE;
                    let hit = if t < 0. {
                        0.
                    } else {
                        0.5 * (-t / 0.15).exp() * (std::f32::consts::TAU * hz * t).sin()
                    };
                    [hit; 2]
                })
                .collect();
            let snapshot = analyzer
                .push(&pcm, now)
                .expect("finite stereo benchmark input")
                .expect("each push completes exactly one window");
            snapshot.left.iter().sum()
        })
        .collect();
    let peak = levels.iter().copied().fold(0., f32::max);
    let shown = levels
        .iter()
        .position(|level| *level >= peak / 2.)
        .expect("the peak itself is at least half of it");
    ((shown + 1) * WINDOW_FRAMES - offset) as f32 / RATE * 1000.
}
