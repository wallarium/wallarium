//! The registry of seen monitors in the manager (decision
//! `manager/output-registry`): what a live source reports reaches
//! `status.outputs`, a monitor that went away stays there with its last
//! facts, and the registry survives a manager restart. No compositor: the
//! sources are fed by hand.
use super::super::{
    Server,
    intent::IntentStore,
    tests::{Fixture, memory_roots, run_accepted},
};
use super::{MAX_FILE_BYTES, OutputRegistry, SCHEMA};
use crate::config::Store;
use wlr_control::protocol::{OutputInfo, OutputSet, PhysicalSize, Request, Status};

fn info(name: &str, model: &str, refresh_mhz: u32) -> OutputInfo {
    serde_json::from_value(serde_json::json!({
        "name": name, "make": "Dell Inc.", "model": model,
        "description": format!("Dell {model} ({name})"),
        "physical": {"width": 2560, "height": 1440}, "scale": 1.0,
        "refresh_mhz": refresh_mhz, "transform": "normal"
    }))
    .unwrap()
}

fn status(server: &Server) -> Status {
    server.wire_status(&mut super::super::control::WireCache::default())
}

/// What the live watch reports, as `poll_outputs` takes it.
fn live(server: &mut Server, outputs: &[OutputInfo]) {
    if server.seen_outputs.observe(outputs, true) {
        server.save_output_registry().unwrap();
    }
}

fn restart(fixture: &mut Fixture) {
    let state = fixture.root.join("state");
    let spare = fixture.root.join("spare");
    let placeholder = Server::restore(Store::reopen(&spare).unwrap(), &spare, false).unwrap();
    // Keep the intent directory lock while replacing the server. The new
    // server still reads outputs.json from disk, just as serve does.
    let intent = fixture.server.intent.take();
    drop(std::mem::replace(&mut fixture.server, placeholder));
    fixture.server = Server::restore(Store::reopen(&state).unwrap(), &state, false).unwrap();
    fixture.server.memory_roots = memory_roots(&fixture.root);
    fixture.server.intent = intent;
    fixture.server.load_output_registry().unwrap();
}

fn forget(server: &mut Server, name: &str) {
    live(server, &[]);
    run_accepted(
        server,
        Request::ForgetOutput {
            outputs: OutputSet::one(name).unwrap(),
        },
    )
    .unwrap();
}

#[test]
fn a_monitor_that_went_away_stays_in_status_with_its_last_facts() {
    let mut fixture = Fixture::new();
    live(
        &mut fixture.server,
        &[
            info("DP-1", "U2720Q", 59_997),
            info("HDMI-A-1", "P2419H", 60_000),
        ],
    );
    let both = status(&fixture.server);
    let hdmi = both.outputs.iter().find(|o| o.name == "HDMI-A-1").unwrap();
    assert!(hdmi.connected);
    assert_eq!(hdmi.model.as_deref(), Some("P2419H"));
    live(&mut fixture.server, &[info("DP-1", "U2720Q", 59_997)]);
    let after = status(&fixture.server);
    let names: Vec<_> = after.outputs.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(
        names,
        ["DP-1", "HDMI-A-1"],
        "a monitor without an assignment is listed too"
    );
    let hdmi = after.outputs.iter().find(|o| o.name == "HDMI-A-1").unwrap();
    assert!(!hdmi.connected);
    assert_eq!(hdmi.make.as_deref(), Some("Dell Inc."));
    assert_eq!(hdmi.model.as_deref(), Some("P2419H"));
    assert_eq!(hdmi.description.as_deref(), Some("Dell P2419H (HDMI-A-1)"));
    assert_eq!(
        hdmi.physical,
        Some(PhysicalSize {
            width: 2560,
            height: 1440
        })
    );
    assert_eq!(hdmi.refresh_mhz, Some(60_000));
    assert_eq!(hdmi.process, None, "a disconnected monitor has no process");
    assert!(
        after
            .outputs
            .iter()
            .find(|o| o.name == "DP-1")
            .unwrap()
            .connected
    );
}

#[test]
fn a_new_monitor_is_remembered_across_a_manager_restart() {
    let mut fixture = Fixture::new();
    fixture.server.load_output_registry().unwrap();
    // A one-shot enumeration (`list-outputs`) handed to the loop.
    fixture
        .server
        .output_source
        .offered
        .offer(vec![info("DP-2", "S2721DGF", 164_997)]);
    fixture.server.poll_outputs().unwrap();
    restart(&mut fixture);
    let after = status(&fixture.server);
    let dp = after
        .outputs
        .iter()
        .find(|o| o.name == "DP-2")
        .expect("remembered");
    assert_eq!(dp.model.as_deref(), Some("S2721DGF"));
    assert_eq!(dp.refresh_mhz, Some(164_997));
}

/// Without the intent directory the registry is in the boot Store; once
/// `serve` knows the directory, it moves there and stays across boots.
#[test]
fn the_registry_moves_next_to_the_saved_intent() {
    let mut fixture = Fixture::new();
    live(&mut fixture.server, &[info("DP-1", "U2720Q", 59_997)]);
    let intent_dir = fixture.root.join("intent");
    let intent = IntentStore::open(&intent_dir).unwrap();
    fixture.server.intent = Some(intent);
    fixture.server.load_output_registry().unwrap();
    let store = fixture.server.intent.as_ref().unwrap().store();
    let registry = OutputRegistry::load(store).unwrap();
    assert_eq!(
        registry.get("DP-1").unwrap().model.as_deref(),
        Some("U2720Q")
    );
    assert_eq!(fixture.server.seen_outputs.connected("DP-1"), Some(true));
}

