//! What a real browser tells of a page with something wrong, which goes on being shown.
#[path = "support/ffmpeg.rs"]
mod ffmpeg;
#[path = "support/root.rs"]
mod root;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wlr_web::{
    AudioState, CefConfig, CefInstance, CefLifetime, CefMediaPlayback, CefMediaProperties,
    CefMediaSnapshot, CefPoll, CefUserPropertyState, CefViewId, CefViewport, WebAssets,
};
use wlr_web::{CefPagePlace, CefPageProblem, CefPageProblemKind as Kind};

const VIDEO: [&str; 6] = [
    "-f",
    "lavfi",
    "-i",
    "color=c=0x2060c0:s=64x48:r=30:d=2",
    "-pix_fmt",
    "yuv420p",
];

fn project(name: &str) -> root::TemporaryRoot {
    let root = root::private_root(name);
    let pages = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/page-problems");
    for page in std::fs::read_dir(pages).unwrap() {
        let page = page.unwrap();
        std::fs::copy(page.path(), root.path().join(page.file_name())).unwrap();
    }
    std::fs::write(root.path().join("notes.xyz"), "notes").unwrap();
    std::fs::copy(
        root.path().join("sound.html"),
        root.path().join("index.html"),
    )
    .unwrap();
    for (file, codec) in [
        ("vp8.webm", "libvpx"),
        ("vp9.webm", "libvpx-vp9"),
        ("h264.mp4", "libx264"),
    ] {
        let arguments = [&VIDEO[..], &["-c:v", codec]].concat();
        ffmpeg::ffmpeg(&root.path().join(file), &arguments);
    }
    std::fs::copy(
        root.path().join("h264.mp4"),
        root.path().join("h264-too.mp4"),
    )
    .unwrap();
    root
}

fn launch(root: &root::TemporaryRoot, entry: &str) -> CefInstance {
    launch_with(root, entry, &[])
}

