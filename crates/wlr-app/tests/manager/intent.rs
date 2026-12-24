//! Boot-independent intent and the current saved schema; the intent writer.
use super::*;
use std::{
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use wlr_control::protocol::{OutputSet, Reply, Request, ServerFrame};

/// How long a test waits for the writer or a gated write waits for its release.
const WAIT: Duration = Duration::from_secs(10);

/// The directory's real Store behind test probes: each write reports its
/// file and bytes as it starts, optionally waits for a release, can fail
/// once before reaching the Store, and reports that it returned.
pub(crate) struct Probe {
    store: Store,
    entered: mpsc::Sender<(IntentFile, Vec<u8>)>,
    release: Option<mpsc::Receiver<()>>,
    fail_first: Option<IntentFile>,
    returned: mpsc::Sender<IntentFile>,
}

impl IntentSink for Probe {
    fn write(&mut self, file: IntentFile, bytes: &[u8]) -> Result<Durability> {
        let _ = self.entered.send((file, bytes.to_vec()));
        let result = (|| {
            if let Some(release) = &self.release {
                release
                    .recv_timeout(WAIT)
                    .context("the test did not release the write")?;
            }
            if self.fail_first == Some(file) {
                self.fail_first = None;
                bail!("injected {file:?} write failure");
            }
            self.store.write(file, bytes)
        })();
        let _ = self.returned.send(file);
        result
    }
}

/// Waits until every write handed to `intent` has finished, at most until `deadline`.
pub(crate) fn settle(intent: &IntentStore, deadline: Instant) -> Flush {
    intent
        .shared
        .wait(deadline, &wlr_platform::StopToken::default())
}

/// The test side of a [`Probe`].
pub(crate) struct Probes {
    pub(crate) entered: mpsc::Receiver<(IntentFile, Vec<u8>)>,
    pub(crate) returned: mpsc::Receiver<IntentFile>,
    release: mpsc::Sender<()>,
}

impl Probes {
    /// Lets one gated write proceed.
    pub(crate) fn release(&self) {
        self.release.send(()).unwrap();
    }

    /// Every write started so far, waiting for the writer to settle first.
    pub(crate) fn writes(&self, intent: &IntentStore) -> Vec<(IntentFile, Vec<u8>)> {
        assert_eq!(settle(intent, Instant::now() + WAIT), Flush::Settled);
        self.entered.try_iter().collect()
    }
}

/// Opens `directory` with a [`Probe`]; `gated` writes wait for [`Probes::release`].
pub(crate) fn probed(
    directory: &Path,
    gated: bool,
    fail_first: Option<IntentFile>,
) -> (IntentStore, Probes) {
    let (entered, entered_rx) = mpsc::channel();
    let (release_tx, release) = mpsc::channel();
    let (returned, returned_rx) = mpsc::channel();
    let intent = IntentStore::open_with(directory, |store| Probe {
        store,
        entered,
        release: gated.then_some(release),
        fail_first,
        returned,
    })
    .unwrap();
    let probes = Probes {
        entered: entered_rx,
        returned: returned_rx,
        release: release_tx,
    };
    (intent, probes)
}

/// The project of output A in saved intent bytes.
pub(crate) fn project_of(bytes: &[u8]) -> Value {
    serde_json::from_slice::<Value>(bytes).unwrap()["desired"]["assignments"][0]["project"].clone()
}

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dirs {
    root: PathBuf,
}
impl Dirs {
    fn new() -> Self {
        let root = crate::memory_dir::root().join(format!(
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
fn invalid_content_of_the_current_schema_is_set_aside() {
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
        assert_set_aside(&dirs, &document, case);
    }
}

/// Current saved intent has no explicit groups.
#[test]
fn current_intent_with_groups_is_set_aside() {
    let dirs = Dirs::new();
    let document = json!({"schema":SCHEMA,"enabled":["A","B"],"desired":{"version":11,"assignments":[
        {"output":"A","project":"/fixture/scene"},{"output":"B","project":"/fixture/scene"}],
        "groups":[{"id":"desk","members":["A","B"]}]}});
    let store = Store::open(&dirs.intent()).unwrap();
    store
        .replace_intent(&serde_json::to_vec(&document).unwrap())
        .unwrap();
    drop(store);
    assert_set_aside(&dirs, &document, "groups");
}

/// Damaged content does not keep the service from starting: nothing of it is
/// taken, and the file stays beside for the user.
fn assert_set_aside(dirs: &Dirs, document: &Value, case: &str) {
    let opened = IntentStore::open(&dirs.intent()).unwrap();
    assert!(opened.intent().enabled.is_empty(), "{case}");
    assert_eq!(opened.intent().desired, Intent::empty().desired, "{case}");
    let kept = std::fs::read(dirs.intent().join(format!("{INTENT_FILE}.old-v{SCHEMA}"))).unwrap();
    assert_eq!(kept, serde_json::to_vec(document).unwrap(), "{case}");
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
    assert!(!directory.join("intent.json").exists());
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
        // The file is complete once the writer is done, however long that takes.
        let far = Instant::now() + Duration::from_secs(120);
        let flush = intent.close(far, &wlr_platform::StopToken::default());
        assert_eq!(flush, Flush::Settled);
    }
    let file: Value =
        serde_json::from_slice(&std::fs::read(dirs.intent().join("intent.json")).unwrap()).unwrap();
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

/// An intent assigning `project` to output A.
fn assigned(project: &str) -> Intent {
    Intent {
        desired: json!({"version":11,"assignments":[{"output":"A","project":project}]}),
        enabled: BTreeSet::new(),
        wallpapers: Wallpapers::default(),
    }
}

fn saved_file(directory: &Path) -> Option<Vec<u8>> {
    match std::fs::read(directory.join("intent.json")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("reading intent.json: {error}"),
    }
}

/// The accepted reply does not wait for `intent.json`: the manager thread
/// hands the intent over and the writer saves it while the reply is out.
#[test]
fn intent_write_does_not_block_the_accepted_reply() {
    let mut fixture = super::super::tests::Fixture::new();
    let assignments = vec![fixture.assignment("A"), fixture.assignment("B")];
    fixture.install(assignments);
    let directory = fixture.root.join("intent");
    let (intent, probes) = probed(&directory, true, None);
    let server = &mut fixture.server;
    server.intent = Some(intent);
    server.intent_restored = true;

    let reply = super::super::tests::run_accepted(
        server,
        Request::RemoveAssignment {
            outputs: OutputSet::one("A").unwrap(),
        },
    )
    .unwrap();
    assert!(
        matches!(
            reply,
            ServerFrame::Result {
                reply: Reply::Accepted { .. },
                ..
            }
        ),
        "{reply:?}"
    );
    let (file, bytes) = probes
        .entered
        .recv_timeout(WAIT)
        .expect("the intent write started");
    assert_eq!(file, IntentFile::Intent);
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    let outputs: Vec<&Value> = saved["desired"]["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|assignment| &assignment["output"])
        .collect();
    assert_eq!(outputs, [&json!("B")], "A is removed");
    assert!(
        probes.returned.try_recv().is_err(),
        "the accepted reply waited for the intent write"
    );

    probes.release();
    let intent = server.intent.as_ref().unwrap();
    assert_eq!(settle(intent, Instant::now() + WAIT), Flush::Settled);
    assert_eq!(saved_file(&directory), Some(bytes));
}

/// A newer intent replaces one the writer has not taken: with A on the
/// disk path, B is never written and C lands last.
#[test]
fn latest_intent_wins_while_a_write_is_in_flight() {
    let dirs = Dirs::new();
    let (mut intent, probes) = probed(&dirs.intent(), true, None);
    intent.record(assigned("/fixture/a")).unwrap();
    let (_, first) = probes.entered.recv_timeout(WAIT).unwrap();
    intent.record(assigned("/fixture/b")).unwrap();
    intent.record(assigned("/fixture/c")).unwrap();
    probes.release();
    probes.release();

    let rest = probes.writes(&intent);
    let projects: Vec<Value> = std::iter::once(&first)
        .chain(rest.iter().map(|(_, bytes)| bytes))
        .map(|bytes| project_of(bytes))
        .collect();
    assert_eq!(projects, [json!("/fixture/a"), json!("/fixture/c")]);
    assert_eq!(
        project_of(&saved_file(&dirs.intent()).unwrap()),
        json!("/fixture/c")
    );
}

/// A failed write leaves the file as it was; the same intent recorded
/// again is written, not skipped as already saved.
#[test]
fn failed_intent_write_is_rewritten_by_the_same_intent() {
    let dirs = Dirs::new();
    let (mut intent, probes) = probed(&dirs.intent(), false, Some(IntentFile::Intent));
    intent.record(assigned("/fixture/a")).unwrap();
    assert_eq!(probes.writes(&intent).len(), 1);
    assert_eq!(saved_file(&dirs.intent()), None);

    intent.record(assigned("/fixture/a")).unwrap();
    assert_eq!(probes.writes(&intent).len(), 1, "the same intent again");
    assert_eq!(
        project_of(&saved_file(&dirs.intent()).unwrap()),
        json!("/fixture/a")
    );
    intent.record(assigned("/fixture/a")).unwrap();
    assert!(probes.writes(&intent).is_empty(), "saved: nothing to write");
}

#[test]
fn flush_settles_a_slow_write_before_the_deadline() {
    let dirs = Dirs::new();
    let (mut intent, probes) = probed(&dirs.intent(), true, None);
    intent.record(assigned("/fixture/a")).unwrap();
    probes.entered.recv_timeout(WAIT).unwrap();
    let release = probes.release.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
    });
    assert_eq!(settle(&intent, Instant::now() + WAIT), Flush::Settled);
    releaser.join().unwrap();
    assert_eq!(
        project_of(&saved_file(&dirs.intent()).unwrap()),
        json!("/fixture/a")
    );
}

#[test]
fn flush_returns_pending_at_the_deadline() {
    let dirs = Dirs::new();
    let (mut intent, probes) = probed(&dirs.intent(), true, None);
    intent.record(assigned("/fixture/a")).unwrap();
    probes.entered.recv_timeout(WAIT).unwrap();
    let start = Instant::now();
    assert_eq!(
        settle(&intent, start + Duration::from_millis(50)),
        Flush::Pending
    );
    assert!(start.elapsed() < WAIT);
    assert_eq!(saved_file(&dirs.intent()), None);
    probes.release();
    assert_eq!(settle(&intent, Instant::now() + WAIT), Flush::Settled);
    assert!(saved_file(&dirs.intent()).is_some());
}

/// The project of output B as the only assignment of the fixture's file.
fn outputs_of(bytes: &[u8]) -> Vec<Value> {
    serde_json::from_slice::<Value>(bytes).unwrap()["desired"]["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|assignment| assignment["output"].clone())
        .collect()
}

/// A server with assignments A and B and a gated intent directory whose
/// first write (A removed) has been handed over.
fn server_removing_a() -> (super::super::tests::Fixture, Probes, PathBuf) {
    let mut fixture = super::super::tests::Fixture::new();
    let assignments = vec![fixture.assignment("A"), fixture.assignment("B")];
    fixture.install(assignments);
    let directory = fixture.root.join("intent");
    let (intent, probes) = probed(&directory, true, None);
    fixture.server.intent = Some(intent);
    fixture.server.intent_restored = true;
    super::super::tests::run_accepted(
        &mut fixture.server,
        Request::RemoveAssignment {
            outputs: OutputSet::one("A").unwrap(),
        },
    )
    .unwrap();
    probes.entered.recv_timeout(WAIT).unwrap();
    let _ = super::super::take_journal();
    (fixture, probes, directory)
}

fn intent_flush_phase() -> String {
    super::super::take_journal()
        .into_iter()
        .find(|line| line.contains(r#""phase":"intent-flush""#))
        .expect("the stop journals the intent flush")
}

/// Stop closes the intent directory before the quiesce reply: the last
/// accepted intent is in its file.
#[test]
fn stop_closes_the_intent_directory_with_the_last_intent() {
    let (mut fixture, probes, directory) = server_removing_a();
    probes.release();
    fixture
        .server
        .finish_intent(Instant::now() + WAIT, &wlr_platform::StopToken::default());
    assert!(fixture.server.intent.is_none());
    assert!(intent_flush_phase().contains(r#""settled":true"#));
    assert_eq!(outputs_of(&saved_file(&directory).unwrap()), [json!("B")]);
}

/// A write held on the disk ends the stop's wait at its deadline, with no
/// further wait after it.
#[test]
fn stop_leaves_a_held_intent_write_at_the_deadline() {
    let (mut fixture, probes, directory) = server_removing_a();
    let start = Instant::now();
    fixture.server.finish_intent(
        start + Duration::from_millis(50),
        &wlr_platform::StopToken::default(),
    );
    assert!(
        start.elapsed() < Duration::from_millis(400),
        "{:?}",
        start.elapsed()
    );
    assert!(fixture.server.intent.is_none());
    assert!(intent_flush_phase().contains(r#""settled":false"#));
    assert_eq!(saved_file(&directory), None);
    probes.release();
}

/// A repeated stop signal cuts the intent flush short.
#[test]
fn an_urgent_stop_cuts_the_intent_flush_short() {
    let (mut fixture, probes, _) = server_removing_a();
    let urgent = wlr_platform::StopToken::default();
    urgent.stop();
    let start = Instant::now();
    fixture.server.finish_intent(start + WAIT, &urgent);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert!(intent_flush_phase().contains(r#""settled":false"#));
    probes.release();
}

/// A failed registry write is written again when the directory closes.
#[test]
fn failed_registry_write_is_retried_at_close() {
    let dirs = Dirs::new();
    let (intent, probes) = probed(&dirs.intent(), false, Some(IntentFile::Outputs));
    let bytes = b"{\"version\":1,\"outputs\":{}}\n".to_vec();
    intent.save_outputs(bytes.clone());
    assert_eq!(probes.writes(&intent).len(), 1);
    let path = dirs.intent().join("outputs.json");
    assert!(!path.exists());
    assert_eq!(
        intent.close(Instant::now() + WAIT, &wlr_platform::StopToken::default()),
        Flush::Settled
    );
    assert_eq!(probes.entered.try_iter().count(), 1, "written again");
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

struct Panicking;

impl IntentSink for Panicking {
    fn write(&mut self, _: IntentFile, _: &[u8]) -> Result<Durability> {
        panic!("injected intent writer panic");
    }
}

/// A writer that panicked ends every wait at once instead of at its deadline.
#[test]
fn a_panicked_writer_does_not_hold_the_flush() {
    let dirs = Dirs::new();
    let mut intent = IntentStore::open_with(&dirs.intent(), |_| Panicking).unwrap();
    intent.record(assigned("/fixture/a")).unwrap();
    let start = Instant::now();
    assert_eq!(settle(&intent, start + WAIT), Flush::Pending);
    assert!(start.elapsed() < WAIT / 2, "{:?}", start.elapsed());
    let start = Instant::now();
    assert_eq!(
        intent.close(start + WAIT, &wlr_platform::StopToken::default()),
        Flush::Pending
    );
    assert!(start.elapsed() < WAIT / 2);
}
