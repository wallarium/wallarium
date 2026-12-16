//! Finite capture-after-dispatch byte controls, NOT Chromium commit certificates.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    AudioState, CefActivationState, CefConfig, CefInstance, CefLifetime, CefPoll, CefViewport,
    OwnedPaint, WebAssets,
};
fn launch(entry: &str) -> CefInstance {
    let config = CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit pinned runtime")),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/activation-capture");
    CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&root, entry).unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap()
}
fn literal(frame: &OwnedPaint, color: [u8; 4]) -> bool {
    assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
    assert_eq!(frame.pixels.len(), 128 * 96 * 4);
    frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| *pixel == color)
}
fn gpu_equal(gpu: &Gpu, renderer: &mut FrameRenderer, frame: &OwnedPaint) {
    renderer
        .upload(
            gpu,
            CpuFrameView {
                pixels: &frame.pixels,
                width: frame.width,
                height: frame.height,
                stride: frame.stride,
                timestamp: frame.timestamp,
                format: PixelFormat::Bgra8,
                alpha: AlphaMode::Opaque,
                color: ColorSpace::Srgb,
            },
        )
        .unwrap();
    let rgba = renderer.capture(gpu, [frame.width, frame.height]).unwrap();
    assert_eq!(rgba.len(), frame.pixels.len());
    for (rgba, bgra) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0)
    {
        assert_eq!(*rgba, [bgra[2], bgra[1], bgra[0], bgra[3]]);
    }
}
fn qualifier(session: &mut CefInstance, captured: bool) -> OwnedPaint {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            Instant::now() < deadline,
            "activation: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        {
            CefPoll::Frame(frame) => {
                let identity = frame.source_identity().unwrap();
                match session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .activation_state()
                {
                    CefActivationState::Captured(receipt) => {
                        if let Some(actual) = frame.activation_receipt() {
                            assert!(captured);
                            assert_eq!(actual, receipt);
                            assert_eq!(receipt.frame_identity(), identity);
                            assert_eq!(
                                receipt.sequence(),
                                frame.sequence,
                                "EXACT qualifier, never >="
                            );
                            return frame;
                        }
                    }
                    CefActivationState::NoListenerReady {
                        identity: current,
                        through_sequence,
                    } => {
                        assert!(frame.activation_receipt().is_none());
                        if !captured && identity == current && frame.sequence >= through_sequence {
                            return frame;
                        }
                    }
                    CefActivationState::Pending(_) => assert!(
                        frame.activation_receipt().is_none(),
                        "witness cannot lag exact static FULL"
                    ),
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("silent activation stop"),
        }
    }
}
#[test]
#[ignore = "coordinated CEF/GPU slot and WLR_CEF_RUNTIME only"]
fn exact_capture_full_upload_then_ordinary_stream_has_no_inherited_receipt() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = launch("index.html");
    let capture = qualifier(&mut session, true);
    assert!(literal(&capture, [0, 0, 255, 255]));
    gpu_equal(&gpu, &mut renderer, &capture);
    let receipt = capture.activation_receipt().unwrap();
    let identity = capture.source_identity();
    for _ in 0..3 {
        assert_eq!(
            session
                .view(wlr_web::CefViewId::FIRST)
                .unwrap()
                .activation_state(),
            CefActivationState::Captured(receipt)
        );
    }
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(capture)
        .unwrap();
    session.set_spectrum_state(AudioState::Running, 1).unwrap();
    let mut bands = [0.; 128];
    bands[0] = 0.75;
    assert!(session.submit_spectrum(&bands, 1, Instant::now()).unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "ordinary stream: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        {
            CefPoll::Frame(frame) => {
                assert!(frame.activation_receipt().is_none());
                assert_eq!(frame.source_identity(), identity);
                assert!(frame.sequence > receipt.sequence());
                assert_eq!(
                    session
                        .view(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .activation_state(),
                    CefActivationState::Captured(receipt)
                );
                let green = literal(&frame, [0, 255, 0, 255]);
                if green {
                    gpu_equal(&gpu, &mut renderer, &frame);
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                if green {
                    break;
                }
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("ordinary stream stopped"),
        }
    }
    session.stop().unwrap();
    println!(
        "ACTIVATION exact post-dispatch PNG FULL/literal/GPU -> ordinary None receipt PASS; no commit/scanout claim"
    );
}
#[test]
#[ignore = "coordinated CEF/GPU slot and WLR_CEF_RUNTIME only"]
fn static_noop_black_capture_and_settled_no_listener_complete_without_natural_wait() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    for (entry, captured) in [("noop.html", true), ("black.html", false)] {
        let mut session = launch(entry);
        let frame = qualifier(&mut session, captured);
        assert!(literal(&frame, [0, 0, 0, 255]));
        gpu_equal(&gpu, &mut renderer, &frame);
        let state = session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .activation_state();
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .unwrap();
        let deadline = Instant::now() + Duration::from_millis(700);
        while Instant::now() < deadline {
            match session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap()
            {
                CefPoll::Frame(frame) => {
                    assert!(frame.activation_receipt().is_none());
                    assert!(literal(&frame, [0, 0, 0, 255]));
                    session
                        .view_mut(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .unwrap();
                }
                CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                CefPoll::Stopped => panic!("static activation stopped"),
            }
            assert_eq!(
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .activation_state(),
                state,
                "idempotent witness; NoListener retries must not reprepare"
            );
        }
        session.stop().unwrap();
    }
    println!(
        "ACTIVATION actual static/no-op black and one-time NoListener progress FULL/GPU PASS;700ms observed stability only"
    );
}
