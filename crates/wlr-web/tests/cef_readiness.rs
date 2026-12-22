//! Candidate-only startup proof. CPU tests do not certify compositor ordering.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{CefConfig, CefInstance, CefLifetime, CefPoll, CefViewport, OwnedPaint, WebAssets};

#[derive(Clone, Copy, Debug)]
enum Oracle {
    Corners,
    Solid([u8; 4]),
}

fn verify(frame: &OwnedPaint, oracle: Oracle, viewport: CefViewport, generation: u64) {
    assert_eq!([frame.width, frame.height], viewport.physical_size());
    assert_eq!(frame.generation, generation);
    assert_eq!(frame.stride, frame.width as usize * 4);
    assert_eq!(frame.pixels.len(), frame.stride * frame.height as usize);
    let sample = |x: usize, y: usize| {
        let offset = y * frame.stride + x * 4;
        <[u8; 4]>::try_from(&frame.pixels[offset..offset + 4]).expect("BGRA pixel")
    };
    match oracle {
        Oracle::Corners => {
            let right = frame.width as usize - 1;
            let bottom = frame.height as usize - 1;
            assert_eq!(sample(0, 0), [0, 0, 255, 255], "authored red top-left");
            assert_eq!(
                sample(right, 0),
                [0, 255, 0, 255],
                "authored green top-right"
            );
            assert_eq!(
                sample(0, bottom),
                [255, 0, 0, 255],
                "authored blue bottom-left"
            );
            assert_eq!(
                sample(right, bottom),
                [0, 255, 255, 255],
                "authored yellow bottom-right"
            );
            assert_eq!(sample(right / 2, bottom / 2), [157, 79, 19, 255]);
            assert!(
                frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255)
            );
        }
        Oracle::Solid(color) => assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == color),
            "first or subsequent frame must equal literal authored opaque BGRA {color:?}"
        ),
    }
}

fn next(session: &mut CefInstance, deadline: Instant) -> OwnedPaint {
    loop {
        assert!(
            Instant::now() < deadline,
            "first captured frame deadline: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("bounded candidate startup")
        {
            CefPoll::Frame(frame) => return frame,
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("stopped before first frame: {}", session.diagnostics()),
        }
    }
}

fn verify_gpu(gpu: &Gpu, renderer: &mut FrameRenderer, frame: &OwnedPaint) {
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
        .expect("shared uploader accepts immutable BGRA");
    let rgba = renderer
        .capture(gpu, [frame.width, frame.height])
        .expect("shared GPU readback");
    assert_eq!(rgba.len(), frame.pixels.len(), "exact full GPU byte length");
    for (actual, bgra) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0.iter())
    {
        assert_eq!(
            *actual,
            [bgra[2], bgra[1], bgra[0], bgra[3]],
            "exact RGBA/BGRA alpha roundtrip"
        );
    }
}

