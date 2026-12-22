//! GNOME adapter: the subscription and the classification of the snapshots
//! of the Shell extension on a fake session bus.
//!
//! `fixtures/gnome/snapshot.json` is what the extension sent on Ubuntu 26.04
//! with GNOME Shell 50.1: one output 1280x800, this engine's wallpaper and the
//! window of the Desktop Icons extension in the desktop layer, and a text
//! editor window.
use super::super::shell_feed::fake::{Answer, FakeSessionBus, OWNER};
use super::super::sway::tests::{Wakes, temp_dir, wait_until};
use super::super::{Adapter, LayoutSource, Visibility, snapshot::Monitor};
use super::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, sync::Arc};

const SNAPSHOT_JSON: &str = include_str!("fixtures/gnome/snapshot.json");

fn output() -> String {
    let root: Value = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    root["outputs"][0]["name"].as_str().unwrap().to_owned()
}

fn editor(root: &mut Value) -> &mut Value {
    root["windows"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|window| window["kind"] == "normal")
        .unwrap()
}

#[test]
fn desktop_gnome_session_subscribes_and_classifies_the_extension_snapshots() {
    let directory = temp_dir("desktop-gnome");
    let path = directory.join("bus");
    let bus = FakeSessionBus::start(
        &path,
        EXTENSION,
        true,
        Box::new(|call| {
            assert_eq!(call.member.as_deref(), Some("WatchLayout"));
            assert_eq!(call.path.as_deref(), Some(gnome::PATH));
            assert_eq!(call.interface.as_deref(), Some(gnome::INTERFACE));
            Some(Answer::Return("", Vec::new()))
        }),
    );
    let wakes = Arc::new(Wakes::default());
    let monitor = Monitor::spawn(
        Adapter::Gnome(path),
        Some(std::task::Waker::from(Arc::clone(&wakes))),
        None,
    )
    .unwrap();
    let name = output();
    monitor.set_outputs(&BTreeMap::from([(name.clone(), None)]));
    assert_eq!(monitor.status()["adapter"], "gnome");
    let shows = |visibility: Visibility| {
        monitor
            .changed_since(None)
            .and_then(|layout| layout.visibility)
            == Some(BTreeMap::from([(name.clone(), visibility)]))
    };
    wait_until("subscribed", || {
        bus.seen(|seen| seen.calls.iter().any(|call| call == "WatchLayout"))
    });

    // The wallpaper and the icons cover the output but are the desktop.
    let serial = bus.snapshot(OWNER, SNAPSHOT_JSON);
    wait_until("open", || shows(Visibility::Open));
    wait_until("answered", || bus.seen(|seen| seen.answered == [serial]));

    let mut root: Value = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    editor(&mut root)["fullscreen"] = json!(true);
    bus.snapshot(OWNER, &root.to_string());
    wait_until("fullscreen", || shows(Visibility::Fullscreen));

    // Minimized or on another workspace, it covers nothing.
    editor(&mut root)["minimized"] = json!(true);
    bus.snapshot(OWNER, &root.to_string());
    wait_until("minimized", || shows(Visibility::Open));
    editor(&mut root)["minimized"] = json!(false);
    editor(&mut root)["desktops"] = json!(["other"]);
    bus.snapshot(OWNER, &root.to_string());
    wait_until("other workspace consumed", || {
        monitor.status()["snapshots"] == 4
    });
    assert!(shows(Visibility::Open));

    // The extension switched off: nothing is known until it is back.
    bus.owner_changed(OWNER, "");
    wait_until("lost", || monitor.status()["stream"] != "connected");
    assert_eq!(monitor.changed_since(None).unwrap().visibility, None);
    drop(monitor);
    drop(bus);
    let _ = fs::remove_dir_all(directory);
}
