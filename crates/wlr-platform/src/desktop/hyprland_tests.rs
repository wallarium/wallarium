//! Hyprland adapter: reply classification, event-line framing and the
//! event-driven monitor on fake sockets.
//!
//! Fixtures in `fixtures/hyprland/` follow the JSON that hyprctl's server
//! writes, field for field: `monitors.json` and `clients.json` the format
//! strings of `CCommandFormatter::getMonitorData`/`getWindowData` in
//! `src/ipc/s1/Commands.cpp` of Hyprland v0.57.2 (commit
//! 11cbc6c577b84ffb1edf4df3fc5b6128c3ae6947); the `-v0.40` pair those of
//! `src/debug/HyprCtl.cpp` in v0.40.0 (commit
//! cba1ade848feac44b2eda677503900639581c3f4), where workspaces have a
//! numeric id and fullscreen is a boolean with `fullscreenMode`. The values
//! are a made-up desktop: DP-1 2560x1440 at scale 1 with two tiled windows
//! (and a hidden group member), eDP-1 2880x1800 at scale 1.25 (2304x1440
//! logical) with one floating window, and a fullscreen mpv on workspace 3,
//! which no monitor shows. Event names are from the wiki IPC page
//! (`content/ipc/_index.md`, hyprland-wiki commit
//! fa653d7d3d2b6339da40f9f71d7cc3840ba3015c).
use super::super::sway::tests::{Wakes, temp_dir, wait_until};
use super::super::{Adapter, LayoutSource, Size, Visibility, snapshot::Monitor};
use super::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MONITORS: &str = include_str!("fixtures/hyprland/monitors.json");
const CLIENTS: &str = include_str!("fixtures/hyprland/clients.json");
const MONITORS_040: &str = include_str!("fixtures/hyprland/monitors-v0.40.json");
const CLIENTS_040: &str = include_str!("fixtures/hyprland/clients-v0.40.json");

