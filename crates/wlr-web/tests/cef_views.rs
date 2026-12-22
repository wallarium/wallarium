//! Several browser views of one CEF instance on the CPU frame path: each view
//! paints its own extent, resizes, pauses and closes without disturbing the
//! others, and the instance retires them all at once.
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_content::PropertySnapshot;
use wlr_web::{
    CefBrowserActivity, CefBrowserActivityStatus, CefConfig, CefDocumentState, CefInstance,
    CefLifetime, CefPoll, CefUserPropertyState, CefViewId, CefViewport, OwnedPaint, PaintDamage,
    WebAssets,
};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web")
}
fn config() -> CefConfig {
    CefConfig::new(
        Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")),
        &PathBuf::from(
            std::env::var_os("WLR_CEF_RUNTIME")
                .expect("set WLR_CEF_RUNTIME to the exact installed CEF158 runtime directory"),
        ),
    )
    .unwrap()
    .with_lifetime(CefLifetime::Bounded(Duration::from_secs(60)))
    .unwrap()
}
/// The continuously animated first-party page: it paints on every animation
/// frame, and its bottom anchors are fixed red, green, blue and white quarters.
fn animated(viewport: CefViewport) -> CefInstance {
    CefInstance::launch_project_scaled(
        &config(),
        WebAssets::open(&fixtures().join("cadence/animation"), "index.html").unwrap(),
        viewport,
    )
    .unwrap()
}
fn first_viewport() -> CefViewport {
    CefViewport::new([320, 200], 120).unwrap()
}
fn second_viewport() -> CefViewport {
    CefViewport::new([256, 160], 180).unwrap()
}

