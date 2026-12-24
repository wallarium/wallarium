//! What the service remembers for itself across boots: the monitors it has seen,
//! which of them the user has stopped, and what ran on each last
//! (`outputs.json`, decision `manager/output-registry`), and how the desktops it
//! started wallpapers on ended (`desktop.json`, decision `manager/desktop-guard`).
//! What the user wants is not here: that is the settings file.
//!
//! The per-boot Store (`--state-dir`, `$XDG_RUNTIME_DIR/wallarium/store` in the
//! release launcher, so it ends with the runtime directory) keeps runtime facts.
//! This directory (`serve --intent-dir`) is private and has its own writer lock.
//!
//! The files are written by a thread of its own, never by the manager thread: a
//! disk fsync costs milliseconds and under writeback has hung for tens of
//! seconds. A slot for each file holds its newest bytes; they replace ones the writer has not
//! taken yet, so an older document is never written after a newer one.

use std::{
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use super::desktop_guard::DesktopGuard;
use super::output_registry::OutputRegistry;
use crate::config::{
    DESKTOP_FILE, DESKTOP_MAX_BYTES, Durability, OUTPUTS_FILE, Store, VersionedState,
};

/// A file of the directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryFile {
    /// `outputs.json`.
    Outputs,
    /// `desktop.json`.
    Desktop,
}

impl MemoryFile {
    fn subject(self) -> &'static str {
        match self {
            Self::Outputs => "the output registry",
            Self::Desktop => "the record of the desktop",
        }
    }
}

/// Where the writer thread replaces the files: the directory's own Store; a test
/// wraps it to hold or fail a write.
pub(crate) trait MemorySink: Send {
    fn write(&mut self, file: MemoryFile, bytes: &[u8]) -> Result<Durability>;
}

