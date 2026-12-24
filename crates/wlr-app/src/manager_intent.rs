//! Boot-independent user intent: desired assignments, which outputs are enabled
//! and remembered wallpaper sound (decision `manager/intent-stored-outside-boot-store`).
//!
//! The per-boot Store (`--state-dir`, `$XDG_RUNTIME_DIR/wallarium/store` in the
//! release launcher, so it ends with the runtime directory) keeps runtime
//! facts: processes, `runtime_active`, failures, the service epoch.
//! What the user asked for lives in `intent.json` of a separate private
//! directory (`serve --intent-dir`), so a stop survives a reboot and a GUI
//! change is not lost with the boot Store. The file is written after every
//! accepted change of intent, atomically (temporary file, fsync, rename,
//! directory fsync) by the same Store primitive, under its own writer lock.
//!
//! The directory's files (`intent.json` and the registry of seen monitors,
//! `outputs.json`) are written by one writer thread, never by the manager
//! thread: a disk fsync costs milliseconds and under writeback has hung for
//! tens of seconds. Each file has one slot holding its newest bytes; a newer
//! document replaces one the writer has not taken yet, so an older document
//! is never written after a newer one. A batch writes the intent before the
//! registry.

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::config::{
    CURRENT_VERSION, Durability, INTENT_FILE, MAX_BYTES, OUTPUTS_FILE, RuntimeConfig,
    STORE_VERSION, Store, VersionedState, Wallpapers,
};

/// Current `intent.json` schema, containing a current-version desired
/// document with its `wallpapers` records and their order of use.
const SCHEMA: u64 = 9;

/// The saved intent: a desired document (`desired.json` form, with the
/// optional `manager` section and without wallpaper records), the enabled
/// outputs and the wallpaper records.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Intent {
    pub(crate) desired: Value,
    pub(crate) enabled: BTreeSet<String>,
    pub(crate) wallpapers: Wallpapers,
}

impl Intent {
    fn empty() -> Self {
        Self {
            desired: json!({"version":CURRENT_VERSION,"assignments":[]}),
            enabled: BTreeSet::new(),
            wallpapers: Wallpapers::default(),
        }
    }

    /// Validates and canonicalizes the desired state and its enabled outputs.
    fn checked(desired: &Value, enabled: BTreeSet<String>, wallpapers: Wallpapers) -> Result<Self> {
        let desired = crate::config::canonical_desired(desired)
            .context("saved intent has an invalid desired state")?;
        let config = RuntimeConfig::parse_saved(&serde_json::to_vec(&desired)?)?;
        let outputs: BTreeSet<&str> = config
            .assignments()
            .iter()
            .map(|assignment| assignment.output.as_str())
            .collect();
        ensure!(
            enabled.iter().all(|name| outputs.contains(name.as_str())),
            "saved intent enables an output without an assignment"
        );
        Ok(Self {
            desired,
            enabled,
            wallpapers,
        })
    }

    fn decode(mut value: Value) -> Result<Self> {
        let wallpapers = Wallpapers::take_saved(&mut value)?;
        let fields = value.as_object().context("saved intent is not an object")?;
        ensure!(
            fields.len() == 3
                && ["schema", "desired", "enabled"]
                    .iter()
                    .all(|key| fields.contains_key(*key)),
            "saved intent has unknown or missing fields"
        );
        let enabled = enabled_set(&value["enabled"])?;
        Self::checked(&value["desired"], enabled, wallpapers)
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut doc = json!({"schema":SCHEMA,"desired":self.desired,"enabled":self.enabled});
        self.wallpapers.save_into(&mut doc)?;
        Ok(serde_json::to_vec_pretty(&doc)?)
    }

    fn is_empty(&self) -> bool {
        self.wallpapers.is_empty()
            && self.desired["assignments"]
                .as_array()
                .is_some_and(Vec::is_empty)
    }
}

fn enabled_set(value: &Value) -> Result<BTreeSet<String>> {
    let names = value
        .as_array()
        .context("enabled outputs must be an array")?;
    let mut set = BTreeSet::new();
    for name in names {
        let name = name.as_str().context("enabled output must be a string")?;
        ensure!(set.insert(name.to_owned()), "duplicate enabled output");
    }
    Ok(set)
}

