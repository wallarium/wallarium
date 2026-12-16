//! Ignored native readiness oracles. Fault cases require a DEBUG helper; the host
//! injection field exists only under cfg(test), never in the public API.
use super::*;
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};

const A: [u8; 4] = [59, 37, 203, 255];
const B: [u8; 4] = [211, 117, 23, 255];
const REPLACEMENT_LISTENER: [u8; 4] = [43, 173, 61, 255];

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/readiness")
}
fn config(fault: Option<&'static str>) -> CefConfig {
    let mut config = CefConfig::new(
        Path::new(&std::env::var_os("WLR_CEF_HELPER").expect("explicit frozen helper")),
        Path::new(&std::env::var_os("WLR_CEF_RUNTIME").expect("exact CEF135 runtime")),
    )
    .expect("trusted helper/runtime")
    .with_lifetime(CefLifetime::Bounded(
        CEF_FIRST_PAINT_BUDGET + Duration::from_secs(5),
    ))
    .expect("bounded case");
    config.injected_fault = fault;
    config
}
fn launch(entry: &str, fault: Option<&'static str>) -> CefInstance {
    let mut session = CefInstance::launch_project(
        &config(fault),
        WebAssets::open(&fixture(), entry).expect("first-party rooted assets"),
        Viewport::new(128, 96).expect("small native oracle"),
    )
    .expect("capped project launch");
    session
        .set_spectrum_state(crate::AudioState::Running, 1)
        .expect("independent first-party command generation");
    session
}
fn solid(frame: &OwnedPaint, color: [u8; 4]) -> bool {
    assert_eq!([frame.width, frame.height], [128, 96]);
    assert_eq!(frame.stride, 128 * 4);
    assert_eq!(frame.pixels.len(), 128 * 96 * 4);
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255)
    );
    frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| *pixel == color)
}
fn next(session: &mut CefInstance) -> OwnedPaint {
    next_before(session, Instant::now() + Duration::from_secs(10))
}
fn next_before(session: &mut CefInstance, until: Instant) -> OwnedPaint {
    loop {
        assert!(
            Instant::now() < until,
            "next frame deadline; {}",
            session.diagnostics()
        );
        match session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("candidate frame")
        {
            CefPoll::Frame(frame) => return frame,
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("unexpected stop: {}", session.diagnostics()),
        }
    }
}
fn submit(session: &mut CefInstance, band: usize) -> bool {
    let mut levels = [0.0; 128];
    levels[band] = 0.75;
    session
        .submit_spectrum(&levels, 1, Instant::now())
        .expect("fresh authored command")
}
fn command(session: &mut CefInstance, band: usize) {
    assert!(submit(session, band));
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
        .expect("shared upload");
    let rgba = renderer
        .capture(gpu, [frame.width, frame.height])
        .expect("shared GPU capture");
    assert_eq!(rgba.len(), frame.pixels.len());
    for (actual, expected) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0)
    {
        assert_eq!(
            *actual,
            [expected[2], expected[1], expected[0], expected[3]]
        );
    }
}

