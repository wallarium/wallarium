//! KWin adapter: snapshot classification, the script text and the session
//! on a fake session bus.
//!
//! `fixtures/kwin/snapshot.json` has the shape `kwin_layout.js` produces
//! (`snapshot()`, `describe()`), with the property values KWin 6.8.3 gives
//! scripts (`src/window.h`, `src/scripting/workspace_wrapper.h`, tag v6.8.3,
//! commit 3e528155d822d41285a509d09751a88fa956267f). The desktop is made up:
//! DP-1 2560x1440 and eDP-1 2304x1440 logical to its right, both on virtual
//! desktop `d1`; Plasma's desktop windows and this engine's background
//! layer-surfaces (KWin types a layer surface with namespace
//! `wallarium` as a normal window in the desktop layer) on both;
//! a bottom panel; two tiles that cover 96.9 % of DP-1; a small window on
//! eDP-1; a fullscreen mpv on desktop `d2`; a minimized window and a tooltip.
use super::super::sway::tests::{Wakes, temp_dir, wait_until};
use super::super::{Adapter, LayoutSource, Size, Visibility, snapshot::Monitor};
use super::*;
use crate::dbus::{
    Header, METHOD_CALL, METHOD_RETURN, Message, SIGNAL, Writer, frame_len, message_from, parse,
    strings,
};
use serde_json::json;
use std::{
    io::Read,
    os::unix::net::UnixListener,
    sync::{Arc, Mutex},
    thread,
};

const SNAPSHOT_JSON: &str = include_str!("fixtures/kwin/snapshot.json");
const ERROR: u8 = 3;
/// Unique names on the fake bus: this client and KWin.
const CLIENT: &str = ":1.7";
const KWIN_NAME: &str = ":1.2";

fn fixture() -> Value {
    serde_json::from_str(SNAPSHOT_JSON).unwrap()
}

fn classify(root: &Value) -> BTreeMap<String, Visibility> {
    parse_snapshot(root)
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

/// A change of the snapshot.
type Change = Box<dyn Fn(&mut Value)>;

/// A named change of the snapshot and the result.
type Variant = (&'static str, Change, Vec<(&'static str, Visibility)>);

#[test]
fn desktop_kwin_classifies_script_snapshots() {
    use Visibility::*;
    let root = fixture();
    let desktop = parse_snapshot(&root).unwrap();
    assert_eq!(desktop["eDP-1"].area, (2560., 0., 4864., 1440.));
    // Only the two tiles count on DP-1: not Plasma's desktop, not this
    // engine's own layer surface, not the panel.
    assert_eq!(desktop["DP-1"].windows.len(), 2);
    assert_eq!(
        classify(&root),
        outputs(&[("DP-1", Occluded), ("eDP-1", Open)])
    );

    let variants: Vec<Variant> = vec![
        (
            "eDP-1 switched to d2 alone (per-output desktops): mpv fullscreen there",
            Box::new(|r| r["outputs"][1]["desktop"] = json!("d2")),
            vec![("DP-1", Occluded), ("eDP-1", Fullscreen)],
        ),
        (
            "mpv on every desktop",
            Box::new(|r| r["windows"][8]["desktops"] = json!([])),
            vec![("DP-1", Occluded), ("eDP-1", Fullscreen)],
        ),
        (
            "both outputs on d2: the tiles are on d1",
            Box::new(|r| {
                r["outputs"][0]["desktop"] = json!("d2");
                r["outputs"][1]["desktop"] = json!("d2");
            }),
            vec![("DP-1", Open), ("eDP-1", Fullscreen)],
        ),
        (
            "the minimized window restored covers eDP-1",
            Box::new(|r| r["windows"][9]["minimized"] = json!(false)),
            vec![("DP-1", Occluded), ("eDP-1", Occluded)],
        ),
        (
            "a tile minimized",
            Box::new(|r| r["windows"][6]["minimized"] = json!(true)),
            vec![("DP-1", Open), ("eDP-1", Open)],
        ),
        (
            "show desktop hides the tiles",
            Box::new(|r| {
                r["windows"][5]["showDesktop"] = json!(true);
                r["windows"][6]["showDesktop"] = json!(true);
            }),
            vec![("DP-1", Open), ("eDP-1", Open)],
        ),
        (
            "a hidden tile",
            Box::new(|r| r["windows"][5]["hidden"] = json!(true)),
            vec![("DP-1", Open), ("eDP-1", Open)],
        ),
        (
            "the current activity is another one: the left tile is not on it",
            Box::new(|r| r["activity"] = json!("5e0b1e2c-0000-4000-8000-000000000002")),
            vec![("DP-1", Open), ("eDP-1", Open)],
        ),
        (
            "no activity service: every window is on the current activity",
            Box::new(|r| r["activity"] = json!("")),
            vec![("DP-1", Occluded), ("eDP-1", Open)],
        ),
        (
            "a keep-below tile (below layer) still covers the wallpaper",
            Box::new(|r| r["windows"][6]["layer"] = json!(1)),
            vec![("DP-1", Occluded), ("eDP-1", Open)],
        ),
        (
            "a dialog or utility window counts like a normal one",
            Box::new(|r| {
                r["windows"][5]["kind"] = json!("dialog");
                r["windows"][6]["kind"] = json!("utility");
            }),
            vec![("DP-1", Occluded), ("eDP-1", Open)],
        ),
        (
            "a window across both outputs covers part of each",
            Box::new(|r| {
                r["windows"][9]["minimized"] = json!(false);
                r["windows"][9]["x"] = json!(1500);
                r["windows"][9]["width"] = json!(3364);
                r["windows"][5]["minimized"] = json!(true);
            }),
            vec![("DP-1", Open), ("eDP-1", Occluded)],
        ),
        (
            "a fullscreen window on an output KWin did not list counts nowhere",
            Box::new(|r| {
                r["windows"][8]["output"] = json!("HDMI-A-1");
                r["windows"][8]["desktops"] = json!([]);
            }),
            vec![("DP-1", Occluded), ("eDP-1", Open)],
        ),
        (
            "an output name the policy refuses is not described",
            Box::new(|r| r["outputs"][1]["name"] = json!("")),
            vec![("DP-1", Occluded)],
        ),
    ];
    for (name, change, expected) in variants {
        let mut root = fixture();
        change(&mut root);
        assert_eq!(classify(&root), outputs(&expected), "{name}");
    }
}