fn value(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn classify(monitors: &Value, clients: &Value) -> BTreeMap<String, Visibility> {
    parse(monitors, clients)
        .unwrap()
        .iter()
        .map(|(name, view)| (name.clone(), view.classify()))
        .collect()
}

fn outputs(pairs: &[(&str, Visibility)]) -> BTreeMap<String, Visibility> {
    pairs
        .iter()
        .map(|(name, visibility)| ((*name).to_owned(), *visibility))
        .collect()
}

/// A named change of the replies (monitors, clients) and the result.
type ReplyVariant = (
    &'static str,
    Box<dyn Fn(&mut Value, &mut Value)>,
    Vec<(&'static str, Visibility)>,
);

#[test]
fn desktop_hyprland_classifies_hyprctl_replies() {
    use Visibility::*;
    let (monitors, clients) = (value(MONITORS), value(CLIENTS));
    let desktop = parse(&monitors, &clients).unwrap();
    // eDP-1: 2880x1800 at scale 1.25 is 2304x1440 logical, right of DP-1.
    assert_eq!(desktop["eDP-1"].area, (2560., 0., 4864., 1440.));
    // DP-1: two tiles (the hidden group member is skipped), 95.4 %.
    assert_eq!(desktop["DP-1"].windows.len(), 2);
    assert_eq!(
        classify(&monitors, &clients),
        outputs(&[("DP-1", Occluded), ("eDP-1", Open)])
    );

    let variants: Vec<ReplyVariant> = vec![
        (
            "mpv fullscreen moved to the shown workspace 2",
            Box::new(|_, c| {
                c[4]["workspace"] = json!({"address":"2","id":2,"type":"regular","name":"2"})
            }),
            vec![("DP-1", Occluded), ("eDP-1", Fullscreen)],
        ),
        (
            "mpv maximized (mode 1) on workspace 2 covers it, not fullscreen",
            Box::new(|_, c| {
                c[4]["workspace"] = json!({"address":"2","id":2,"type":"regular","name":"2"});
                c[4]["fullscreen"] = json!(1);
            }),
            vec![("DP-1", Occluded), ("eDP-1", Occluded)],
        ),
        (
            "fullscreen and maximized bits together (mode 3)",
            Box::new(|_, c| c[2]["fullscreen"] = json!(3)),
            vec![("DP-1", Fullscreen), ("eDP-1", Open)],
        ),
        (
            "firefox closed: half of DP-1",
            Box::new(|_, c| {
                c.as_array_mut().unwrap().remove(2);
            }),
            vec![("DP-1", Open), ("eDP-1", Open)],
        ),
        (
            "a special workspace over eDP-1 with a large window",
            Box::new(|m, c| {
                m[1]["specialWorkspace"] = json!({"address":"special:scratch","id":-98,"type":"special","name":"special:scratch"});
                c[3]["workspace"] = json!({"address":"special:scratch","id":-98,"type":"special","name":"special:scratch"});
                c[3]["at"] = json!([2600, 40]);
                c[3]["size"] = json!([2224, 1380]);
            }),
            vec![("DP-1", Occluded), ("eDP-1", Occluded)],
        ),
        (
            "eDP-1 rotated (transform 1): 1440x2304 logical",
            Box::new(|m, c| {
                m[1]["transform"] = json!(1);
                c[3]["at"] = json!([2560, 0]);
                c[3]["size"] = json!([1440, 2200]);
            }),
            vec![("DP-1", Occluded), ("eDP-1", Occluded)],
        ),
        (
            "a disabled monitor is not described",
            Box::new(|m, _| m[1]["disabled"] = json!(true)),
            vec![("DP-1", Occluded)],
        ),
    ];
    for (name, change, expected) in variants {
        let (mut monitors, mut clients) = (value(MONITORS), value(CLIENTS));
        change(&mut monitors, &mut clients);
        assert_eq!(classify(&monitors, &clients), outputs(&expected), "{name}");
    }

    // The v0.40 reply format: numeric workspace ids, boolean fullscreen.
    let (monitors, mut clients) = (value(MONITORS_040), value(CLIENTS_040));
    assert_eq!(
        classify(&monitors, &clients),
        outputs(&[("DP-1", Fullscreen)])
    );
    // Without the fullscreen mpv only the maximized kitty is left.
    clients.as_array_mut().unwrap().remove(0);
    assert_eq!(
        classify(&monitors, &clients),
        outputs(&[("DP-1", Occluded)])
    );
}

#[test]
fn desktop_hyprland_refuses_malformed_and_unbounded_replies() {
    let (monitors, clients) = (value(MONITORS), value(CLIENTS));
    assert!(parse(&json!({}), &clients).is_err());
    assert!(parse(&monitors, &json!("unknown request")).is_err());
    let mut bad = clients.clone();
    bad[0]["at"] = json!([1, 2, 3]);
    assert!(parse(&monitors, &bad).is_err());
    let mut bad = monitors.clone();
    bad[0]["scale"] = json!(0);
    assert!(parse(&bad, &clients).is_err());
    let mut bad = monitors.clone();
    bad[1]["name"] = json!("DP-1");
    assert!(parse(&bad, &clients).is_err(), "repeated monitor name");
    let many = Value::Array(vec![monitors[0].clone(); MAX_OUTPUTS + 1]);
    assert_eq!(
        parse(&many, &clients),
        Err("Hyprland monitors exceed bound")
    );
    let many = Value::Array(vec![clients[0].clone(); MAX_WINDOWS + 1]);
    assert_eq!(
        parse(&monitors, &many),
        Err("Hyprland clients exceed bound")
    );
}

#[test]
fn desktop_hyprland_event_lines_keep_only_bounded_names() {
    let stream = format!(
        "openwindow>>5d1a00000010,1,kitty,a>>b\nwindowtitlev2>>5d1a00000010,{}\n{}>>x\nfullscreen>>1\nconfigreloaded>>\n",
        "t".repeat(100_000),
        "n".repeat(200)
    );
    for split in [1, 3, 64, 65536] {
        let mut lines = Lines::default();
        let mut names = Vec::new();
        for chunk in stream.as_bytes().chunks(split) {
            lines.feed(chunk, |name| {
                names.push(String::from_utf8(name.to_vec()).unwrap());
            });
            assert!(lines.name.len() <= 64);
        }
        assert_eq!(
            names,
            [
                "openwindow",
                "windowtitlev2",
                "",
                "fullscreen",
                "configreloaded"
            ],
            "chunks of {split}"
        );
    }
    for (name, expected) in [
        (&b"openwindow"[..], true),
        (b"closewindow", true),
        (b"movewindowv2", true),
        (b"fullscreen", true),
        (b"workspacev2", true),
        (b"activespecial", true),
        (b"changefloatingmode", true),
        (b"monitoraddedv2", true),
        (b"activewindowv2", true),
        (b"windowtitle", false),
        (b"windowtitlev2", false),
        (b"urgent", false),
        (b"openlayer", false),
        (b"activelayout", false),
        (b"submap", false),
        (b"screencast", false),
        (b"", false),
    ] {
        assert_eq!(
            moves_windows(name),
            expected,
            "{}",
            String::from_utf8_lossy(name)
        );
    }
}

/// A Hyprland instance directory: `.socket.sock` answers `j/monitors` and
/// `j/clients` from shared replies and closes; `.socket2.sock` takes the
/// test's event lines.
struct FakeHyprland {
    directory: std::path::PathBuf,
    clients: Arc<Mutex<Value>>,
    queries: Arc<AtomicUsize>,
    events: Arc<Mutex<Option<UnixStream>>>,
    done: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}
impl FakeHyprland {
    fn start(directory: std::path::PathBuf) -> Self {
        let requests = UnixListener::bind(directory.join(".socket.sock")).unwrap();
        let stream = UnixListener::bind(directory.join(".socket2.sock")).unwrap();
        let clients = Arc::new(Mutex::new(value(CLIENTS)));
        let queries = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(None));
        let done = Arc::new(AtomicBool::new(false));
        let answer = {
            let (clients, queries, done) = (clients.clone(), queries.clone(), done.clone());
            thread::spawn(move || {
                for connection in requests.incoming() {
                    if done.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut connection = connection.unwrap();
                    let mut request = [0u8; 64];
                    let count = connection.read(&mut request).unwrap();
                    let reply = match &request[..count] {
                        b"j/monitors" => MONITORS.to_owned(),
                        b"j/clients" => {
                            queries.fetch_add(1, Ordering::SeqCst);
                            clients.lock().unwrap().to_string()
                        }
                        other => panic!("unexpected request {other:?}"),
                    };
                    connection.write_all(reply.as_bytes()).unwrap();
                }
            })
        };
        let accept = {
            let events = events.clone();
            thread::spawn(move || {
                let (connection, _) = stream.accept().unwrap();
                *events.lock().unwrap() = Some(connection);
            })
        };
        Self {
            directory,
            clients,
            queries,
            events,
            done,
            threads: vec![answer, accept],
        }
    }
    fn send(&self, lines: &str) {
        self.events
            .lock()
            .unwrap()
            .as_mut()
            .expect("connected")
            .write_all(lines.as_bytes())
            .unwrap();
    }
    fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}
impl Drop for FakeHyprland {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        // Unblock the request listener.
        let _ = std::os::unix::net::UnixStream::connect(self.directory.join(".socket.sock"));
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn visibility(monitor: &Monitor) -> Option<BTreeMap<String, Visibility>> {
    monitor
        .changed_since(None)
        .and_then(|layout| layout.visibility)
}

#[test]
fn desktop_hyprland_wakes_only_when_the_classification_changes() {
    use Visibility::*;
    let directory = temp_dir("desktop-hypr");
    let hyprland = FakeHyprland::start(directory.clone());
    let wakes = Arc::new(Wakes::default());
    let monitor = Monitor::spawn(
        Adapter::Hyprland(directory.clone()),
        Some(std::task::Waker::from(Arc::clone(&wakes))),
        None,
    )
    .unwrap();
    let size = |width, height| Some(Size { width, height });
    monitor.set_outputs(&BTreeMap::from([
        ("DP-1".to_owned(), size(2560., 1440.)),
        ("eDP-1".to_owned(), size(2304., 1440.)),
    ]));
    let initial = Some(outputs(&[("DP-1", Occluded), ("eDP-1", Open)]));
    wait_until("connected and classified", || {
        visibility(&monitor) == initial
    });
    wait_until("event socket accepted", || {
        hyprland.events.lock().unwrap().is_some()
    });
    // The adapter wakes after it publishes. Once it has read one more event, the
    // wake for the classification is counted.
    hyprland.send("windowtitlev2>>5d1a00000010,settled\n");
    wait_until("one more event read", || monitor.status()["events"] == 1);
    let settled = wakes.count();
    assert!(settled >= 1, "the first classification wakes");
    let seen = monitor
        .changed_since(None)
        .map(|layout| (layout.epoch, layout.revision));
    assert_eq!(monitor.status()["adapter"], "hyprland");

    // Title changes never re-query.
    let queries = hyprland.queries();
    hyprland.send(&"windowtitlev2>>5d1a00000010,~/src\n".repeat(100));
    wait_until("titles consumed", || monitor.status()["events"] == 101);
    assert_eq!(hyprland.queries(), queries, "a title event costs no query");

    // A storm that re-queries unchanged clients.
    let mut storm = String::new();
    for _ in 0..50 {
        storm.push_str("activewindow>>kitty,~/src\nactivewindowv2>>5d1a00000010\n");
        storm.push_str("workspace>>1\nmovewindowv2>>5d1a00000012,2,2\n");
    }
    hyprland.send(&storm);
    // The adapter counts a chunk's events before it re-queries (the query
    // opens the next loop turn), so `events == 301` alone can be seen while
    // the last query is still pending. A title marker written only after the
    // whole storm is counted lands in a later read, which the adapter starts
    // only after answering the storm's last chunk: 302 events means that
    // query is done, and the marker itself asks nothing.
    wait_until("storm consumed", || monitor.status()["events"] == 301);
    hyprland.send("windowtitlev2>>5d1a00000010,marker\n");
    wait_until("storm answered", || monitor.status()["events"] == 302);
    assert!(hyprland.queries() > queries, "the storm re-queried");
    assert_eq!(
        monitor.status()["snapshots"],
        json!(hyprland.queries()),
        "every storm query was answered"
    );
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

    // firefox goes fullscreen on DP-1: one wake.
    hyprland.clients.lock().unwrap()[2]["fullscreen"] = json!(2);
    hyprland.send("fullscreen>>1\n");
    let fullscreen = Some(outputs(&[("DP-1", Fullscreen), ("eDP-1", Open)]));
    wait_until("fullscreen published", || {
        visibility(&monitor) == fullscreen
    });
    wait_until("one wake", || wakes.count() == settled + 1);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(wakes.count(), settled + 1, "exactly one wake");

    let begin = Instant::now();
    drop(monitor);
    assert!(
        begin.elapsed() < Duration::from_secs(1),
        "Stop wakes the idle wait"
    );
    drop(hyprland);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn desktop_hyprland_oversized_reply_is_refused_and_ends_the_session() {
    let directory = temp_dir("desktop-hypr-big");
    let requests = UnixListener::bind(directory.join(".socket.sock")).unwrap();
    let _events = UnixListener::bind(directory.join(".socket2.sock")).unwrap();
    let (stop, read_stop) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let (mut connection, _) = requests.accept().unwrap();
        let mut request = [0u8; 64];
        let _ = connection.read(&mut request).unwrap();
        // Larger than the monitors bound; the reader gives up before the end.
        let _ = connection.write_all(&vec![b' '; MAX_MONITORS_REPLY + 65536]);
    });
    let error = request(&directory, b"j/monitors", MAX_MONITORS_REPLY, &read_stop).unwrap_err();
    assert!(error.to_string().contains("exceeds"), "{error}");
    server.join().unwrap();
    drop(stop);
    fs::remove_dir_all(directory).unwrap();
}
