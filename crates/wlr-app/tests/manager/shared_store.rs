//! Filesystem-only desired-state controls; no Scene/backend/process owner is created.
use super::*;
use crate::manager_runtime::tests::{memory_roots, write_ample_memory};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_SHARED_STORE: AtomicU64 = AtomicU64::new(0);

struct SharedStoreFixture(PathBuf);
impl SharedStoreFixture {
    fn new() -> Self {
        let root = crate::memory_dir::root().join(format!(
            "wlr-shared-store-{}-{}",
            std::process::id(),
            NEXT_SHARED_STORE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fixture = Self(root);
        let directory = fixture.directory();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        write_ample_memory(&directory);
        fixture
    }
    fn directory(&self) -> PathBuf {
        self.0.join("state")
    }
    fn open(&self) -> Store {
        // Reopen after a dropped owner; see Store::reopen for the spawn race.
        Store::reopen(&self.directory()).unwrap()
    }
    fn restore(&self) -> Server {
        let directory = self.directory();
        let mut server = Server::restore(
            self.open(),
            &directory,
            crate::desktop_id::DesktopId::for_test(1),
        )
        .unwrap();
        server.memory_roots = memory_roots(&directory);
        server.installation = crate::manager_runtime::install::Installation::fixture(&directory);
        server
    }
}
impl Drop for SharedStoreFixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn shared_document() -> Value {
    json!({"version":11,"assignments":[
        {"output":"eDP-1","project":"/shared-store-fixture/source","fps":60},
        {"output":"HDMI-A-1","project":"/shared-store-fixture/source","fps":30}
    ],"groups":[{"id":"stable-desk","members":["HDMI-A-1","eDP-1"]}]})
}

fn parse_runtime(value: &Value) -> RuntimeConfig {
    RuntimeConfig::parse(&serde_json::to_vec(value).unwrap()).unwrap()
}

/// The assignments of `runtime` by output: saved desired keeps them in
/// output order, a group document in member order.
fn by_output(runtime: &RuntimeConfig) -> BTreeMap<String, Assignment> {
    runtime
        .assignments()
        .iter()
        .map(|assignment| (assignment.output.clone(), assignment.clone()))
        .collect()
}

fn shared_config(value: &Value) -> SharedConfig {
    // Groups are the topology plan's, built the way the plan builds them.
    Config::parse_shared_v2(&serde_json::to_vec(value).unwrap()).unwrap()
}

fn manager_document(desired: Value) -> Value {
    json!({"version":crate::config::STORE_VERSION,"revision":41,"confirmed":{"version":11,"assignments":[]},
        "previous_confirmed":{"version":11,"assignments":[]},"desired":desired,"enabled":["eDP-1","HDMI-A-1"],
        "runtime_active":false,"failures":{}})
}

fn durable_replace(store: &Store, value: &Value) {
    let outcome = store.replace(&serde_json::to_vec(value).unwrap()).unwrap();
    assert!(matches!(outcome, Durability::Durable), "{outcome:?}");
}

fn assert_stopped_without_owners(server: &Server) {
    assert!(server.groups.is_empty());
    assert!(server.active.is_empty());
    assert!(server.candidates.is_empty());
    assert!(server.quarantine.is_empty());
    assert!(server.audio.is_empty());
    for output in server.state.outputs.values() {
        assert!(!output.running);
        assert!(output.pending.is_none());
        assert_eq!(output.generation, 0);
    }
}

/// An unclean runtime keeps desired assignments stopped and adopts no owner.
/// The V3 Store has no place for saved PIDs: a document naming them is
/// refused by the one Store validator.
#[test]
fn shared_runtime_store_restart_preserves_desire_stopped_and_never_adopts_saved_pids() {
    let fixture = SharedStoreFixture::new();
    let mut desired = shared_document();
    desired.as_object_mut().unwrap().remove("groups");
    let expected = parse_runtime(&desired);
    let mut saved = manager_document(desired.clone());
    saved["runtime_active"] = json!(true);
    {
        let store = fixture.open();
        durable_replace(&store, &saved);
    }
    let mut server = fixture.restore();
    assert_eq!(server.desired.len(), 2);
    for assignment in expected.assignments() {
        assert_eq!(server.desired.get(&assignment.output), Some(assignment));
    }
    assert!(
        !server
            .state
            .outputs
            .keys()
            .any(|name| server.output_requires_recovery(name)),
        "what is saved says nothing about processes that still run"
    );
    assert_stopped_without_owners(&server);
    server.persist(None, false).unwrap();
    let persisted: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(persisted["revision"], 42);
    assert_eq!(persisted["runtime_active"], false);
    assert!(persisted["desired"].get("groups").is_none(), "{persisted}");
    assert_eq!(
        by_output(&parse_runtime(&persisted["desired"])),
        by_output(&parse_runtime(&desired))
    );
    assert!(persisted.get("workers").is_none() && persisted.get("groups").is_none());
    drop(server);
    let restored = fixture.restore();
    assert_eq!(restored.desired.len(), 2);
    assert_stopped_without_owners(&restored);
}

#[test]
fn shared_runtime_store_with_groups_refuses_before_rewriting_or_creating_owners() {
    let invalid = shared_document();
    assert!(RuntimeConfig::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
    let fixture = SharedStoreFixture::new();
    let store = fixture.open();
    durable_replace(&store, &manager_document(invalid));
    let original = store.read().unwrap().unwrap();
    let entries = || {
        let mut names = fs::read_dir(fixture.directory())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let before = entries();
    let error = Server::restore(
        store,
        &fixture.directory(),
        crate::desktop_id::DesktopId::for_test(1),
    )
    .err()
    .expect("groups in desired state must refuse restore");
    assert!(
        error.to_string().contains("unknown config field"),
        "{error:#}"
    );
    let reopened = fixture.open();
    assert_eq!(reopened.read().unwrap().unwrap(), original);
    assert_eq!(entries(), before);
}

/// A version-3 boot Store is set aside before restore, leaving empty manager state (не запускался)
#[test]
fn older_boot_store_is_set_aside_before_restore() {
    let fixture = SharedStoreFixture::new();
    let directory = fixture.directory();
    let store = fixture.open();
    let mut desired = shared_document();
    desired.as_object_mut().unwrap().remove("groups");
    let mut saved = manager_document(desired);
    saved["version"] = json!(3);
    saved["runtime_active"] = json!(true);
    for key in ["confirmed", "previous_confirmed", "desired"] {
        saved[key]["version"] = json!(9);
    }
    let bytes = serde_json::to_vec(&saved).unwrap();
    store.replace(&bytes).unwrap();
    let backup = directory.join("manager.json.old-v3");
    fs::write(&backup, b"previous set-aside file").unwrap();

    store.prepare_boot_store().unwrap();
    let mut server =
        Server::restore(store, &directory, crate::desktop_id::DesktopId::for_test(1)).unwrap();
    server.memory_roots = memory_roots(&directory);
    assert!(server.store.read().unwrap().is_none());
    assert_eq!(server.revision, 0);
    assert!(server.desired.is_empty() && server.enabled.is_empty());
    assert!(server.previous.is_none());
    assert_stopped_without_owners(&server);
    assert_eq!(fs::read(backup).unwrap(), bytes);
    let error = crate::config::recovery_state(&bytes).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported manager state version 3")
    );
}

/// A save of the members of a Shared process (the plan's group in memory)
/// whose durability is unknown is explicit and sticky; the saved desired
/// carries the members' assignments, never the group.
#[test]
fn shared_runtime_store_visible_unsynced_is_explicit_and_sticky_without_retry_write() {
    let fixture = SharedStoreFixture::new();
    let mut server = fixture.restore();
    let mut desired = shared_document();
    let install = |server: &mut Server, value: &Value| {
        let config = shared_config(value);
        server.desired = config
            .assignments()
            .iter()
            .map(|assignment| (assignment.output.clone(), assignment.clone()))
            .collect();
        server.shared_desired = Some(config);
    };
    install(&mut server, &desired);
    server.persist(None, false).unwrap();
    let revision = server.revision;
    desired["assignments"][0]["fps"] = json!(144);
    install(&mut server, &desired);
    server.store.fail_next_directory_sync();
    let error = server.persist(None, false).unwrap_err();
    assert!(
        error.to_string().contains("durability is unknown"),
        "{error:#}"
    );
    assert!(server.uncertain);
    assert_eq!(
        server.revision, revision,
        "visible state is not a durability acknowledgement"
    );
    let visible = server.store.read().unwrap().unwrap();
    let saved: Value = serde_json::from_slice(&visible).unwrap();
    assert_eq!(saved["revision"], revision + 1);
    assert!(saved["desired"].get("groups").is_none(), "{saved}");
    assert_eq!(
        by_output(&parse_runtime(&saved["desired"])),
        by_output(&RuntimeConfig::Shared(shared_config(&desired))),
        "the members' assignments"
    );
    assert_eq!(saved["runtime_active"], false);
    let refusal = server.persist(None, false).unwrap_err();
    assert!(
        refusal.to_string().contains("requires recovery"),
        "{refusal:#}"
    );
    assert_eq!(server.store.read().unwrap().unwrap(), visible);
    assert!(server.uncertain);
    assert_stopped_without_owners(&server);
}
