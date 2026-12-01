//! Snapshot-profile admission controls; sparse metadata inputs are not media proofs.
use super::*;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicU64,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
const MIB: u64 = 1 << 20;
const ADMITTED: &str = "metadata admitted to controlled probe";

struct Sources {
    directory: PathBuf,
    next_file: usize,
}
impl Sources {
    fn new() -> Self {
        Self::in_directory(&std::env::temp_dir())
    }
    fn in_directory(parent: &Path) -> Self {
        let directory = parent.join(format!(
            "wlr-video-snapshot-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        Self {
            directory,
            next_file: 0,
        }
    }
    fn create(&mut self) -> (PathBuf, File) {
        let path = self.directory.join(format!("source-{}", self.next_file));
        self.next_file += 1;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        (path, file)
    }
    fn input(&mut self, len: u64) -> SceneSoundInput {
        let (path, file) = self.create();
        // Sparse logical lengths exercise admission without payload allocation/copy.
        file.set_len(len).unwrap();
        drop(file);
        SceneSoundInput {
            input: File::open(path).unwrap(),
            looping: false,
            volume: 1.,
            random: None,
        }
    }
    fn inputs(&mut self, lengths: &[u64]) -> Vec<SceneSoundInput> {
        lengths.iter().map(|len| self.input(*len)).collect()
    }
    fn bytes(&mut self, bytes: &[u8]) -> SceneSoundInput {
        let (path, mut file) = self.create();
        file.write_all(bytes).unwrap();
        drop(file);
        SceneSoundInput {
            input: File::open(path).unwrap(),
            looping: false,
            volume: 1.,
            random: None,
        }
    }
}
impl Drop for Sources {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.directory).unwrap();
    }
}

fn admission(
    inputs: Vec<SceneSoundInput>,
    profile: SceneSoundPreparationProfile,
    control: &crate::PrepareCancel,
) -> (SceneSoundPrepareFailure, usize) {
    let mut probes = 0;
    let failure =
        SceneSoundSession::prepare_owned_profile_with(inputs, control, profile, |_, _| {
            probes += 1;
            Err(VideoError::Protocol(ADMITTED).into())
        })
        .unwrap_err();
    (failure, probes)
}
fn admitted(failure: &SceneSoundPrepareFailure) -> bool {
    matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 0,
            error: VideoError::Protocol(ADMITTED)
        }
    )
}

#[test]
fn snapshot_profile_preserves_legacy_source_and_selected_64_mib_limits() {
    for lengths in [vec![64 * MIB + 1], vec![32 * MIB + 1, 32 * MIB]] {
        let mut sources = Sources::new();
        let (failure, probes) = admission(
            sources.inputs(&lengths),
            SceneSoundPreparationProfile::Compatibility,
            &crate::PrepareCancel::new(),
        );
        assert_eq!(
            probes, 0,
            "legacy profile must reject before any probe: {lengths:?}"
        );
        assert!(matches!(
            failure.error(),
            SceneSoundError::Input("source exceeds 64 MiB" | "sources exceed 64 MiB")
        ));
        assert!(!failure.retirement_pending());
    }
}

#[test]
fn snapshot_profile_legacy_exact_64_mib_still_reaches_controlled_probe() {
    for lengths in [vec![64 * MIB], vec![32 * MIB, 32 * MIB]] {
        let mut sources = Sources::new();
        let (failure, probes) = admission(
            sources.inputs(&lengths),
            SceneSoundPreparationProfile::Compatibility,
            &crate::PrepareCancel::new(),
        );
        assert_eq!(probes, 1);
        assert!(admitted(&failure));
    }
}

#[test]
fn snapshot_profile_exact_128_source_and_256_selected_reach_controlled_probe() {
    for lengths in [vec![128 * MIB], vec![128 * MIB, 128 * MIB], vec![1; 8]] {
        let mut sources = Sources::new();
        let (failure, probes) = admission(
            sources.inputs(&lengths),
            SceneSoundPreparationProfile::Snapshot,
            &crate::PrepareCancel::new(),
        );
        assert_eq!(probes, 1);
        assert!(
            admitted(&failure),
            "metadata admission is not successful media preparation: {lengths:?}"
        );
        assert!(!failure.retirement_pending());
    }
}

