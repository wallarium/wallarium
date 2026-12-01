use super::*;

use rustfft::{FftPlanner, num_complex::Complex};

const STEREO: usize = 2;

/// Deterministic noise in [-0.5, 0.5): a 32-bit LCG, fixed seed.
fn noise(frames: usize, channels: usize, seed: u32) -> Vec<f32> {
    let mut state = seed;
    (0..frames * channels)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1 << 24) as f32 - 0.5
        })
        .collect()
}

/// Stereo sine at `hz` with amplitude `amplitude`, both channels equal.
fn sine(frames: usize, hz: f64, amplitude: f32) -> Vec<f32> {
    (0..frames)
        .flat_map(|frame| {
            let phase = std::f64::consts::TAU * hz * frame as f64 / f64::from(SAMPLE_RATE);
            let sample = amplitude * phase.sin() as f32;
            [sample, sample]
        })
        .collect()
}

/// Feeds `input` in producer-sized blocks of 480 frames.
fn feed(stretcher: &mut Stretcher, input: &[f32], output: &mut Vec<f32>) {
    for block in input.chunks(480 * stretcher.channels()) {
        stretcher.process(block, output);
    }
}

/// Frequency of the strongest bin of the left channel over `frames` frames from
/// `start`, Hann-windowed, refined by parabolic interpolation.
fn dominant_hz(interleaved: &[f32], start: usize, frames: usize) -> f64 {
    let mut spectrum: Vec<Complex<f32>> = (0..frames)
        .map(|i| {
            let weight = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / frames as f32).cos();
            Complex::new(interleaved[(start + i) * STEREO] * weight, 0.0)
        })
        .collect();
    FftPlanner::new()
        .plan_fft_forward(frames)
        .process(&mut spectrum);
    let magnitude: Vec<f64> = spectrum[..frames / 2]
        .iter()
        .map(|bin| f64::from(bin.norm()))
        .collect();
    let peak = (1..magnitude.len() - 1)
        .max_by(|a, b| magnitude[*a].total_cmp(&magnitude[*b]))
        .expect("spectrum has interior bins");
    let (left, centre, right) = (magnitude[peak - 1], magnitude[peak], magnitude[peak + 1]);
    let shift = 0.5 * (left - right) / (left - 2.0 * centre + right);
    (peak as f64 + shift) * f64::from(SAMPLE_RATE) / frames as f64
}

fn largest_step(interleaved: &[f32]) -> f32 {
    let (frames, _) = interleaved.as_chunks::<STEREO>();
    frames
        .iter()
        .zip(&frames[1..])
        .flat_map(|(a, b)| a.iter().zip(b).map(|(a, b)| (b - a).abs()))
        .fold(0.0, f32::max)
}

#[test]
fn one_x_passes_audio_through() {
    let mut stretcher = Stretcher::new(2);
    let input: Vec<f32> = (0..64).map(|i| i as f32 * 0.01).collect();
    let mut output = Vec::new();
    stretcher.process(&input, &mut output);
    stretcher.flush(&mut output);
    assert_eq!(output, input);
    assert_eq!(stretcher.consumed_frames(), 32);
    assert_eq!(stretcher.produced_frames(), 32);
}

#[test]
fn tempo_one_x_is_bit_exact_without_delay() {
    let input = noise(10_007, STEREO, 7);
    let mut stretcher = Stretcher::new(STEREO);
    let mut output = Vec::new();
    // Irregular block sizes, including empty ones: every call returns its input at once.
    let mut rest = input.as_slice();
    for frames in [0, 1, 479, 480, 3, 4_096, 0, 17].iter().cycle() {
        if rest.is_empty() {
            break;
        }
        let take = (frames * STEREO).min(rest.len());
        let before = output.len();
        stretcher.process(&rest[..take], &mut output);
        assert_eq!(
            output.len() - before,
            take,
            "pass-through holds nothing back"
        );
        assert_eq!(stretcher.latency_frames(), 0);
        rest = &rest[take..];
    }
    stretcher.flush(&mut output);
    assert_eq!(output.len(), input.len());
    assert!(
        output
            .iter()
            .zip(&input)
            .all(|(a, b)| a.to_bits() == b.to_bits()),
        "1x output differs from input bit for bit"
    );
}