impl MemorySink for Store {
    fn write(&mut self, file: MemoryFile, bytes: &[u8]) -> Result<Durability> {
        match file {
            MemoryFile::Outputs => self.replace_outputs(bytes),
            MemoryFile::Desktop => self.replace_desktop(bytes),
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
    fn hand_over(&mut self, bytes: Vec<u8>) {
        self.pending = Some(bytes);
        self.failed = None;
    }
}

/// What the manager hands the writer and what the writer reports back.
#[derive(Default)]
struct Slots {
    /// Written first: a wallpaper that can bring the desktop down is starting.
    desktop: FileSlot,
    outputs: FileSlot,
    /// The writer holds taken bytes. Independent of the others: a newer document
    /// can wait while an older one is being written.
    writing: bool,
    /// The directory is closing: the writer exits once nothing is pending.
    closed: bool,
    /// The writer thread has ended (closed, or panicked): nothing pending
    /// will be written any more.
    writer_exited: bool,
}

impl Slots {
    fn settled(&self) -> bool {
        self.desktop.pending.is_none() && self.outputs.pending.is_none() && !self.writing
    }

    fn file(&mut self, file: MemoryFile) -> &mut FileSlot {
        match file {
            MemoryFile::Desktop => &mut self.desktop,
            MemoryFile::Outputs => &mut self.outputs,
        }
    }

    fn take(&mut self) -> Option<(MemoryFile, Vec<u8>)> {
        [MemoryFile::Desktop, MemoryFile::Outputs]
            .into_iter()
            .find_map(|file| Some((file, self.file(file).pending.take()?)))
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
        if let Ok(mut slot) = self.0.slots.lock() {
            slot.writer_exited = true;
        }
        self.0.changed.notify_all();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slots> {
        self.slots
            .lock()
            .expect("the slots are only replaced whole, never left half-updated")
    }

    /// The writer thread, until the directory closes.
    fn run(&self, sink: &mut impl MemorySink) {
        let _exit = WriterExit(self);
        loop {
            let mut slot = self
                .changed
                .wait_while(self.lock(), |slot| slot.settled() && !slot.closed)
                .expect("the slots are only replaced whole, never left half-updated");
            let Some((file, bytes)) = slot.take() else {
                return;
            };
            slot.writing = true;
            drop(slot);
            let written = write(sink, file, &bytes);
            let mut slot = self.lock();
            slot.writing = false;
            // A newer document handed over meanwhile supersedes the failed one.
            if !written && slot.file(file).pending.is_none() {
                slot.file(file).failed = Some(bytes);
            }
            drop(slot);
            self.changed.notify_all();
        }
    }

    /// Waits until every handed-over write has finished or the writer has
    /// ended, at most until `deadline`; an `urgent` stop cuts the wait short.
    fn wait(&self, deadline: Instant, urgent: &wlr_platform::StopToken) -> Flush {
        let (slot, _) = crate::termination::wait_until_urgent(
            &self.changed,
            self.lock(),
            deadline,
            urgent,
            |slot| slot.settled() || slot.writer_exited,
        );
        if slot.settled() {
            Flush::Settled
        } else {
            Flush::Pending
        }
    }
}

/// Writes one file; a failure goes to the journal, as what it tells of has
/// happened already. Returns whether the file now holds `bytes`.
fn write(sink: &mut impl MemorySink, file: MemoryFile, bytes: &[u8]) -> bool {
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

/// The directory, held for the manager's lifetime.
pub(crate) struct Memory {
    /// The saved registry of seen monitors, read at open, until the
    /// manager loads it.
    saved_outputs: Option<VersionedState<OutputRegistry>>,
    /// The saved record of the desktop, until the manager takes it.
    desktop: DesktopGuard,
    shared: Arc<Shared>,
    /// Taken when the directory closes.
    writer: Option<JoinHandle<()>>,
}

impl Memory {
    /// Opens the private directory and reads the registry.
    pub(crate) fn open(directory: &Path) -> Result<Self> {
        Self::open_with(directory, |store| store)
    }

    /// [`Self::open`] with the directory's Store wrapped by `sink`, which
    /// then moves to the writer thread together with the writer lock.
    pub(crate) fn open_with<S: MemorySink + 'static>(
        directory: &Path,
        sink: impl FnOnce(Store) -> S,
    ) -> Result<Self> {
        let store = Store::open(directory).context("opening the directory of the service")?;
        let saved_outputs = store.read_versioned_state(
            OUTPUTS_FILE,
            super::output_registry::MAX_FILE_BYTES,
            "version",
            super::output_registry::SCHEMA,
            OutputRegistry::decode,
        )?;
        let desktop = store
            .read_current_state(
                DESKTOP_FILE,
                DESKTOP_MAX_BYTES,
                "version",
                super::desktop_guard::SCHEMA,
                DesktopGuard::decode,
            )
            .unwrap_or_else(|error| {
                // It must never keep the wallpapers from starting.
                eprintln!("manager: reading {DESKTOP_FILE}: {error:#}; starting without it");
                None
            })
            .unwrap_or_default();
        let shared = Arc::new(Shared::default());
        let mut sink = sink(store);
        let writer = Arc::clone(&shared);
        let writer = std::thread::Builder::new()
            .name("wallarium-memory".into())
            .spawn(move || writer.run(&mut sink))
            .context("starting the writer of the memory")?;
        Ok(Self {
            saved_outputs: Some(saved_outputs),
            desktop,
            shared,
            writer: Some(writer),
        })
    }

    /// The registry of seen monitors as the directory held it at open;
    /// `None` once taken.
    pub(crate) fn take_saved_outputs(&mut self) -> Option<VersionedState<OutputRegistry>> {
        self.saved_outputs.take()
    }

    /// The record of the desktop as the directory held it at open.
    pub(crate) fn take_desktop(&mut self) -> DesktopGuard {
        std::mem::take(&mut self.desktop)
    }

    /// Hands the `outputs.json` bytes to the writer. Does not wait for the write.
    pub(crate) fn save_outputs(&self, bytes: Vec<u8>) {
        self.save(MemoryFile::Outputs, bytes);
    }

    /// Hands the `desktop.json` bytes to the writer. Does not wait for the write.
    pub(crate) fn save_desktop(&self, bytes: Vec<u8>) {
        self.save(MemoryFile::Desktop, bytes);
    }

    fn save(&self, file: MemoryFile, bytes: Vec<u8>) {
        self.shared.lock().file(file).hand_over(bytes);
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
            for slot in [&mut slots.desktop, &mut slots.outputs] {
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
                    super::journal("manager: the writer of the memory panicked");
                }
            }
            Flush::Pending if exited => {
                let _ = writer.join();
                super::journal(
                    "manager: the writer of the memory panicked; its last documents are not written",
                );
            }
            Flush::Pending => super::journal(
                "manager: the memory is still being written; the writer is left to finish it",
            ),
        }
        flush
    }
}

impl Drop for Memory {
    /// A directory that was never closed (an error or test path) closes
    /// within [`DROP_FLUSH`].
    fn drop(&mut self) {
        self.finish(
            Instant::now() + DROP_FLUSH,
            &wlr_platform::StopToken::default(),
        );
    }
}

#[cfg(test)]
#[path = "../tests/manager/memory.rs"]
pub(super) mod tests;
