//! Preset imports through CEF: imported images and their aliases, live property updates and
//! same-origin fetch/XHR.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    CefConfig, CefDocumentState, CefInstance, CefLifetime, CefPoll, CefViewport, OwnedPaint,
    WebAssets,
};
struct Fixture {
    root: PathBuf,
    base: PathBuf,
    preset: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-preset-native-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let fixture = Self {
            base: root.join("base"),
            preset: root.join("preset"),
            root,
        };
        std::fs::create_dir(&fixture.base).unwrap();
        std::fs::create_dir(&fixture.preset).unwrap();
        std::fs::create_dir(fixture.preset.join("files")).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/preset-imports");
        for name in [
            "index.html",
            "listener.js",
            "project.json",
            "alias.html",
            "alias.js",
            "plain.html",
        ] {
            std::fs::copy(source.join(name), fixture.base.join(name)).unwrap();
        }
        image::RgbaImage::from_pixel(2, 2, image::Rgba([17, 101, 231, 255]))
            .save_with_format(
                fixture.preset.join("files/selected.png"),
                image::ImageFormat::Png,
            )
            .unwrap();
        fixture
    }
    fn resolved(&self, flag: bool) -> wlr_content::ResolvedProject {
        self.resolved_image(flag, "files/selected.png")
    }
    fn resolved_image(&self, flag: bool, image: &str) -> wlr_content::ResolvedProject {
        std::fs::write(
            self.preset.join("project.json"),
            serde_json::to_vec(
                &serde_json::json!({"dependency":"base","preset":{"picture":image,"flag":flag}}),
            )
            .unwrap(),
        )
        .unwrap();
        wlr_content::resolve_project(
            &self.preset,
            &BTreeMap::from([("base".into(), self.base.clone())]),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn config() -> CefConfig {
    CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(
            std::env::var_os("WLR_CEF_RUNTIME")
                .expect("WLR_CEF_RUNTIME names the pinned CEF runtime"),
        ),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
    .unwrap()
}
fn matches(frame: &OwnedPaint, flag: bool) -> bool {
    assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
    assert_eq!(frame.pixels.len(), 128 * 96 * 4);
    frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(i, pixel)| {
            *pixel
                == if i / 128 < 64 {
                    [231, 101, 17, 255]
                } else if flag {
                    [0, 255, 0, 255]
                } else {
                    [0, 0, 255, 255]
                }
        })
}
fn authored(session: &mut CefInstance, revision: u64, after: u64, flag: bool) -> OwnedPaint {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "import authored deadline: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("live import session")
        {
            CefPoll::Frame(frame) => {
                let current = matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().document_state(),CefDocumentState::Ready{identity,through_sequence} if frame.source_identity()==Some(identity)&&frame.sequence>=through_sequence&&identity.property_revision().get()==revision);
                if current && frame.sequence > after && matches(&frame, flag) {
                    return frame;
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("stopped before imported image"),
        }
    }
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
    for (actual, bgra) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0)
    {
        assert_eq!(*actual, [bgra[2], bgra[1], bgra[0], bgra[3]]);
    }
}
#[test]
#[ignore = "requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU"]
fn resolved_png_callback_url_and_bool_update_retain_authored_pixels() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let fixture = Fixture::new();
    let resolved = fixture.resolved(true);
    let config = config().with_resolved_user_properties(&resolved).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&fixture.base, "index.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let initial = authored(&mut session, 1, 0, true);
    gpu_equal(&gpu, &mut renderer, &initial);
    let sequence = initial.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(initial)
        .unwrap();
    let updated = fixture.resolved(false);
    assert_eq!(
        session
            .update_user_properties(updated.properties())
            .unwrap()
            .get(),
        2
    );
    let changed = authored(&mut session, 2, sequence, false);
    gpu_equal(&gpu, &mut renderer, &changed);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(changed)
        .unwrap();
    session.stop().unwrap();
    session.stop().unwrap();
    println!(
        "PRESET_IMPORT firstparty PNG URL callback+image completion literal allpixels GPU; live bool retains same file binding"
    );
}