#[test]
fn snapshot_profile_oversized_later_source_and_selected_sum_refuse_before_first_probe() {
    for (lengths, message) in [
        (vec![1, 128 * MIB + 1], "snapshot source exceeds 128 MiB"),
        (
            vec![128 * MIB, 128 * MIB, 1],
            "snapshot sources exceed 256 MiB",
        ),
    ] {
        let mut sources = Sources::new();
        let (failure, probes) = admission(
            sources.inputs(&lengths),
            SceneSoundPreparationProfile::Snapshot,
            &crate::PrepareCancel::new(),
        );
        assert_eq!(
            probes, 0,
            "all selected metadata must precede the first probe"
        );
        assert!(matches!(failure.error(), SceneSoundError::Input(actual) if *actual == message));
    }
}

#[test]
fn snapshot_profile_count_and_authored_gain_limits_match_compatibility() {
    for profile in [
        SceneSoundPreparationProfile::Compatibility,
        SceneSoundPreparationProfile::Snapshot,
    ] {
        for count in [0, 9] {
            let mut sources = Sources::new();
            let (failure, probes) = admission(
                sources.inputs(&vec![1; count]),
                profile,
                &crate::PrepareCancel::new(),
            );
            assert_eq!(probes, 0);
            assert!(matches!(
                failure.error(),
                SceneSoundError::Input("requires one to eight sounds")
            ));
        }
        for gain in [f32::NAN, f32::INFINITY, -0.1, 4.01] {
            let mut sources = Sources::new();
            let mut inputs = sources.inputs(&[1, 1]);
            inputs[1].volume = gain;
            let (failure, probes) = admission(inputs, profile, &crate::PrepareCancel::new());
            assert_eq!(probes, 0);
            assert!(matches!(
                failure.error(),
                SceneSoundError::Input("gain must be finite in [0,4]")
            ));
        }
    }
}

#[test]
fn snapshot_profile_regular_nonempty_metadata_for_every_source_precedes_probe() {
    let mut sources = Sources::new();
    let inputs = vec![sources.input(1), sources.input(0)];
    let (failure, probes) = admission(
        inputs,
        SceneSoundPreparationProfile::Snapshot,
        &crate::PrepareCancel::new(),
    );
    assert_eq!(probes, 0);
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 1,
            error: VideoError::Limit("video file size")
        }
    ));

    let inputs = vec![
        sources.input(1),
        SceneSoundInput {
            input: File::open(&sources.directory).unwrap(),
            looping: false,
            volume: 1.,
            random: None,
        },
    ];
    let (failure, probes) = admission(
        inputs,
        SceneSoundPreparationProfile::Snapshot,
        &crate::PrepareCancel::new(),
    );
    assert_eq!(probes, 0);
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 1,
            error: VideoError::Unsupported("video input must be a regular file")
        }
    ));
}

#[test]
fn snapshot_profile_cancelled_original_control_refuses_before_metadata_admission() {
    let mut sources = Sources::new();
    let control = crate::PrepareCancel::new();
    let shared = control.clone();
    control.cancel();
    let (failure, probes) = admission(
        sources.inputs(&[128 * MIB]),
        SceneSoundPreparationProfile::Snapshot,
        &shared,
    );
    assert_eq!(probes, 0);
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 0,
            error: VideoError::Cancelled
        }
    ));
    assert!(matches!(shared.check(), Err(VideoError::Cancelled)));
}