#[test]
fn tempo_output_length_follows_rate() {
    const FRAMES: u64 = 24_000;
    let input = noise(FRAMES as usize, STEREO, 11);
    for rate in (MIN_RATE..=MAX_RATE).step_by(25) {
        let mut stretcher = Stretcher::new(STEREO);
        stretcher.set_rate(rate);
        let mut output = Vec::new();
        feed(&mut stretcher, &input, &mut output);
        stretcher.flush(&mut output);
        let produced = (output.len() / STEREO) as u64;
        let expected = FRAMES * 100 / u64::from(rate);
        assert_eq!(produced, stretcher.produced_frames(), "rate {rate}");
        assert_eq!(stretcher.consumed_frames(), FRAMES, "rate {rate}");
        assert!(
            produced.abs_diff(expected) <= HOP as u64,
            "rate {rate}: {produced} output frames for {FRAMES} input, expected {expected} ± {HOP}"
        );
    }
}

#[test]
fn tempo_hops_advance_exact_hundredths() {
    // Rates whose hop advance has a fraction: 512 · p / 100 is not whole.
    for rate in [33, 101, 133, 257, 399] {
        let mut stretcher = Stretcher::new(STEREO);
        stretcher.set_rate(rate);
        let mut output = Vec::new();
        let input = noise(20_000, STEREO, u32::from(rate));
        for _ in 0..10 {
            feed(&mut stretcher, &input, &mut output);
            let produced = stretcher.produced_frames();
            assert!(produced.is_multiple_of(HOP as u64));
            let hops = produced / HOP as u64;
            // Hand formula ⌊k·Hs·p/100⌋, independent of the per-hop carry.
            assert_eq!(
                stretcher.analysis,
                hops * 512 * u64::from(rate) / 100,
                "rate {rate}"
            );
            assert_eq!(
                stretcher.analysis,
                media_frames(produced, rate),
                "rate {rate}"
            );
            assert!(stretcher.latency_frames() < LOOKAHEAD as u64, "rate {rate}");
        }
    }
}

#[test]
fn tempo_rate_change_starts_a_new_exact_segment() {
    // The Timeline the actor keeps: a segment at the output frame where the
    // new rate applies. The stretcher's media position must match it.
    let input = noise(9_600, STEREO, 3);
    let mut stretcher = Stretcher::new(STEREO);
    let mut timeline = Timeline::new(0, 0, RATE_ONE);
    let mut output = Vec::new();
    for rate in [133, 77, 100, 399, 25, 100, 251] {
        timeline.set_rate_at(stretcher.produced_frames(), rate);
        stretcher.set_rate(rate);
        for _ in 0..4 {
            feed(&mut stretcher, &input, &mut output);
            let media = timeline.media_at(stretcher.produced_frames());
            let position = match stretcher.mode {
                Mode::Bypass => stretcher.consumed_frames() + stretcher.skip,
                Mode::Stretch => stretcher.analysis,
            };
            assert_eq!(position, media, "rate {rate}");
        }
    }
}

/// Media position of the next output frame, from the stretcher's own state.
fn media_position(stretcher: &Stretcher) -> u64 {
    match stretcher.mode {
        Mode::Bypass => stretcher.consumed_frames() + stretcher.skip,
        Mode::Stretch => stretcher.analysis,
    }
}