fn uniform_ready(session: &mut CefInstance, expected: [u8; 4]) -> OwnedPaint {
    uniform_ready_revision(session, expected, 0)
}
fn uniform_ready_revision(
    session: &mut CefInstance,
    expected: [u8; 4],
    revision: u64,
) -> OwnedPaint {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "plain prototype readiness: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("plain source")
        {
            CefPoll::Frame(frame) => {
                assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
                assert_eq!(frame.pixels.len(), 128 * 96 * 4);
                let ready = matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().document_state(),CefDocumentState::Ready{identity,through_sequence} if frame.source_identity()==Some(identity)&&frame.sequence>=through_sequence&&identity.property_revision().get()==revision);
                if ready
                    && frame
                        .pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|pixel| *pixel == expected)
                {
                    return frame;
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("plain source stopped"),
        }
    }
}
#[test]
#[ignore = "requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU"]
fn exact_file_prefix_image_aliases_load_and_plain_descriptor_stays_native() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let fixture = Fixture::new();
    let configured = config();
    // Same process/config factory, but no imports: untouched native setter. Bwrap
    // clears caller env; the imports-only catalogue never leaks to this helper.
    let mut plain = CefInstance::launch_project_scaled(
        &configured,
        WebAssets::open(&fixture.base, "plain.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let frame = uniform_ready(&mut plain, [11, 39, 71, 255]);
    gpu_equal(&gpu, &mut renderer, &frame);
    plain
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(frame)
        .unwrap();
    plain.stop().unwrap();
    plain.stop().unwrap();
    let resolved = fixture.resolved(true);
    let imported = configured.with_resolved_user_properties(&resolved).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &imported,
        WebAssets::open(&fixture.base, "alias.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    // Fixture reaches this literal only after BOTH exact three/four slash aliases
    // load, all malformed/foreign/file-path aliases error unchanged, and native
    // receiver/coercion/exception checks finish. First P/ACK is not this oracle.
    let initial = authored(&mut session, 1, 0, true);
    gpu_equal(&gpu, &mut renderer, &initial);
    let sequence = initial.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(initial)
        .unwrap();
    let updated = fixture.resolved(false);
    assert_eq!(
        session
            .update_user_properties(updated.properties())
            .unwrap()
            .get(),
        2
    );
    let changed = authored(&mut session, 2, sequence, false);
    gpu_equal(&gpu, &mut renderer, &changed);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(changed)
        .unwrap();
    session.stop().unwrap();
    session.stop().unwrap();
    println!(
        "PRESET_IMPORT exact img.src three/four-slash aliases + denied near/foreign/encoded paths + native receiver/coercion; plain descriptor unchanged; literal/GPU bool update"
    );
}

// Block-aligned neutral grayscale: no chroma edges/upsampling, EXIF or profiles.
// Quality100 keeps constant-block DC quantization within one code value (CPU
// fixture criterion); allow2 only for JPEG across independent CEF IDCT rounding.
fn jpeg_pattern() -> Vec<u8> {
    let pixels = image::RgbImage::from_fn(64, 32, |x, y| {
        let level = [32, 96, 160, 224][usize::from(y >= 16) * 2 + usize::from(x >= 32)];
        image::Rgb([level; 3])
    });
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 100)
        .encode_image(&pixels)
        .unwrap();
    bytes
}
fn jpeg_matches(frame: &OwnedPaint, flag: bool) -> bool {
    assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
    assert_eq!(frame.pixels.len(), 128 * 96 * 4);
    frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(index, pixel)| {
            let x = index % 128;
            let y = index / 128;
            if y >= 64 {
                *pixel
                    == if flag {
                        [0, 255, 0, 255]
                    } else {
                        [0, 0, 255, 255]
                    }
            } else {
                let expected =
                    [32u8, 96, 160, 224][usize::from(y >= 32) * 2 + usize::from(x >= 64)];
                pixel[3] == 255 && pixel[..3].iter().all(|value| value.abs_diff(expected) <= 2)
            }
        })
}
fn jpeg_authored(session: &mut CefInstance, flag: bool, after_document: u64) -> OwnedPaint {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "JPEG authored full-frame/reload: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        {
            CefPoll::Frame(frame) => {
                let ready = matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().document_state(),CefDocumentState::Ready{identity,through_sequence}
                    if frame.source_identity()==Some(identity)&&frame.sequence>=through_sequence&&identity.document_revision().get()>after_document);
                if ready && jpeg_matches(&frame, flag) {
                    return frame;
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("JPEG helper stopped before authored pixels"),
        }
    }
}
#[test]
#[ignore = "requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU"]
fn resolved_jpeg_pattern_pixels_literal_marker_and_actual_same_origin_reload() {
    let fixture = Fixture::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/preset-imports");
    for name in ["jpeg.html", "jpeg.js"] {
        std::fs::copy(source.join(name), fixture.base.join(name)).unwrap();
    }
    std::fs::write(fixture.preset.join("files/selected.jpeg"), jpeg_pattern()).unwrap();
    let resolved = fixture.resolved_image(true, "files/selected.jpeg");
    let config = config().with_resolved_user_properties(&resolved).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&fixture.base, "jpeg.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let initial = jpeg_authored(&mut session, true, 0);
    let document = initial.source_identity().unwrap().document_revision().get();
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(initial)
        .unwrap();
    let updated = fixture.resolved_image(false, "files/selected.jpeg");
    session
        .update_user_properties(updated.properties())
        .unwrap();
    let reloaded = jpeg_authored(&mut session, false, document);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(reloaded)
        .unwrap();
    session.stop().unwrap();
}

