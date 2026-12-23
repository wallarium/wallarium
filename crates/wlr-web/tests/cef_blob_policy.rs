//! Native Blob loader policy control; requires the owned CEF helper boundary.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_web::{CefConfig, CefInstance, CefLifetime, CefPoll, Viewport, WebAssets};

#[test]
#[ignore = "requires exact CEF158, user scope and sandbox; explicit WLR_CEF_RUNTIME"]
fn blob_scripts_and_code_from_strings_run_while_data_and_remote_scripts_are_csp_blocked() {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit pinned runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("owned exact helper/runtime")
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(20)))
        .expect("bounded helper");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/blob-script-policy");
    let mut session = CefInstance::launch_project(
        &config,
        WebAssets::open(&root, "index.html").expect("authored policy fixture"),
        Viewport::new(128, 96).expect("finite viewport"),
    )
    .expect("sandboxed project session");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "Blob policy completion timed out: {}",
            session.diagnostics()
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("actual CEF paint stream")
        {
            CefPoll::Frame(frame) => {
                assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
                assert_eq!(frame.pixels.len(), 128 * 96 * 4);
                // Green is authored only after two Blob onload stages, eval,
                // Function, a string timer and two actual CSP violations; red
                // startup pixels never qualify.
                let complete = frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [67, 157, 19, 255]);
                session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return bounded paint lease");
                if complete {
                    break;
                }
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => panic!(
                "helper stopped before policy completion: {}",
                session.diagnostics()
            ),
        }
    }
    session.stop().expect("normal owned helper stop");
    assert!(matches!(
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap(),
        CefPoll::Stopped
    ));
}