fn candidate(entry: &str, oracle: Oracle, resize: bool) {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit CEF158 runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("trusted exact helper/runtime")
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
        .expect("bounded native trial");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/readiness");
    // GPU initialization precedes CEF, so startup deadlines do not hide adapter work.
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit native GPU slot");
    let mut renderer =
        FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).expect("shared renderer");
    let view = CefViewport::new([128, 96], 150).expect("exact160x120 physical at DPR1.25");
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&root, entry).expect("first-party assets"),
        view,
    )
    .expect("capped isolated project");
    let mut first = next(&mut session, Instant::now() + Duration::from_secs(10));
    verify(
        &first,
        oracle,
        view,
        session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .generation(),
    );
    verify_gpu(&gpu, &mut renderer, &first);
    let mut sequence = first.sequence;
    println!(
        "STARTUP first entry={entry} sequence={sequence} generation={} physical={}x{} t={:?}",
        first.generation, first.width, first.height, first.timestamp
    );
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(first)
        .expect("return first immutable lease");
    let catchup = next(&mut session, Instant::now() + Duration::from_secs(10));
    assert!(
        catchup.sequence > sequence,
        "Q catch-up must actually arrive"
    );
    sequence = catchup.sequence;
    verify(
        &catchup,
        oracle,
        view,
        session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .generation(),
    );
    verify_gpu(&gpu, &mut renderer, &catchup);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(catchup)
        .expect("return startup catch-up lease");
    if resize {
        // Same-size generation changes must invalidate capture identity as well.
        for viewport in [
            view,
            CefViewport::new([160, 80], 150).expect("resize"),
            view,
        ] {
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .resize_viewport(viewport)
                .expect("new viewport generation");
            first = next(&mut session, Instant::now() + Duration::from_secs(10));
            assert!(first.sequence > sequence);
            sequence = first.sequence;
            verify(
                &first,
                oracle,
                viewport,
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .generation(),
            );
            verify_gpu(&gpu, &mut renderer, &first);
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(first)
                .expect("return resize lease");
            let catchup = next(&mut session, Instant::now() + Duration::from_secs(10));
            assert!(
                catchup.sequence > sequence,
                "resize Q catch-up must actually arrive"
            );
            sequence = catchup.sequence;
            verify(
                &catchup,
                oracle,
                viewport,
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .generation(),
            );
            verify_gpu(&gpu, &mut renderer, &catchup);
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(catchup)
                .expect("return resized catch-up lease");
        }
    }
    let until = Instant::now() + Duration::from_millis(700);
    while Instant::now() < until {
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("no delayed stale OnPaint rollback")
        {
            CefPoll::Frame(frame) => {
                assert!(frame.sequence > sequence);
                sequence = frame.sequence;
                verify(
                    &frame,
                    oracle,
                    view,
                    session
                        .view(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .generation(),
                );
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return quiet/late paint lease");
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("unexpected stop before no-rollback observation"),
        }
    }
    session.stop().expect("bounded close, shutdown, scope reap");
    println!(
        "STARTUP candidate entry={entry} P/catch-up/GPU/700ms-quiet/stop PASS; deliberate stale injection/navigation/error/presentation-failure paths remain unverified"
    );
}

#[test]
#[ignore = "requires coordinated CEF158/GPU native slot"]
fn cold_static_first_frame_and_generation_resizes_have_exact_pixels() {
    candidate("static.html", Oracle::Corners, true);
}
#[test]
#[ignore = "requires coordinated CEF158/GPU native slot"]
fn legitimate_all_black_static_needs_no_future_natural_paint() {
    candidate("black.html", Oracle::Solid([0, 0, 0, 255]), false);
}
#[test]
#[ignore = "requires coordinated CEF158/GPU native slot"]
fn blocking_load_resource_placeholder_is_never_first_ready_pixels() {
    candidate("delayed.html", Oracle::Solid([203, 117, 31, 255]), false);
}

// Native production geometry is a separate proof from the small lifecycle cases.
fn fullsize_session(root: &Path, entry: &str, timezone: &str) -> CefInstance {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit CEF158 runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("frozen production helper/runtime")
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
        .unwrap()
        .with_frame_rate(60)
        .unwrap()
        .with_timezone(timezone)
        .expect("explicit trusted timezone");
    CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(root, entry).expect("explicit rooted project"),
        CefViewport::new([2304, 1440], 150).unwrap(),
    )
    .expect("production-sized isolated capture")
}
fn fullsize_envelope(frame: &OwnedPaint, generation: u64) {
    assert_eq!([frame.width, frame.height], [2880, 1800]);
    assert_eq!(frame.generation, generation);
    assert_eq!(frame.stride, 2880 * 4);
    assert_eq!(frame.pixels.len(), 2880 * 1800 * 4);
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255)
    );
}
fn fullsize_literal(frame: &OwnedPaint, generation: u64) {
    fullsize_envelope(frame, generation);
    // Eight integral CSS pixels at DPR1.25 produce exactly ten physical pixels.
    // This oracle inspects every pixel, independently of the transfer/readback.
    for (index, actual) in frame.pixels.as_chunks::<4>().0.iter().enumerate() {
        let x = index % 2880;
        let y = index / 2880;
        let expected = match (x < 10, x >= 2870, y < 10, y >= 1790) {
            (true, _, true, _) => [0, 0, 255, 255],
            (_, true, true, _) => [0, 255, 0, 255],
            (true, _, _, true) => [255, 0, 0, 255],
            (_, true, _, true) => [0, 255, 255, 255],
            _ => [157, 79, 19, 255],
        };
        assert_eq!(*actual, expected, "independent authored BGRA at ({x},{y})");
    }
}
#[test]
#[ignore = "coordinated release CEF158/GPU slot; full physical2880x1800 literal oracle"]
fn production_extent_cold_first_frame_and_catchup_match_every_authored_pixel() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("coordinated GPU slot");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/readiness");
    let mut session = fullsize_session(&root, "static.html", "UTC");
    let mut sequence = 0;
    for phase in ["P", "catch-up"] {
        let frame = next(&mut session, Instant::now() + Duration::from_secs(10));
        assert!(frame.sequence > sequence);
        sequence = frame.sequence;
        fullsize_literal(
            &frame,
            session
                .view(wlr_web::CefViewId::FIRST)
                .unwrap()
                .generation(),
        );
        verify_gpu(&gpu, &mut renderer, &frame);
        println!(
            "FULLSIZE literal phase={phase} seq={} t={:?} requestedDIP=2304x1440 scale120=150 actual=2880x1800 CEF60 all-authored-pixels/GPU PASS",
            frame.sequence, frame.timestamp
        );
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .unwrap();
    }
    session.stop().expect("fullsize normal retirement");
}
#[test]
#[ignore = "explicit real Clock root/timezone/private PNG output; coordinated release CEF158/GPU slot"]
fn explicit_real_clock_first_frame_fullsize_nonblank_and_exact_gpu_transfer() {
    use image::ImageEncoder;
    let root = PathBuf::from(
        std::env::var_os("WLR_CEF_CLOCK_PROJECT_ROOT")
            .expect("explicit read-only real Clock project root"),
    );
    let entry = std::env::var("WLR_CEF_CLOCK_ENTRY").expect("explicit Clock entry");
    let timezone =
        std::env::var("WLR_CEF_CLOCK_TIMEZONE").expect("explicit trusted Clock timezone");
    let output = PathBuf::from(
        std::env::var_os("WLR_CEF_READINESS_OUTPUT").expect("explicit private proof directory"),
    );
    std::fs::create_dir_all(&output).expect("private proof directory");
    let gpu = Gpu::new(Gpu::instance(), None).expect("coordinated GPU slot");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = fullsize_session(&root, &entry, &timezone);
    let first = next(&mut session, Instant::now() + Duration::from_secs(10));
    fullsize_envelope(
        &first,
        session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .generation(),
    );
    // A deliberately limited nonblank control. This does not prove the authored
    // time/digits; the independent reviewer must inspect the first actual PNG.
    let bright = first
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 160 && pixel[1] > 160 && pixel[2] > 160)
        .count();
    let different = first
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| **pixel != [first.pixels[0], first.pixels[1], first.pixels[2], 255])
        .count();
    verify_gpu(&gpu, &mut renderer, &first);
    let rgba = renderer.capture(&gpu, [first.width, first.height]).unwrap();
    assert_eq!(rgba.len(), first.pixels.len());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output.join("clock-first-actual.png"))
        .expect("never overwrite previous proof");
    image::codecs::png::PngEncoder::new(file)
        .write_image(
            &rgba,
            first.width,
            first.height,
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    println!(
        "CLOCK FIRST seq={} generation={} t={:?} requestedDIP=2304x1440 scale120=150 actual=2880x1800 CEF60 timezone={timezone} bright={bright} nonflat={different}; first PNG requires independent authored visual review, not a time/digit oracle",
        first.sequence, first.generation, first.timestamp
    );
    assert!(
        bright >= 100,
        "first actual Clock capture lacks even bounded bright content"
    );
    assert!(
        different >= 1000,
        "first actual Clock capture is essentially flat"
    );
    let sequence = first.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(first)
        .unwrap();
    let catchup = next(&mut session, Instant::now() + Duration::from_secs(10));
    fullsize_envelope(
        &catchup,
        session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .generation(),
    );
    assert!(catchup.sequence > sequence);
    verify_gpu(&gpu, &mut renderer, &catchup);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(catchup)
        .unwrap();
    session.stop().expect("real project normal retirement");
}