/// This is an actual JS location.replace / context replacement. It deliberately
/// does not equate a test-injected old revision with an unversioned CEF paint.
fn navigation_case(entry: &str, fault: Option<&'static str>) {
    let gpu = Gpu::new(Gpu::instance(), None).expect("coordinated native GPU slot");
    let mut renderer =
        FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).expect("shared renderer");
    let mut session = launch(entry, fault);
    let old = next(&mut session);
    assert!(
        solid(&old, A),
        "first authored A, no skipped black/background frame"
    );
    gpu_equal(&gpu, &mut renderer, &old);
    let old_sequence = old.sequence;
    let generation = old.generation;
    let mut last_command = Instant::now() - Duration::from_secs(1);
    let until = Instant::now() + Duration::from_secs(5);
    // One borrowed canvas means the replacement cannot be copied until return.
    // Control/heartbeats and old immutable bytes must remain live meanwhile.
    while !session
        .diagnostics()
        .contains("CEF navigation intent revision=2")
    {
        assert!(
            Instant::now() < until,
            "actual authored navigation did not begin: {}",
            session.diagnostics()
        );
        if last_command.elapsed() >= Duration::from_millis(40) {
            command(&mut session, 0);
            last_command = Instant::now();
        }
        assert!(matches!(
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("service while old lease is held"),
            CefPoll::Pending
        ));
        assert!(
            solid(&old, A),
            "navigation cannot mutate the held old canvas"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        session.view(crate::CefViewId::FIRST).unwrap().generation(),
        generation,
        "main navigation is not a viewport resize"
    );
    session
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(old)
        .expect("return old lease while replacement is live");
    let until = Instant::now() + Duration::from_secs(10);
    let replacement = loop {
        assert!(
            Instant::now() < until,
            "actual B first frame; {}",
            session.diagnostics()
        );
        let frame = next_before(&mut session, until);
        assert!(frame.sequence > old_sequence);
        assert_eq!(frame.generation, generation);
        if solid(&frame, B) {
            break frame;
        }
        assert!(
            solid(&frame, A) || (entry == "nav-rapid-a.html" && solid(&frame, [101, 71, 43, 255])),
            "only A or the authored intermediate may precede B"
        );
        session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .expect("discard only pre-B in-flight A");
    };
    gpu_equal(&gpu, &mut renderer, &replacement);
    let mut sequence = replacement.sequence;
    session
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(replacement)
        .expect("return B seed");
    let until = Instant::now() + Duration::from_secs(5);
    let mut saw_listener = false;
    let mut saw_catchup = false;
    let mut last_command = Instant::now() - Duration::from_secs(1);
    while Instant::now() < until {
        if last_command.elapsed() >= Duration::from_millis(40) {
            command(&mut session, 1);
            last_command = Instant::now();
        }
        match session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("new context, late results and paintings")
        {
            CefPoll::Frame(frame) => {
                assert!(frame.sequence > sequence);
                sequence = frame.sequence;
                assert_eq!(frame.generation, generation);
                assert!(
                    solid(&frame, B) || solid(&frame, REPLACEMENT_LISTENER),
                    "actual CEF replacement must retain current B/listener pixels"
                );
                saw_catchup = true;
                if solid(&frame, REPLACEMENT_LISTENER) {
                    saw_listener = true;
                    gpu_equal(&gpu, &mut renderer, &frame);
                }
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return new-context lease");
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => panic!("unexpected context replacement stop"),
        }
        let late_done = fault != Some("--wlr-readiness-test=late-result")
            || session
                .diagnostics()
                .contains("CEF TEST readiness late-result ignored");
        if saw_listener && saw_catchup && late_done {
            // Continue a bounded observation after actual new-listener pixels.
            let quiet = Instant::now() + Duration::from_millis(700);
            while Instant::now() < quiet {
                match session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .expect("700ms no-rollback observation")
                {
                    CefPoll::Frame(frame) => {
                        assert!(
                            solid(&frame, B) || solid(&frame, REPLACEMENT_LISTENER),
                            "ROLLBACK after context replacement"
                        );
                        assert!(frame.sequence > sequence);
                        sequence = frame.sequence;
                        session
                            .view_mut(crate::CefViewId::FIRST)
                            .unwrap()
                            .recycle_paint(frame)
                            .expect("return late current paint");
                    }
                    CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                    CefPoll::Stopped => panic!("unexpected quiet stop"),
                }
            }
            break;
        }
    }
    assert!(
        saw_catchup && saw_listener,
        "actual new context/catch-up pixels not observed: {}",
        session.diagnostics()
    );
    if fault == Some("--wlr-readiness-test=late-result") {
        assert!(
            session
                .diagnostics()
                .contains("CEF TEST readiness debug_fault=LateResult")
        );
        assert!(
            session
                .diagnostics()
                .contains("CEF TEST readiness late-result ignored")
        );
    }
    session.stop().expect("fallible retirement");
    session.stop().expect("idempotent repeated stop");
}

#[test]
#[ignore = "coordinated CEF135/GPU native slot, explicit helper/runtime"]
fn real_main_navigation_replaces_context_while_old_canvas_is_held() {
    navigation_case("nav-a.html", None);
}
#[test]
#[ignore = "coordinated DEBUG helper/GPU native slot; explicit cfg(test) host fault"]
fn late_old_cdp_result_after_real_navigation_is_ignored() {
    navigation_case("nav-a.html", Some("--wlr-readiness-test=late-result"));
}
#[test]
#[ignore = "coordinated CEF135/GPU native slot; real back-to-back local navigation"]
fn rapid_main_navigation_replaces_intermediate_context() {
    navigation_case("nav-rapid-a.html", None);
}

#[test]
#[ignore = "coordinated DEBUG helper native slot; bounded no-result fault"]
fn missing_capture_result_times_out_without_ready_pixels() {
    let mut session = launch("static.html", Some("--wlr-readiness-test=no-result"));
    let until = Instant::now() + CEF_FIRST_PAINT_BUDGET + Duration::from_secs(5);
    let failure = loop {
        assert!(
            Instant::now() < until,
            "missing result did not terminate: {}",
            session.diagnostics()
        );
        match session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
        {
            Err(error) => break error,
            Ok(CefPoll::Frame(frame)) => {
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return unexpected frame");
                panic!("withheld P must not become ready");
            }
            Ok(CefPoll::Stopped) => panic!("silent stopped instead of explicit startup error"),
            Ok(CefPoll::Pending) => std::thread::sleep(Duration::from_millis(1)),
        }
    };
    assert!(
        failure
            .to_string()
            .contains("CEF authored first paint timeout")
            || failure
                .to_string()
                .contains("CEF startup capture deadline exceeded"),
        "{failure}"
    );
    assert!(
        session
            .diagnostics()
            .contains("CEF TEST readiness withheld-result")
    );
    retire_after_fault(&mut session);
}
#[test]
#[ignore = "coordinated DEBUG helper native slot; pending-capture cancellation"]
fn stop_pending_capture_rejects_late_publication_and_retires_once() {
    let mut session = launch("static.html", Some("--wlr-readiness-test=no-result"));
    let until = Instant::now() + Duration::from_secs(10);
    while !session
        .diagnostics()
        .contains("CEF TEST readiness withheld-result")
    {
        assert!(
            Instant::now() < until,
            "actual pending result seam not reached"
        );
        assert!(matches!(
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("pending capture"),
            CefPoll::Pending
        ));
        std::thread::sleep(Duration::from_millis(1));
    }
    session.stop().expect("stop pending capture");
    session.stop().expect("repeat stop pending capture");
    assert!(
        matches!(
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame(),
            Ok(CefPoll::Stopped) | Err(_)
        ),
        "no late ready publication after stop"
    );
}

fn failed_navigation(entry: &str, expected: &str) {
    let mut session = launch(entry, None);
    let first = next(&mut session);
    assert!(solid(&first, A));
    session
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(first)
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut navigating = false;
    loop {
        assert!(
            Instant::now() < until,
            "negative main navigation did not fault: {}",
            session.diagnostics()
        );
        if last.elapsed() >= Duration::from_millis(40) {
            // The first accepted command starts the authored navigation; its fault
            // ends the helper, so a later command may meet the closed pipe and be
            // refused before poll_frame reports the fault.
            let accepted = submit(&mut session, 0);
            assert!(
                accepted || (navigating && session.instance.disconnected_since.is_some()),
                "authored command refused by a live helper: {}",
                session.diagnostics()
            );
            navigating = true;
            last = Instant::now();
        }
        match session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
        {
            Err(error) => {
                assert!(
                    error.to_string().contains(expected),
                    "{error}; {}",
                    session.diagnostics()
                );
                break;
            }
            Ok(CefPoll::Frame(frame)) => {
                assert!(
                    solid(&frame, A),
                    "failed navigation must never publish empty404/external pixels"
                );
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            Ok(CefPoll::Pending) => std::thread::sleep(Duration::from_millis(1)),
            Ok(CefPoll::Stopped) => panic!("silent negative-navigation stop"),
        }
    }
    retire_after_fault(&mut session);
    for line in session
        .diagnostics()
        .lines()
        .filter(|line| {
            line.len() <= 256
                && (line.starts_with("CEF main load error code=")
                    || line.starts_with("CEF main load HTTP status="))
        })
        .take(2)
    {
        println!("CEF classified-main diagnostic: {line}");
    }
}
#[test]
#[ignore = "coordinated CEF135 native slot; authored missing-page navigation"]
fn missing_main_document_http404_never_becomes_ready() {
    failed_navigation("nav-missing.html", "unsuccessful HTTP status");
}
#[test]
#[ignore = "coordinated CEF135 native slot; no external access is authorized"]
fn external_main_navigation_is_cancelled_inside_project_boundary() {
    failed_navigation("nav-external.html", "leaves isolated project origin");
}

// A helper's deliberate exit(1) is operational failure, not evidence of failed
// retirement. Inspect private ownership and the sticky cleanup failure separately.
fn retire_after_fault(session: &mut CefInstance) {
    if let Err(error) = session.stop() {
        assert!(
            matches!(error, WebError::Browser(ref message) if message.starts_with("CEF helper exited ") && message.contains("exit status: 1")),
            "unexpected retirement error: {error}"
        );
    }
    assert!(session.instance.child.is_none());
    assert!(session.instance.scope().is_none());
    assert!(session.instance.cleanup_failure.is_none());
    session.stop().expect("repeated fully retired stop");
}

#[test]
#[ignore = "coordinated DEBUG helper/GPU slot; pending same-size resize cancellation"]
fn pending_capture_same_size_resize_ignores_old_result_and_publishes_new_full() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("coordinated native GPU slot");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = launch("nav-a.html", Some("--wlr-readiness-test=resize-cancel"));
    let until = Instant::now() + Duration::from_secs(10);
    while !session
        .diagnostics()
        .contains("CEF TEST readiness withheld-result")
    {
        assert!(
            Instant::now() < until,
            "pending P seam: {}",
            session.diagnostics()
        );
        assert!(matches!(
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("pending old capture"),
            CefPoll::Pending
        ));
        std::thread::sleep(Duration::from_millis(1));
    }
    let old_generation = session.view(crate::CefViewId::FIRST).unwrap().generation();
    session
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .resize(Viewport::new(128, 96).unwrap())
        .expect("same-size cancellation");
    assert!(session.view(crate::CefViewId::FIRST).unwrap().generation() > old_generation);
    let mut sequence = 0;
    for _ in 0..2 {
        let frame = next(&mut session);
        assert_eq!(
            frame.generation,
            session.view(crate::CefViewId::FIRST).unwrap().generation()
        );
        assert!(frame.sequence > sequence);
        sequence = frame.sequence;
        assert!(solid(&frame, A));
        gpu_equal(&gpu, &mut renderer, &frame);
        session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .unwrap();
    }
    let until = Instant::now() + Duration::from_secs(3);
    while !session
        .diagnostics()
        .contains("CEF TEST readiness late-result ignored")
    {
        assert!(Instant::now() < until, "old result replay not reached");
        if let CefPoll::Frame(frame) = session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("late old result")
        {
            assert!(solid(&frame, A));
            assert_eq!(
                frame.generation,
                session.view(crate::CefViewId::FIRST).unwrap().generation()
            );
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(frame)
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(session.diagnostics().contains("debug_fault=ResizeCancel"));
    session.stop().unwrap();
    session.stop().unwrap();
}

#[test]
#[ignore = "coordinated DEBUG helper native slot; explicit negative CDP result"]
fn negative_capture_result_fails_without_ready_pixels() {
    let mut session = launch("static.html", Some("--wlr-readiness-test=negative-result"));
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < until, "negative capture did not fail");
        match session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
        {
            Err(error) => {
                assert!(
                    error
                        .to_string()
                        .contains("CEF startup capture failed or exceeded result budget"),
                    "{error}; {}",
                    session.diagnostics()
                );
                break;
            }
            Ok(CefPoll::Pending) => std::thread::sleep(Duration::from_millis(1)),
            Ok(CefPoll::Frame(frame)) => {
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                panic!("negative result cannot publish ready pixels");
            }
            Ok(CefPoll::Stopped) => panic!("negative result silently stopped"),
        }
    }
    assert!(session.diagnostics().contains("debug_fault=NegativeResult"));
    assert!(
        session
            .diagnostics()
            .contains("CEF TEST readiness negative-result")
    );
    retire_after_fault(&mut session);
}

#[test]
#[ignore = "requires coordinated exact CEF135 helper/native GPU slot"]
fn actual_navigation_ready_frame_has_immutable_document_identity() {
    fn ready(session: &mut CefInstance, until: Instant) -> OwnedPaint {
        loop {
            let frame = next_before(session, until);
            let identity = frame
                .source_identity()
                .expect("rooted project lease identity");
            if let crate::CefDocumentState::Ready {
                identity: current,
                through_sequence,
            } = session
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .document_state()
                && current == identity
                && frame.sequence >= through_sequence
            {
                return frame;
            }
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(frame)
                .expect("Pending seed must return its only canvas");
        }
    }
    let gpu = Gpu::new(Gpu::instance(), None).expect("coordinated GPU slot");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut session = launch("nav-a.html", None);
    let old = ready(&mut session, Instant::now() + Duration::from_secs(10));
    assert!(solid(&old, A));
    gpu_equal(&gpu, &mut renderer, &old);
    let original = old.source_identity().unwrap();
    let old_sequence = old.sequence;
    assert_eq!(original.property_revision().get(), 0);
    let until = Instant::now() + Duration::from_secs(5);
    let mut sent = Instant::now() - Duration::from_secs(1);
    while !session
        .diagnostics()
        .contains("CEF navigation intent revision=2")
    {
        assert!(
            Instant::now() < until,
            "actual navigation while old immutable lease is held"
        );
        if sent.elapsed() >= Duration::from_millis(40) {
            command(&mut session, 0);
            sent = Instant::now();
        }
        assert!(matches!(
            session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        assert_eq!(old.source_identity(), Some(original));
        assert!(solid(&old, A));
        std::thread::sleep(Duration::from_millis(1));
    }
    session
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(old)
        .unwrap();
    let replacement = ready(&mut session, Instant::now() + Duration::from_secs(10));
    let identity = replacement.source_identity().unwrap();
    assert_eq!(identity.instance(), original.instance());
    assert_eq!(identity.transport_epoch(), original.transport_epoch());
    assert_eq!(
        identity.viewport_generation(),
        original.viewport_generation()
    );
    assert!(identity.document_revision().get() > original.document_revision().get());
    assert!(replacement.sequence > old_sequence);
    assert!(solid(&replacement, B));
    gpu_equal(&gpu, &mut renderer, &replacement);
    session
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(replacement)
        .unwrap();
    session.stop().expect("normal owned retirement");
    session.stop().unwrap();
    assert!(matches!(
        session
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .document_state(),
        crate::CefDocumentState::Pending(_)
    ));
}