/// A file of the intent directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntentFile {
    /// `intent.json`.
    Intent,
    /// `outputs.json`, the registry of seen monitors (decision `manager/output-registry`).
    Outputs,
}

impl IntentFile {
    fn subject(self) -> &'static str {
        match self {
            Self::Intent => "boot-independent intent",
            Self::Outputs => "the output registry",
        }
    }
}

/// Where the writer thread replaces the directory's files: the directory's
/// own Store; a test wraps it to hold or fail a write.
pub(crate) trait IntentSink: Send {
    fn write(&mut self, file: IntentFile, bytes: &[u8]) -> Result<Durability>;
}

impl IntentSink for Store {
    fn write(&mut self, file: IntentFile, bytes: &[u8]) -> Result<Durability> {
        match file {
            IntentFile::Intent => self.replace_intent(bytes),
            IntentFile::Outputs => self.replace_outputs(bytes),
        }
    }
}

/// Whether every handed-over write has finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flush {
    Settled,
    Pending,
}

/// One file's handover between the manager and the writer.
#[derive(Default)]
struct FileSlot {
    /// The newest bytes the writer has not taken yet.
    pending: Option<Vec<u8>>,
    /// The bytes of the last write when it failed and nothing newer was
    /// handed over since: written again at close.
    failed: Option<Vec<u8>>,
}

impl FileSlot {
    /// Hands over `bytes`; they replace any untaken or failed document.
    fn hand_over(&mut self, bytes: Vec<u8>) {
        self.pending = Some(bytes);
        self.failed = None;
    }
}

/// What the manager hands the writer and what the writer reports back.
#[derive(Default)]
struct Slots {
    intent: FileSlot,
    outputs: FileSlot,
    /// The writer holds a taken batch. Independent of the slots: a newer
    /// document can wait while an older one is being written.
    writing: bool,
    /// The directory is closing: the writer exits once the slots are empty.
    closed: bool,
    /// The writer thread has ended (closed, or panicked): nothing pending
    /// will be written any more.
    writer_exited: bool,
}

impl Slots {
    fn settled(&self) -> bool {
        self.intent.pending.is_none() && self.outputs.pending.is_none() && !self.writing
    }

    fn file(&mut self, file: IntentFile) -> &mut FileSlot {
        match file {
            IntentFile::Intent => &mut self.intent,
            IntentFile::Outputs => &mut self.outputs,
        }
    }
}

#[derive(Default)]
struct Shared {
    slots: Mutex<Slots>,
    changed: Condvar,
}

/// Marks the writer as ended however `run` leaves, a panic included, so no
/// wait lasts its whole deadline for a write that cannot finish.
struct WriterExit<'a>(&'a Shared);

impl Drop for WriterExit<'_> {
    fn drop(&mut self) {
        // The writer never panics while holding the lock (it only writes
        // whole flags under it), so the lock is not poisoned here. A batch
        // cut short by a panic stays `writing`: it is not settled.
        if let Ok(mut slots) = self.0.slots.lock() {
            slots.writer_exited = true;
        }
        self.0.changed.notify_all();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slots> {
        self.slots
            .lock()
            .expect("the intent slots are only replaced whole, never left half-updated")
    }

    /// The writer thread: takes both slots as one batch and writes the
    /// intent before the registry, until the directory closes.
    fn run(&self, sink: &mut impl IntentSink) {
        let _exit = WriterExit(self);
        loop {
            let (intent, outputs) = {
                let mut slots = self
                    .changed
                    .wait_while(self.lock(), |slots| slots.settled() && !slots.closed)
                    .expect("the intent slots are only replaced whole, never left half-updated");
                if slots.settled() {
                    return;
                }
                slots.writing = true;
                (slots.intent.pending.take(), slots.outputs.pending.take())
            };
            let mut failed = Vec::new();
            for (file, bytes) in [(IntentFile::Intent, intent), (IntentFile::Outputs, outputs)] {
                if let Some(bytes) = bytes
                    && !write(sink, file, &bytes)
                {
                    failed.push((file, bytes));
                }
            }
            let mut slots = self.lock();
            slots.writing = false;
            for (file, bytes) in failed {
                let slot = slots.file(file);
                // A newer document handed over meanwhile supersedes the failed one.
                if slot.pending.is_none() {
                    slot.failed = Some(bytes);
                }
            }
            drop(slots);
            self.changed.notify_all();
        }
    }

    /// Waits until every handed-over write has finished or the writer has
    /// ended, at most until `deadline`; an `urgent` stop cuts the wait short.
    fn wait(&self, deadline: Instant, urgent: &wlr_platform::StopToken) -> Flush {
        let (slots, _) = crate::termination::wait_until_urgent(
            &self.changed,
            self.lock(),
            deadline,
            urgent,
            |slots| slots.settled() || slots.writer_exited,
        );
        if slots.settled() {
            Flush::Settled
        } else {
            Flush::Pending
        }
    }
}

