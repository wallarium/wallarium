//! Prepared native General FPS controls. Requires the coordinator's reserved slot.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    AudioState, CefConfig, CefDocumentState, CefInstance, CefLifetime, CefPoll,
    CefUserPropertyState, CefViewport, OwnedPaint, WebAssets,
};
fn launch(entry: &str, fps: u32, configured_user: bool) -> CefInstance {
    let mut config = CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit pinned runtime")),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))
    .unwrap()
    .with_frame_rate(fps)
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/general-fps");
    if configured_user {
        config = config
            .with_user_properties(
                &wlr_content::load_project(&root)
                    .unwrap()
                    .property_snapshot()
                    .unwrap(),
            )
            .unwrap();
    }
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
/// The first frame of the page, which confirms it and already shows its settings.
fn first_ready(session: &mut CefInstance, property: u64, color: [u8; 4]) -> OwnedPaint {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "first frame: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        {
            CefPoll::Frame(frame) => {
                assert_eq!(frame.sequence, 1, "no frame may be silently skipped");
                assert!(
                    literal(&frame, color),
                    "the first frame shows the general settings"
                );
                let identity = frame.source_identity().unwrap();
                assert_eq!(identity.property_revision().get(), property);
                assert!(matches!(
                    session
                        .view(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .document_state(),
                    CefDocumentState::Ready { identity: current, through_sequence }
                        if current == identity && frame.sequence >= through_sequence
                ));
                return frame;
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("stopped before the first frame"),
        }
    }
}
fn await_color(
    session: &mut CefInstance,
    color: [u8; 4],
    after: u64,
    document_after: u64,
    property: u64,
    known_ready: Option<CefDocumentState>,
) -> OwnedPaint {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut observed_ready = known_ready;
    let mut observed_user = None;
    loop {
        assert!(
            Instant::now() < deadline,
            "General literal {color:?}: {}",
            session.diagnostics()
        );
        if let Some(ready) = observed_ready {
            assert_eq!(
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .document_state(),
                ready,
                "General must not reset Ready between polls"
            );
        }
        if let Some(user) = observed_user {
            assert_eq!(
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .user_property_state(),
                user,
                "General must not mutate user callback state"
            );
        }
        let poll = session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap();
        if let Some(ready) = observed_ready {
            assert_eq!(
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .document_state(),
                ready,
                "General must not hide a transient Pending inside color filtering"
            );
        }
        if let Some(user) = observed_user {
            assert_eq!(
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .user_property_state(),
                user
            );
        }
        match poll {
            CefPoll::Frame(frame) => {
                let identity = frame.source_identity().unwrap();
                assert_eq!(
                    identity.property_revision().get(),
                    property,
                    "General never changes the current user revision"
                );
                if let CefDocumentState::Ready {
                    identity: current,
                    through_sequence,
                } = session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .document_state()
                    && identity == current
                    && frame.sequence >= through_sequence
                    && identity.document_revision().get() > document_after
                {
                    observed_ready = Some(
                        session
                            .view(wlr_web::CefViewId::FIRST)
                            .unwrap()
                            .document_state(),
                    );
                    match session
                        .view(wlr_web::CefViewId::FIRST)
                        .unwrap()
                        .user_property_state()
                    {
                        CefUserPropertyState::Applied { revision, .. }
                            if revision.get() == property =>
                        {
                            observed_user = Some(
                                session
                                    .view(wlr_web::CefViewId::FIRST)
                                    .unwrap()
                                    .user_property_state(),
                            )
                        }
                        CefUserPropertyState::Unconfigured if property == 0 => {
                            observed_user = Some(CefUserPropertyState::Unconfigured)
                        }
                        _ => {}
                    }
                    if frame.sequence > after && literal(&frame, color) {
                        return frame;
                    }
                }
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("silent General stop"),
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
    let pixels = renderer.capture(gpu, [frame.width, frame.height]).unwrap();
    assert_eq!(pixels.len(), frame.pixels.len());
    for (rgba, bgra) in pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0)
    {
        assert_eq!(*rgba, [bgra[2], bgra[1], bgra[0], bgra[3]]);
    }
}
fn signal(session: &mut CefInstance) {
    session.set_spectrum_state(AudioState::Running, 1).unwrap();
    let mut bands = [0.; 128];
    bands[0] = 0.75;
    assert!(session.submit_spectrum(&bands, 1, Instant::now()).unwrap());
}
#[test]
#[ignore = "coordinated native CEF/GPU slot and WLR_CEF_RUNTIME only"]
fn direct_configured_fps_bounds_and_actual_new_context_replay() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    for fps in [1, 60] {
        let configured_user = fps == 60;
        let property = u64::from(configured_user);
        let mut session = launch("index.html", fps, configured_user);
        let a = first_ready(
            &mut session,
            property,
            if fps == 1 {
                [0, 0, 255, 255]
            } else {
                [255, 0, 0, 255]
            },
        );
        gpu_equal(&gpu, &mut renderer, &a);
        let identity = a.source_identity().unwrap();
        let sequence = a.sequence;
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(a)
            .unwrap();
        signal(&mut session);
        let b = await_color(
            &mut session,
            [0, 255, 0, 255],
            sequence,
            identity.document_revision().get(),
            property,
            None,
        );
        gpu_equal(&gpu, &mut renderer, &b);
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(b)
            .unwrap();
        session.stop().unwrap();
        session.stop().unwrap();
        println!(
            "GENERAL configured fps={fps} direct-number/descriptor literal + actual context replay + GPU PASS"
        );
    }
}
#[test]
#[ignore = "coordinated native CEF/GPU slot and WLR_CEF_RUNTIME only"]
fn causal_late_general_listener_preserves_ready_and_user_revision_zero() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = launch("late.html", 60, false);
    let black = await_color(&mut session, [0, 0, 0, 255], 0, 0, 0, None);
    let identity = black.source_identity();
    let sequence = black.sequence;
    let ready = session
        .view(wlr_web::CefViewId::FIRST)
        .unwrap()
        .document_state();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !session
        .diagnostics()
        .lines()
        .any(|line| line.contains("CEF general FPS ACK") && line.contains("outcome=NoListener"))
    {
        assert!(Instant::now() < deadline, "{}", session.diagnostics());
        assert!(matches!(
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        assert!(literal(&black, [0, 0, 0, 255]));
        std::thread::sleep(Duration::from_millis(1));
    }
    signal(&mut session);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(black)
        .unwrap();
    let blue = await_color(&mut session, [255, 0, 0, 255], sequence, 0, 0, Some(ready));
    assert_eq!(blue.source_identity(), identity);
    assert_eq!(
        session
            .view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .document_state(),
        ready,
        "General ACK never resets or opens Ready"
    );
    gpu_equal(&gpu, &mut renderer, &blue);
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(blue)
        .unwrap();
    session.stop().unwrap();
    println!(
        "GENERAL actual NoListener -> authored assignment -> bounded retry literal/GPU; unchanged Ready/user0 PASS"
    );
}
#[test]
#[ignore = "coordinated native CEF slot and WLR_CEF_RUNTIME only"]
fn getter_and_callback_exceptions_are_explicit_general_faults() {
    for entry in ["getter-throws.html", "callback-throws.html"] {
        let mut session = launch(entry, 30, false);
        let deadline = Instant::now() + Duration::from_secs(10);
        let fault = loop {
            assert!(Instant::now() < deadline, "{}", session.diagnostics());
            match session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
            {
                Err(error) => break error,
                Ok(CefPoll::Frame(frame)) => session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap(),
                Ok(CefPoll::Pending) => std::thread::sleep(Duration::from_millis(1)),
                Ok(CefPoll::Stopped) => panic!("silent stop is not an exception"),
            }
        };
        if let Err(error) = session.stop() {
            assert!(
                matches!(&error, wlr_web::WebError::Browser(message) if message.starts_with("CEF helper exited ") && !message.contains("graceful close timed out")),
                "{error}"
            );
        }
        assert!(
            fault
                .to_string()
                .contains("general property listener exception")
                || session
                    .diagnostics()
                    .contains("general property listener exception"),
            "{fault}; {}",
            session.diagnostics()
        );
        session.stop().unwrap();
    }
}
