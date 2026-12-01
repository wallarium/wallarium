//! Random playlist through real FFmpeg decoders and the CPU producer mixer.
use super::*;
use crate::sound_playlist::{Next, Playlist};

fn tone(root: &std::path::Path, name: &str, frequency: u32, seconds: f32) -> File {
    let path = root.join(name);
    assert!(
        std::process::Command::new("/usr/bin/ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg(format!(
                "sine=frequency={frequency}:sample_rate=48000:duration={seconds}"
            ))
            .args(["-c:a", "pcm_s16le", "-n"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    File::open(path).unwrap()
}

fn mixed(producer: &mut SceneSoundProducer, frames: usize) -> Vec<f32> {
    let mut samples = Vec::with_capacity(frames * 2);
    let deadline = Instant::now() + Duration::from_secs(10);
    while samples.len() < frames * 2 {
        match producer.poll_block().unwrap() {
            ScenePcmPoll::Block(block) => samples.extend(block.samples),
            ScenePcmPoll::Pending => std::thread::yield_now(),
            ScenePcmPoll::Eof => panic!("a random playlist never ends"),
        }
        assert!(Instant::now() < deadline, "producer stalled");
    }
    samples.truncate(frames * 2);
    samples
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

#[test]
fn random_playlist_plays_one_track_at_a_time_with_silent_gaps() {
    let root = std::env::temp_dir().join(format!("wlr-sound-random-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let random = crate::RandomTrack {
        playlist: 0,
        delay: [0.05, 0.15],
        seed: 0x5eed,
    };
    let inputs = [(750, 0.2), (1500, 0.3), (3000, 0.25)]
        .into_iter()
        .enumerate()
        .map(|(index, (frequency, seconds))| SceneSoundInput {
            input: tone(&root, &format!("t{index}.wav"), frequency, seconds),
            looping: false,
            volume: 1.,
            random: Some(random),
        })
        .collect();
    let mut prepared = SceneSoundSession::prepare(inputs).unwrap();
    let lengths: Vec<u64> = prepared
        .sounds
        .as_ref()
        .unwrap()
        .iter()
        .map(|sound| sound.loop_frames.expect("random tracks are measured"))
        .collect();
    for (length, seconds) in lengths.iter().zip([0.2, 0.3, 0.25]) {
        assert!(
            length.abs_diff((seconds * 48_000.) as u64) < 1200,
            "{length}"
        );
    }
    // Independent schedule from the same policy: (track, start, end) by frame.
    let mut reference = Playlist::new(lengths.clone(), random.delay, random.seed).unwrap();
    let horizon = 96_000_u64;
    let mut plays = Vec::new();
    for track in 0..3 {
        let mut frame = 0;
        while frame < horizon {
            match reference.next_for(track, frame) {
                Next::Play(segment) => {
                    plays.push((track, segment.start, segment.end));
                    frame = segment.end;
                }
                Next::Silent { until } => frame = until,
            }
        }
    }
    plays.sort_by_key(|play| play.1);
    for pair in plays.windows(2) {
        assert!(pair[0].2 <= pair[1].1, "plays never overlap");
        assert_ne!(pair[0].0, pair[1].0, "no back-to-back repeat");
    }
    let mut producer = prepared
        .take_producer(NonZeroU64::new(5).unwrap(), 0)
        .unwrap();
    let pcm = mixed(&mut producer, horizon as usize);
    let window = |start: u64, end: u64| {
        let start = start.min(horizon) as usize * 2;
        let end = (end.min(horizon) as usize * 2).max(start);
        &pcm[start..end]
    };
    let mut silent_from = 0;
    for &(_, start, end) in &plays {
        if start + 4800 >= horizon {
            break;
        }
        // Margins absorb decoder seek granularity at the play edges.
        // FFmpeg sine amplitude is 1/8 (RMS ~0.088); gaps must be exact silence.
        let gap = window(silent_from + 480, start.saturating_sub(480));
        assert!(rms(gap) < 1e-3, "gap before {start}");
        assert!(
            rms(window(start + 480, end - 480)) > 0.05,
            "play {start}..{end} rms {}",
            rms(window(start + 480, end - 480)),
        );
        silent_from = end;
    }
    producer.stop().unwrap();

    // A nonzero origin inside a later play resumes that track mid-play.
    let (_, start, end) = plays[2];
    let mut prepared = SceneSoundSession::prepare(
        [(750, 0.2), (1500, 0.3), (3000, 0.25)]
            .into_iter()
            .enumerate()
            .map(|(index, (frequency, seconds))| SceneSoundInput {
                input: tone(&root, &format!("s{index}.wav"), frequency, seconds),
                looping: false,
                volume: 1.,
                random: Some(random),
            })
            .collect(),
    )
    .unwrap();
    let middle = start + (end - start) / 2;
    let mut producer = prepared
        .take_producer(NonZeroU64::new(6).unwrap(), middle)
        .unwrap();
    let pcm = mixed(&mut producer, 2400);
    assert!(rms(&pcm[960..]) > 0.05, "seek lands inside the play");
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn random_and_loop_together_or_mismatched_policy_are_refused() {
    let root = std::env::temp_dir().join(format!("wlr-sound-random-bad-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let random = crate::RandomTrack {
        playlist: 1,
        delay: [1., 5.],
        seed: 1,
    };
    let looping = SceneSoundSession::prepare(vec![SceneSoundInput {
        input: tone(&root, "a.wav", 750, 0.1),
        looping: true,
        volume: 1.,
        random: Some(random),
    }]);
    assert!(matches!(looping, Err(SceneSoundError::Input(_))));
    let mismatched = SceneSoundSession::prepare(vec![
        SceneSoundInput {
            input: tone(&root, "b.wav", 750, 0.1),
            looping: false,
            volume: 1.,
            random: Some(random),
        },
        SceneSoundInput {
            input: tone(&root, "c.wav", 750, 0.1),
            looping: false,
            volume: 1.,
            random: Some(crate::RandomTrack { seed: 2, ..random }),
        },
    ]);
    assert!(matches!(mismatched, Err(SceneSoundError::Input(_))));
    std::fs::remove_dir_all(root).unwrap();
}
