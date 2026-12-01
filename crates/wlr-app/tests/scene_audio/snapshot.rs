//! Public Content range -> production snapshot callers; no native device/GPU.
use super::*;
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    num::NonZeroU64,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new(bytes: &[u8]) -> Self {
        // Checkout filesystem; `artifacts/` is git-ignored and may not exist yet.
        let parent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../artifacts");
        fs::create_dir_all(&parent).unwrap();
        let root = parent.canonicalize().unwrap().join(format!(
            "app-audio-range-caller-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        fs::write(
            root.join("project.json"),
            br#"{"type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
        fs::write(
            root.join("scene.json"),
            br#"{"objects":[{"sound":["source.bin"],"playbackmode":"single","volume":1}] }"#,
        )
        .unwrap();
        fs::write(root.join("source.bin"), bytes).unwrap();
        Self(root)
    }
    fn source(&self) -> wlr_content::OwnedAudioRange {
        wlr_content::load_scene_sounds(&self.0, None)
            .unwrap()
            .remove(0)
            .assets
            .remove(0)
            .source
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn range_snapshot_caller_preserves_exact_bytes_seek_eof_readonly_and_authored_gain() {
    let bytes = b"authored range starts at decoder origin zero";
    let fixture = Fixture::new(bytes);
    let mut inputs = snapshot_inputs(
        vec![SnapshotSource {
            source: fixture.source(),
            looping: true,
            volume: 4.,
            random: None,
        }],
        &wlr_video::PrepareCancel::new(),
    )
    .unwrap();
    let input = inputs.pop().unwrap();
    assert!(input.looping);
    assert_eq!(input.volume, 4.);
    let mut file = input.input;
    let mut actual = Vec::new();
    file.read_to_end(&mut actual).unwrap();
    assert_eq!(actual, bytes);
    assert_eq!(file.read(&mut [0]).unwrap(), 0);
    file.seek(SeekFrom::Start(9)).unwrap();
    let mut middle = [0; 5];
    file.read_exact(&mut middle).unwrap();
    assert_eq!(&middle, &bytes[9..14]);
    assert_eq!(file.metadata().unwrap().nlink(), 0);
    assert!(file.write_all(b"bad").is_err());
    assert!(file.set_len(0).is_err());
}

#[test]
fn caller_refuses_cancelled_budget_invalid_gain_and_changed_source_before_decoder() {
    let fixture = Fixture::new(b"unchanged");
    let control = wlr_video::PrepareCancel::new();
    control.cancel();
    let error = snapshot_inputs(
        vec![SnapshotSource {
            source: fixture.source(),
            looping: false,
            volume: 1.,
            random: None,
        }],
        &control,
    )
    .unwrap_err();
    assert!(preparation_cancelled(&error));
    assert!(
        snapshot_inputs(
            vec![SnapshotSource {
                source: fixture.source(),
                looping: false,
                volume: f32::NAN,
                random: None,
            }],
            &wlr_video::PrepareCancel::new()
        )
        .is_err()
    );
    let source = fixture.source();
    fs::write(fixture.0.join("source.bin"), b"a changed and longer source").unwrap();
    assert!(
        snapshot_inputs(
            vec![SnapshotSource {
                source,
                looping: false,
                volume: 1.,
                random: None,
            }],
            &wlr_video::PrepareCancel::new()
        )
        .is_err()
    );
}

#[test]
fn ordinary_owned_failure_preserves_cancellation_after_actual_retirement() {
    let control = wlr_video::PrepareCancel::new();
    control.cancel();
    let failure =
        wlr_video::SceneSoundSession::prepare_owned_snapshot_cancellable(Vec::new(), &control)
            .unwrap_err();
    let error = retire_preparation_failure(failure);
    assert!(preparation_cancelled(&error));
    assert!(matches!(
        error.downcast_ref::<wlr_video::SceneSoundError>(),
        Some(wlr_video::SceneSoundError::Source {
            error: wlr_video::VideoError::Cancelled,
            ..
        })
    ));
}

#[test]
#[ignore = "ENV only: actual first-party WAV -> ordinary preparation worker -> FFmpeg CPU producer, no native device"]
fn ordinary_snapshot_worker_owns_ranges_and_emits_exact_real_pcm_then_joins() {
    const FRAMES: usize = 137;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + FRAMES as u32 * 4).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&48000u32.to_le_bytes());
    wav.extend_from_slice(&192000u32.to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(FRAMES as u32 * 4).to_le_bytes());
    let expected: Vec<f32> = (0..FRAMES)
        .flat_map(|index| {
            let value = 8000 + index as i16 * 17;
            wav.extend_from_slice(&value.to_le_bytes());
            wav.extend_from_slice(&(-value).to_le_bytes());
            [f32::from(value) / 32768., f32::from(-value) / 32768.]
        })
        .collect();
    let fixture = Fixture::new(&wav);
    let scene = wlr_content::Scene {
        draw_order: None,
        width: 1,
        height: 1,
        clear_color: [0.; 4],
        bloom: None,
        parallax: None,
        shake: None,
        images: Vec::new(),
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        sounds: wlr_content::load_scene_sounds(&fixture.0, None).unwrap(),
    };
    let mut sounds = SceneSounds::new(
        &scene,
        wlr_audio::PlaybackOptions::default(),
        crate::audio::GroupClient::cpu_held(),
    )
    .unwrap()
    .unwrap();
    drop(scene); // The worker owns explicit duplicate range descriptors.
    let mut prepared = sounds.prepare.take().unwrap().join().unwrap().unwrap();
    assert!(!sounds.prepared_for_activation());
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut actual = Vec::new();
    loop {
        assert!(Instant::now() < deadline);
        match producer.poll_block().unwrap() {
            wlr_video::ScenePcmPoll::Block(block) => {
                assert_eq!(block.first_media_frame, actual.len() as u64 / 2);
                actual.extend(block.samples);
            }
            wlr_video::ScenePcmPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            wlr_video::ScenePcmPoll::Eof => break,
        }
    }
    let mut cleanup_error = None;
    loop {
        match producer.poll_stop() {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                cleanup_error.get_or_insert(error);
            }
        }
        if !producer.retirement_pending() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(cleanup_error.is_none() && !producer.retirement_pending());
    assert_eq!(
        actual, expected,
        "every real short tail sample, no pad/drop/gain fit"
    );
    assert_eq!(actual.len(), FRAMES * 2);
}

#[test]
fn random_playlist_identity_is_content_derived_and_only_for_random_mode() {
    let fixture = Fixture::new(b"track");
    fs::write(fixture.0.join("other.bin"), b"other").unwrap();
    let load = |objects: &str| {
        fs::write(
            fixture.0.join("scene.json"),
            format!(r#"{{"objects":{objects}}}"#),
        )
        .unwrap();
        wlr_content::load_scene_sounds(&fixture.0, None).unwrap()
    };
    let authored = r#"[{"sound":["source.bin"],"playbackmode":"loop"},
        {"sound":["source.bin","other.bin"],"playbackmode":"random","mintime":1,"maxtime":5}]"#;
    let sounds = load(authored);
    assert_eq!(random_track(0, &sounds[0]), None);
    let first = random_track(1, &sounds[1]).expect("random object");
    assert_eq!((first.playlist, first.delay), (1, [1., 5.]));
    // Another load (another process of the group) derives the same schedule.
    assert_eq!(random_track(1, &load(authored)[1]), Some(first));
    // Different track order or object position gives a different seed.
    let swapped = load(
        r#"[{"sound":["other.bin","source.bin"],"playbackmode":"random","mintime":1,"maxtime":5}]"#,
    );
    assert_ne!(random_track(1, &swapped[0]).unwrap().seed, first.seed);
    assert_ne!(random_track(0, &sounds[1]).unwrap().seed, first.seed);
}
