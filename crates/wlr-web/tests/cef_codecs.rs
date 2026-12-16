//! Native codec evidence requires decoded PCM from the public local-audio route.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_web::{CefConfig, CefInstance, CefPoll, Viewport, WebAssets};

const SAMPLE_RATE: u64 = 48_000;
const SAMPLES_PER_SECOND: usize = 48_000 * 2;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-codecs")
}

fn configuration() -> CefConfig {
    let runtime = PathBuf::from(
        std::env::var_os("WLR_CEF_RUNTIME").expect("explicit exact CEF135 runtime is required"),
    );
    CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("trusted exact native helper and runtime")
        .with_local_audio()
}

fn amplitude(samples: &[f32], frequency: f64, channel: usize) -> f64 {
    let mut real = 0.0;
    let mut imaginary = 0.0;
    for (index, frame) in samples.as_chunks::<2>().0.iter().enumerate() {
        let phase = std::f64::consts::TAU * frequency * index as f64 / SAMPLE_RATE as f64;
        real += f64::from(frame[channel]) * phase.cos();
        imaginary += f64::from(frame[channel]) * phase.sin();
    }
    real.hypot(imaginary) * 2.0 / (samples.len() / 2) as f64
}

fn decoded_stereo(entry: &str, codec: &str) {
    let assets = WebAssets::open(&fixture(), entry).expect("bounded authored codec project");
    let mut session = CefInstance::launch_project(
        &configuration(),
        assets,
        Viewport::new(128, 128).expect("small codec paint viewport"),
    )
    .expect("capped native local-audio project");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut next_service = Instant::now();
    let mut samples = Vec::with_capacity(SAMPLES_PER_SECOND + 960);
    let mut generation = None;
    let mut sequence = 0;
    let mut frames = 0u64;
    let mut paints = 0;
    while samples.len() < SAMPLES_PER_SECOND || paints == 0 {
        assert!(
            Instant::now() < deadline,
            "{codec}: actual decoded PCM/paint deadline; frames={frames}, paints={paints}: {}",
            session.diagnostics()
        );
        for _ in 0..8 {
            let Some(block) = session.poll_audio().expect("actual CEF callback PCM") else {
                break;
            };
            assert!(
                !block.samples.is_empty()
                    && block.samples.len() <= 960
                    && block.samples.len().is_multiple_of(2),
                "{codec}: nonempty stereo chunk at most480frames"
            );
            assert!(
                block
                    .samples
                    .iter()
                    .all(|value| value.is_finite() && (-1.0..=1.0).contains(value)),
                "{codec}: finite normalized decoded samples"
            );
            if let Some(active) = generation {
                assert_eq!(
                    block.generation, active,
                    "{codec}: stable stream generation"
                );
            } else {
                generation = Some(block.generation);
            }
            assert_eq!(
                block.sequence,
                sequence + 1,
                "{codec}: contiguous PCM chunks"
            );
            sequence = block.sequence;
            let expected = Duration::from_nanos(frames * 1_000_000_000 / SAMPLE_RATE);
            assert!(
                block.timestamp.abs_diff(expected) <= Duration::from_nanos(1),
                "{codec}: sample-count timestamp {:?} != {expected:?}",
                block.timestamp
            );
            frames += block.samples.len() as u64 / 2;
            // Bound this test's memory independently of media duration and decoder padding.
            let remaining = SAMPLES_PER_SECOND.saturating_sub(samples.len());
            samples.extend_from_slice(&block.samples[..remaining.min(block.samples.len())]);
        }
        if let CefPoll::Frame(frame) = session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("paint alongside codec PCM")
        {
            assert_eq!((frame.width, frame.height), (128, 128));
            paints += 1;
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(frame)
                .expect("return immutable canvas");
        }
        next_service += Duration::from_millis(8);
        std::thread::sleep(next_service.saturating_duration_since(Instant::now()));
    }
    // The encoded file is two seconds. Use only the first capture second, excluding
    // its first100ms for startup/codec delay; never combine phase-reset loop iterations.
    let signal = &samples[9_600..SAMPLES_PER_SECOND];
    let left = amplitude(signal, 440.0, 0);
    let right = amplitude(signal, 1760.0, 1);
    let cross_left = amplitude(signal, 1760.0, 0);
    let cross_right = amplitude(signal, 440.0, 1);
    let rms = |channel: usize| {
        (signal
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| f64::from(frame[channel]).powi(2))
            .sum::<f64>()
            / (signal.len() / 2) as f64)
            .sqrt()
    };
    println!(
        "{codec}: actual local media→CEF callback→public poll_audio: {frames}frames/{sequence}chunks, generation={generation:?}, paints={paints}, L440={left:.6}, R1760={right:.6}, crossL1760={cross_left:.6}, crossR440={cross_right:.6}, rmsL={:.6}, rmsR={:.6}",
        rms(0),
        rms(1)
    );
    session.stop().expect("owned codec helper/scope cleanup");
    assert!(
        session.poll_audio().is_err(),
        "{codec}: no late PCM after stop"
    );
    assert!(
        left > 0.1 && right > 0.1,
        "{codec}: actual nonzero decoded tones"
    );
    assert!(
        left > cross_left * 10.0 && right > cross_right * 10.0,
        "{codec}: independent channels with correct frequency/order"
    );
    assert!(
        rms(0) > 0.05 && rms(1) > 0.05,
        "{codec}: substantial decoded PCM"
    );
}

#[test]
fn authored_codec_assets_are_tiny_and_identify_their_containers() {
    for (entry, asset, magic) in [
        ("mp3.html", "tone.mp3", &b"ID3"[..]),
        ("vorbis.html", "tone.ogg", &b"OggS"[..]),
        ("flac.html", "tone.flac", &b"fLaC"[..]),
    ] {
        WebAssets::open(&fixture(), entry).expect("normal rooted authored entry");
        let bytes = std::fs::read(fixture().join(asset)).expect("authored codec asset");
        assert!(bytes.len() < 4 * 1024 * 1024);
        assert!(
            bytes.starts_with(magic),
            "{asset}: expected container signature"
        );
        if asset == "tone.ogg" {
            assert!(bytes.windows(7).any(|window| window == b"\x01vorbis"));
            assert!(!bytes.windows(8).any(|window| window == b"OpusHead"));
        }
    }
}

#[test]
#[ignore = "requires exact CEF135, local audio callback and sandbox; explicit WLR_CEF_RUNTIME"]
fn local_mp3_decodes_actual_independent_stereo_pcm() {
    decoded_stereo("mp3.html", "MP3");
}

#[test]
#[ignore = "requires exact CEF135, local audio callback and sandbox; explicit WLR_CEF_RUNTIME"]
fn local_ogg_vorbis_decodes_actual_independent_stereo_pcm() {
    decoded_stereo("vorbis.html", "Ogg Vorbis");
}

#[test]
#[ignore = "requires exact CEF135, local audio callback and sandbox; explicit WLR_CEF_RUNTIME"]
fn local_flac_decodes_actual_independent_stereo_pcm() {
    decoded_stereo("flac.html", "FLAC");
}
