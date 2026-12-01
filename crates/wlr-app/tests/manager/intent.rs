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
#[test]
fn intent_refuses_invalid_content_of_the_current_schema() {
    for (case, document) in [
        ("missing", json!({"schema":8,"desired":desired()})),
        (
            "extra",
            json!({"schema":8,"desired":desired(),"enabled":[],"alias":1}),
        ),
        (
            "unknown-output",
            json!({"schema":8,"desired":desired(),"enabled":["C"]}),
        ),
        (
            "duplicate",
            json!({"schema":8,"desired":desired(),"enabled":["A","A"]}),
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
    let document = json!({"schema":8,"enabled":["A","B"],"desired":{"version":11,"assignments":[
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
    let bytes = br#"{"schema":7,"desired":{"version":10,"assignments":"opaque"},"enabled":null}"#;
    {
        let store = Store::open(&directory).unwrap();
        store.replace_intent(bytes).unwrap();
    }
    let intent = IntentStore::open(&directory).unwrap();
    assert_eq!(intent.intent(), &Intent::empty());
    assert!(intent.store().read_intent().unwrap().is_none());
    assert_eq!(
        std::fs::read(directory.join("intent.json.old-v7")).unwrap(),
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
