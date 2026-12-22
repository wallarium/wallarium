//! Future native URL execution proof; run only after the readiness packet is
//! accepted and root assigns a separate frozen CEF/GPU slot.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{CefConfig, CefInstance, CefLifetime, CefPoll, CefViewport, WebAssets};

#[test]
#[ignore = "separate coordinated CEF158/GPU native slot after readiness acceptance"]
fn spaces_unicode_and_literal_percent_resources_execute_in_their_exact_namespace() {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit matching CEF runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .unwrap()
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(20)))
        .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/url-paths");
    let gpu = Gpu::new(Gpu::instance(), None).expect("root-owned native GPU slot");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&root, "入口 % start.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let mut sequence = 0;
    for phase in ["first", "catch-up"] {
        let until = Instant::now() + Duration::from_secs(10);
        let frame = loop {
            assert!(
                Instant::now() < until,
                "URL literal deadline: {}",
                session.diagnostics()
            );
            match session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("rooted URL execution")
            {
                CefPoll::Frame(frame) => break frame,
                CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                CefPoll::Stopped => panic!("stopped before authored URL proof"),
            }
        };
        assert_eq!([frame.width, frame.height], [128, 96]);
        assert_eq!(frame.stride, 128 * 4);
        assert_eq!(frame.pixels.len(), 128 * 96 * 4);
        assert_eq!(
            frame.generation,
            session
                .view(wlr_web::CefViewId::FIRST)
                .unwrap()
                .generation()
        );
        assert!(frame.sequence > sequence);
        sequence = frame.sequence;
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [157, 79, 19, 255]),
            "all15 blocking scripts must execute, without skipping initial red/background"
        );
        renderer
            .upload(
                &gpu,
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
        let rgba = renderer.capture(&gpu, [128, 96]).unwrap();
        assert_eq!(rgba.len(), frame.pixels.len());
        assert!(
            rgba.as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [19, 79, 157, 255])
        );
        println!("URL namespace {phase} seq={sequence} literal15scripts + exactGPU PASS");
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .unwrap();
    }
    session.stop().expect("bounded URL test retirement");
}