#[test]
fn a_forgotten_monitor_does_not_return_from_the_boot_registry() {
    let mut fixture = Fixture::new();
    let name = "DP-1";
    live(&mut fixture.server, &[info(name, "U2720Q", 59_997)]);
    let intent = IntentStore::open(&fixture.root.join("intent")).unwrap();
    assert!(intent.store().read_outputs().unwrap().is_none());
    fixture.server.intent = Some(intent);
    restart(&mut fixture);
    assert!(
        fixture.server.seen_outputs.contains(name),
        "seeded from boot"
    );

    forget(&mut fixture.server, name);
    assert!(status(&fixture.server).outputs.is_empty());
    assert!(
        OutputRegistry::load(&fixture.server.store)
            .unwrap()
            .contains(name)
    );

    for attempt in 1..=2 {
        restart(&mut fixture);
        let server = &fixture.server;
        let store = server.intent.as_ref().unwrap().store();
        let bytes = store
            .read_outputs()
            .unwrap()
            .expect("the main registry exists");
        let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            saved["outputs"],
            serde_json::json!({}),
            "disk after restart {attempt}"
        );
        assert!(
            status(server).outputs.is_empty(),
            "status after restart {attempt}"
        );
        assert!(
            !server.seen_outputs.contains(name),
            "registry after restart {attempt}"
        );
    }
}

#[test]
fn a_forgotten_monitor_stays_forgotten_without_an_intent_directory() {
    let mut fixture = Fixture::new();
    let name = "DP-1";
    live(&mut fixture.server, &[info(name, "U2720Q", 59_997)]);
    restart(&mut fixture);
    assert!(fixture.server.seen_outputs.contains(name));

    forget(&mut fixture.server, name);
    restart(&mut fixture);
    assert!(status(&fixture.server).outputs.is_empty());
    let saved = OutputRegistry::load(&fixture.server.store).unwrap();
    assert!(
        !saved.contains(name),
        "forgotten in the boot registry on disk"
    );
}

#[test]
fn startup_observations_are_saved_alongside_the_main_registry() {
    let mut fixture = Fixture::new();
    let intent = IntentStore::open(&fixture.root.join("intent")).unwrap();
    let mut saved = OutputRegistry::default();
    saved.observe(
        &[
            info("DP-1", "U2720Q", 59_997),
            info("DP-2", "P2419H", 60_000),
        ],
        false,
    );
    intent
        .store()
        .replace_outputs(&saved.encode().unwrap())
        .unwrap();
    fixture.server.intent = Some(intent);
    fixture.server.output_source.offered.offer(vec![
        info("DP-1", "U2720Q", 143_998),
        info("DP-3", "S2721DGF", 164_997),
    ]);
    fixture.server.poll_outputs().unwrap();
    fixture.server.load_output_registry().unwrap();

    let store = fixture.server.intent.as_ref().unwrap().store();
    let saved = OutputRegistry::load(store).unwrap();
    let names: Vec<_> = saved.names().map(String::as_str).collect();
    assert_eq!(names, ["DP-1", "DP-2", "DP-3"]);
    assert_eq!(saved.get("DP-1").unwrap().refresh_mhz, Some(143_998));
}

/// A version-0 registry is set aside and the loaded registry is empty (не запускался)
#[test]
fn older_output_registry_is_set_aside() {
    let fixture = Fixture::new();
    let state = fixture.root.join("state");
    let store = &fixture.server.store;
    let bytes = br#"{"version":0,"outputs":{"DP-1":{"model":"A monitor"}}}"#;
    store.replace_outputs(bytes).unwrap();

    let registry = OutputRegistry::load(store).unwrap();
    assert_eq!(registry.names().count(), 0);
    assert!(store.read_outputs().unwrap().is_none());
    assert_eq!(
        std::fs::read(state.join("outputs.json.old-v0")).unwrap(),
        bytes
    );
}

#[test]
fn oversized_foreign_output_registry_is_set_aside_and_loads_empty() {
    use std::fs::{self, OpenOptions};
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let fixture = Fixture::new();
    let directory = fixture.root.join("state");
    let path = directory.join("outputs.json");
    let mut bytes = serde_json::to_vec(&serde_json::json!({"version": SCHEMA + 1})).unwrap();
    bytes.resize(MAX_FILE_BYTES + 1, b' ');
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(&bytes).unwrap();
    let original = file.metadata().unwrap();
    drop(file);

    let registry = OutputRegistry::load(&fixture.server.store).unwrap();
    assert_eq!(registry.names().count(), 0);
    assert!(!path.exists());
    let backup_path = directory.join("outputs.json.old-vunknown");
    let backup = fs::metadata(&backup_path).unwrap();
    assert_eq!(backup.ino(), original.ino());
    assert_eq!(backup.len(), original.len());
    assert_eq!(fs::read(backup_path).unwrap(), bytes);
}
