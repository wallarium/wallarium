//! sway adapter: i3-ipc framing, tree classification and the event-driven
//! monitor on a fake socket.
//!
//! Fixtures in `fixtures/sway/` are the examples of sway-ipc(7) as of sway
//! 1.12 (`sway/sway-ipc.7.scd`, commit
//! 88869399f421d9180dd8b6ed0b5a1f4a3585d252), copied verbatim except for
//! trailing commas the man page has inside `idle_inhibitors` (not valid
//! JSON). Variants are derived from them in the tests.
use super::super::{Adapter, LayoutSource, Size, Visibility, snapshot::Monitor};
use super::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::net::UnixListener,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const TREE: &str = include_str!("fixtures/sway/get_tree.json");
const WINDOW_NEW: &str = include_str!("fixtures/sway/event_window_new.json");
const WORKSPACE_INIT: &str = include_str!("fixtures/sway/event_workspace_init.json");
const SUBSCRIBED: &str = include_str!("fixtures/sway/subscribe_reply.json");
/// `GET_TREE` of a live sway 1.12 (nested, wayland backend, 1280x800):
/// two windows stacked under a docked bar, gaps inner 10 / outer 6,
/// `normal` borders. Captured 2026-11-20, unchanged.
const LIVE_STACKED: &str = include_str!("fixtures/sway/live_tree_stacked_bar.json");

fn tree() -> Value {
    serde_json::from_str(TREE).unwrap()
}

/// The `eDP-1` workspace `1` of the man-page tree.
fn workspace(tree: &mut Value) -> &mut Value {
    &mut tree["nodes"][1]["nodes"][0]
}

fn classify(tree: &Value) -> Option<Visibility> {
    parse_tree(tree)
        .unwrap()
        .get("eDP-1")
        .map(|view| view.classify())
}

