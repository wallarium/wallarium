//! Source-prepared isolated native lifecycle qualification; no desktop/audio sink.
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use wlr_web::{
    CefBrowserActivity as Activity, CefBrowserActivityStatus as Status, CefConfig, CefInstance,
    CefPoll, Viewport, WebAssets,
};
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-activity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let source =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser-activity");
        for file in ["index.html", "main.js"] {
            std::fs::copy(source.join(file), root.join(file)).unwrap();
        }
        // Two seconds of authored 48kHz stereo16 PCM, no external assets/codecs.
        let frames = 96000u32;
        let size = frames * 4;
        let mut wav = Vec::with_capacity(size as usize + 44);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(size + 36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48000u32.to_le_bytes());
        wav.extend_from_slice(&192000u32.to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&size.to_le_bytes());
        for i in 0..frames {
            let sample =
                ((f64::from(i) * 440. * std::f64::consts::TAU / 48000.).sin() * 4000.) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(root.join("tone.wav"), wav).unwrap();
        Self(root)
    }
    fn launch(&self, boot_paused: bool) -> CefInstance {
        let helper = PathBuf::from(
            std::env::var_os("WLR_CEF_HELPER").expect("explicit matched production helper"),
        );
        let runtime =
            PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit CEF158 runtime"));
        std::fs::write(self.0.join("project.json"),serde_json::to_vec(&serde_json::json!({"type":"web","file":"index.html","general":{"properties":{"bootPaused":{"type":"bool","value":boot_paused}}}})).unwrap()).unwrap();
        let snapshot = wlr_content::load_project(&self.0)
            .unwrap()
            .property_snapshot()
            .unwrap();
        let config = CefConfig::new(&helper, &runtime)
            .unwrap()
            .with_user_properties(&snapshot)
            .unwrap()
            .with_local_audio()
            .with_timeout(Duration::from_secs(30))
            .unwrap();
        CefInstance::launch_project(
            &config,
            WebAssets::open(&self.0, "index.html").unwrap(),
            Viewport::new(128, 96).unwrap(),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[derive(Default)]
struct Seen {
    sequence: u64,
    identity: Option<wlr_web::CefFrameIdentity>,
    pcm_epoch: u64,
    pcm_packets: usize,
    nonzero: bool,
    green: bool,
    paints: usize,
    ready: bool,
}
fn service(session: &mut CefInstance, seen: &mut Seen) {
    match session
        .view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .poll_frame()
        .expect("live native activity session")
    {
        CefPoll::Frame(frame) => {
            assert_ne!(
                session
                    .view(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .browser_activity()
                    .unwrap(),
                Status::Paused,
                "no returned frame after public applied pause"
            );
            seen.sequence = frame.sequence;
            seen.identity = frame.source_identity();
            seen.paints += 1;
            assert_eq!((frame.width, frame.height, frame.stride), (128, 96, 512));
            seen.ready |= frame.pixels[4..8] == [255, 255, 255, 255];
            seen.green = frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[231, 101, 17, 255]);
            assert!(
                !frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p == &[0, 0, 255, 255]),
                "authored lifecycle assertion failed"
            );
            session
                .view_mut(wlr_web::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(frame)
                .unwrap();
        }
        CefPoll::Pending => {}
        CefPoll::Stopped => panic!("unexpected stopped session"),
    }
    for _ in 0..32 {
        let Some(pcm) = session.poll_audio().unwrap() else {
            break;
        };
        assert_ne!(
            session
                .view(wlr_web::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap(),
            Status::Paused,
            "no returned PCM after public applied pause"
        );
        seen.pcm_packets += 1;
        seen.pcm_epoch = pcm.generation;
        seen.nonzero |= pcm.samples.iter().any(|v| v.abs() > 0.01);
    }
}
fn until(
    a: &mut CefInstance,
    sa: &mut Seen,
    b: &mut CefInstance,
    sb: &mut Seen,
    condition: impl Fn(&CefInstance, &Seen, &Seen) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition(a, sa, sb) {
        assert!(
            Instant::now() < deadline,
            "native activity deadline: {}",
            a.diagnostics()
        );
        service(a, sa);
        service(b, sb);
        std::thread::sleep(Duration::from_millis(2));
    }
}
#[test]
#[ignore = "requires explicit production WLR_CEF_HELPER/WLR_CEF_RUNTIME, isolated CEF158 slot; no playback"]
fn per_browser_native_pause_resume_fences_authored_work_and_fresh_pcm() {
    let fixture = Fixture::new();
    let mut a = fixture.launch(false);
    let mut b = fixture.launch(true);
    let (mut sa, mut sb) = (Seen::default(), Seen::default());
    // Real App ordering: request before the first poll/readiness with configured
    // revision1 properties. Bootstrap may run while output remains gated.
    b.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Paused)
        .unwrap();
    until(&mut b, &mut sb, &mut a, &mut sa, |b, _, _| {
        b.view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap()
            == Status::Paused
    });
    assert_eq!(sb.paints, 0, "early pause never exposed bootstrap output");
    assert_eq!(sb.pcm_packets, 0, "early pause never exposed bootstrap PCM");
    b.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Active)
        .unwrap();
    until(&mut a, &mut sa, &mut b, &mut sb, |_, a, b| {
        a.identity.is_some() && a.ready && a.nonzero && b.identity.is_some() && b.ready && b.nonzero
    });
    let identity = sa.identity;
    assert_eq!(identity.unwrap().property_revision().get(), 1);
    assert_eq!(sb.identity.unwrap().property_revision().get(), 1);
    let old_epoch = sa.pcm_epoch;
    a.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Paused)
        .unwrap();
    until(&mut a, &mut sa, &mut b, &mut sb, |a, _, _| {
        a.view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap()
            == Status::Paused
    });
    let stopped_sequence = sa.sequence;
    let stopped_pcm_packets = sa.pcm_packets;
    let independent = sb.sequence;
    let independent_paints = sb.paints;
    sb.nonzero = false;
    let quiet = Instant::now() + Duration::from_millis(900);
    while Instant::now() < quiet {
        service(&mut a, &mut sa);
        assert_eq!(
            sa.pcm_packets, stopped_pcm_packets,
            "service must not consume any PCM during applied pause"
        );
        service(&mut b, &mut sb);
        assert_eq!(
            sa.sequence, stopped_sequence,
            "no canvas during applied pause"
        );
        assert!(
            a.poll_audio().unwrap().is_none(),
            "no host PCM during pause"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        sb.sequence > independent && sb.paints > independent_paints && sb.nonzero,
        "independent browser continues"
    );
    sa.nonzero = false;
    a.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Active)
        .unwrap();
    until(&mut a, &mut sa, &mut b, &mut sb, |a, s, _| {
        a.view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap()
            == Status::Active
            && s.green
            && s.nonzero
    });
    assert_eq!(
        sa.identity, identity,
        "pause does not fabricate document/property identity"
    );
    assert!(
        sa.sequence > stopped_sequence && sa.pcm_epoch > old_epoch,
        "new canvas floor and PCM epoch"
    );
    // Opposite request while the native pause transaction is still in flight
    // must complete both ordered targets, never leave a frozen Active browser.
    sa.green = false;
    a.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Paused)
        .unwrap();
    a.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Active)
        .unwrap();
    until(&mut a, &mut sa, &mut b, &mut sb, |a, s, _| {
        a.view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap()
            == Status::Active
            && s.green
    });
    assert_eq!(sa.identity, identity);
    b.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Paused)
        .unwrap();
    until(&mut b, &mut sb, &mut a, &mut sa, |b, _, _| {
        b.view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap()
            == Status::Paused
    });
    b.stop().unwrap(); // stop from an applied native pause, no implicit resume
    a.view_mut(wlr_web::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(Activity::Paused)
        .unwrap();
    a.stop().unwrap(); // stop while transition is pending

    assert!(
        a.view(wlr_web::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .is_err()
    );
    assert!(a.poll_audio().is_err());
}

/// A monitor changes its size while the wallpaper stands still for longer than a page may
/// owe an answer: the page owes the new picture only from its return.
#[test]
#[ignore = "requires WLR_CEF_RUNTIME, user scope and sandbox; the page stands for 35 s"]
fn a_size_changed_in_a_long_pause_is_drawn_after_the_return_by_the_same_browser() {
    use wlr_web::{CefLifetime, CefViewId, CefViewport};
    let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    let runtime = PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME"));
    let config = CefConfig::new(
        std::path::Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &runtime,
    )
    .unwrap()
    .with_lifetime(CefLifetime::Continuous)
    .unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&page, "index.html").unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap();
    // Serves the page until `done` and returns the size of its last frame.
    let serve = |session: &mut CefInstance,
                 seconds: u64,
                 done: &dyn Fn(Status, Option<[u32; 2]>) -> bool| {
        let until = Instant::now() + Duration::from_secs(seconds);
        let mut size = None;
        loop {
            let mut view = session.view_mut(CefViewId::FIRST).unwrap();
            if let CefPoll::Frame(frame) = view.poll_frame().expect("the browser stays") {
                size = Some([frame.width, frame.height]);
                view.recycle_paint(frame).unwrap();
            }
            let view = session.view(CefViewId::FIRST).unwrap();
            if done(view.browser_activity().unwrap(), size) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    assert!(serve(&mut session, 30, &|_, size| size == Some([128, 96])));
    let request = |session: &mut CefInstance, activity| {
        let mut view = session.view_mut(CefViewId::FIRST).unwrap();
        view.request_browser_activity(activity).unwrap();
    };
    request(&mut session, Activity::Paused);
    assert!(serve(&mut session, 30, &|status, _| status == Status::Paused));
    session
        .view_mut(CefViewId::FIRST)
        .unwrap()
        .resize_viewport(CefViewport::new([160, 120], 120).unwrap())
        .unwrap();
    let drew = serve(&mut session, 35, &|_, size| size.is_some());
    assert!(!drew, "a page that stands still draws nothing");

    request(&mut session, Activity::Active);
    assert!(serve(&mut session, 30, &|status, size| {
        status == Status::Active && size == Some([160, 120])
    }));
    assert_eq!(session.recovery_reason(), None);
    session.stop().unwrap();
}