fn launch_with(root: &root::TemporaryRoot, entry: &str, typed: &[(&str, &str)]) -> CefInstance {
    let runtime = PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME"));
    let mut project =
        wlr_content::resolve_project(root.path(), &std::collections::BTreeMap::new()).unwrap();
    let typed = typed
        .iter()
        .map(|&(name, text)| (name.into(), wlr_content::PropertyValue::Text(text.into())))
        .collect();
    project.apply_user_values(&typed).unwrap();
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .unwrap()
        .with_lifetime(CefLifetime::Continuous)
        .unwrap()
        .with_user_properties(project.properties())
        .unwrap();
    CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(root.path(), entry).unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap()
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn trouble_without_a_word_is_told_and_the_page_goes_on() {
    let root = project("wlr-problems-wordless");
    let mut session = launch(&root, "wordless.html");
    let told = told(&mut session, 2);
    assert!(of(&told, Kind::Exception).contains(&"uncaught exception"));
    assert!(of(&told, Kind::Media).is_empty(), "no address is no file");
    assert!(!of(&told, Kind::Console).is_empty());
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_page_that_calls_on_the_network_is_broken_only_by_what_it_throws() {
    let root = project("wlr-problems-refused");
    let mut session = launch(&root, "refused.html");
    let told = told(&mut session, 3);
    let mut network = of(&told, Kind::Network);
    network.sort_unstable();
    assert_eq!(
        network,
        [
            "connect-src (https://api.example.org)",
            "connect-src (https://weather.example.org)",
            "connect-src (wss://live.example.org:8443)",
            "script-src-elem (https://api.example.org)",
        ]
    );
    let broken = of(&told, Kind::Exception);
    assert_eq!(broken.len(), 1, "{told:?}");
    assert!(broken[0].contains("weather"), "{told:?}");
    for secret in ["SECRET", "37.8", "bob"] {
        assert!(!format!("{told:?}").contains(secret), "{secret}: {told:?}");
    }
    session.stop().unwrap();
}

/// Shows the page for `seconds` after its first frame and returns what was told. The page must be drawing to the end.
fn told(session: &mut CefInstance, seconds: u64) -> Vec<CefPageProblem> {
    let mut problems = Vec::new();
    let started = Instant::now();
    let mut shown: Option<Instant> = None;
    let mut last = started;
    while shown.is_none_or(|shown| shown.elapsed() < Duration::from_secs(seconds)) {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{}",
            session.diagnostics()
        );
        let mut view = session.view_mut(CefViewId::FIRST).unwrap();
        if let CefPoll::Frame(frame) = view.poll_frame().expect("the wallpaper goes on") {
            view.recycle_paint(frame).unwrap();
            shown.get_or_insert_with(Instant::now);
            last = Instant::now();
        }
        problems.extend(session.take_page_problems());
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(last.elapsed() < Duration::from_secs(2), "it still draws");
    for problem in &problems {
        println!(
            "{problem:?} => {:?}",
            problem.journal().map(|line| line.to_string())
        );
    }
    problems
}
fn of(told: &[CefPageProblem], kind: Kind) -> Vec<&str> {
    let of_kind = told.iter().filter(|problem| problem.kind() == kind);
    of_kind.map(CefPageProblem::text).collect()
}
/// The files of the project and the origins the problems of a kind are about, in order.
fn places(told: &[CefPageProblem], kind: Kind) -> Vec<Option<&str>> {
    let of_kind = told.iter().filter(|problem| problem.kind() == kind);
    let mut places: Vec<_> = of_kind
        .map(|problem| {
            problem.place().map(|place| match place {
                CefPagePlace::File(name) => name.as_str(),
                CefPagePlace::Origin(origin) => origin.as_str(),
            })
        })
        .collect();
    places.sort_unstable();
    places
}

/// What may leave the journal: a page can name a script as it likes, and a video at a
/// refused address is the closed network and no unknown format.
#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_place_is_a_file_of_the_project_or_a_foreign_origin() {
    let root = project("wlr-problems-places");
    let mut session = launch(&root, "places.html");
    let told = told(&mut session, 2);
    assert_eq!(
        places(&told, Kind::Exception),
        [None, Some("load.js"), Some("places.html")],
        "{told:?}"
    );
    assert_eq!(places(&told, Kind::Media), [Some("h264.mp4")], "{told:?}");
    assert_eq!(
        places(&told, Kind::Network),
        [Some("https://films.example.org")],
        "{told:?}"
    );
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn an_uncaught_exception_and_the_words_of_the_console_are_told() {
    let root = project("wlr-problems-scripts");
    let mut session = launch(&root, "scripts.html");
    let told = told(&mut session, 2);
    assert_eq!(of(&told, Kind::Exception).len(), 2);
    let console = of(&told, Kind::Console);
    assert_eq!(console.len(), 3, "{console:?}");
    assert!(console[0].contains("at load") && console[0].ends_with("(/load.js:1)"));
    assert!(console[1].contains("missingName"));
    assert!(console[2].contains("said by the page"));
    assert_eq!(told.len(), 5);
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_sound_page_with_interrupted_media_is_not_called_broken() {
    let root = project("wlr-problems-sound");
    let mut session = launch(&root, "sound.html");
    let told = told(&mut session, 3);
    assert!(
        told.iter().all(|problem| problem.kind() == Kind::Console),
        "{told:?}"
    );
    assert!(
        !of(&told, Kind::Console)
            .iter()
            .any(|line| line.contains("expected"))
    );
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_refused_request_is_the_closed_network_and_not_a_broken_script() {
    let root = project("wlr-problems-network");
    for (entry, kind, text) in [
        (
            "network.html",
            Kind::Network,
            "connect-src (https://weather.example.org)",
        ),
        ("worker.html", Kind::Policy, "worker-src (/draw.js)"),
    ] {
        let mut session = launch(&root, entry);
        let told = told(&mut session, 2);
        assert_eq!(of(&told, kind), [text]);
        assert!(of(&told, Kind::Exception).is_empty(), "{told:?}");
        assert!(!format!("{told:?}").contains("SECRET"), "{told:?}");
        session.stop().unwrap();
    }
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn missing_files_and_unknown_formats_are_told_apart() {
    let root = project("wlr-problems-files");
    let mut session = launch(&root, "files.html");
    let told = told(&mut session, 2);
    let mut missing = of(&told, Kind::MissingFile);
    missing.sort_unstable();
    assert_eq!(missing, ["/lost-too.webm", "/lost.png", "/lost.webm"]);
    assert_eq!(of(&told, Kind::Media), ["/h264.mp4"]);
    assert_eq!(of(&told, Kind::UnknownFile), ["/notes.xyz"]);
    assert_eq!(of(&told, Kind::CutFile), ["/long.json"]);
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_page_that_fails_without_end_is_told_a_few_times() {
    let root = project("wlr-problems-many");
    for (entry, most) in [("frames.html", 8), ("reload.html", 1)] {
        let mut session = launch(&root, entry);
        let told = told(&mut session, 10);
        let lines = of(&told, Kind::Console).len();
        assert!((1..=most).contains(&lines), "{entry}: {told:?}");
        assert_eq!(told.len(), lines + of(&told, Kind::Exception).len());
        session.stop().unwrap();
    }
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn handlers_that_throw_are_told_and_get_the_next_value() {
    let root = project("wlr-problems-handlers");
    let mut session = launch(&root, "handlers.html");
    play(&mut session, "");
    session.set_spectrum_state(AudioState::Running, 1).unwrap();
    let mut told = told(&mut session, 1);
    session
        .submit_spectrum(&[0.5; 128], 1, Instant::now())
        .unwrap();
    let mut project =
        wlr_content::resolve_project(root.path(), &std::collections::BTreeMap::new()).unwrap();
    project
        .apply_user_values(&std::collections::BTreeMap::from([(
            "level".to_owned(),
            wlr_content::PropertyValue::Number(2.0),
        )]))
        .unwrap();
    session
        .update_user_properties(project.properties())
        .unwrap();
    told.extend(self::told(&mut session, 2));
    let handlers = of(&told, Kind::Console);
    for name in [
        "user properties",
        "general properties",
        "spectrum",
        "player status",
    ] {
        let lines = handlers.iter().filter(|line| line.contains(name)).count();
        assert_eq!(lines, 1, "{name}: {told:?}");
    }
    assert!(handlers.iter().all(|line| line.contains("(/handlers.js:")));
    assert_eq!(of(&told, Kind::Exception).len(), 4);
    assert!(matches!(
        session.view(CefViewId::FIRST).unwrap().user_property_state(),
        CefUserPropertyState::Applied { revision, .. } if revision.get() == 2
    ));
    session.stop().unwrap();
}

/// A player plays the track `title`.
fn play(session: &mut CefInstance, title: &str) {
    session
        .update_media_snapshot(CefMediaSnapshot {
            enabled: true,
            playback: CefMediaPlayback::Playing,
            properties: CefMediaProperties {
                title: title.into(),
                ..Default::default()
            },
            thumbnail: Default::default(),
            position: 0.0,
            duration: 0.0,
        })
        .unwrap();
}

/// How many times the reader is told why there are no words.
fn explained(told: &[CefPageProblem]) -> usize {
    let explains = |problem: &&CefPageProblem| problem.text().contains("WLR_WEB_TRACE=1");
    told.iter().filter(explains).count()
}

const TYPED: [(&str, &str); 2] = [
    ("key", "PROPKEY123"),
    ("picture", "/home/user/Pictures/My cat.png"),
];

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn what_a_person_entered_is_not_told_whatever_the_page_does_with_it() {
    let root = project("wlr-problems-personal");
    let mut session = launch_with(&root, "personal.html", &TYPED);
    let told = told(&mut session, 3);
    let all = format!("{told:?}").to_lowercase();
    for part in ["propkey", "propke", "p r o p", "user", "cat", "%20"] {
        assert!(!all.contains(part), "{part}: {told:?}");
    }
    let console = of(&told, Kind::Console);
    assert_eq!(console[0], "before the settings (/personal.js:3)");
    assert!(
        console[1..]
            .iter()
            .any(|line| line.contains("(/personal.js:")),
        "the place is still told: {told:?}"
    );
    assert_eq!(of(&told, Kind::MissingFile), [".png"]);
    assert_eq!(of(&told, Kind::Network), ["connect-src"]);
    assert_eq!(
        places(&told, Kind::Network),
        [None],
        "the host is made of it"
    );
    assert!(places(&told, Kind::Exception).contains(&Some("personal.js")));
    assert!(!of(&told, Kind::Exception).is_empty());
    assert_eq!(explained(&told), 1);
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_page_that_does_not_ask_for_what_a_person_entered_or_plays_keeps_its_words() {
    let root = project("wlr-problems-deaf");
    let mut session = launch_with(&root, "scripts.html", &TYPED);
    play(&mut session, "PROPKEY song");
    let told = told(&mut session, 2);
    let console = of(&told, Kind::Console);
    assert!(console.iter().any(|line| line.contains("said by the page")));
    assert_eq!(explained(&told), 0);
    session.stop().unwrap();
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg, user scope and sandbox"]
fn a_track_is_given_to_the_page_and_not_told() {
    let root = project("wlr-problems-track");
    let mut session = launch(&root, "track.html");
    play(&mut session, "PROPKEY song");
    let told = told(&mut session, 3);
    assert!(!format!("{told:?}").contains("PROPKEY"), "{told:?}");
    let console = of(&told, Kind::Console);
    for words in ["before the track", "a player"] {
        assert!(console.iter().any(|line| line.contains(words)), "{told:?}");
    }
    assert_eq!(of(&told, Kind::MissingFile), [".webp"], "the page got it");
    assert_eq!(explained(&told), 1);
    session.stop().unwrap();
}
