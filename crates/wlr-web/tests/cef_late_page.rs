//! A page that keeps its thread for seconds answers late and stays; one that never
//! answers gets a new browser.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wlr_content::PropertySnapshot;
use wlr_web::{
    AudioState, CEF_FIRST_PAINT_BUDGET, CefConfig, CefInstance, CefLifetime, CefPoll, CefRecovery,
    CefRecoveryPoll, CefUserPropertyState, CefViewId, CefViewport, WebAssets, WebError,
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/late-page")
}
/// The properties of the page with `work` seconds.
fn working(seconds: f64) -> PropertySnapshot {
    let mut project = wlr_content::resolve_project(&root(), &BTreeMap::new()).unwrap();
    project
        .apply_user_values(&BTreeMap::from([(
            "work".to_owned(),
            wlr_content::PropertyValue::Number(seconds),
        )]))
        .unwrap();
    project.properties().clone()
}
fn launch(entry: &str) -> CefInstance {
    let config = CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit pinned runtime")),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Continuous)
    .unwrap()
    .with_user_properties(&working(0.0))
    .unwrap();
    CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&root(), entry).unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap()
}
/// Services the page until `done`, which gets the frames shown so far.
fn serve(
    session: &mut CefInstance,
    mut done: impl FnMut(&mut CefInstance, usize) -> bool,
) -> Result<(), WebError> {
    let until = Instant::now() + CEF_FIRST_PAINT_BUDGET * 2;
    let mut frames = 0;
    while !done(session, frames) {
        assert!(Instant::now() < until, "{}", session.diagnostics());
        let mut page = session.view_mut(CefViewId::FIRST).unwrap();
        if let CefPoll::Frame(frame) = page.poll_frame()? {
            page.recycle_paint(frame)?;
            frames += 1;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}
/// [`serve`] for a page that must keep its browser.
fn stays(session: &mut CefInstance, done: impl FnMut(&mut CefInstance, usize) -> bool) {
    if let Err(error) = serve(session, done) {
        panic!("recovery {:?}: {error}", session.recovery_reason());
    }
}
fn applied(session: &CefInstance, revision: u64) -> bool {
    matches!(
        session.view(CefViewId::FIRST).unwrap().user_property_state(),
        CefUserPropertyState::Applied { revision: applied, .. } if applied.get() == revision
    )
}

#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME"]
fn a_page_that_works_after_it_loads_is_shown() {
    let mut session = launch("loading.html");
    stays(&mut session, |session, frames| {
        frames > 2 && applied(session, 1)
    });
    session.stop().unwrap();
}

#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME"]
fn a_page_that_works_on_its_settings_or_the_sound_goes_on() {
    let mut session = launch("index.html");
    stays(&mut session, |_, frames| frames > 2);
    session.update_user_properties(&working(4.0)).unwrap();
    let since = Instant::now();
    stays(&mut session, |session, frames| {
        frames > 2 && applied(session, 2)
    });
    assert!(since.elapsed() >= Duration::from_secs(4), "it was late");

    session.set_spectrum_state(AudioState::Running, 1).unwrap();
    let since = Instant::now();
    let mut quiet = Instant::now();
    let mut seen = 0;
    let mut longest = Duration::ZERO;
    stays(&mut session, |session, frames| {
        session
            .submit_spectrum(&[1.0; 128], 1, Instant::now())
            .unwrap();
        if frames != seen {
            seen = frames;
            longest = longest.max(quiet.elapsed());
            quiet = Instant::now();
        }
        longest >= Duration::from_secs(3) && since.elapsed() >= Duration::from_secs(6)
    });
    session.stop().unwrap();
}

#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME"]
fn a_page_that_never_answers_gets_a_new_browser() {
    let mut session = launch("stuck.html");
    stays(&mut session, |_, frames| frames > 2);
    session.set_spectrum_state(AudioState::Running, 1).unwrap();
    let error = serve(&mut session, |session, _| {
        session
            .submit_spectrum(&[1.0; 128], 1, Instant::now())
            .unwrap();
        false
    })
    .expect_err("a stuck page is given up");
    assert!(session.recovery_reason().is_some(), "{error}");
    let mut owner = Some(session);
    let mut recovery = CefRecovery::recreate(&mut owner).unwrap();
    let until = Instant::now() + CEF_FIRST_PAINT_BUDGET;
    loop {
        match recovery.poll().unwrap() {
            CefRecoveryPoll::Pending => {
                assert!(Instant::now() < until, "bounded recreation");
                std::thread::sleep(Duration::from_millis(2));
            }
            CefRecoveryPoll::Ready(mut session) => {
                stays(&mut session, |_, frames| frames > 2);
                session.stop().unwrap();
                return;
            }
            other => panic!("unexpected {other:?}; {:?}", recovery.failure()),
        }
    }
}

/// Every new size asks for another picture. A page that gives none of them is as silent as
/// one that was asked once.
#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME; takes 35 s"]
fn a_page_that_hangs_is_given_up_though_its_size_changes_every_second() {
    let mut session = launch("stuck-later.html");
    stays(&mut session, |_, frames| frames > 0);
    std::thread::sleep(Duration::from_secs(1));
    let hung = Instant::now() + Duration::from_secs(2);
    stays(&mut session, |_, _| Instant::now() >= hung);
    let since = Instant::now();
    let mut sizes = 0;
    let error = serve(&mut session, |session, _| {
        if since.elapsed() >= Duration::from_secs(sizes) {
            sizes += 1;
            let size = [128 + (sizes % 2) as u32 * 32, 96];
            let mut view = session.view_mut(CefViewId::FIRST).unwrap();
            view.resize_viewport(CefViewport::new(size, 120).unwrap())
                .unwrap();
        }
        since.elapsed() > Duration::from_secs(45)
    })
    .expect_err("a page that hangs is given up");
    assert!(session.recovery_reason().is_some(), "{error}");
    assert!(since.elapsed() >= Duration::from_secs(29), "{error}");
}

/// The size may change faster than a picture of it can be made, as while a window is
/// dragged. The page draws all the time and keeps its browser.
#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME; takes 45 s"]
fn a_page_whose_size_changes_without_end_goes_on() {
    let mut session = launch("index.html");
    stays(&mut session, |_, frames| frames > 2);
    let since = Instant::now();
    let mut sizes = 0;
    stays(&mut session, |session, _| {
        if since.elapsed() >= Duration::from_millis(16 * sizes) {
            sizes += 1;
            let size = [128 + (sizes % 16) as u32 * 8, 96];
            let mut view = session.view_mut(CefViewId::FIRST).unwrap();
            view.resize_viewport(CefViewport::new(size, 120).unwrap())
                .unwrap();
        }
        since.elapsed() >= Duration::from_secs(40)
    });
    stays(&mut session, |_, frames| frames > 2);
    session.stop().unwrap();
}

/// Another view has its own start and nobody but the helper to judge it: a page that
/// never comes to a picture there gets a new browser, whatever the first view shows.
#[test]
#[ignore = "requires coordinated native CEF slot and WLR_CEF_RUNTIME; takes 35 s"]
fn a_second_view_that_never_shows_the_page_gets_a_new_browser() {
    let mut session = launch("reloading.html");
    stays(&mut session, |_, frames| frames > 2);
    let second = session
        .create_view(CefViewport::new([192, 96], 120).unwrap())
        .unwrap();
    let since = Instant::now();
    let error = serve(&mut session, |session, _| {
        let mut view = session.view_mut(second).unwrap();
        if let Ok(CefPoll::Frame(_)) = view.poll_frame() {
            panic!("a page that only loads itself was shown");
        }
        since.elapsed() > Duration::from_secs(45)
    })
    .expect_err("the second view is given up");
    assert!(session.recovery_reason().is_some(), "{error}");
    assert!(since.elapsed() >= Duration::from_secs(29), "{error}");
}