#[test]
fn desktop_kwin_refuses_malformed_or_oversized_snapshots() {
    let refused: Vec<(&str, Change)> = vec![
        ("unknown version", Box::new(|r| r["version"] = json!(2))),
        ("no activity", Box::new(|r| r["activity"] = Value::Null)),
        (
            "window without a layer",
            Box::new(|r| r["windows"][5]["layer"] = Value::Null),
        ),
        (
            "window flag not boolean",
            Box::new(|r| r["windows"][5]["minimized"] = json!(0)),
        ),
        (
            "negative width",
            Box::new(|r| r["windows"][5]["width"] = json!(-1)),
        ),
        (
            "output desktop missing",
            Box::new(|r| r["outputs"][0]["desktop"] = Value::Null),
        ),
        (
            "duplicate output",
            Box::new(|r| r["outputs"][1]["name"] = json!("DP-1")),
        ),
        (
            "desktop id not a string",
            Box::new(|r| r["windows"][5]["desktops"] = json!([1])),
        ),
        (
            "too many desktop ids",
            Box::new(|r| r["windows"][5]["desktops"] = json!(vec!["d1"; MAX_IDS + 1])),
        ),
        (
            "too many outputs",
            Box::new(|r| {
                let output = r["outputs"][0].clone();
                r["outputs"] = Value::Array(
                    (0..=MAX_OUTPUTS)
                        .map(|index| {
                            let mut output = output.clone();
                            output["name"] = json!(format!("DP-{index}"));
                            output
                        })
                        .collect(),
                );
            }),
        ),
        (
            "too many windows",
            Box::new(|r| {
                let window = r["windows"][5].clone();
                r["windows"] = Value::Array(vec![window; MAX_WINDOWS + 1]);
            }),
        ),
    ];
    for (name, change) in refused {
        let mut root = fixture();
        change(&mut root);
        assert!(parse_snapshot(&root).is_err(), "{name}");
    }
    assert!(parse_snapshot(&json!([])).is_err());
}