/// Writes one file; a failure goes to the journal, as the transaction that
/// asked for it is already committed in the boot Store. Returns whether the
/// file now holds `bytes`.
fn write(sink: &mut impl IntentSink, file: IntentFile, bytes: &[u8]) -> bool {
    match sink.write(file, bytes) {
        Ok(Durability::Durable) => true,
        Ok(Durability::VisibleNotSynced(reason)) => {
            super::journal(&format!(
                "manager: saving {} failed: it is visible but its durability is unknown: {reason}",
                file.subject()
            ));
            true
        }
        Err(error) => {
            super::journal(&format!(
                "manager: saving {} failed: {error:#}",
                file.subject()
            ));
            false
        }
    }
}

/// How long dropping a directory that was never closed waits for its last
/// writes (error and test paths; `serve` closes it within its stop window).
const DROP_FLUSH: Duration = Duration::from_millis(500);

/// The intent directory, held for the manager's lifetime: the recorded
/// intent on the manager thread, the files on the writer thread.
pub(crate) struct IntentStore {
    /// The newest intent handed to the writer (at open, the saved one).
    recorded: Intent,
    /// The saved registry of seen monitors, read at open, until the
    /// manager loads it.
    saved_outputs: Option<VersionedState<super::output_registry::OutputRegistry>>,
    shared: Arc<Shared>,
    /// Taken when the directory closes.
    writer: Option<JoinHandle<()>>,
}

impl IntentStore {
    /// Opens the private intent directory and loads the current intent.
    /// The in-memory intent starts empty when the file is absent or set aside.
    pub(crate) fn open(directory: &Path) -> Result<Self> {
        Self::open_with(directory, |store| store)
    }