#[test]
fn tempo_rate_switch_marks_the_slope_start() {
    // Changes land between 480-frame blocks, i.e. mid-hop for the input; the
    // reported switch alone must place the new slope: after it, output frames
    // map to media exactly as ⌊Δ·p/100⌋ from the switch, at every block.
    let input = noise(200 * 480, STEREO, 29);
    let mut blocks = input.chunks(480 * STEREO);
    let mut stretcher = Stretcher::new(STEREO);
    let mut output = Vec::new();
    for _ in 0..5 {
        stretcher.process(blocks.next().expect("input left"), &mut output);
    }
    for (rate, count) in [(150, 13), (37, 21), (100, 9), (400, 17), (73, 11), (100, 7)] {
        stretcher.set_rate(rate);
        assert_eq!(
            stretcher.rate_switch(),
            None,
            "set_rate clears the old switch"
        );
        for index in 0..count {
            stretcher.process(blocks.next().expect("input left"), &mut output);
            let switch = stretcher
                .rate_switch()
                .expect("the first call after set_rate applies the change");
            assert_eq!(switch.rate, rate);
            let since = stretcher
                .produced_frames()
                .checked_sub(switch.output_frame)
                .expect("output made at the new rate cannot precede the switch");
            assert_eq!(
                media_position(&stretcher),
                switch.input_frame + media_frames(since, rate),
                "rate {rate}, block {index}: {since} output frames after the switch"
            );
        }
    }
    // Setting the rate in effect is no change; reset forgets the switch.
    stretcher.set_rate(100);
    stretcher.process(blocks.next().expect("input left"), &mut output);
    assert_eq!(stretcher.rate_switch(), None);
    stretcher.set_rate(200);
    stretcher.reset();
    stretcher.process(blocks.next().expect("input left"), &mut output);
    assert_eq!(
        stretcher.rate_switch(),
        None,
        "reset starts at the set rate"
    );
}

#[test]
fn tempo_keeps_pitch() {
    let input = sine(96_000, 440.0, 0.5);
    for rate in [25, 50, 200, 400] {
        let mut stretcher = Stretcher::new(STEREO);
        stretcher.set_rate(rate);
        let mut output = Vec::new();
        feed(&mut stretcher, &input, &mut output);
        stretcher.flush(&mut output);
        let frames = 16_384;
        let start = (output.len() / STEREO - frames) / 2;
        let hz = dominant_hz(&output, start, frames);
        assert!(
            (hz - 440.0).abs() <= 440.0 * 0.02,
            "rate {rate}: dominant {hz:.1} Hz, expected 440 Hz ± 2 %"
        );
    }
}

#[test]
fn tempo_rate_changes_do_not_click() {
    // A 440 Hz sine at 0.5 moves at most 0.5 · 2π · 440 / 48000 ≈ 0.029 per
    // sample; a hard cut between unrelated phases can step by up to 1.0.
    const SMOOTH: f32 = 0.05;
    let input = sine(240_000, 440.0, 0.5);
    let mut stretcher = Stretcher::new(STEREO);
    let mut output = Vec::new();
    let mut blocks = input.chunks(480 * STEREO);
    // Odd block counts so changes land at varying grain phases.
    for (rate, blocks_at_rate) in [
        (100, 7),
        (200, 23),
        (100, 31),
        (50, 19),
        (100, 13),
        (400, 29),
        (100, 11),
        (25, 17),
        (150, 21),
        (100, 9),
    ] {
        stretcher.set_rate(rate);
        for block in blocks.by_ref().take(blocks_at_rate) {
            stretcher.process(block, &mut output);
        }
    }
    stretcher.flush(&mut output);
    let step = largest_step(&output);
    assert!(step <= SMOOTH, "largest step {step} exceeds {SMOOTH}");
}

#[test]
fn tempo_reset_drops_state() {
    let input = noise(30_000, STEREO, 5);
    let mut fresh = Stretcher::new(STEREO);
    fresh.set_rate(200);
    let mut expected = Vec::new();
    feed(&mut fresh, &input, &mut expected);

    let mut stretcher = Stretcher::new(STEREO);
    stretcher.set_rate(200);
    let mut discarded = Vec::new();
    feed(&mut stretcher, &noise(7_000, STEREO, 9), &mut discarded);
    assert!(stretcher.latency_frames() > 0, "stretching holds lookahead");
    stretcher.reset();
    assert_eq!(stretcher.rate(), 200, "reset keeps the rate");
    assert_eq!(stretcher.consumed_frames(), 0);
    assert_eq!(stretcher.produced_frames(), 0);
    assert_eq!(stretcher.latency_frames(), 0);
    let mut output = Vec::new();
    feed(&mut stretcher, &input, &mut output);
    assert_eq!(output, expected, "after reset the stretcher behaves as new");

    // Reset at 1x returns to bit-exact pass-through.
    stretcher.set_rate(RATE_ONE);
    stretcher.reset();
    let mut output = Vec::new();
    feed(&mut stretcher, &input, &mut output);
    assert_eq!(output, input);
}