#[test]
fn snapshot_profile_partial_probe_failure_retains_first_decoder_and_pcm() {
    let mut sources = Sources::new();
    let (decoder, release) =
        crate::audio::controlled_first_audio(Ok(AudioPoll::Block(crate::AudioBlock {
            samples: vec![0.25; 960],
            source_pts_ns: 0,
        })));
    let mut first = Some(decoder);
    let mut probes = 0;
    let mut failure = SceneSoundSession::prepare_owned_profile_with(
        sources.inputs(&[128 * MIB, 128 * MIB]),
        &crate::PrepareCancel::new(),
        SceneSoundPreparationProfile::Snapshot,
        |_, _| {
            probes += 1;
            match first.take() {
                Some(decoder) => Ok(AudioSource::Decoder(decoder)),
                None => Err(VideoError::Protocol("second snapshot controlled failure").into()),
            }
        },
    )
    .unwrap_err();
    let retained = failure.retirement_pending();
    let prefix = failure.prepared.sounds.as_ref().unwrap()[0].pcm.len();
    let first_retirement = failure.poll_stop();
    release.send(()).unwrap();
    drain(&mut failure);
    assert_eq!(probes, 2);
    assert!(retained && prefix == 960);
    assert!(matches!(first_retirement, Ok(false)));
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 1,
            error: VideoError::Protocol("second snapshot controlled failure")
        }
    ));
    assert!(failure.poll_stop().unwrap());
}

fn drain(failure: &mut SceneSoundPrepareFailure) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let _ = failure.poll_stop();
        if !failure.retirement_pending() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "controlled snapshot owner must actually join"
        );
        std::thread::yield_now();
    }
}

#[test]
#[ignore = "ENV-only controlled media: real ffprobe/ffmpeg on a tiny synthetic readonly file"]
fn snapshot_tiny_wav_exact_pcm_seek_restart_and_owned_cleanup() {
    let parent = std::env::var_os("WLR_VIDEO_SNAPSHOT_TEST_DIR")
        .expect("ENV must select a verified disk-backed private test directory");
    let mut sources = Sources::in_directory(Path::new(&parent));
    let mut pcm = Vec::with_capacity(4800);
    for frame in 0..2400 {
        pcm.push(((frame * 37 % 12000) as i16) - 6000);
        pcm.push(((frame * 53 % 10000) as i16) - 5000);
    }
    let payload_bytes = u32::try_from(pcm.len() * 2).unwrap();
    let mut wav = Vec::with_capacity(44 + payload_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + payload_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes()); // integer PCM
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&48000_u32.to_le_bytes());
    wav.extend_from_slice(&192000_u32.to_le_bytes());
    wav.extend_from_slice(&4_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&payload_bytes.to_le_bytes());
    for sample in &pcm {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    let expected = pcm
        .iter()
        .map(|sample| f32::from(*sample) / 32768.)
        .collect::<Vec<_>>();
    let control = crate::PrepareCancel::new();
    control.check().unwrap();
    let mut input = sources.bytes(&wav);
    control.check().unwrap();
    assert!(
        input.input.write(&[0]).is_err(),
        "all writable snapshot owners are closed"
    );
    let mut prepared =
        SceneSoundSession::prepare_owned_snapshot_cancellable(vec![input], &control).unwrap();
    let sound = &mut prepared.sounds.as_mut().unwrap()[0];
    assert_eq!(
        sound.pcm.iter().copied().collect::<Vec<_>>(),
        expected[..960]
    );
    sound.decoder.seek_to_source(25_000_000).unwrap();
    let seek = crate::prepare::first_audio(&mut sound.decoder, &control).unwrap();
    assert_eq!(seek.source_pts_ns, 25_000_000);
    assert_eq!(seek.samples, expected[2400..3360]);
    sound.decoder.restart().unwrap();
    let restarted = crate::prepare::first_audio(&mut sound.decoder, &control).unwrap();
    assert_eq!(restarted.source_pts_ns, 0);
    assert_eq!(restarted.samples, expected[..960]);
    let mut failure =
        prepared.into_failure(SceneSoundError::Input("controlled snapshot retirement"));
    assert!(
        failure.retirement_pending(),
        "finished but unjoined is still owned"
    );
    drain(&mut failure);
    assert!(failure.poll_stop().unwrap());
}
