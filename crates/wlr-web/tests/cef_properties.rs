//! Explicit native/GPU slot only. Pure model controls live in the library.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat, PropertySnapshot};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    CefConfig, CefDocumentState, CefInstance, CefLifetime, CefPoll, CefUserPropertyState,
    CefViewport, OwnedPaint, WebAssets,
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/user-properties")
}
fn config() -> CefConfig {
    CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit pinned CEF runtime")),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
    .unwrap()
    .with_user_properties(
        &wlr_content::load_project(&root())
            .unwrap()
            .property_snapshot()
            .unwrap(),
    )
    .unwrap()
}
fn launch(entry: &str) -> CefInstance {
    CefInstance::launch_project_scaled(
        &config(),
        WebAssets::open(&root(), entry).unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap()
}
fn literal(frame: &OwnedPaint, color: [u8; 4]) {
    assert_eq!([frame.width, frame.height], [128, 96]);
    assert_eq!(frame.stride, 512);
    assert_eq!(frame.pixels.len(), 128 * 96 * 4);
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == color),
        "authored exact opaque BGRA {color:?}"
    );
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
    let pixels = renderer.capture(gpu, [frame.width, frame.height]).unwrap();
    assert_eq!(pixels.len(), frame.pixels.len());
    for (actual, bgra) in pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0)
    {
        assert_eq!(*actual, [bgra[2], bgra[1], bgra[0], bgra[3]]);
    }
}
#[derive(Clone, Copy)]
enum InitialPolicy {
    DeclaredListener,
    Other,
}
fn ready(session: &mut CefInstance, property: u64, after: u64) -> OwnedPaint {
    ready_document(session, property, after, 0, InitialPolicy::Other)
}
fn ready_document(
    session: &mut CefInstance,
    property: u64,
    after: u64,
    document_after: u64,
    initial: InitialPolicy,
) -> OwnedPaint {
    let mut first_published = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "property ready{property}: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("bounded property session")
        {
            CefPoll::Frame(frame) => {
                let identity = frame.source_identity().expect("opaque owned provenance");
                if matches!(initial, InitialPolicy::DeclaredListener) {
                    assert_eq!(
                        identity.property_revision().get(),
                        1,
                        "every initial frame, including P before Ready, must follow the declared listener ACK"
                    );
                    if first_published.is_none() {
                        first_published = Some(frame.sequence);
                        assert_eq!(
                            first_published,
                            Some(1),
                            "initial P must be the first published sequence, not an eventual replacement"
                        );
                        println!(
                            "PROPERTY initial first-published sequence={} property_revision=1",
                            frame.sequence
                        );
                    }
                }
                if let CefDocumentState::Ready {
                    identity: current,
                    through_sequence,
                } = session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .document_state()
                    && current == identity
                    && identity.property_revision().get() == property
                    && frame.sequence >= through_sequence
                    && frame.sequence > after
                    && identity.document_revision().get() > document_after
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
            CefPoll::Stopped => panic!("stopped before property readiness"),
        }
    }
}
struct Preset(PathBuf);
impl Preset {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-property-native-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn values(&self, values: serde_json::Value) -> PropertySnapshot {
        std::fs::write(
            self.0.join("project.json"),
            serde_json::to_vec(&serde_json::json!({"dependency":"base","preset":values})).unwrap(),
        )
        .unwrap();
        wlr_content::resolve_project(&self.0, &BTreeMap::from([("base".into(), root())]))
            .unwrap()
            .properties()
            .clone()
    }
}
impl Drop for Preset {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires coordinated native CEF/GPU slot and WLR_CEF_RUNTIME"]
fn initial_changed_only_and_real_navigation_full_replay_preserve_literal_data() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = launch("index.html");
    let a = ready_document(&mut session, 1, 0, 0, InitialPolicy::DeclaredListener);
    literal(&a, [0, 0, 255, 255]);
    gpu_equal(&gpu, &mut renderer, &a);
    let aid = a.source_identity().unwrap();
    let seq = a.sequence;
    let preset = Preset::new();
    let update = preset.values(serde_json::json!({"phase":2}));
    assert_eq!(session.update_user_properties(&update).unwrap().get(), 2);
    assert_eq!(
        session.update_user_properties(&update).unwrap().get(),
        2,
        "desired no-op does not allocate token"
    );
    // Host/controller service remains live while the previous immutable canvas is
    // held; its provenance/pixels cannot be retagged as the new desired revision.
    let until = Instant::now() + Duration::from_secs(3);
    while !matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().user_property_state(),CefUserPropertyState::Applied{revision,..} if revision.get()==2)
    {
        assert!(
            Instant::now() < until,
            "new property ACK: {}",
            session.diagnostics()
        );
        assert!(matches!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        literal(&a, [0, 0, 255, 255]);
        assert_eq!(a.source_identity(), Some(aid));
        std::thread::sleep(Duration::from_millis(1));
    }
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(a)
        .unwrap();
    let b = ready(&mut session, 2, seq);
    literal(&b, [0, 255, 0, 255]);
    gpu_equal(&gpu, &mut renderer, &b);
    let bid = b.source_identity().unwrap();
    let seq = b.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(b)
        .unwrap();
    assert_eq!(
        session
            .update_user_properties(&preset.values(serde_json::json!({"phase":2,"navigate":true})))
            .unwrap()
            .get(),
        3
    );
    let c = ready_document(
        &mut session,
        3,
        seq,
        bid.document_revision().get(),
        InitialPolicy::Other,
    );
    literal(&c, [157, 79, 19, 255]);
    gpu_equal(&gpu, &mut renderer, &c);
    assert!(
        c.source_identity().unwrap().document_revision().get() > bid.document_revision().get(),
        "actual authored location/context replacement"
    );
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(c)
        .unwrap();
    session.stop().unwrap();
    session.stop().unwrap();
    println!(
        "PROPERTY initial1 changed2 real-navigation full-replay3 literalkey/descriptor and full GPU PASS"
    );
}

