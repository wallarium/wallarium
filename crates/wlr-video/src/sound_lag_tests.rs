//! A lagging or failing source of the mixed path: the others keep playing,
//! it plays silence and then catches up its phase (decision
//! `audio/lagging-source-silence-catch-up`). Real FFmpeg decoders that are
//! never late on the test clock, which is the output: every latency is a
//! modelled one, so the result does not depend on the machine's load (decision
//! `audio/deterministic-regression-test-clock`).
use super::*;
use std::sync::atomic::AtomicU64;

/// The managed actor's reserve at 1x (`RESERVE_FRAMES`, ≈ 2.4 s): a producer
/// that holds back the mix longer than this underruns the output.
const RESERVE: u64 = 115_200;
const SECOND: u64 = 48_000;
/// Every file is longer than any test plays.
const LENGTH: u64 = 8 * SECOND;
const STEADY: f32 = 0.125;

/// Source 0 at media frame `n`: a ramp that never repeats inside 2048 frames
/// and is never zero, so a shifted, doubled or missing phase is visible.
fn ramp(n: u64) -> i16 {
    ((n % 2048 + 1) * 8) as i16
}

fn wav(path: &std::path::Path, sample: impl Fn(u64) -> (i16, i16)) {
    let data = LENGTH as u32 * 4;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&48_000_u32.to_le_bytes());
    bytes.extend_from_slice(&192_000_u32.to_le_bytes());
    bytes.extend_from_slice(&4_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for n in 0..LENGTH {
        let (left, right) = sample(n);
        bytes.extend_from_slice(&left.to_le_bytes());
        bytes.extend_from_slice(&right.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

/// Source 0 is the ramp, source 1 a steady 0.125; both play once, gain 1.
fn two_sources(tag: &str) -> (std::path::PathBuf, SceneSoundProducer, Arc<AtomicU64>) {
    let root = std::env::temp_dir().join(format!("wlr-sound-lag-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    wav(&root.join("ramp.wav"), |n| (ramp(n), -ramp(n)));
    wav(&root.join("steady.wav"), |_| (4096, 4096));
    let inputs = ["ramp.wav", "steady.wav"]
        .into_iter()
        .map(|name| SceneSoundInput {
            input: File::open(root.join(name)).unwrap(),
            looping: false,
            volume: 1.,
            random: None,
        })
        .collect();
    let mut prepared = SceneSoundSession::prepare(inputs).unwrap();
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    for sound in &mut producer.sounds {
        sound.decoder.never_late();
    }
    let clock = Arc::new(AtomicU64::new(0));
    producer.test_clock = Some(Arc::clone(&clock));
    (root, producer, clock)
}

/// Pulls blocks as the output consumes them: a block advances the clock by
/// its length, a Pending by 1 ms (the output keeps draining the reserve).
/// Returns the longest run of Pending in frames; a run as long as the reserve
/// fails the test (the output would underrun).
fn play(
    producer: &mut SceneSoundProducer,
    clock: &AtomicU64,
    out: &mut Vec<f32>,
    until: u64,
) -> u64 {
    let mut longest = 0;
    let mut run = 0;
    while (out.len() as u64 / 2) < until {
        match producer.poll_block().unwrap() {
            ScenePcmPoll::Block(block) => {
                assert_eq!(
                    block.first_media_frame,
                    out.len() as u64 / 2,
                    "contiguous media timeline"
                );
                clock.fetch_add(block.samples.len() as u64 / 2, Ordering::AcqRel);
                out.extend(block.samples);
                run = 0;
            }
            ScenePcmPoll::Pending => {
                clock.fetch_add(SECOND / 1000, Ordering::AcqRel);
                run += SECOND / 1000;
                longest = longest.max(run);
                assert!(
                    run < RESERVE,
                    "the producer held back the mix for {run} frames at media frame {} \
                     (the output reserve is {RESERVE})",
                    out.len() / 2
                );
            }
            ScenePcmPoll::Eof => panic!("both sources outlast the test"),
        }
    }
    longest
}

/// Media frames where source 0 was silent; every other frame must be the
/// exact mix of both sources at that frame (no shift, no doubling).
fn silent_frames(out: &[f32]) -> Vec<u64> {
    let mut silent = Vec::new();
    let (frames, _) = out.as_chunks::<2>();
    for (n, frame) in frames.iter().enumerate() {
        let n = n as u64;
        let ramp = f32::from(ramp(n)) / 32768.;
        let full = [ramp + STEADY, -ramp + STEADY];
        if (frame[0] - full[0]).abs() < 1e-6 && (frame[1] - full[1]).abs() < 1e-6 {
            continue;
        }
        assert!(
            (frame[0] - STEADY).abs() < 1e-6 && (frame[1] - STEADY).abs() < 1e-6,
            "frame {n}: {frame:?} is neither the mix {full:?} nor source 1 alone"
        );
        silent.push(n);
    }
    silent
}

fn one_run(silent: &[u64]) -> std::ops::Range<u64> {
    let (Some(&first), Some(&last)) = (silent.first(), silent.last()) else {
        panic!("source 0 was never silent");
    };
    assert_eq!(
        last - first + 1,
        silent.len() as u64,
        "one silent run, then the source is back in phase"
    );
    first..last + 1
}

/// Source 0 delivers no PCM for 3 s of output (longer than the reserve plus
/// the actor's underrun bound): the producer keeps the timeline going with
/// source 0 silent, source 1 keeps sounding, and once source 0 delivers again
/// it plays at the media position of the clock.
#[test]
fn a_stalled_source_is_silent_and_then_back_in_phase() {
    let (root, mut producer, clock) = two_sources("stall");
    let mut out = Vec::new();
    play(&mut producer, &clock, &mut out, SECOND);
    let release = clock.load(Ordering::Acquire) + 3 * SECOND;
    producer.sounds[0]
        .decoder
        .delay_start_until(Arc::clone(&clock), release);
    let longest = play(&mut producer, &clock, &mut out, 6 * SECOND);
    let silent = one_run(&silent_frames(&out));
    assert!(
        silent.start >= SECOND - 480 && silent.start < SECOND + SECOND / 10,
        "silent from where its PCM ran out: {silent:?}"
    );
    assert!(
        silent.end >= release - 3 * SECOND / 2 && silent.end < 5 * SECOND,
        "back once its decoder delivers: {silent:?}"
    );
    assert!(
        longest < saturating_frames(SCENE_SOURCE_STALL_BOUND) + SECOND / 5,
        "the mix waited {longest} frames for the source"
    );
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// FFmpeg of source 0 fails once: silent at once, restarted after the retry
/// delay at the clock position, then, after a cold start, in phase; nothing
/// fails.
#[test]
fn a_failed_source_restarts_in_phase() {
    let (root, mut producer, clock) = two_sources("fail");
    let mut out = Vec::new();
    play(&mut producer, &clock, &mut out, SECOND);
    // The clock runs ahead of the media by the Pending polls of the start.
    let failed_at = clock.load(Ordering::Acquire);
    let lead = failed_at - out.len() as u64 / 2;
    let retry = failed_at + SECOND;
    // The restarted FFmpeg delivers half a second of the clock after the
    // retry; the media it decoded meanwhile is dropped by `skip`.
    let delivers = retry + SECOND / 2;
    producer.sounds[0].decoder.fail_polls(1);
    producer.sounds[0]
        .decoder
        .delay_start_until(Arc::clone(&clock), delivers);
    play(&mut producer, &clock, &mut out, retry - lead - 480);
    assert!(
        producer.health[0].retry_at.is_some(),
        "no restart before the retry delay"
    );
    play(&mut producer, &clock, &mut out, 5 * SECOND);
    let silent = one_run(&silent_frames(&out));
    assert!(silent.start >= SECOND - 480 && silent.start < SECOND + SECOND / 10);
    // Dropping the backlog takes a few blocks of the clock, not wall time.
    assert!(
        silent.end >= delivers - lead && silent.end < delivers - lead + SECOND / 10,
        "back once the restarted decoder delivers at {}: {silent:?}",
        delivers - lead
    );
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// FFmpeg of source 0 fails on every restart: after the last attempt the
/// source stays silent and the producer keeps the timeline to the end.
#[test]
fn a_source_that_never_returns_stays_silent() {
    let (root, mut producer, clock) = two_sources("lost");
    let mut out = Vec::new();
    play(&mut producer, &clock, &mut out, SECOND);
    producer.sounds[0].decoder.fail_polls(u32::MAX);
    play(&mut producer, &clock, &mut out, 7 * SECOND);
    let silent = one_run(&silent_frames(&out));
    assert_eq!(silent.end, 7 * SECOND, "silent to the end: {silent:?}");
    assert!(producer.health[0].lost);
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
