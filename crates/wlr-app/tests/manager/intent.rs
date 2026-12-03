//! Boot-independent intent and the current saved schema.
use super::*;
use std::{
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dirs {
    root: PathBuf,
}
impl Dirs {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-intent-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs_mkdir(&root);
        Self { root }
    }
    fn intent(&self) -> PathBuf {
        self.root.join("intent")
    }
}
impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn fs_mkdir(path: &Path) {
    std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn desired() -> Value {
    json!({"version":11,"assignments":[
        {"output":"A","project":"/fixture/scene"},{"output":"B","project":"/fixture/scene"}]})
}
/// `desired()` with a remembered sound for its wallpaper.
fn with_sound() -> Value {
    let mut desired = desired();
    desired["wallpapers"] = json!({"/fixture/scene":{"audio":{"volume":30}}});
    desired
}

#[test]
fn intent_refuses_invalid_content_of_the_current_schema() {
    for (case, document) in [
        ("missing", json!({"schema":SCHEMA,"desired":desired()})),
        (
            "extra",
            json!({"schema":SCHEMA,"desired":desired(),"enabled":[],"alias":1}),
        ),
        (
            "unknown-output",
            json!({"schema":SCHEMA,"desired":desired(),"enabled":["C"]}),
        ),
        (
            "duplicate",
            json!({"schema":SCHEMA,"desired":desired(),"enabled":["A","A"]}),
        ),
        (
            "recency-without-records",
            json!({"schema":SCHEMA,"desired":desired(),"enabled":[],
                "wallpaper_recency":["/fixture/scene"]}),
        ),
        (
            "records-without-recency",
            json!({"schema":SCHEMA,"desired":with_sound(),"enabled":[]}),
        ),
        (
            "recency-of-another-key",
            json!({"schema":SCHEMA,"desired":with_sound(),"enabled":[],
                "wallpaper_recency":["/fixture/other"]}),
        ),
        (
            "duplicate-recency",
            json!({"schema":SCHEMA,"desired":with_sound(),"enabled":[],
                "wallpaper_recency":["/fixture/scene","/fixture/scene"]}),
        ),
    ] {
        let dirs = Dirs::new();
        let store = Store::open(&dirs.intent()).unwrap();
        store
            .replace_intent(&serde_json::to_vec(&document).unwrap())
            .unwrap();
        drop(store);
        assert!(IntentStore::open(&dirs.intent()).is_err(), "{case}");
    }
}

/// Current saved intent rejects explicit groups.
#[test]
fn current_intent_with_groups_is_refused() {
    let dirs = Dirs::new();
    let document = json!({"schema":SCHEMA,"enabled":["A","B"],"desired":{"version":11,"assignments":[
        {"output":"A","project":"/fixture/scene"},{"output":"B","project":"/fixture/scene"}],
        "groups":[{"id":"desk","members":["A","B"]}]}});
    let store = Store::open(&dirs.intent()).unwrap();
    store
        .replace_intent(&serde_json::to_vec(&document).unwrap())
        .unwrap();
    drop(store);
    assert!(IntentStore::open(&dirs.intent()).is_err());
}

/// The old outer schema is enough to set the file aside before decoding its payload.
#[test]
fn older_intent_schema_is_set_aside_without_reading_the_payload() {
    let dirs = Dirs::new();
    let directory = dirs.intent();
    let bytes = br#"{"schema":8,"desired":{"version":11,"assignments":"opaque"},"enabled":null}"#;
    {
        let store = Store::open(&directory).unwrap();
        store.replace_intent(bytes).unwrap();
    }
    let intent = IntentStore::open(&directory).unwrap();
    assert_eq!(intent.intent(), &Intent::empty());
    assert!(intent.store().read_intent().unwrap().is_none());
    assert_eq!(
        std::fs::read(directory.join("intent.json.old-v8")).unwrap(),
        bytes
    );
}

#[test]
fn oversized_foreign_intent_is_set_aside_and_opens_empty() {
    use std::fs::{self, OpenOptions};
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let dirs = Dirs::new();
    let directory = dirs.intent();
    fs_mkdir(&directory);
    let path = directory.join("intent.json");
    let mut bytes = serde_json::to_vec(&json!({"schema": SCHEMA + 1})).unwrap();
    bytes.resize(crate::config::MAX_BYTES + 1, b' ');
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(&bytes).unwrap();
    let original = file.metadata().unwrap();
    drop(file);

    let intent = IntentStore::open(&directory).unwrap();
    assert_eq!(intent.intent(), &Intent::empty());
    assert!(!path.exists());
    let backup_path = directory.join("intent.json.old-vunknown");
    let backup = fs::metadata(&backup_path).unwrap();
    assert_eq!(backup.ino(), original.ino());
    assert_eq!(backup.len(), original.len());
    assert_eq!(fs::read(backup_path).unwrap(), bytes);
}

/// An explicit older desired file is refused and stays byte for byte.
#[test]
fn desired_input_refuses_an_older_version_without_writes() {
    let dirs = Dirs::new();
    let path = dirs.root.join("desired.json");
    let bytes = br#"{"version":10,"assignments":[]}"#;
    std::fs::write(&path, bytes).unwrap();

    let error = read_desired_file(&path).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("version 10") && message.contains("reads 11"),
        "{message}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(&dirs.root).unwrap().count(), 1);
}

#[test]
fn intent_without_wallpaper_records_restores_stopped_outputs() {
    use super::super::service_recovery::{StartupApply, saved_intent_decision};

    let dirs = Dirs::new();
    let document = json!({"schema":SCHEMA,"desired":desired(),"enabled":["B"]});
    {
        let store = Store::open(&dirs.intent()).unwrap();
        store
            .replace_intent(&serde_json::to_vec(&document).unwrap())
            .unwrap();
    }
    let intent = IntentStore::open(&dirs.intent()).unwrap();
    let boot_dir = dirs.root.join("boot");
    {
        let boot = Store::open(&boot_dir).unwrap();
        assert!(seed_boot_store(&boot, intent.intent()).unwrap());
    }
    let boot = Store::open(&boot_dir).unwrap();
    boot.prepare_boot_store().unwrap();
    assert!(!seed_boot_store(&boot, intent.intent()).unwrap());
    let (document, state) =
        crate::config::parse_boot_state(&boot.read().unwrap().unwrap()).unwrap();
    assert_eq!(document["desired"], intent.intent().desired);
    assert_eq!(state.enabled, BTreeSet::from(["B".to_owned()]));
    assert!(state.wallpapers.is_empty());
    assert!(matches!(
        saved_intent_decision(Some(&document), &intent.intent().desired),
        StartupApply::Subset(enabled) if enabled == state.enabled
    ));
}

/// Remembered wallpaper sound and its recency survive the intent and seed the boot Store.
#[test]
fn wallpaper_recency_round_trips_and_seeds_the_boot_store() {
    let dirs = Dirs::new();
    let mut desired = with_sound();
    desired["assignments"] = json!([]);
    let mut document = json!({"desired":desired,"wallpaper_recency":["/fixture/scene"]});
    let saved = Intent {
        wallpapers: Wallpapers::take_saved(&mut document).unwrap(),
        desired: document["desired"].clone(),
        enabled: BTreeSet::new(),
    };
    {
        let mut intent = IntentStore::open(&dirs.intent()).unwrap();
        intent.record(saved.clone()).unwrap();
    }
    let file: Value = serde_json::from_slice(
        &IntentStore::open(&dirs.intent())
            .unwrap()
            .store()
            .read_intent()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(file["desired"]["wallpapers"], with_sound()["wallpapers"]);
    assert_eq!(file["wallpaper_recency"], json!(["/fixture/scene"]));
    let intent = IntentStore::open(&dirs.intent()).unwrap();
    assert_eq!(intent.intent(), &saved);

    let boot_dir = dirs.root.join("boot");
    let boot = Store::open(&boot_dir).unwrap();
    assert!(seed_boot_store(&boot, intent.intent()).unwrap());
    let seeded: Value = serde_json::from_slice(&boot.read().unwrap().unwrap()).unwrap();
    assert_eq!(seeded["wallpaper_recency"], json!(["/fixture/scene"]));
    let (_, state) =
        crate::config::parse_boot_state(&serde_json::to_vec(&seeded).unwrap()).unwrap();
    assert!(state.desired.assignments.is_empty());
    assert_eq!(
        state.wallpapers.audio(Path::new("/fixture/scene")).volume,
        30
    );
}