#[test]
#[ignore = "requires coordinated native CEF/GPU slot and WLR_CEF_RUNTIME"]
fn no_listener_then_causal_authored_install_retries_full_before_applied_paint() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = launch("late.html");
    session
        .set_spectrum_state(wlr_web::AudioState::Running, 1)
        .unwrap();
    let zero = ready(&mut session, 0, 0);
    literal(&zero, [0, 0, 0, 255]);
    gpu_equal(&gpu, &mut renderer, &zero);
    let identity = zero.source_identity().unwrap();
    let seq = zero.sequence;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().user_property_state(),CefUserPropertyState::NoListener{desired,..} if desired.get()==1)
    {
        assert!(Instant::now() < deadline);
        assert!(matches!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        std::thread::sleep(Duration::from_millis(1));
    }
    // Signal through the existing production spectrum listener only AFTER actual
    // NoListener+QReady0. No audio resource, sink or local_audio flag is involved.
    let mut bands = [0.0; 128];
    bands[0] = 0.75;
    let until = Instant::now() + Duration::from_secs(4);
    let mut last = Instant::now() - Duration::from_secs(1);
    while !matches!(session.view(wlr_web::CefViewId::FIRST).unwrap().user_property_state(),CefUserPropertyState::Applied{revision,..} if revision.get()==1)
    {
        assert!(
            Instant::now() < until,
            "late authored install: {}",
            session.diagnostics()
        );
        if last.elapsed() >= Duration::from_millis(40) {
            assert!(session.submit_spectrum(&bands, 1, Instant::now()).unwrap());
            last = Instant::now();
        }
        assert!(matches!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        literal(&zero, [0, 0, 0, 255]);
        assert_eq!(zero.source_identity(), Some(identity));
        std::thread::sleep(Duration::from_millis(1));
    }
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(zero)
        .unwrap();
    let applied = ready(&mut session, 1, seq);
    literal(&applied, [157, 79, 19, 255]);
    gpu_equal(&gpu, &mut renderer, &applied);
    assert_eq!(
        applied.source_identity().unwrap().document_revision(),
        identity.document_revision(),
        "property does not invent navigation"
    );
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(applied)
        .unwrap();
    session.stop().unwrap();
    println!(
        "PROPERTY NoListener Ready0 -> real authored install -> Applied1/QReady1 exact GPU PASS"
    );
}

fn exception(entry: &str) {
    let mut session = launch(entry);
    let deadline = Instant::now() + Duration::from_secs(10);
    let original = loop {
        assert!(
            Instant::now() < deadline,
            "explicit property exception: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
        {
            Err(error) => break error,
            Ok(CefPoll::Pending) => std::thread::sleep(Duration::from_millis(1)),
            Ok(CefPoll::Frame(frame)) => {
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                panic!("failed listener must not publish initial property Ready");
            }
            Ok(CefPoll::Stopped) => panic!("silent stop is not property exception evidence"),
        }
    };
    // Helper stderr must be fully drained/reaped before reading the concrete
    // callback diagnostic. Only the expected operational exit may be returned;
    // graceful-close timeout, OS/scope errors remain test failures.
    if let Err(error) = session.stop() {
        assert!(
            matches!(&error,wlr_web::WebError::Browser(message) if message.starts_with("CEF helper exited ") && !message.contains("graceful close timed out")),
            "unexpected retirement error: {error}"
        );
    }
    assert!(
        original.to_string().contains("property listener exception")
            || session
                .diagnostics()
                .contains("property listener exception"),
        "concrete callback/getter exception, not generic IPC closure: {original}; {}",
        session.diagnostics()
    );
    session.stop().expect("idempotent exact owned retirement");
}
#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME"]
fn throwing_global_listener_getter_is_exception_not_no_listener() {
    exception("getter-throws.html");
}
#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME"]
fn throwing_user_callback_is_exception_not_applied() {
    exception("callback-throws.html");
}

#[test]
#[ignore = "requires coordinated native CEF/GPU slot and WLR_CEF_RUNTIME"]
fn user_layer_value_reaches_the_page_listener_as_a_change_event() {
    let mut session = launch("index.html");
    let a = ready_document(&mut session, 1, 0, 0, InitialPolicy::DeclaredListener);
    literal(&a, [0, 0, 255, 255]);
    let seq = a.sequence;
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(a)
        .unwrap();
    // The engine's user layer (assignment values / --set), not a preset project.
    let mut resolved = wlr_content::resolve_project(&root(), &BTreeMap::new()).unwrap();
    resolved
        .apply_user_values(&BTreeMap::from([(
            "phase".to_owned(),
            wlr_content::PropertyValue::Number(2.0),
        )]))
        .unwrap();
    assert_eq!(
        resolved.value_source("phase"),
        Some(wlr_content::ValueSource::User)
    );
    assert_eq!(
        session
            .update_user_properties(resolved.properties())
            .unwrap()
            .get(),
        2
    );
    // The listener paints green only for a second call carrying exactly {phase: 2}.
    let b = ready(&mut session, 2, seq);
    literal(&b, [0, 255, 0, 255]);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(b)
        .unwrap();
    session.stop().unwrap();
    println!("PROPERTY user-layer phase=2 delivered as a changed-only event PASS");
}