/// A named change of the man-page tree and the classification it gives.
type TreeVariant = (&'static str, Box<dyn Fn(&mut Value)>, Option<Visibility>);

#[test]
fn desktop_sway_classifies_the_man_page_tree_and_its_variants() {
    use Visibility::*;
    let desktop = parse_tree(&tree()).unwrap();
    // The scratchpad output `__i3` is not an output.
    assert_eq!(desktop.keys().collect::<Vec<_>>(), ["eDP-1"]);
    let view = &desktop["eDP-1"];
    assert_eq!(view.area, (0., 0., 1920., 1080.));
    assert!(!view.fullscreen);
    // urxvt and termite side by side below a 23 px bar: 97.9 %. Each
    // title bar is a rectangle of its own, placed by `deco_rect` relative
    // to the parent (the man page puts both at the workspace origin, inside
    // the windows; the union counts them once).
    assert_eq!(
        view.windows,
        [
            (0., 23., 960., 48.),
            (0., 23., 960., 1080.),
            (0., 23., 960., 48.),
            (960., 23., 1920., 1080.)
        ]
    );
    assert_eq!(view.classify(), Occluded);

    let variants: Vec<TreeVariant> = vec![
        (
            "termite fullscreen on its workspace",
            Box::new(|t| workspace(t)["nodes"][1]["fullscreen_mode"] = json!(1)),
            Some(Fullscreen),
        ),
        (
            "global fullscreen",
            Box::new(|t| workspace(t)["nodes"][1]["fullscreen_mode"] = json!(2)),
            Some(Fullscreen),
        ),
        (
            "termite closed: half the output",
            Box::new(|t| {
                workspace(t)["nodes"].as_array_mut().unwrap().pop();
            }),
            Some(Open),
        ),
        (
            "termite a hidden tab",
            Box::new(|t| workspace(t)["nodes"][1]["visible"] = json!(false)),
            Some(Open),
        ),
        (
            "termite floating on the other half",
            Box::new(|t| {
                let window = workspace(t)["nodes"].as_array_mut().unwrap().pop().unwrap();
                workspace(t)["floating_nodes"] = json!([window]);
            }),
            Some(Occluded),
        ),
        (
            "both in a split container",
            Box::new(|t| {
                let windows = workspace(t)["nodes"].take();
                workspace(t)["nodes"] = json!([{"type":"con","rect":{"x":0,"y":23,"width":1920,"height":1057},"nodes":windows}]);
            }),
            Some(Occluded),
        ),
        (
            "a window reaching past the output is clipped",
            Box::new(|t| {
                workspace(t)["nodes"][0]["rect"] =
                    json!({"x":-5000,"y":23,"width":5100,"height":1057});
            }),
            Some(Open),
        ),
        (
            "another workspace is current",
            Box::new(|t| t["nodes"][1]["current_workspace"] = json!("2")),
            None,
        ),
        (
            "fullscreen on a hidden workspace does not count",
            Box::new(|t| {
                t["nodes"][1]["current_workspace"] = json!("2");
                let mut other = workspace(t).clone();
                other["name"] = json!("2");
                other["nodes"] = json!([]);
                workspace(t)["nodes"][1]["fullscreen_mode"] = json!(1);
                t["nodes"][1]["nodes"].as_array_mut().unwrap().push(other);
            }),
            Some(Open),
        ),
    ];
    for (name, change, expected) in variants {
        let mut tree = tree();
        change(&mut tree);
        assert_eq!(classify(&tree), expected, "{name}");
    }
}

#[test]
fn desktop_sway_tree_refuses_malformed_and_unbounded_input() {
    assert!(parse_tree(&json!([])).is_err());
    let mut bad = tree();
    workspace(&mut bad)["nodes"][0]["rect"] = json!({"x":0,"y":0,"width":-1,"height":1});
    assert!(parse_tree(&bad).is_err());
    let mut bad = tree();
    workspace(&mut bad)["nodes"] = json!({"not":"an array"});
    assert!(parse_tree(&bad).is_err());
    let mut bad = tree();
    bad["nodes"][1]["rect"] = Value::Null;
    assert!(parse_tree(&bad).is_err());
    // Nesting deeper than the walk allows (serde_json allows 128).
    let mut deep = json!({"type":"con","rect":{"x":0,"y":0,"width":1,"height":1},"nodes":[]});
    for _ in 0..80 {
        deep = json!({"type":"con","nodes":[deep]});
    }
    let mut bad = tree();
    workspace(&mut bad)["nodes"] = json!([deep]);
    assert_eq!(parse_tree(&bad), Err("sway tree exceeds depth bound"));
    // More windows than the bound, flat.
    let window = workspace(&mut tree())["nodes"][0].clone();
    let mut bad = tree();
    workspace(&mut bad)["nodes"] = Value::Array(vec![window; MAX_WINDOWS + 1]);
    assert_eq!(parse_tree(&bad), Err("sway tree exceeds window bound"));
}

#[test]
fn desktop_sway_frames_split_messages_and_refuses_oversized_headers() {
    let messages = [
        frame(SUBSCRIBE, SUBSCRIBED.as_bytes()),
        frame(EVENT_WINDOW, WINDOW_NEW.as_bytes()),
        frame(GET_TREE, TREE.as_bytes()),
        frame(EVENT_OUTPUT, b""),
    ]
    .concat();
    for split in [1, 7, 13, 14, 15, 4096] {
        let mut decoder = Decoder::default();
        let mut seen = Vec::new();
        for chunk in messages.chunks(split) {
            decoder
                .feed(chunk, |kind, payload| {
                    seen.push((kind, payload.len()));
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            seen,
            [
                (SUBSCRIBE, SUBSCRIBED.len()),
                (EVENT_WINDOW, WINDOW_NEW.len()),
                (GET_TREE, TREE.len()),
                (EVENT_OUTPUT, 0),
            ],
            "chunks of {split}"
        );
    }
    // The length is refused from the header, before any payload is kept.
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&u32::try_from(MAX_MESSAGE + 1).unwrap().to_ne_bytes());
    header.extend_from_slice(&GET_TREE.to_ne_bytes());
    let mut decoder = Decoder::default();
    let error = decoder
        .feed(&[header.as_slice(), &[b'{'; 1024]].concat(), |_, _| Ok(()))
        .unwrap_err();
    assert!(error.to_string().contains("exceeds"), "{error}");
    assert!(decoder.bytes.len() <= HEADER);
    let mut decoder = Decoder::default();
    assert!(
        decoder
            .feed(b"i4-ipc\0\0\0\0\0\0\0\0", |_, _| Ok(()))
            .is_err()
    );
}

#[test]
fn desktop_sway_requeries_only_on_events_that_can_move_windows() {
    let window = |change: &str| json!({"change":change,"container":{}}).to_string();
    let cases = [
        (EVENT_WINDOW, WINDOW_NEW.to_owned(), true),
        (EVENT_WORKSPACE, WORKSPACE_INIT.to_owned(), true),
        (EVENT_OUTPUT, r#"{"change":"unspecified"}"#.to_owned(), true),
        (EVENT_WINDOW, window("close"), true),
        (EVENT_WINDOW, window("move"), true),
        (EVENT_WINDOW, window("floating"), true),
        (EVENT_WINDOW, window("fullscreen_mode"), true),
        (EVENT_WINDOW, window("focus"), true),
        (EVENT_WINDOW, window("some-future-change"), true),
        (EVENT_WINDOW, window("title"), false),
        (EVENT_WINDOW, window("mark"), false),
        (EVENT_WINDOW, window("urgent"), false),
        (EVENT_WORKSPACE, r#"{"change":"urgent"}"#.to_owned(), false),
        (EVENT_WORKSPACE, r#"{"change":"rename"}"#.to_owned(), false),
        (EVENT | 2, r#"{"change":"default"}"#.to_owned(), false),
        // `layout`, `resize` and `gaps` send no event; the binding that
        // ran them does.
        (
            EVENT_BINDING,
            r#"{"change":"run","binding":{"command":"layout tabbed"}}"#.to_owned(),
            true,
        ),
        (
            EVENT | 4,
            r#"{"id":"bar-0","mode":"dock"}"#.to_owned(),
            false,
        ),
    ];
    for (kind, payload, expected) in cases {
        assert_eq!(
            moves_windows(kind, payload.as_bytes()),
            expected,
            "{payload}"
        );
    }
}

/// Counts wake-ups like the manager loop's eventfd would see them.
#[derive(Default)]
pub(crate) struct Wakes(AtomicUsize);
impl std::task::Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
impl Wakes {
    pub(crate) fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

pub(crate) fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(2));
    }
}

pub(crate) fn temp_dir(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "wlr-{name}-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

/// A sway that answers `SUBSCRIBE` and `GET_TREE` with `tree` and lets the
/// test write events between the replies.
struct FakeSway {
    writer: Arc<Mutex<Option<UnixStream>>>,
    tree: Arc<Mutex<Value>>,
    queries: Arc<AtomicUsize>,
    peer: Option<thread::JoinHandle<()>>,
}
impl FakeSway {
    fn start(path: &std::path::Path) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        let writer = Arc::new(Mutex::new(None::<UnixStream>));
        let tree = Arc::new(Mutex::new(self::tree()));
        let queries = Arc::new(AtomicUsize::new(0));
        let peer = {
            let (writer, tree, queries) = (writer.clone(), tree.clone(), queries.clone());
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                *writer.lock().unwrap() = Some(stream.try_clone().unwrap());
                let reply = |kind, payload: &[u8]| {
                    let mut writer = writer.lock().unwrap();
                    writer
                        .as_mut()
                        .unwrap()
                        .write_all(&frame(kind, payload))
                        .unwrap();
                };
                let mut decoder = Decoder::default();
                let mut chunk = [0u8; 4096];
                loop {
                    let count = stream.read(&mut chunk).unwrap();
                    if count == 0 {
                        return;
                    }
                    decoder
                        .feed(&chunk[..count], |kind, payload| {
                            match kind {
                                SUBSCRIBE => {
                                    assert_eq!(payload, EVENTS);
                                    reply(SUBSCRIBE, SUBSCRIBED.as_bytes());
                                }
                                GET_TREE => {
                                    queries.fetch_add(1, Ordering::SeqCst);
                                    let tree = tree.lock().unwrap().to_string();
                                    reply(GET_TREE, tree.as_bytes());
                                }
                                other => panic!("unexpected request {other}"),
                            }
                            Ok(())
                        })
                        .unwrap();
                }
            })
        };
        Self {
            writer,
            tree,
            queries,
            peer: Some(peer),
        }
    }
    fn event(&self, kind: u32, payload: &str) {
        let mut writer = self.writer.lock().unwrap();
        writer
            .as_mut()
            .expect("connected")
            .write_all(&frame(kind, payload.as_bytes()))
            .unwrap();
    }
    fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}
impl Drop for FakeSway {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.take() {
            let _ = peer.join();
        }
    }
}

fn visibility(monitor: &Monitor) -> Option<BTreeMap<String, Visibility>> {
    monitor
        .changed_since(None)
        .and_then(|layout| layout.visibility)
}

#[test]
fn desktop_sway_wakes_only_when_the_classification_changes() {
    let directory = temp_dir("desktop-sway");
    let path = directory.join("sway-ipc.sock");
    let sway = FakeSway::start(&path);
    let wakes = Arc::new(Wakes::default());
    let monitor = Monitor::spawn(
        Adapter::Sway(path.clone()),
        Some(std::task::Waker::from(Arc::clone(&wakes))),
        None,
    )
    .unwrap();
    let size = Size {
        width: 1920.,
        height: 1080.,
    };
    monitor.set_outputs(&BTreeMap::from([("eDP-1".to_owned(), Some(size))]));
    let occluded = Some(BTreeMap::from([("eDP-1".to_owned(), Visibility::Occluded)]));
    wait_until("connected and classified", || {
        visibility(&monitor) == occluded
    });
    // The adapter wakes after it publishes. Once it has read one more event, the
    // wake for the classification is counted.
    let title = json!({"change":"title","container":{}}).to_string();
    sway.event(EVENT_WINDOW, &title);
    wait_until("one more event read", || monitor.status()["events"] == 1);
    let settled = wakes.count();
    assert!(settled >= 1, "the first classification wakes");
    let seen = monitor
        .changed_since(None)
        .map(|layout| (layout.epoch, layout.revision));
    assert_eq!(monitor.status()["adapter"], "sway");

    // Titles never re-query.
    let queries = sway.queries();
    for _ in 0..100 {
        sway.event(EVENT_WINDOW, &title);
    }
    wait_until("titles consumed", || monitor.status()["events"] == 101);
    assert_eq!(sway.queries(), queries, "a title event costs no query");

    // A storm of events that re-query an unchanged tree.
    let focus = json!({"change":"focus","container":{}}).to_string();
    for id in 0..200 {
        match id % 4 {
            0 => sway.event(EVENT_WINDOW, &focus),
            1 => sway.event(EVENT_WINDOW, WINDOW_NEW),
            2 => sway.event(EVENT_WORKSPACE, WORKSPACE_INIT),
            _ => sway.event(EVENT_OUTPUT, r#"{"change":"unspecified"}"#),
        }
    }
    // The events are counted before the query they ask for is sent. One more
    // window under the covering one marks the end: once it is seen, every answer
    // with the storm's tree has been judged.
    wait_until("storm consumed", || monitor.status()["events"] == 301);
    let windows = monitor.status()["windows"].clone();
    {
        let mut tree = sway.tree.lock().unwrap();
        let nodes = workspace(&mut tree)["nodes"].as_array_mut().unwrap();
        nodes.push(nodes[0].clone());
    }
    sway.event(EVENT_WINDOW, WINDOW_NEW);
    wait_until("the mark answered", || {
        monitor.status()["windows"] != windows
    });
    assert!(sway.queries() > queries, "the storm re-queried");
    assert_eq!(
        wakes.count(),
        settled,
        "unchanged classification never wakes"
    );
    assert_eq!(
        monitor.changed_since(seen),
        None,
        "and publishes no revision"
    );

    // One fullscreen change: one wake.
    workspace(&mut sway.tree.lock().unwrap())["nodes"][1]["fullscreen_mode"] = json!(1);
    sway.event(
        EVENT_WINDOW,
        &json!({"change":"fullscreen_mode","container":{}}).to_string(),
    );
    let fullscreen = Some(BTreeMap::from([(
        "eDP-1".to_owned(),
        Visibility::Fullscreen,
    )]));
    wait_until("fullscreen published", || {
        visibility(&monitor) == fullscreen
    });
    wait_until("one wake", || wakes.count() == settled + 1);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(wakes.count(), settled + 1, "exactly one wake");

    // Stop interrupts the idle wait at once.
    let begin = Instant::now();
    drop(monitor);
    assert!(begin.elapsed() < Duration::from_secs(1));
    drop(sway);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn desktop_sway_lost_socket_is_unknown_and_reconnects_with_a_bound() {
    let directory = temp_dir("desktop-sway-lost");
    let (observed, states) = std::sync::mpsc::sync_channel(64);
    let monitor = Monitor::spawn(
        Adapter::Sway(directory.join("absent.sock")),
        None,
        Some(observed),
    )
    .unwrap();
    while states.recv_timeout(Duration::from_secs(10)).unwrap() != "disconnected" {}
    assert_eq!(monitor.changed_since(None).unwrap().visibility, None);
    let begin = Instant::now();
    drop(monitor);
    assert!(
        begin.elapsed() < Duration::from_secs(1),
        "Stop wakes the reconnect wait"
    );
    fs::remove_dir_all(directory).unwrap();
}

/// Audit p1: the snapshot adapters (sway, Hyprland, KWin, X11) gave up for
/// good after three failed connections. A compositor that comes back later
/// is read again, from a fresh snapshot.
#[test]
fn desktop_sway_reconnects_after_three_failures_with_a_fresh_snapshot() {
    let directory = temp_dir("desktop-sway-back");
    let path = directory.join("sway-ipc.sock");
    let (observed, states) = std::sync::mpsc::sync_channel(64);
    let monitor = Monitor::spawn(Adapter::Sway(path.clone()), None, Some(observed)).unwrap();
    monitor.set_outputs(&BTreeMap::from([("eDP-1".to_owned(), None)]));
    let mut failures = 0;
    while failures < 3 {
        let state = states.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_ne!(state, "reconnect-exhausted");
        failures += usize::from(state == "disconnected");
    }
    assert_eq!(visibility(&monitor), None, "no compositor: layout unknown");
    let sway = FakeSway::start(&path);
    let occluded = Some(BTreeMap::from([("eDP-1".to_owned(), Visibility::Occluded)]));
    let deadline = Instant::now() + Duration::from_secs(30);
    while visibility(&monitor) != occluded {
        assert!(
            Instant::now() < deadline,
            "not read again: {}",
            monitor.status()
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(monitor.changed_since(None).unwrap().epoch, 4);
    drop(monitor);
    drop(sway);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn desktop_sway_counts_title_bars_of_a_live_tree() {
    // sway 1.12 reports `rect` without the title bar and `deco_rect`
    // relative to the parent. Two stacked windows under a bar leave only
    // gaps and the bar open (9.4 %): the visible window alone covers 84 %,
    // with both stacked titles 90.6 %.
    let tree: Value = serde_json::from_str(LIVE_STACKED).unwrap();
    let desktop = parse_tree(&tree).unwrap();
    let view = &desktop["WL-1"];
    assert_eq!(view.area, (0., 0., 1280., 800.));
    assert!(
        view.windows.contains(&(16., 41., 1264., 68.)),
        "hidden stacked window title"
    );
    assert!(
        view.windows.contains(&(16., 68., 1264., 95.)),
        "visible window title"
    );
    assert!(
        view.windows.contains(&(16., 95., 1264., 784.)),
        "visible window"
    );
    assert_eq!(view.classify(), Visibility::Occluded);
}

#[test]
fn desktop_sway_classifies_an_output_whose_size_the_manager_lacks() {
    // Live under sway 1.12 the manager may hold no logical size for an
    // output (the worker re-configured an unchanged surface); the tree
    // carries the output rectangle, so the classification does not wait.
    let directory = temp_dir("desktop-sway-no-size");
    let path = directory.join("sway-ipc.sock");
    let sway = FakeSway::start(&path);
    let monitor = Monitor::spawn(Adapter::Sway(path.clone()), None, None).unwrap();
    monitor.set_outputs(&BTreeMap::from([("eDP-1".to_owned(), None)]));
    let occluded = Some(BTreeMap::from([("eDP-1".to_owned(), Visibility::Occluded)]));
    wait_until("classified without a size", || {
        visibility(&monitor) == occluded
    });
    assert_eq!(monitor.status()["outputs"]["eDP-1"]["logical"], Value::Null);
    drop(monitor);
    drop(sway);
    fs::remove_dir_all(directory).unwrap();
}
