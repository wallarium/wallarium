//! A first-party JavaScript file over 4 MiB is delivered, executed to its final statement and painted.
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    CefConfig, CefDocumentState, CefInstance, CefLifetime, CefPoll, CefViewport, OwnedPaint,
    WebAssets,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-large-native-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/large-script");
        std::fs::copy(source.join("index.html"), path.join("index.html")).unwrap();
        let mut script = File::create(path.join("large.js")).unwrap();
        script.write_all(b"/*").unwrap();
        let chunk = [b'x'; 65536];
        for _ in 0..80 {
            script.write_all(&chunk).unwrap();
        }
        script.write_all(b"*/\n").unwrap();
        script
            .write_all(&std::fs::read(source.join("end.js")).unwrap())
            .unwrap();
        assert!(script.metadata().unwrap().len() > 4 * 1024 * 1024);
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn literal(frame: &OwnedPaint) -> bool {
    assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
    assert_eq!(frame.pixels.len(), 128 * 96 * 4);
    frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| *pixel == [223, 109, 23, 255])
}
#[test]
#[ignore = "requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU"]
fn large_valid_script_final_statement_paints_literal_pixels_and_stops() {
    let fixture = Fixture::new();
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let config = CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(
            std::env::var_os("WLR_CEF_RUNTIME")
                .expect("WLR_CEF_RUNTIME names the pinned CEF runtime"),
        ),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
    .unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&fixture.0, "index.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let frame = loop {
        assert!(
            Instant::now() < until,
            "large final-statement pixel deadline: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("large script provider")
        {
            CefPoll::Frame(frame) => {
                let current = matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().document_state(),CefDocumentState::Ready{identity,through_sequence} if frame.source_identity()==Some(identity)&&frame.sequence>=through_sequence);
                if current && literal(&frame) {
                    break frame;
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("stopped before final statement"),
        }
    };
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
            .all(|pixel| *pixel == [23, 109, 223, 255])
    );
    let sequence = frame.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(frame)
        .unwrap();
    session.stop().expect("normal large-script CEF retirement");
    session.stop().expect("idempotent retirement");
    println!(
        "LARGE_SCRIPT firstparty end-of-payload5MiB JS executed; literal128x96 BGRA+GPU RGBA exact; sequence={sequence}; normalstop. No Unity/blob/Wasm/performance/scanout claim."
    );
}
