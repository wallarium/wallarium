//! A page that reads its files without end takes nothing from its own picture or from
//! another view of the same browser.
#[path = "support/root.rs"]
mod root;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_web::{CefConfig, CefInstance, CefLifetime, CefPoll, CefViewId, CefViewport, WebAssets};

/// Frames per second of every view and the longest time each went without one.
fn frames(session: &mut CefInstance, views: &[CefViewId], seconds: u64) -> Vec<(f64, Duration)> {
    let started = Instant::now();
    let mut seen = vec![(0u32, started, Duration::ZERO); views.len()];
    while started.elapsed() < Duration::from_secs(seconds) {
        for (view, seen) in views.iter().zip(&mut seen) {
            let mut view = session.view_mut(*view).unwrap();
            if let CefPoll::Frame(frame) = view.poll_frame().expect("the browser stays") {
                view.recycle_paint(frame).unwrap();
                *seen = (seen.0 + 1, Instant::now(), seen.2.max(seen.1.elapsed()));
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    seen.into_iter()
        .map(|(count, _, longest)| (f64::from(count) / seconds as f64, longest))
        .collect()
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, user scope and sandbox; takes 25 s"]
fn a_page_that_reads_without_end_does_not_slow_its_picture_or_another_view() {
    let root = root::private_root("wlr-greedy-files");
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/greedy-files");
    std::fs::copy(page.join("index.html"), root.path().join("index.html")).unwrap();
    std::fs::File::create(root.path().join("large.data"))
        .unwrap()
        .set_len(200 * 1024 * 1024)
        .unwrap();
    let runtime = PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .unwrap()
        .with_lifetime(CefLifetime::Continuous)
        .unwrap()
        .with_frame_rate(60)
        .unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(root.path(), "index.html").unwrap(),
        CefViewport::new([320, 200], 120).unwrap(),
    )
    .unwrap();
    let second = session
        .create_view(CefViewport::new([256, 160], 120).unwrap())
        .unwrap();
    let views = [CefViewId::FIRST, second];
    frames(&mut session, &views, 4);
    let quiet = frames(&mut session, &views, 5);
    frames(&mut session, &views, 5);
    let greedy = frames(&mut session, &views, 10);
    println!("quiet {quiet:?}\ngreedy {greedy:?}");
    for ((before, _), (now, longest)) in quiet.iter().zip(&greedy) {
        assert!(*now > before * 0.8, "{before} frames a second became {now}");
        assert!(*longest < Duration::from_millis(500), "{longest:?}");
    }
    session.stop().unwrap();
}
