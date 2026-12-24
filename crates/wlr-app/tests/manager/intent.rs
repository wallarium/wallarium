//! The writer of the files that outlive the boot: it never holds the manager up.
use super::*;
use std::{
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use super::super::tests::{Fixture, changes, run_accepted};
use wlr_control::protocol::{OutputSet, Request};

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

/// A registry of seen monitors that names `output`.
fn seen(output: &str) -> Vec<u8> {
    let registry = json!({"version":1,"outputs":{output:{}}});
    serde_json::to_vec(&registry).unwrap()
}

fn saved_file(directory: &Path) -> Option<Vec<u8>> {
    match std::fs::read(directory.join("outputs.json")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("reading outputs.json: {error}"),
    }
}

/// The reply to a stop does not wait for `outputs.json`, which remembers it: the
/// manager hands the registry over and the writer saves it while the reply is out.
#[test]
fn a_write_does_not_block_the_accepted_reply() {
    let (fixture, probes, directory) = server_stopping_a();
    assert!(
        probes.returned.try_recv().is_err(),
        "the accepted reply waited for the write"
    );
    probes.release();
    let intent = fixture.server.intent.as_ref().unwrap();
    assert_eq!(settle(intent, Instant::now() + WAIT), Flush::Settled);
    assert_eq!(stopped_in(&saved_file(&directory).unwrap()), json!(["A"]));
}

/// A newer document replaces one the writer has not taken: with A on the
/// disk path, B is never written and C lands last.
#[test]
fn the_latest_document_wins_while_a_write_is_in_flight() {
    let dirs = Dirs::new();
    let (intent, probes) = probed(&dirs.intent(), true, None);
    intent.save_outputs(seen("A"));
    let (_, first) = probes.entered.recv_timeout(WAIT).unwrap();
    intent.save_outputs(seen("B"));
    intent.save_outputs(seen("C"));
    probes.release();
    probes.release();

    let rest = probes.writes(&intent).into_iter().map(|(_, bytes)| bytes);
    let written: Vec<_> = std::iter::once(first).chain(rest).collect();
    assert_eq!(written, [seen("A"), seen("C")]);
    assert_eq!(saved_file(&dirs.intent()), Some(seen("C")));
}

/// A failed write leaves the file as it was; the same document handed over
/// again is written.
#[test]
fn a_failed_write_is_made_good_by_the_same_document() {
    let dirs = Dirs::new();
    let (intent, probes) = probed(&dirs.intent(), false, Some(IntentFile::Outputs));
    for saved in [None, Some(seen("A"))] {
        intent.save_outputs(seen("A"));
        assert_eq!(probes.writes(&intent).len(), 1);
        assert_eq!(saved_file(&dirs.intent()), saved);
    }
}

#[test]
fn flush_settles_a_slow_write_before_the_deadline() {
    let dirs = Dirs::new();
    let (intent, probes) = probed(&dirs.intent(), true, None);
    intent.save_outputs(seen("A"));
    probes.entered.recv_timeout(WAIT).unwrap();
    let release = probes.release.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
    });
    assert_eq!(settle(&intent, Instant::now() + WAIT), Flush::Settled);
    releaser.join().unwrap();
    assert_eq!(saved_file(&dirs.intent()), Some(seen("A")));
}

#[test]
fn flush_returns_pending_at_the_deadline() {
    let dirs = Dirs::new();
    let (intent, probes) = probed(&dirs.intent(), true, None);
    intent.save_outputs(seen("A"));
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

/// The outputs a registry remembers as stopped.
fn stopped_in(bytes: &[u8]) -> Value {
    serde_json::from_slice::<Value>(bytes).unwrap()["stopped"]["outputs"].clone()
}

/// A server that has replied to a stop of A, one of two outputs, with the gated
/// write of it handed over.
fn server_stopping_a() -> (Fixture, Probes, PathBuf) {
    let mut fixture = Fixture::new();
    let assignments = vec![fixture.assignment("A"), fixture.assignment("B")];
    fixture.install(assignments);
    let directory = fixture.root.join("intent");
    let (intent, probes) = probed(&directory, true, None);
    let server = &mut fixture.server;
    server.enabled = ["A", "B"].map(String::from).into();
    server.intent = Some(intent);
    server.load_output_registry().unwrap();
    changes::follow(server, &[]);
    let request = Request::Stop {
        outputs: Some(OutputSet::one("A").unwrap()),
    };
    run_accepted(server, request).unwrap();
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

/// The service closes the directory before the quiesce reply: what it accepted
/// last is in the file.
#[test]
fn the_end_of_the_service_closes_the_directory_with_the_last_document() {
    let (mut fixture, probes, directory) = server_stopping_a();
    probes.release();
    fixture
        .server
        .finish_intent(Instant::now() + WAIT, &wlr_platform::StopToken::default());
    assert!(fixture.server.intent.is_none());
    assert!(intent_flush_phase().contains(r#""settled":true"#));
    assert_eq!(stopped_in(&saved_file(&directory).unwrap()), json!(["A"]));
}

/// A write held on the disk ends the stop's wait at its deadline, with no
/// further wait after it.
#[test]
fn stop_leaves_a_held_intent_write_at_the_deadline() {
    let (mut fixture, probes, directory) = server_stopping_a();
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
    let (mut fixture, probes, _) = server_stopping_a();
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
    let intent = IntentStore::open_with(&dirs.intent(), |_| Panicking).unwrap();
    intent.save_outputs(seen("A"));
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
