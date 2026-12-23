mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_web::{AudioState, CefConfig, CefInstance, CefPoll, Viewport, WebAssets};

fn config() -> CefConfig {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit exact CEF runtime"));
    CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("trusted runtime")
}
fn pixel(frame: &wlr_web::OwnedPaint, x: usize, y: usize) -> &[u8] {
    &frame.pixels[(y * frame.width as usize + x) * 4..(y * frame.width as usize + x) * 4 + 4]
}
fn await_frame(
    session: &mut CefInstance,
    values: Option<(&[f32; 128], u64)>,
    matches: impl Fn(&wlr_web::OwnedPaint) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "authored audio pixels: {}",
            session.diagnostics()
        );
        if let Some((levels, generation)) = values {
            session
                .submit_spectrum(levels, generation, Instant::now())
                .expect("fresh bounded host spectrum");
        }
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("CEF native renderer stream")
        {
            CefPoll::Frame(frame) => {
                let matched = matches(&frame);
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return immutable canvas");
                if matched {
                    return;
                }
            }
            CefPoll::Stopped => panic!("stopped before audio oracle"),
            _ => std::thread::sleep(Duration::from_millis(3)),
        }
    }
}

#[test]
#[ignore = "requires exact CEF158, user scope and sandbox; explicit WLR_CEF_RUNTIME"]
fn registered_renderer_listener_has_stereo_order_freshness_pause_and_generations() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-listener");
    let assets = WebAssets::open(&fixture, "index.html").expect("authored fixture");
    let mut session = CefInstance::launch_project(
        &config(),
        assets,
        Viewport::new(128, 128).expect("viewport"),
    )
    .expect("capped project");
    await_frame(&mut session, None, |frame| {
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[0, 0, 0, 255])
    });
    session
        .set_spectrum_state(AudioState::Running, 10)
        .expect("independent monitor generation");
    let mut levels = [0.0; 128];
    levels[0] = 1.0;
    levels[63] = 0.5;
    levels[64] = 0.75;
    levels[127] = 0.25;
    await_frame(&mut session, Some((&levels, 10)), |frame| {
        pixel(frame, 0, 0) == [0, 0, 255, 255]
            && pixel(frame, 63, 64) == [0, 0, 255, 255]
            && pixel(frame, 63, 63) == [0, 0, 0, 255]
            && pixel(frame, 64, 32) == [255, 0, 0, 255]
            && pixel(frame, 64, 31) == [0, 0, 0, 255]
            && pixel(frame, 127, 96) == [255, 0, 0, 255]
            && pixel(frame, 127, 95) == [0, 0, 0, 255]
            && pixel(frame, 1, 127) == [0, 0, 0, 255]
    });
    let unavailable_at = Instant::now();
    // A source becoming unavailable is no submission, never fresh synthesized PCM.
    await_frame(&mut session, None, |frame| {
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[0, 0, 0, 255])
    });
    assert!(
        unavailable_at.elapsed() <= Duration::from_millis(700),
        "250ms freshness plus450ms paint/transport tolerance"
    );
    println!(
        "native unavailable→zero paint {:?};250msdataTTL+450mspaint/transporttolerance",
        unavailable_at.elapsed()
    );
    await_frame(&mut session, Some((&levels, 10)), |frame| {
        pixel(frame, 0, 0) == [0, 0, 255, 255]
    });
    session
        .set_spectrum_state(AudioState::Paused, 11)
        .expect("pause invalidates samples");
    assert!(
        !session
            .submit_spectrum(&levels, 10, Instant::now())
            .expect("old generation discarded")
    );
    await_frame(&mut session, None, |frame| {
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[0, 0, 0, 255])
    });
    session
        .set_spectrum_state(AudioState::Running, 12)
        .expect("resume requires fresh source");
    assert!(
        !session
            .submit_spectrum(&levels, 10, Instant::now())
            .expect("old generation rejected while Running")
    );
    assert!(
        session
            .submit_spectrum(&levels, 12, Instant::now() + Duration::from_secs(1))
            .is_err()
    );
    await_frame(&mut session, Some((&levels, 12)), |frame| {
        pixel(frame, 64, 32) == [255, 0, 0, 255]
    });
    session.stop().expect("clean renderer/native root teardown");
    assert!(
        session
            .submit_spectrum(&levels, 12, Instant::now())
            .is_err()
    );
}