#[test]
fn tempo_flush_drains_and_empties() {
    let input = noise(20_000, STEREO, 13);
    let mut stretcher = Stretcher::new(STEREO);
    stretcher.set_rate(150);
    let mut output = Vec::new();
    feed(&mut stretcher, &input, &mut output);
    let before = output.len();
    stretcher.flush(&mut output);
    assert!(output.len() > before, "flush releases the held tail");
    assert_eq!(stretcher.latency_frames(), 0, "flush leaves nothing held");
    let after = output.len();
    stretcher.flush(&mut output);
    assert_eq!(output.len(), after, "a second flush has nothing to add");

    // The next stream starts clean: same output as a fresh stretcher.
    let mut fresh = Stretcher::new(STEREO);
    fresh.set_rate(150);
    let mut expected = Vec::new();
    feed(&mut fresh, &input, &mut expected);
    let mut next = Vec::new();
    feed(&mut stretcher, &input, &mut next);
    assert_eq!(next, expected);

    // Flush at 1x adds nothing.
    let mut bypass = Stretcher::new(STEREO);
    let mut output = Vec::new();
    feed(&mut bypass, &input, &mut output);
    bypass.flush(&mut output);
    assert_eq!(output, input);
}

#[test]
fn tempo_steady_state_does_not_grow_buffers() {
    let input = noise(48_000, STEREO, 17);
    for rate in [25, 100, 400] {
        let mut stretcher = Stretcher::new(STEREO);
        stretcher.set_rate(rate);
        let capacities = |s: &Stretcher| (s.input.capacity(), s.mono.capacity());
        let reserved = capacities(&stretcher);
        let mut output = Vec::with_capacity(input.len() * 4 + WINDOW * STEREO);
        feed(&mut stretcher, &input, &mut output);
        assert_eq!(capacities(&stretcher), reserved, "rate {rate}");
    }
}

/// CPU cost of one second of 4x output (four seconds of 48 kHz stereo input) in
/// 480-frame blocks. A measurement, not a check: run on demand with
/// `--run-ignored only --no-capture` and read the printed figure.
#[test]
#[ignore = "timing measurement, prints a figure"]
fn tempo_cpu_cost_at_4x() {
    const ROUNDS: u32 = 20;
    let input = noise(4 * SAMPLE_RATE as usize, STEREO, 23);
    let mut output = Vec::with_capacity(input.len());
    let started = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let mut stretcher = Stretcher::new(STEREO);
        stretcher.set_rate(MAX_RATE);
        output.clear();
        feed(&mut stretcher, &input, &mut output);
    }
    let per_second = started.elapsed() / ROUNDS;
    let seconds = output.len() as f64 / STEREO as f64 / f64::from(SAMPLE_RATE);
    println!(
        "tempo 4x: {per_second:?} CPU for {seconds:.3} s of output ({:.3} % of one core)",
        per_second.as_secs_f64() / seconds * 100.0
    );
}

#[test]
fn timeline_is_continuous_across_rate_changes() {
    let mut timeline = Timeline::new(1_000, 5_000, RATE_ONE);
    timeline.set_rate_at(2_000, 250);
    timeline.set_rate_at(2_400, 25);
    assert_eq!(timeline.media_at(1_500), 5_500);
    assert_eq!(timeline.media_at(2_000), 6_000);
    assert_eq!(timeline.media_at(2_400), 7_000);
    assert_eq!(timeline.media_at(2_800), 7_100);
    assert_eq!(timeline.rate_at(2_399), 250);
    assert_eq!(timeline.next_after(2_100).map(|s| s.output), Some(2_400));
}

#[test]
fn hundredths_do_not_drift() {
    // 1.01x over one hour at 48 kHz: exactly floor(n * 101 / 100).
    let frames = 48_000 * 3_600;
    let timeline = Timeline::new(0, 0, 101);
    assert_eq!(timeline.media_at(frames), frames * 101 / 100);
}

#[test]
fn forget_keeps_the_segment_in_effect() {
    let mut timeline = Timeline::new(0, 0, RATE_ONE);
    timeline.set_rate_at(100, 200);
    timeline.set_rate_at(300, 50);
    timeline.forget_before(250);
    assert_eq!(timeline.segments().len(), 2);
    assert_eq!(timeline.media_at(250), 400);
}
