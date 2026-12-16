use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use wlr_web::{CefConfig, CefInstance, CefPoll, Viewport};

fn helper() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")).to_owned()
}
fn runtime() -> PathBuf {
    std::env::var_os("WLR_CEF_RUNTIME")
        .map(PathBuf::from)
        .expect("set WLR_CEF_RUNTIME to the exact installed CEF135 runtime directory")
}

#[test]
fn direct_helper_without_owned_pipes_refuses_before_native_initialization() {
    let output = Command::new(helper())
        .output()
        .expect("run helper negative CLI");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("exclusively inherited"));
}

#[test]
#[ignore = "requires exact installed CEF135 runtime, explicit WLR_CEF_RUNTIME"]
fn abi_mismatches_refuse_before_execute_or_initialize() {
    let library = runtime().join("libcef.so");
    for extra in [
        "--expected-hash=0000000000000000000000000000000000000000",
        "--expected-major=134",
    ] {
        let output = Command::new(helper())
            .arg("--abi-check")
            .arg(&library)
            .arg(extra)
            .output()
            .expect("ABI mismatch diagnostic");
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "mismatch must refuse: {extra}");
        assert!(
            diagnostic.contains("mismatch"),
            "explicit mismatch: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("initializing browser"),
            "mismatch returns before initialization"
        );
    }
    let output = Command::new(helper())
        .arg("--abi-check")
        .arg(library)
        .output()
        .expect("matching ABI diagnostic");
    assert!(
        output.status.success(),
        "matching guard: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The first-party timed red/green page as a rooted project.
fn timed_project() -> wlr_web::WebAssets {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    wlr_web::WebAssets::open(&root, "index.html").expect("first-party timed project")
}

fn frame(session: &mut CefInstance, until: Instant) -> wlr_web::OwnedPaint {
    loop {
        assert!(Instant::now() < until, "bounded CEF paint wait");
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("owned CEF stream")
        {
            CefPoll::Frame(frame) => return frame,
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => panic!("unexpected stop before frame"),
        }
    }
}

#[test]
#[ignore = "requires exact installed CEF135 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn real_onpaint_temporal_frame_resize_and_clean_restart() {
    let config = CefConfig::new(&helper(), &runtime()).expect("matching runtime resource manifest");
    let mut session = CefInstance::launch_project(
        &config,
        timed_project(),
        Viewport::new(128, 96).expect("viewport"),
    )
    .expect("isolated launch");
    let until = Instant::now() + Duration::from_secs(12);
    let mut red = false;
    let mut green = false;
    let mut last_sequence = 0;
    while !red || !green {
        let paint = frame(&mut session, until);
        assert_eq!(
            paint.pixels.len(),
            paint.width as usize * paint.height as usize * 4
        );
        assert!(
            paint
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255),
            "opaque CEF profile validated on authored paints"
        );
        assert!(paint.sequence > last_sequence);
        last_sequence = paint.sequence;
        let sample =
            &paint.pixels[(paint.width as usize + 1) * 4..(paint.width as usize + 1) * 4 + 4];
        red |= sample == [40, 30, 220, 255];
        green |= red && sample == [60, 210, 20, 255];
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(paint)
            .expect("return canvas");
    }
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .resize(Viewport::new(160, 90).expect("resize viewport"))
        .expect("request resize");
    let resized = frame(&mut session, until);
    assert_eq!(
        (
            resized.width,
            resized.height,
            resized.stride,
            resized.generation
        ),
        (160, 90, 640, 2)
    );
    assert_eq!(
        &resized.pixels[(160 + 1) * 4..(160 + 1) * 4 + 4],
        &[60, 210, 20, 255]
    );
    session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(resized)
        .expect("return canvas");
    session
        .stop()
        .expect("CEF closes browser, shutdown releases roots, helper exits zero");
    session.stop().expect("repeat stop");
    assert!(matches!(
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame(),
        Ok(CefPoll::Stopped)
    ));
    let mut recovered = CefInstance::launch_project(
        &config,
        timed_project(),
        Viewport::new(64, 48).expect("viewport"),
    )
    .expect("fresh helper");
    let paint = frame(&mut recovered, Instant::now() + Duration::from_secs(8));
    recovered
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(paint)
        .expect("return canvas");
    recovered.stop().expect("recovered close");
}

#[test]
#[ignore = "requires exact CEF135, user resource manager and sandbox, explicit WLR_CEF_RUNTIME"]
fn capped_project_root_survives_original_path_replacement() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let parent = std::env::temp_dir().join(format!("wlr-cef-root-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&parent).expect("private parent");
    let original = parent.join("project");
    std::fs::create_dir(&original).expect("original root");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    for name in ["index.html", "style.css", "main.js"] {
        std::fs::copy(fixture.join(name), original.join(name)).expect("copy first-party asset");
    }
    let assets = wlr_web::WebAssets::open(&original, "index.html").expect("securely opened root");
    std::fs::rename(&original, parent.join("held-original")).expect("rename original root");
    std::fs::create_dir(&original).expect("replacement root");
    std::fs::write(
        original.join("index.html"),
        "<!doctype html><body style='background:magenta'>replacement must not be loaded",
    )
    .expect("replacement HTML");
    let config = CefConfig::new(&helper(), &runtime())
        .expect("runtime")
        .with_timezone("Asia/Yekaterinburg")
        .expect("explicit timezone");
    let mut session =
        CefInstance::launch_project(&config, assets, Viewport::new(128, 96).expect("viewport"))
            .expect("owned capped project");
    let until = Instant::now() + Duration::from_secs(10);
    let mut red = false;
    let mut green = false;
    while !red || !green {
        let paint = frame(&mut session, until);
        let sample =
            &paint.pixels[(paint.width as usize + 1) * 4..(paint.width as usize + 1) * 4 + 4];
        red |= sample == [40, 30, 220, 255];
        green |= red && sample == [60, 210, 20, 255];
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(paint)
            .expect("return immutable canvas");
    }
    session
        .stop()
        .expect("graceful browser close and resource scope cleanup");
    std::fs::remove_dir_all(parent).expect("remove private first-party roots");
}