/// The next paint of `view`, servicing the whole instance while it waits.
fn frame(session: &mut CefInstance, view: CefViewId, until: Instant) -> OwnedPaint {
    loop {
        assert!(
            Instant::now() < until,
            "bounded paint of view {}: {}",
            view.get(),
            session.diagnostics()
        );
        match session
            .view_mut(view)
            .expect("open view")
            .poll_frame()
            .expect("owned CEF stream")
        {
            CefPoll::Frame(frame) => return frame,
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => panic!("unexpected stop before a paint of view {}", view.get()),
        }
    }
}
fn recycle(session: &mut CefInstance, view: CefViewId, paint: OwnedPaint) {
    session
        .view_mut(view)
        .expect("open view")
        .recycle_paint(paint)
        .expect("return canvas");
}
/// The authored anchors of the animation page, in BGRA, at the extent the
/// paint was made for.
fn assert_anchors(paint: &OwnedPaint, physical: [u32; 2]) {
    assert_eq!([paint.width, paint.height], physical);
    assert_eq!(paint.stride, physical[0] as usize * 4);
    assert_eq!(paint.pixels.len(), paint.stride * paint.height as usize);
    let y = paint.height as usize * 85 / 100;
    for (quarter, bgra) in [
        [0, 0, 255, 255],
        [0, 255, 0, 255],
        [255, 0, 0, 255],
        [255, 255, 255, 255],
    ]
    .into_iter()
    .enumerate()
    {
        let x = paint.width as usize * (2 * quarter + 1) / 8;
        let at = y * paint.stride + x * 4;
        assert_eq!(
            paint.pixels[at..at + 4],
            bgra,
            "anchor {quarter} of a {physical:?} paint"
        );
    }
}
/// Descendant processes of this test process: the instance's process tree.
fn descendants() -> Vec<u32> {
    let parents: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let parent = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()?;
            Some((pid, parent))
        })
        .collect();
    let mut tree = vec![std::process::id()];
    let mut at = 0;
    while at < tree.len() {
        let parent = tree[at];
        tree.extend(
            parents
                .iter()
                .filter(|(_, of)| *of == parent)
                .map(|(pid, _)| *pid),
        );
        at += 1;
    }
    tree.remove(0);
    tree
}
fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state != "Z")
    })
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn two_views_paint_their_own_extents() {
    let mut session = animated(first_viewport());
    let until = Instant::now() + Duration::from_secs(15);
    let first = frame(&mut session, CefViewId::FIRST, until);
    let second_id = session.create_view(second_viewport()).unwrap();
    assert_eq!(second_id, CefViewId::FIRST.next().unwrap());
    assert_eq!(
        session.view_ids().collect::<Vec<_>>(),
        [CefViewId::FIRST, second_id]
    );
    let second = frame(&mut session, second_id, until);
    for (paint, view, viewport) in [
        (&first, CefViewId::FIRST, first_viewport()),
        (&second, second_id, second_viewport()),
    ] {
        assert_anchors(paint, viewport.physical_size());
        let identity = paint.source_identity().expect("owned provenance");
        assert_eq!(identity.view(), view);
        assert_eq!(
            identity.viewport_generation(),
            session.view(view).unwrap().generation()
        );
    }
    assert_eq!(second.width, 384, "1.5 device scale of 256 CSS pixels");
    recycle(&mut session, CefViewId::FIRST, first);
    recycle(&mut session, second_id, second);
    session.stop().unwrap();
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn resize_view_keeps_the_other_stream() {
    let mut session = animated(first_viewport());
    let until = Instant::now() + Duration::from_secs(15);
    let first = frame(&mut session, CefViewId::FIRST, until);
    let first_generation = first.generation;
    recycle(&mut session, CefViewId::FIRST, first);
    let second = session.create_view(second_viewport()).unwrap();
    let paint = frame(&mut session, second, until);
    let old_generation = paint.generation;
    recycle(&mut session, second, paint);
    let resized = CefViewport::new([200, 120], 120).unwrap();
    session
        .view_mut(second)
        .unwrap()
        .resize_viewport(resized)
        .unwrap();
    let new_generation = session.view(second).unwrap().generation();
    assert!(new_generation > old_generation);
    let paint = loop {
        let paint = frame(&mut session, second, until);
        if paint.generation == new_generation {
            break paint;
        }
        recycle(&mut session, second, paint);
    };
    assert_anchors(&paint, resized.physical_size());
    assert_eq!(
        paint.damage(),
        PaintDamage::Full,
        "a new generation starts from a full paint"
    );
    recycle(&mut session, second, paint);
    for _ in 0..3 {
        let paint = frame(&mut session, CefViewId::FIRST, until);
        assert_eq!(paint.generation, first_generation);
        assert_anchors(&paint, first_viewport().physical_size());
        recycle(&mut session, CefViewId::FIRST, paint);
    }
    assert_eq!(
        session.view(CefViewId::FIRST).unwrap().generation(),
        first_generation
    );
    session.stop().unwrap();
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn close_view_keeps_instance() {
    let mut session = animated(first_viewport());
    let until = Instant::now() + Duration::from_secs(20);
    let paint = frame(&mut session, CefViewId::FIRST, until);
    recycle(&mut session, CefViewId::FIRST, paint);
    let second = session.create_view(second_viewport()).unwrap();
    let paint = frame(&mut session, second, until);
    recycle(&mut session, second, paint);
    session.close_view(second).unwrap();
    assert!(session.view(second).is_none());
    assert_eq!(session.view_ids().collect::<Vec<_>>(), [CefViewId::FIRST]);
    let watched = Instant::now();
    let mut last = 0;
    let mut paints = 0;
    while watched.elapsed() < Duration::from_millis(1500) {
        let paint = frame(&mut session, CefViewId::FIRST, until);
        assert!(paint.sequence > last);
        last = paint.sequence;
        paints += 1;
        recycle(&mut session, CefViewId::FIRST, paint);
    }
    assert!(paints > 10, "the first view keeps painting: {paints}");
    assert_eq!(session.recovery_reason(), None);
    let third = session.create_view(second_viewport()).unwrap();
    assert_eq!(third.get(), 3, "closed numbers are not reused");
    let paint = frame(&mut session, third, until);
    assert_anchors(&paint, second_viewport().physical_size());
    assert_eq!(paint.source_identity().unwrap().view(), third);
    recycle(&mut session, third, paint);
    session.stop().unwrap();
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn paused_view_does_not_stall_the_other() {
    let mut session = animated(first_viewport());
    let until = Instant::now() + Duration::from_secs(20);
    let paint = frame(&mut session, CefViewId::FIRST, until);
    recycle(&mut session, CefViewId::FIRST, paint);
    let second = session.create_view(second_viewport()).unwrap();
    let paint = frame(&mut session, second, until);
    recycle(&mut session, second, paint);
    session
        .view_mut(second)
        .unwrap()
        .request_browser_activity(CefBrowserActivity::Paused)
        .unwrap();
    while session.view(second).unwrap().browser_activity().unwrap()
        != CefBrowserActivityStatus::Paused
    {
        let paint = frame(&mut session, CefViewId::FIRST, until);
        recycle(&mut session, CefViewId::FIRST, paint);
    }
    let watched = Instant::now();
    let mut paints = 0;
    while watched.elapsed() < Duration::from_secs(1) {
        let paint = frame(&mut session, CefViewId::FIRST, until);
        paints += 1;
        recycle(&mut session, CefViewId::FIRST, paint);
        assert!(matches!(
            session.view_mut(second).unwrap().poll_frame().unwrap(),
            CefPoll::Pending
        ));
    }
    assert!(paints > 10, "the active view keeps painting: {paints}");
    session
        .view_mut(second)
        .unwrap()
        .request_browser_activity(CefBrowserActivity::Active)
        .unwrap();
    let paint = frame(&mut session, second, until);
    assert_anchors(&paint, second_viewport().physical_size());
    assert_eq!(
        session.view(second).unwrap().browser_activity().unwrap(),
        CefBrowserActivityStatus::Active
    );
    recycle(&mut session, second, paint);
    assert_eq!(session.recovery_reason(), None);
    session.stop().unwrap();
}

fn properties_root() -> PathBuf {
    fixtures().join("user-properties")
}
/// The `phase` property set to `value` over the authored defaults.
fn phase(directory: &Path, value: u64) -> PropertySnapshot {
    std::fs::write(
        directory.join("project.json"),
        serde_json::to_vec(&serde_json::json!({"dependency":"base","preset":{"phase":value}}))
            .unwrap(),
    )
    .unwrap();
    wlr_content::resolve_project(
        directory,
        &BTreeMap::from([("base".into(), properties_root())]),
    )
    .unwrap()
    .properties()
    .clone()
}
/// The first paint of `view` whose document is Ready with property `revision`
/// applied, after `after`.
fn ready(session: &mut CefInstance, view: CefViewId, revision: u64, after: u64) -> OwnedPaint {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let paint = frame(session, view, until);
        let identity = paint.source_identity().expect("owned provenance");
        if let CefDocumentState::Ready {
            identity: current,
            through_sequence,
        } = session.view(view).unwrap().document_state()
            && current == identity
            && identity.property_revision().get() == revision
            && paint.sequence >= through_sequence
            && paint.sequence > after
        {
            return paint;
        }
        recycle(session, view, paint);
    }
}
fn literal(paint: &OwnedPaint, physical: [u32; 2], bgra: [u8; 4]) {
    assert_eq!([paint.width, paint.height], physical);
    assert!(
        paint
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == bgra),
        "authored opaque BGRA {bgra:?}"
    );
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn property_update_reaches_every_view() {
    let directory =
        std::env::temp_dir().join(format!("wlr-views-properties-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let config = config()
        .with_user_properties(
            &wlr_content::load_project(&properties_root())
                .unwrap()
                .property_snapshot()
                .unwrap(),
        )
        .unwrap();
    let first_viewport = CefViewport::new([128, 96], 120).unwrap();
    let second_viewport = CefViewport::new([96, 64], 120).unwrap();
    let mut session = CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(&properties_root(), "index.html").unwrap(),
        first_viewport,
    )
    .unwrap();
    // The page paints only when a property changes it: each view's first
    // applied paint is the one to wait for.
    let mut after = BTreeMap::new();
    let paint = ready(&mut session, CefViewId::FIRST, 1, 0);
    literal(&paint, first_viewport.physical_size(), [0, 0, 255, 255]);
    after.insert(CefViewId::FIRST, paint.sequence);
    recycle(&mut session, CefViewId::FIRST, paint);
    let second = session.create_view(second_viewport).unwrap();
    let paint = ready(&mut session, second, 1, 0);
    literal(&paint, second_viewport.physical_size(), [0, 0, 255, 255]);
    after.insert(second, paint.sequence);
    recycle(&mut session, second, paint);
    let views = [
        (CefViewId::FIRST, first_viewport),
        (second, second_viewport),
    ];
    assert_eq!(
        session
            .update_user_properties(&phase(&directory, 2))
            .unwrap()
            .get(),
        2
    );
    for (view, viewport) in views {
        let paint = ready(&mut session, view, 2, after[&view]);
        literal(&paint, viewport.physical_size(), [0, 255, 0, 255]);
        recycle(&mut session, view, paint);
        let until = Instant::now() + Duration::from_secs(3);
        while !matches!(
            session.view(view).unwrap().user_property_state(),
            CefUserPropertyState::Applied { revision, .. } if revision.get() == 2
        ) {
            assert!(
                Instant::now() < until,
                "property ACK of view {}",
                view.get()
            );
            if let CefPoll::Frame(paint) = session.view_mut(view).unwrap().poll_frame().unwrap() {
                recycle(&mut session, view, paint);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    session.stop().unwrap();
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn stop_with_two_views_retires_cleanly() {
    let mut session = animated(first_viewport());
    let until = Instant::now() + Duration::from_secs(15);
    let paint = frame(&mut session, CefViewId::FIRST, until);
    recycle(&mut session, CefViewId::FIRST, paint);
    let second = session.create_view(second_viewport()).unwrap();
    let paint = frame(&mut session, second, until);
    recycle(&mut session, second, paint);
    let tree = descendants();
    assert!(!tree.is_empty(), "the instance runs a process tree");
    session.stop().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while tree.iter().any(|pid| running(*pid)) {
        assert!(
            Instant::now() < until,
            "instance processes outlived stop: {:?}",
            tree.iter().filter(|pid| running(**pid)).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    session.stop().unwrap();
}

/// `memory.max` and `pids.max` of the browser scope the instance's process
/// tree runs in, read from the kernel files of its cgroup.
fn scope_limits() -> (u64, u32) {
    let tree = descendants();
    let group = tree
        .iter()
        .find_map(|pid| {
            let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
            let path = membership
                .lines()
                .find_map(|line| line.strip_prefix("0::"))?
                .to_owned();
            let leaf = path.rsplit('/').next()?;
            (leaf.starts_with("wlr-web-") && leaf.ends_with(".scope")).then_some(path)
        })
        .unwrap_or_else(|| panic!("no browser scope among {tree:?}"));
    let directory = Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/'));
    let read = |name: &str| {
        std::fs::read_to_string(directory.join(name))
            .unwrap_or_else(|error| panic!("{name} of {}: {error}", directory.display()))
            .trim()
            .to_owned()
    };
    (
        read("memory.max").parse().unwrap(),
        read("pids.max").parse().unwrap(),
    )
}

/// The scope of a software-composited instance holds 256 MiB and 128 tasks plus
/// 768 MiB and 64 tasks per open view: raised before a view is created, lowered
/// after it closed once the scope's usage is under the lower limits.
#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn native_second_view_raises_scope_limits_and_closing_it_lowers_them() {
    const ONE_VIEW: (u64, u32) = (1_073_741_824, 192);
    const TWO_VIEWS: (u64, u32) = (1_879_048_192, 256);
    let mut session = animated(first_viewport());
    let until = Instant::now() + Duration::from_secs(40);
    let paint = frame(&mut session, CefViewId::FIRST, until);
    recycle(&mut session, CefViewId::FIRST, paint);
    assert_eq!(scope_limits(), ONE_VIEW);
    let second = session.create_view(second_viewport()).unwrap();
    assert_eq!(scope_limits(), TWO_VIEWS, "raised before the view exists");
    let paint = frame(&mut session, second, until);
    recycle(&mut session, second, paint);
    assert_eq!(scope_limits(), TWO_VIEWS);
    session.close_view(second).unwrap();
    let lowered = Instant::now() + Duration::from_secs(10);
    while scope_limits() != ONE_VIEW {
        assert!(
            Instant::now() < lowered,
            "limits of one view within 10 s of the close: {:?}",
            scope_limits()
        );
        let paint = frame(&mut session, CefViewId::FIRST, until);
        recycle(&mut session, CefViewId::FIRST, paint);
    }
    assert_eq!(session.recovery_reason(), None);
    session.stop().unwrap();
}

/// A view created right after launch, before the first paint, raises the scope
/// limits while `systemd-run` may still be starting the scope and the sandbox
/// may still be checking them: the instance starts and both views paint. The
/// instance runs in a systemd scope (no contained service is configured).
#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn second_view_right_after_launch_keeps_the_instance() {
    const TWO_VIEWS: (u64, u32) = (1_879_048_192, 256);
    let mut session = animated(first_viewport());
    let second = session.create_view(second_viewport()).unwrap();
    let until = Instant::now() + Duration::from_secs(40);
    for (view, viewport) in [
        (CefViewId::FIRST, first_viewport()),
        (second, second_viewport()),
    ] {
        let paint = frame(&mut session, view, until);
        assert_anchors(&paint, viewport.physical_size());
        recycle(&mut session, view, paint);
    }
    assert_eq!(scope_limits(), TWO_VIEWS);
    assert_eq!(session.recovery_reason(), None);
    session.stop().unwrap();
}

/// At the view limit, a closed view's place frees only once its browser is
/// gone: closing and creating in quick turns never exceeds the limit, and the
/// instance and its other views go on.
#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn rapid_close_and_create_at_the_view_limit_keeps_the_instance() {
    let small = CefViewport::new([96, 64], 120).unwrap();
    let mut session = animated(small);
    let until = Instant::now() + Duration::from_secs(60);
    let paint = frame(&mut session, CefViewId::FIRST, until);
    recycle(&mut session, CefViewId::FIRST, paint);
    while session.view_ids().count() < 5 {
        session.create_view(small).unwrap();
    }
    assert!(session.create_view(small).is_err(), "five views at most");
    for _ in 0..8 {
        let oldest = session
            .view_ids()
            .find(|view| *view != CefViewId::FIRST)
            .unwrap();
        session.close_view(oldest).unwrap();
        let created = loop {
            assert!(Instant::now() < until, "a closed place frees");
            match session.create_view(small) {
                Ok(created) => break created,
                Err(wlr_web::WebError::Limit("browser view limit reached")) => {
                    let paint = frame(&mut session, CefViewId::FIRST, until);
                    recycle(&mut session, CefViewId::FIRST, paint);
                }
                Err(error) => panic!("create at the limit: {error}"),
            }
        };
        assert_eq!(session.view_ids().count(), 5);
        let paint = frame(&mut session, created, until);
        assert_anchors(&paint, small.physical_size());
        recycle(&mut session, created, paint);
    }
    assert_eq!(session.recovery_reason(), None);
    for view in session.view_ids().collect::<Vec<_>>() {
        let paint = frame(&mut session, view, until);
        recycle(&mut session, view, paint);
    }
    session.stop().unwrap();
}

/// The host PCM stream as a consumer sees it: chunks numbered without gaps, and
/// within one epoch a sample timeline without gaps from zero.
struct PcmStream {
    sequence: u64,
    generation: Option<u64>,
    frames: u64,
}
impl PcmStream {
    /// Takes `block`; a later epoch than the current one only while `new_epoch`.
    fn take(&mut self, block: &wlr_web::OwnedPcm, new_epoch: bool) {
        assert_eq!(
            block.sequence,
            self.sequence + 1,
            "no hidden dropped chunks"
        );
        self.sequence = block.sequence;
        assert!(
            block
                .samples
                .iter()
                .all(|sample| sample.is_finite() && (-1.0..=1.0).contains(sample)),
            "finite normalized PCM"
        );
        if self.generation != Some(block.generation) {
            assert!(
                self.generation.is_none_or(|old| block.generation > old) && new_epoch,
                "epoch {} after {:?}",
                block.generation,
                self.generation
            );
            self.generation = Some(block.generation);
            self.frames = 0;
        }
        let expected = Duration::from_nanos(self.frames * 1_000_000_000 / 48000);
        assert!(
            block.timestamp.abs_diff(expected) <= Duration::from_nanos(1),
            "sample timeline {:?} vs {expected:?}",
            block.timestamp
        );
        self.frames += block.samples.len() as u64 / 2;
    }
}

/// Takes and returns the pending paint of every open view.
fn service_paints(session: &mut CefInstance) {
    for id in session.view_ids().collect::<Vec<_>>() {
        if let CefPoll::Frame(paint) = session
            .view_mut(id)
            .expect("open view")
            .poll_frame()
            .expect("paint alongside PCM")
        {
            recycle(session, id, paint);
        }
    }
}

#[test]
#[ignore = "requires exact CEF158/local audio capture, user scope and sandbox; explicit WLR_CEF_RUNTIME"]
fn closing_the_sounding_view_moves_sound_to_the_next_view() {
    let root = support::audio_playback("wlr-cef-views-sound");
    let mut session = CefInstance::launch_project_scaled(
        &config().with_local_audio(),
        WebAssets::open(root.path(), "index.html").unwrap(),
        first_viewport(),
    )
    .unwrap();
    // A view is created once the instance runs, as every consumer does.
    let paint = frame(
        &mut session,
        CefViewId::FIRST,
        Instant::now() + Duration::from_secs(15),
    );
    recycle(&mut session, CefViewId::FIRST, paint);
    let second = session.create_view(second_viewport()).unwrap();
    let mut stream = PcmStream {
        sequence: 0,
        generation: None,
        frames: 0,
    };
    // Two open views play the same page: one stream of one epoch is heard.
    let until = Instant::now() + Duration::from_secs(15);
    let mut heard = 0;
    while heard < 48000 {
        assert!(
            Instant::now() < until,
            "PCM of two open views: {}",
            session.diagnostics()
        );
        while let Some(block) = session.poll_audio().expect("bounded CEF PCM") {
            let first = stream.generation.is_none();
            stream.take(&block, first);
            heard += block.samples.len() / 2;
        }
        service_paints(&mut session);
        std::thread::sleep(Duration::from_millis(8));
    }
    let old = stream.generation.unwrap();

    session.close_view(CefViewId::FIRST).unwrap();
    let moved = Instant::now();
    let mut loud = 0;
    while stream.generation == Some(old) || loud < 4800 {
        assert!(
            moved.elapsed() < Duration::from_secs(5),
            "sound of the next view: epoch {:?}, {loud} loud frames: {}",
            stream.generation,
            session.diagnostics()
        );
        while let Some(block) = session.poll_audio().expect("bounded CEF PCM") {
            stream.take(&block, true);
            if stream.generation != Some(old) {
                loud += block
                    .samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .filter(|frame| frame.iter().any(|sample| sample.abs() > 0.01))
                    .count();
            }
        }
        service_paints(&mut session);
        std::thread::sleep(Duration::from_millis(8));
    }
    println!(
        "sound moved from epoch {old} to {:?} after {:?}",
        stream.generation,
        moved.elapsed()
    );
    // The page is still: the view that now sounds paints a resize.
    let resized = CefViewport::new([200, 120], 120).unwrap();
    session
        .view_mut(second)
        .unwrap()
        .resize_viewport(resized)
        .unwrap();
    let generation = session.view(second).unwrap().generation();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < until,
            "resize paint: {}",
            session.diagnostics()
        );
        while session.poll_audio().expect("bounded CEF PCM").is_some() {}
        match session.view_mut(second).unwrap().poll_frame().unwrap() {
            CefPoll::Frame(paint) => {
                let current = paint.generation == generation;
                let extent = [paint.width, paint.height];
                recycle(&mut session, second, paint);
                if current {
                    assert_eq!(extent, resized.physical_size());
                    break;
                }
            }
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(8)),
            CefPoll::Stopped => panic!("stopped before the resize paint"),
        }
    }
    assert_eq!(session.view_ids().collect::<Vec<_>>(), [second]);
    assert_eq!(session.recovery_reason(), None);
    session.stop().unwrap();
}