    /// [`Self::open`] with the directory's Store wrapped by `sink`, which
    /// then moves to the writer thread together with the writer lock.
    pub(crate) fn open_with<S: IntentSink + 'static>(
        directory: &Path,
        sink: impl FnOnce(Store) -> S,
    ) -> Result<Self> {
        let store = Store::open(directory).context("opening the intent directory")?;
        let recorded = store
            .read_current_state(INTENT_FILE, MAX_BYTES, "schema", SCHEMA, Intent::decode)?
            .unwrap_or_else(Intent::empty);
        let saved_outputs = store.read_versioned_state(
            OUTPUTS_FILE,
            super::output_registry::MAX_FILE_BYTES,
            "version",
            super::output_registry::SCHEMA,
            super::output_registry::OutputRegistry::decode,
        )?;
        let shared = Arc::new(Shared::default());
        let mut sink = sink(store);
        let writer = Arc::clone(&shared);
        let writer = std::thread::Builder::new()
            .name("wallarium-intent".into())
            .spawn(move || writer.run(&mut sink))
            .context("starting the intent writer")?;
        Ok(Self {
            recorded,
            saved_outputs: Some(saved_outputs),
            shared,
            writer: Some(writer),
        })
    }

    pub(crate) fn intent(&self) -> &Intent {
        &self.recorded
    }

    /// The registry of seen monitors as the directory held it at open;
    /// `None` once taken.
    pub(crate) fn take_saved_outputs(
        &mut self,
    ) -> Option<VersionedState<super::output_registry::OutputRegistry>> {
        self.saved_outputs.take()
    }

    /// Hands `intent` to the writer when it differs from the recorded one
    /// or its last write failed. Does not wait for the write.
    pub(crate) fn record(&mut self, intent: Intent) -> Result<()> {
        if intent == self.recorded && self.shared.lock().intent.failed.is_none() {
            return Ok(());
        }
        let bytes = intent.encode()?;
        self.shared.lock().intent.hand_over(bytes);
        self.shared.changed.notify_all();
        self.recorded = intent;
        Ok(())
    }

    /// Hands the `outputs.json` bytes to the writer. Does not wait for the write.
    pub(crate) fn save_outputs(&self, bytes: Vec<u8>) {
        self.shared.lock().outputs.hand_over(bytes);
        self.shared.changed.notify_all();
    }

    /// Closes the directory: writes once more what failed, waits for the
    /// writer until `deadline` or an `urgent` stop, and joins it when it
    /// settled; a writer still stuck on the disk is left to finish alone.
    pub(crate) fn close(mut self, deadline: Instant, urgent: &wlr_platform::StopToken) -> Flush {
        self.finish(deadline, urgent)
    }

    fn finish(&mut self, deadline: Instant, urgent: &wlr_platform::StopToken) -> Flush {
        let Some(writer) = self.writer.take() else {
            return Flush::Settled;
        };
        {
            let mut guard = self.shared.lock();
            let slots = &mut *guard;
            slots.closed = true;
            for slot in [&mut slots.intent, &mut slots.outputs] {
                if slot.pending.is_none() {
                    slot.pending = slot.failed.take();
                }
            }
        }
        self.shared.changed.notify_all();
        let flush = self.shared.wait(deadline, urgent);
        let exited = self.shared.lock().writer_exited;
        match flush {
            Flush::Settled => {
                if writer.join().is_err() {
                    super::journal("manager: the intent writer panicked");
                }
            }
            Flush::Pending if exited => {
                let _ = writer.join();
                super::journal(
                    "manager: the intent writer panicked; its last documents are not written",
                );
            }
            Flush::Pending => super::journal(
                "manager: the intent directory closed with a write still pending; the writer is left to finish it",
            ),
        }
        flush
    }
}

impl Drop for IntentStore {
    /// A directory that was never closed (an error or test path) closes
    /// within [`DROP_FLUSH`].
    fn drop(&mut self) {
        self.finish(
            Instant::now() + DROP_FLUSH,
            &wlr_platform::StopToken::default(),
        );
    }
}

/// Seeds an absent boot Store from the saved intent (a new boot), so the
/// manager restores it exactly like a Store of this boot. Nothing is written
/// for an empty intent or when this boot already has a Store.
pub(crate) fn seed_boot_store(boot: &Store, intent: &Intent) -> Result<bool> {
    if boot.read()?.is_some() || intent.is_empty() {
        return Ok(false);
    }
    let empty = json!({"version":CURRENT_VERSION,"assignments":[]});
    let mut doc = json!({"version":STORE_VERSION,"revision":0,"confirmed":empty,"previous_confirmed":empty,
        "desired":intent.desired,"enabled":intent.enabled,"runtime_active":false,"failures":{}});
    intent.wallpapers.save_into(&mut doc)?;
    crate::config::recovery_state(&serde_json::to_vec(&doc)?)
        .context("saved intent does not form a valid boot Store")?;
    let written = super::wallpapers::write_boot_store(
        boot,
        &mut doc,
        &super::wallpapers::WallpaperKeys::default(),
        None,
    )?;
    match written.durability {
        Durability::Durable => Ok(true),
        Durability::VisibleNotSynced(reason) => {
            bail!("seeded boot Store is visible but its durability is unknown: {reason}")
        }
    }
}

/// Reads a `desired.json` the way `manager apply --config` does: a bounded
/// regular file (no symlink), with explicit wallpaper resets kept.
pub(crate) fn read_desired_file(path: &Path) -> Result<Value> {
    let document = super::read_config_file(path)?;
    let mut request = crate::config::canonical_desired(&document)?;
    if let Some(records) = document.get("wallpapers") {
        crate::config::Wallpapers::edits_from_document(&document)?;
        request["wallpapers"] = records.clone();
    }
    Ok(request)
}

#[cfg(test)]
#[path = "../tests/manager/intent.rs"]
pub(super) mod tests;
