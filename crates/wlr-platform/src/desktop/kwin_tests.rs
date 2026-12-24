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
use super::super::kwin_script::{plugin_name, text, write_script};
use super::super::shell_feed::{
    SNAPSHOT,
    fake::{Answer, CLIENT, FakeSessionBus, OWNER},
};
use super::super::snapshot::{MAX_OUTPUTS, MAX_WINDOWS};
use super::super::sway::tests::{Wakes, temp_dir, wait_until};
use super::super::window_snapshot::{MAX_IDS, parse_snapshot};
use super::super::{Adapter, LayoutSource, Size, Visibility, snapshot::Monitor};
use super::*;
use crate::dbus::{Message, Writer};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

const SNAPSHOT_JSON: &str = include_str!("fixtures/kwin/snapshot.json");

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
        plugin_name("layout", ":1.42").as_deref(),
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
        assert_eq!(plugin_name("layout", refused), None, "{refused:?}");
    }
    let text = text(SCRIPT, ":1.42", "wallarium-layout-1-42");
    assert!(text.contains(r#"const PEER = ":1.42";"#));
    assert!(text.contains(r#"const PLUGIN = "wallarium-layout-1-42";"#));
    assert!(!text.contains("__PEER__") && !text.contains("__PLUGIN__"));
    // The script calls what the session answers.
    assert!(text.contains(&format!("const PATH = \"{}\";", KWIN.path)));
    assert!(text.contains(&format!("const INTERFACE = \"{}\";", KWIN.interface)));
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

/// What the fake KWin was asked to load and unload.
#[derive(Default)]
struct Scripts {
    /// `(path, plugin, script text)` of `loadScript`.
    loaded: Option<(String, String, String)>,
    unloaded: Vec<String>,
}

/// A session bus with KWin's scripting on it (unless `kwin` is false).
fn kwin_bus(path: &Path, kwin: bool) -> (FakeSessionBus, Arc<Mutex<Scripts>>) {
    let scripts = Arc::new(Mutex::new(Scripts::default()));
    let kept = Arc::clone(&scripts);
    let methods = move |call: &Message| {
        let arguments = call.strings().unwrap();
        let mut scripts = kept.lock().unwrap();
        match call.member.as_deref() {
            Some("loadScript") => {
                let text = fs::read_to_string(arguments[0]).unwrap();
                scripts.loaded = Some((arguments[0].into(), arguments[1].into(), text));
                let mut body = Writer::default();
                body.u32(0);
                Some(Answer::Return("i", body.bytes))
            }
            Some("start") => Some(Answer::Return("", Vec::new())),
            Some("unloadScript") => {
                scripts.unloaded.push(arguments[0].into());
                None
            }
            _ => Some(Answer::Refuse),
        }
    };
    (
        FakeSessionBus::start(path, KWIN, kwin, Box::new(methods)),
        scripts,
    )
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
    let (bus, scripts) = kwin_bus(&bus_path, true);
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
    let (path, plugin, text) = scripts.lock().unwrap().loaded.clone().unwrap();
    assert_eq!(plugin, "wallarium-layout-1-7");
    assert_eq!(Path::new(&path), runtime.join(format!("{plugin}.js")));
    assert_eq!(text, kwin_script::text(SCRIPT, CLIENT, &plugin));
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
    let serial = bus.snapshot(OWNER, SNAPSHOT_JSON);
    let expected = Some(outputs(&[("DP-1", Occluded), ("eDP-1", Open)]));
    wait_until("classified", || visibility(&monitor) == expected);
    wait_until("answered", || bus.seen(|seen| seen.answered == [serial]));
    assert!(!Path::new(&path).exists());
    let settled = wakes.count();
    assert!(settled >= 1);

    // An identical snapshot wakes nobody; a changed one does.
    // The answer goes out after the wake.
    let repeat = bus.snapshot(OWNER, SNAPSHOT_JSON);
    wait_until("repeat answered", || {
        bus.seen(|seen| seen.answered == [serial, repeat])
    });
    assert_eq!(wakes.count(), settled);
    let mut root = fixture();
    root["outputs"][1]["desktop"] = json!("d2");
    bus.snapshot(OWNER, &root.to_string());
    let fullscreen = Some(outputs(&[("DP-1", Occluded), ("eDP-1", Fullscreen)]));
    wait_until("fullscreen", || visibility(&monitor) == fullscreen);
    wait_until("one wake", || wakes.count() == settled + 1);

    // A malformed snapshot makes every output unknown until the next one.
    bus.snapshot(OWNER, "{\"version\":1");
    wait_until("fault", || {
        monitor.status()["fault"] == "layout snapshot is not JSON"
    });
    assert_eq!(
        visibility(&monitor),
        Some(outputs(&[("DP-1", Unknown), ("eDP-1", Unknown)]))
    );

    // KWin leaving the bus loses the layout at once.
    bus.owner_changed(OWNER, "");
    wait_until("disconnected", || monitor.status()["stream"] != "connected");
    assert_eq!(visibility(&monitor), None);
    drop(monitor);
    drop(bus);
    assert_eq!(scripts.lock().unwrap().unloaded, [plugin]);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn desktop_kwin_session_waits_for_kwin_and_unloads_on_stop() {
    let directory = temp_dir("desktop-kwin-late");
    let bus_path = directory.join("bus");
    let runtime = directory.join("wallarium");
    let (bus, scripts) = kwin_bus(&bus_path, false);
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
    assert!(scripts.lock().unwrap().loaded.is_none());
    assert_eq!(monitor.status()["stream"], "connecting");

    // KWin appears: the script is loaded then.
    bus.owner_changed("", OWNER);
    wait_until("script started", || {
        bus.seen(|seen| seen.calls.iter().any(|c| c == "start"))
    });
    let serial = bus.snapshot(OWNER, SNAPSHOT_JSON);
    wait_until("answered", || bus.seen(|seen| seen.answered == [serial]));
    assert_eq!(monitor.status()["stream"], "connected");

    // Stop unloads the script without waiting for KWin.
    drop(monitor);
    drop(bus);
    assert_eq!(scripts.lock().unwrap().unloaded, ["wallarium-layout-1-7"]);
    assert!(
        runtime.read_dir().unwrap().next().is_none(),
        "no script file left"
    );
    let _ = fs::remove_dir_all(directory);
}