#[test]
fn desktop_kwin_script_names_this_connection_and_the_layout_interface() {
    assert_eq!(
        plugin_name(":1.42").as_deref(),
        Some("wallarium-layout-1-42")
    );
    let long = format!(":{}", "1".repeat(65));
    for refused in [
        "",
        ":",
        "1.42",
        ":1.42\"",
        ":1.42;x",
        ":1 42",
        long.as_str(),
    ] {
        assert_eq!(plugin_name(refused), None, "{refused:?}");
    }
    let text = script(":1.42", "wallarium-layout-1-42");
    assert!(text.contains(r#"const PEER = ":1.42";"#));
    assert!(text.contains(r#"const PLUGIN = "wallarium-layout-1-42";"#));
    assert!(!text.contains("__PEER__") && !text.contains("__PLUGIN__"));
    // The script calls what the session answers.
    assert!(text.contains(&format!("const PATH = \"{LAYOUT_PATH}\";")));
    assert!(text.contains(&format!("const INTERFACE = \"{LAYOUT_INTERFACE}\";")));
    assert!(text.contains(&format!("\"{SNAPSHOT}\"")));
    // The seam only reads: no call that changes KWin state besides
    // unloading itself.
    for forbidden in [
        "setMaximize",
        "raiseWindow",
        "slotToggleShowDesktop",
        "readConfig",
    ] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
}

#[test]
fn desktop_kwin_script_file_is_private_and_never_follows_links() {
    let directory = temp_dir("kwin-script-file");
    let runtime = directory.join("wallarium");
    let path = write_script(&runtime, "layout", "text").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "text");
    let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & 0o777;
    assert_eq!(mode(&runtime), 0o700);
    assert_eq!(mode(&path), 0o600);
    // An existing file or symlink is never reused or followed.
    assert!(write_script(&runtime, "layout", "again").is_err());
    let target = directory.join("target");
    std::os::unix::fs::symlink(&target, runtime.join("linked.js")).unwrap();
    assert!(write_script(&runtime, "linked", "text").is_err());
    assert!(!target.exists());
    // A directory others can enter is refused.
    let open = directory.join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(write_script(&open, "layout", "text").is_err());
    assert!(write_script(Path::new("relative"), "layout", "text").is_err());
    let _ = fs::remove_dir_all(directory);
}

fn header<'a>(
    kind: u8,
    serial: u32,
    path: &'a str,
    interface: &'a str,
    member: &'a str,
) -> Header<'a> {
    Header {
        kind,
        serial,
        path,
        interface,
        member,
        destination: Some(CLIENT),
        reply_serial: None,
    }
}

fn reply(serial: u32, to: u32, sender: &str, signature: &str, body: &[u8]) -> Vec<u8> {
    let mut header = header(METHOD_RETURN, serial, "/", "x.Reply", "Reply");
    header.reply_serial = Some(to);
    message_from(&header, sender, signature, body)
}

fn read_line(stream: &mut UnixStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

fn read_frame(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> Option<Message> {
    loop {
        if buffer.len() >= 16 {
            let length = frame_len(&buffer[..16]).unwrap();
            if buffer.len() >= length {
                let message = parse(&buffer[..length]).unwrap();
                buffer.drain(..length);
                return Some(message);
            }
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

/// What the fake bus saw from the client.
#[derive(Default)]
struct Seen {
    calls: Vec<String>,
    /// `(path, plugin, script text)` of `loadScript`.
    loaded: Option<(String, String, String)>,
    unloaded: Vec<String>,
    /// Reply serials of the client's answers to `Snapshot`.
    answered: Vec<u32>,
}

/// A session bus with KWin on it (unless `kwin` is false): answers the
/// client's calls and lets the test deliver signals and script calls.
struct FakeSessionBus {
    writer: Arc<Mutex<Option<UnixStream>>>,
    seen: Arc<Mutex<Seen>>,
    serial: Mutex<u32>,
    peer: Option<thread::JoinHandle<()>>,
}

impl FakeSessionBus {
    fn start(path: &Path, kwin: bool) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        let writer = Arc::new(Mutex::new(None::<UnixStream>));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let peer = {
            let (writer, seen) = (Arc::clone(&writer), Arc::clone(&seen));
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert!(read_line(&mut stream).starts_with("\0AUTH EXTERNAL "));
                stream
                    .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                    .unwrap();
                assert_eq!(read_line(&mut stream), "BEGIN\r\n");
                *writer.lock().unwrap() = Some(stream.try_clone().unwrap());
                let mut buffer = Vec::new();
                let mut serial = 1000;
                while let Some(call) = read_frame(&mut stream, &mut buffer) {
                    serial += 1;
                    if call.kind == METHOD_RETURN {
                        seen.lock()
                            .unwrap()
                            .answered
                            .push(call.reply_serial.unwrap());
                        continue;
                    }
                    let member = call.member.clone().unwrap_or_default();
                    seen.lock().unwrap().calls.push(member.clone());
                    let arguments: Vec<String> = call
                        .strings()
                        .unwrap_or_default()
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    let answer = match member.as_str() {
                        "Hello" => {
                            let (signature, body) = strings(&[CLIENT]);
                            Some(reply(serial, call.serial, BUS, &signature, &body))
                        }
                        "AddMatch" => {
                            assert!(arguments[0].contains("arg0='org.kde.KWin'"));
                            Some(reply(serial, call.serial, BUS, "", &[]))
                        }
                        "GetNameOwner" if kwin => {
                            let (signature, body) = strings(&[KWIN_NAME]);
                            Some(reply(serial, call.serial, BUS, &signature, &body))
                        }
                        "loadScript" => {
                            let text = fs::read_to_string(&arguments[0]).unwrap();
                            seen.lock().unwrap().loaded =
                                Some((arguments[0].clone(), arguments[1].clone(), text));
                            let mut body = Writer::default();
                            body.u32(0);
                            Some(reply(serial, call.serial, KWIN_NAME, "i", &body.bytes))
                        }
                        "start" => Some(reply(serial, call.serial, KWIN_NAME, "", &[])),
                        "unloadScript" => {
                            seen.lock().unwrap().unloaded.push(arguments[0].clone());
                            None
                        }
                        _ => {
                            let mut error = reply(serial, call.serial, BUS, "", &[]);
                            error[1] = ERROR;
                            Some(error)
                        }
                    };
                    if let Some(answer) = answer {
                        writer
                            .lock()
                            .unwrap()
                            .as_mut()
                            .unwrap()
                            .write_all(&answer)
                            .unwrap();
                    }
                }
            })
        };
        Self {
            writer,
            seen,
            serial: Mutex::new(1),
            peer: Some(peer),
        }
    }
    fn write(&self, bytes: &[u8]) {
        self.writer
            .lock()
            .unwrap()
            .as_mut()
            .expect("client connected")
            .write_all(bytes)
            .unwrap();
    }
    fn next_serial(&self) -> u32 {
        let mut serial = self.serial.lock().unwrap();
        *serial += 1;
        *serial
    }
    /// The script's `Snapshot(text)` call as `sender` sends it; its serial.
    fn snapshot(&self, sender: &str, text: &str) -> u32 {
        let serial = self.next_serial();
        let (signature, body) = strings(&[text]);
        self.write(&message_from(
            &header(METHOD_CALL, serial, LAYOUT_PATH, LAYOUT_INTERFACE, SNAPSHOT),
            sender,
            &signature,
            &body,
        ));
        serial
    }
    fn owner_changed(&self, old: &str, new: &str) {
        let serial = self.next_serial();
        let (signature, body) = strings(&[KWIN, old, new]);
        let mut header = header(SIGNAL, serial, BUS_PATH, BUS, "NameOwnerChanged");
        header.destination = None;
        self.write(&message_from(&header, BUS, &signature, &body));
    }
    fn seen<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.seen.lock().unwrap())
    }
}

impl Drop for FakeSessionBus {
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

fn watched() -> BTreeMap<String, Option<Size>> {
    let size = |width, height| Some(Size { width, height });
    BTreeMap::from([
        ("DP-1".to_owned(), size(2560., 1440.)),
        ("eDP-1".to_owned(), size(2304., 1440.)),
    ])
}

#[test]
fn desktop_kwin_session_loads_the_script_and_trusts_only_kwin() {
    use Visibility::*;
    let directory = temp_dir("desktop-kwin");
    let bus_path = directory.join("bus");
    let runtime = directory.join("wallarium");
    let bus = FakeSessionBus::start(&bus_path, true);
    let wakes = Arc::new(Wakes::default());
    let monitor = Monitor::spawn(
        Adapter::KWin {
            bus: bus_path.clone(),
            runtime: runtime.clone(),
        },
        Some(std::task::Waker::from(Arc::clone(&wakes))),
        None,
    )
    .unwrap();
    monitor.set_outputs(&watched());
    assert_eq!(monitor.status()["adapter"], "kwin");

    // The script, written for this connection, is loaded under its plugin
    // name and started.
    wait_until("script started", || {
        bus.seen(|seen| seen.calls.iter().any(|c| c == "start"))
    });
    let (path, plugin, text) = bus.seen(|seen| seen.loaded.clone()).unwrap();
    assert_eq!(plugin, "wallarium-layout-1-7");
    assert_eq!(Path::new(&path), runtime.join(format!("{plugin}.js")));
    assert_eq!(text, script(CLIENT, &plugin));
    assert_eq!(
        bus.seen(|seen| seen.calls.clone()),
        ["Hello", "AddMatch", "GetNameOwner", "loadScript", "start"]
    );
    assert_eq!(
        visibility(&monitor),
        None,
        "no layout before the first snapshot"
    );

    // Another session client cannot pass for KWin: no answer, no layout.
    bus.snapshot(":1.99", SNAPSHOT_JSON);
    wait_until("spoofed call seen", || monitor.status()["events"] == 1);
    assert_eq!(visibility(&monitor), None);
    assert_eq!(monitor.status()["snapshots"], 0);

    // KWin's snapshot is answered and classified; the file is gone once run.
    let serial = bus.snapshot(KWIN_NAME, SNAPSHOT_JSON);
    let expected = Some(outputs(&[("DP-1", Occluded), ("eDP-1", Open)]));
    wait_until("classified", || visibility(&monitor) == expected);
    wait_until("answered", || bus.seen(|seen| seen.answered == [serial]));
    assert!(!Path::new(&path).exists());
    let settled = wakes.count();
    assert!(settled >= 1);

    // An identical snapshot wakes nobody; a changed one does.
    bus.snapshot(KWIN_NAME, SNAPSHOT_JSON);
    wait_until("repeat consumed", || monitor.status()["snapshots"] == 2);
    assert_eq!(wakes.count(), settled);
    let mut root = fixture();
    root["outputs"][1]["desktop"] = json!("d2");
    bus.snapshot(KWIN_NAME, &root.to_string());
    let fullscreen = Some(outputs(&[("DP-1", Occluded), ("eDP-1", Fullscreen)]));
    wait_until("fullscreen", || visibility(&monitor) == fullscreen);
    assert!(wakes.count() > settled);

    // A malformed snapshot makes every output unknown until the next one.
    bus.snapshot(KWIN_NAME, "{\"version\":1");
    wait_until("fault", || {
        monitor.status()["fault"] == "kwin snapshot is not JSON"
    });
    assert_eq!(
        visibility(&monitor),
        Some(outputs(&[("DP-1", Unknown), ("eDP-1", Unknown)]))
    );

    // KWin leaving the bus loses the layout at once.
    bus.owner_changed(KWIN_NAME, "");
    wait_until("disconnected", || monitor.status()["stream"] != "connected");
    assert_eq!(visibility(&monitor), None);
    drop(monitor);
    let unloaded = Arc::clone(&bus.seen);
    drop(bus);
    assert_eq!(unloaded.lock().unwrap().unloaded, [plugin]);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn desktop_kwin_session_waits_for_kwin_and_unloads_on_stop() {
    let directory = temp_dir("desktop-kwin-late");
    let bus_path = directory.join("bus");
    let runtime = directory.join("wallarium");
    let bus = FakeSessionBus::start(&bus_path, false);
    let monitor = Monitor::spawn(
        Adapter::KWin {
            bus: bus_path.clone(),
            runtime: runtime.clone(),
        },
        None,
        None,
    )
    .unwrap();
    monitor.set_outputs(&watched());
    wait_until("asked for KWin", || {
        bus.seen(|seen| seen.calls.iter().any(|c| c == "GetNameOwner"))
    });
    // No KWin: nothing is loaded, the layout stays unknown, no retry.
    thread::sleep(Duration::from_millis(50));
    assert!(bus.seen(|seen| seen.loaded.is_none()));
    assert_eq!(monitor.status()["stream"], "connecting");

    // KWin appears: the script is loaded then.
    bus.owner_changed("", KWIN_NAME);
    wait_until("script started", || {
        bus.seen(|seen| seen.calls.iter().any(|c| c == "start"))
    });
    let serial = bus.snapshot(KWIN_NAME, SNAPSHOT_JSON);
    wait_until("answered", || bus.seen(|seen| seen.answered == [serial]));
    assert_eq!(monitor.status()["stream"], "connected");

    // Stop unloads the script without waiting for KWin.
    drop(monitor);
    let unloaded = Arc::clone(&bus.seen);
    drop(bus);
    assert_eq!(unloaded.lock().unwrap().unloaded, ["wallarium-layout-1-7"]);
    assert!(
        runtime.read_dir().unwrap().next().is_none(),
        "no script file left"
    );
    let _ = fs::remove_dir_all(directory);
}