#[test]
#[ignore = "requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU"]
fn exact_imported_image_set_attribute_aliases_preserve_native_dom_semantics() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let fixture = Fixture::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/preset-imports");
    for name in ["set-attribute.html", "set-attribute.js"] {
        std::fs::copy(source.join(name), fixture.base.join(name)).unwrap();
    }
    let configured = config();
    let mut plain = CefInstance::launch_project_scaled(
        &configured,
        WebAssets::open(&fixture.base, "set-attribute.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let frame = uniform_ready(&mut plain, [11, 39, 71, 255]);
    gpu_equal(&gpu, &mut renderer, &frame);
    plain
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(frame)
        .unwrap();
    plain.stop().unwrap();
    plain.stop().unwrap();
    let resolved = fixture.resolved(true);
    let imported = configured.with_resolved_user_properties(&resolved).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &imported,
        WebAssets::open(&fixture.base, "set-attribute.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    let initial = authored(&mut session, 1, 0, true);
    gpu_equal(&gpu, &mut renderer, &initial);
    let sequence = initial.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(initial)
        .unwrap();
    let updated = fixture.resolved(false);
    assert_eq!(
        session
            .update_user_properties(updated.properties())
            .unwrap()
            .get(),
        2
    );
    let changed = authored(&mut session, 2, sequence, false);
    gpu_equal(&gpu, &mut renderer, &changed);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(changed)
        .unwrap();
    session.stop().unwrap();
    session.stop().unwrap();
    println!(
        "PRESET_IMPORT image setAttribute exact aliases/native DOM semantics; plain prototype unchanged; literal full-frame/GPU bool update"
    );
}

#[test]
#[ignore = "requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU"]
fn same_origin_fetch_and_xhr_deliver_json_and_deny_foreign_connect() {
    let fixture = Fixture::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/preset-imports");
    for name in ["local-fetch.html", "local-fetch.js", "local-fetch.json"] {
        std::fs::copy(source.join(name), fixture.base.join(name)).unwrap();
    }
    // Exact same encoded PNG is available through separate ordinary/import authority.
    std::fs::copy(
        fixture.preset.join("files/selected.png"),
        fixture.base.join("local-image.png"),
    )
    .unwrap();
    // First-party PCM mono48kHz/16-bit: four samples, no playback/audio output.
    let pcm = [0u8, 0, 255, 127, 0, 0, 1, 128];
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&96_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    assert_eq!(wav.len(), 52);
    std::fs::write(fixture.base.join("local-audio.wav"), wav).unwrap();
    let resolved = fixture.resolved(true);
    let config = config().with_resolved_user_properties(&resolved).unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&fixture.base, "local-fetch.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    // Current revision1 full-frame pixels require both image authorities, JSON
    // fetch/XHR, metadata HEAD, audio206/416 and enforced denied-connect evidence.
    // This is transport/HTML proof, never audible playback or browser seek proof.
    let frame = uniform_ready_revision(&mut session, [231, 101, 17, 255], 1);
    gpu_equal(&gpu, &mut renderer, &frame);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(frame)
        .unwrap();
    session.stop().unwrap();
    session.stop().unwrap();
}