#[test]
#[ignore = "requires exact CEF158/local audio capture, user scope and sandbox; explicit WLR_CEF_RUNTIME"]
fn html_local_wav_produces_contiguous_normalized_stereo_pcm_through_cef() {
    let root = support::audio_playback("wlr-cef-local-audio");
    let assets = WebAssets::open(root.path(), "index.html").expect("rooted local audio fixture");
    let mut session = CefInstance::launch_project(
        &config().with_local_audio(),
        assets,
        Viewport::new(1280, 720).expect("viewport"),
    )
    .expect("capped audio project");
    // The engine gives the first paint this long, and a bounded session ends
    // soon after it.
    let until = Instant::now() + wlr_web::CEF_FIRST_PAINT_BUDGET + Duration::from_secs(5);
    let mut samples = Vec::new();
    let mut sequence = 0;
    let mut generation = None;
    let mut frames = 0u64;
    let mut paints = 0;
    let mut next_service = Instant::now();
    while samples.len() < 96000 || paints == 0 {
        assert!(
            Instant::now() < until,
            "native PCM deadline: {}",
            session.diagnostics()
        );
        for _ in 0..8 {
            let Some(block) = session.poll_audio().expect("bounded actual CEF PCM pipe") else {
                break;
            };
            assert!(
                !block.samples.is_empty() && block.samples.len() <= 960,
                "host chunk at most10ms"
            );
            assert!(
                block
                    .samples
                    .iter()
                    .all(|sample| sample.is_finite() && (-1.0..=1.0).contains(sample)),
                "finite normalized PCM"
            );
            if let Some(active) = generation {
                assert_eq!(block.generation, active, "one contiguous native stream");
            } else {
                generation = Some(block.generation);
            }
            assert_eq!(
                block.sequence,
                sequence + 1,
                "no hidden dropped host chunks"
            );
            sequence = block.sequence;
            let expected = Duration::from_nanos(frames * 1_000_000_000 / 48000);
            assert!(
                block.timestamp.abs_diff(expected) <= Duration::from_nanos(1),
                "sample-count timeline {:?} vs {expected:?}",
                block.timestamp
            );
            frames += block.samples.len() as u64 / 2;
            samples.extend(block.samples);
        }
        // The shared decoder must preserve paints while the PCM consumer drains it.
        if let CefPoll::Frame(frame) = session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("paint alongside PCM")
        {
            assert_eq!((frame.width, frame.height), (1280, 720));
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
    assert!(
        paints > 0,
        "actual maximum-extent paint progress alongside continuous PCM"
    );
    println!("8ms consumer service (up to8chunks/update), MAX paint progress: {paints} frames");
    // Keep the original first-second spectral window: HTML looping can restart
    // phase, so a whole multi-loop DFT would cancel an otherwise continuous tone.
    let signal = &samples[9600..96000]; // exclude capture startup silence/transient
    let amplitude = |frequency: f64, channel: usize| {
        let mut real = 0.0;
        let mut imaginary = 0.0;
        for (index, frame) in signal.as_chunks::<2>().0.iter().enumerate() {
            let phase = std::f64::consts::TAU * frequency * index as f64 / 48000.0;
            real += f64::from(frame[channel]) * phase.cos();
            imaginary += f64::from(frame[channel]) * phase.sin();
        }
        (real * real + imaginary * imaginary).sqrt() * 2.0 / (signal.len() / 2) as f64
    };
    let left = amplitude(440.0, 0);
    let right = amplitude(1760.0, 1);
    println!(
        "actual HTML WAV→CEF planar callback→owned IPC: {frames}continuousframes/{sequence}chunks; L440={left:.6},R1760={right:.6},crossL1760={:.6},crossR440={:.6}",
        amplitude(1760.0, 0),
        amplitude(440.0, 1)
    );
    assert!(left > 0.1 && right > 0.1, "actual authored stereo tones");
    assert!(
        left > amplitude(1760.0, 0) * 10.0 && right > amplitude(440.0, 1) * 10.0,
        "L/R order and low cross-channel leakage"
    );
    session.stop().expect("clean audio callbacks/CEF barrier");
    assert!(session.poll_audio().is_err(), "no late PCM after stop");
}

#[test]
#[ignore = "requires exact CEF158/local audio capture, user scope and sandbox; explicit WLR_CEF_RUNTIME"]
fn stalled_pcm_reader_fails_explicitly_and_stop_rejects_late_audio() {
    let root = support::audio_playback("wlr-cef-slow-pcm");
    let assets = WebAssets::open(root.path(), "index.html").expect("rooted assets");
    let mut session = CefInstance::launch_project(
        &config().with_local_audio(),
        assets,
        Viewport::new(128, 96).expect("viewport"),
    )
    .expect("owned audio session");
    let until = Instant::now() + Duration::from_secs(8);
    while session
        .poll_audio()
        .expect("positive PCM before stalling")
        .is_none()
    {
        assert!(Instant::now() < until, "positive PCM deadline");
        std::thread::sleep(Duration::from_millis(2));
    }
    // Leave both host channels unread: kernel pipe plus queued/inflight PCM must
    // fill the fixed200ms producer FIFO, rather than replacing audio silently.
    std::thread::sleep(Duration::from_millis(500));
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        match session.poll_audio() {
            Err(error) => {
                assert!(
                    error.to_string().contains("PCM") || session.diagnostics().contains("PCM"),
                    "explicit bounded audio failure: {error}"
                );
                break;
            }
            Ok(_) => {
                assert!(
                    Instant::now() < until,
                    "stalled PCM must terminate explicitly"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    session
        .stop()
        .expect("idempotent owned cleanup after terminal overflow");
    assert!(
        session.poll_audio().is_err(),
        "no late audio after terminal stop"
    );
}
