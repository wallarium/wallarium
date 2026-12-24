//! The registry of seen monitors (decisions `manager/output-registry`,
//! `protocol/v2-without-groups`): every output the compositor ever reported,
//! with the last make, model, description and mode, connected now or not.
//!
//! It is a fact, not intent: it lives in `outputs.json` next to the saved
//! intent (the boot-independent directory), else in the boot Store, never in
//! desired. Only `forget-output` removes an entry; the manager forgets
//! nothing by itself. Whether a monitor is connected now is not saved: it
//! is known only while a live source (the output watch) reports.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use wlr_control::protocol::{MAX_OUTPUT_NAME_BYTES, MAX_OUTPUTS, OutputInfo, PhysicalSize};

use wlr_platform::{OutputsSnapshot, WatchedOutputs};

use crate::config::{OUTPUTS_FILE, Store, VersionedState};

/// Current schema for the saved monitor registry.
pub(crate) const SCHEMA: u64 = 2;
/// Longest kept make, model or description, in bytes; longer text is cut
/// on a char boundary.
const MAX_TEXT_BYTES: usize = 256;
/// Largest `outputs.json`.
pub(crate) const MAX_FILE_BYTES: usize = 128 * 1024;

/// What the compositor last reported about one monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeenOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) make: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) physical: Option<PhysicalSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) refresh_mhz: Option<u32>,
}

impl SeenOutput {
    fn from_info(info: &OutputInfo) -> Self {
        Self {
            make: info.make.as_deref().map(bounded),
            model: info.model.as_deref().map(bounded),
            description: info.description.as_deref().map(bounded),
            physical: info.physical,
            refresh_mhz: info.refresh_mhz,
        }
    }
}

fn bounded(text: &str) -> String {
    let mut end = text.len().min(MAX_TEXT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u64,
    outputs: BTreeMap<String, SeenOutput>,
    #[serde(default, skip_serializing_if = "Stopped::is_nothing")]
    stopped: Stopped,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    last_shown: BTreeMap<String, String>,
}

/// What the user has stopped. It survives a reboot, and is no setting: the
/// settings file still says what the monitor shows when it is started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Stopped {
    /// Everything, also a monitor that is connected later.
    All,
    /// These outputs.
    Outputs(BTreeSet<String>),
}

impl Default for Stopped {
    fn default() -> Self {
        Self::Outputs(BTreeSet::new())
    }
}

impl Stopped {
    fn is_nothing(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn contains(&self, output: &str) -> bool {
        match self {
            Self::All => true,
            Self::Outputs(outputs) => outputs.contains(output),
        }
    }

    /// The state after a command: of the outputs with a wallpaper (`desired`)
    /// only those of `enabled` run.
    fn after<'a>(
        &self,
        desired: impl Iterator<Item = &'a String>,
        enabled: &BTreeSet<String>,
    ) -> Self {
        let mut outputs = match self {
            Self::All if enabled.is_empty() => return Self::All,
            Self::All => BTreeSet::new(),
            Self::Outputs(outputs) => outputs.clone(),
        };
        for output in desired {
            if enabled.contains(output) {
                outputs.remove(output);
            } else {
                outputs.insert(output.clone());
            }
        }
        Self::Outputs(outputs)
    }
}

/// Seen monitors and which of them are connected now.
#[derive(Debug, Default)]
pub(crate) struct OutputRegistry {
    seen: BTreeMap<String, SeenOutput>,
    /// The connected outputs as the live source reports them; `None`
    /// without one (no watch, its connection lost, before its first round).
    connected: Option<BTreeSet<String>>,
    pub(crate) stopped: Stopped,
    /// The wallpaper, as the settings file names it, that ran on each output last
    /// for a minute.
    last_shown: BTreeMap<String, String>,
}

impl OutputRegistry {
    pub(super) fn decode(value: serde_json::Value) -> Result<Self> {
        let file: File =
            serde_json::from_value(value).context("the saved output registry is malformed")?;
        ensure!(
            file.outputs.len() <= MAX_OUTPUTS,
            "the saved output registry exceeds {MAX_OUTPUTS} outputs"
        );
        for name in file.outputs.keys() {
            ensure!(
                !name.is_empty()
                    && name.len() <= MAX_OUTPUT_NAME_BYTES
                    && !name.chars().any(char::is_control),
                "the saved output registry has an invalid output name"
            );
        }
        Ok(Self {
            seen: file.outputs,
            connected: None,
            stopped: file.stopped,
            last_shown: file.last_shown,
        })
    }

    /// The registry saved in `store`; empty without one.
    pub(crate) fn load(store: &Store) -> Result<Self> {
        Ok(store
            .read_current_state(
                OUTPUTS_FILE,
                MAX_FILE_BYTES,
                "version",
                SCHEMA,
                Self::decode,
            )?
            .unwrap_or_default())
    }

    /// The `outputs.json` bytes.
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let file = File {
            version: SCHEMA,
            outputs: self.seen.clone(),
            stopped: self.stopped.clone(),
            last_shown: self.last_shown.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&file)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// Records what a source reported: every output in `outputs` is seen
    /// with these facts; with `live` (the output watch) they are also the
    /// connected set, the others disconnected. A one-shot enumeration
    /// (`list-outputs`, start-up) only records facts: it is stale at once.
    /// Returns whether the saved part changed. An output past the
    /// [`MAX_OUTPUTS`] bound is not remembered.
    pub(crate) fn observe(&mut self, outputs: &[OutputInfo], live: bool) -> bool {
        let mut changed = false;
        for info in outputs {
            if info.name.is_empty() || info.name.len() > MAX_OUTPUT_NAME_BYTES {
                continue;
            }
            let facts = SeenOutput::from_info(info);
            let room = self.seen.len() < MAX_OUTPUTS;
            match self.seen.get_mut(&info.name) {
                Some(seen) if *seen == facts => {}
                Some(seen) => {
                    *seen = facts;
                    changed = true;
                }
                None if room => {
                    self.seen.insert(info.name.clone(), facts);
                    changed = true;
                }
                None => {}
            }
        }
        if live {
            self.connected = Some(outputs.iter().map(|info| info.name.clone()).collect());
        }
        changed
    }

    /// Every seen monitor as the settings name them, and whether it is
    /// connected now, as far as a live source knows.
    pub(crate) fn monitors(&self) -> Vec<(wlr_config::Monitor, Option<bool>)> {
        let seen = self.seen.iter().filter_map(|(name, facts)| {
            let connector = wlr_config::OneMonitor::parse(name)?;
            let monitor = wlr_config::Monitor::new(connector, facts.model.as_deref());
            Some((monitor, self.connected(name)))
        });
        seen.collect()
    }

    /// The live source is gone: nothing is known about connections now.
    pub(crate) fn lost(&mut self) {
        self.connected = None;
    }

    /// Whether `name` is connected, as far as a live source knows.
    pub(crate) fn connected(&self, name: &str) -> Option<bool> {
        self.connected
            .as_ref()
            .map(|connected| connected.contains(name))
    }

    /// The last facts of `name`.
    pub(crate) fn get(&self, name: &str) -> Option<&SeenOutput> {
        self.seen.get(name)
    }

    /// Every seen output, in name order.
    pub(crate) fn names(&self) -> impl Iterator<Item = &String> {
        self.seen.keys()
    }

    /// Whether `name` was ever seen (and not forgotten).
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.seen.contains_key(name)
    }

    pub(crate) fn last_shown(&self) -> impl Iterator<Item = (&String, &String)> {
        self.last_shown.iter()
    }

    pub(crate) fn was_last_shown(&self, output: &str, wallpaper: &str) -> bool {
        self.last_shown
            .get(output)
            .is_some_and(|shown| shown == wallpaper)
    }

    /// Returns whether that is new.
    pub(crate) fn set_last_shown(&mut self, output: &str, wallpaper: String) -> bool {
        if self.was_last_shown(output, &wallpaper) {
            return false;
        }
        self.last_shown.insert(output.to_owned(), wallpaper);
        true
    }

    /// Forgets `name`; returns whether it was seen.
    pub(crate) fn forget(&mut self, name: &str) -> bool {
        if let Stopped::Outputs(outputs) = &mut self.stopped {
            outputs.remove(name);
        }
        self.last_shown.remove(name);
        self.seen.remove(name).is_some()
    }
}

/// A running watch of the outputs: [`wlr_platform::OutputWatch`], or one that
/// a test feeds by hand.
pub(crate) trait LiveOutputs: Send {
    /// The snapshot as of now; its revision grows with every change.
    fn snapshot(&self) -> OutputsSnapshot;
}

impl LiveOutputs for wlr_platform::OutputWatch {
    fn snapshot(&self) -> OutputsSnapshot {
        Self::snapshot(self)
    }
}

/// Connects a watch to the display the environment names.
type Connect = Box<
    dyn Fn(std::task::Waker) -> Result<Box<dyn LiveOutputs>, wlr_platform::OutputsError> + Send,
>;

/// One watch and what was taken from it. Another connection is another
/// value: the revision does not outlive its watch.
struct Watched {
    live: Box<dyn LiveOutputs>,
    /// Revision of the last snapshot taken.
    revision: u64,
}

impl Watched {
    fn new(live: Box<dyn LiveOutputs>) -> Self {
        Self { live, revision: 0 }
    }

    /// The outputs, if the watch published something since the last call.
    fn take_changed(&mut self) -> Option<WatchedOutputs> {
        let snapshot = self.live.snapshot();
        if snapshot.revision == self.revision {
            return None;
        }
        self.revision = snapshot.revision;
        Some(snapshot.outputs)
    }
}

/// Where the manager learns outputs: the live watch when the window system
/// has one, else one-shot enumerations handed over by other threads
/// (`list-outputs` answers, the start-up enumeration).
pub(crate) struct OutputSource {
    connect: Connect,
    watched: Option<Watched>,
    pub(crate) offered: OutputOffer,
    /// Observations can be saved once the persistent registry has been loaded.
    registry_loaded: bool,
}

impl OutputSource {
    fn new(connect: Connect) -> Self {
        Self {
            connect,
            watched: None,
            offered: OutputOffer::default(),
            registry_loaded: false,
        }
    }

    /// Replaces the watch by a new connection; a failed one changes nothing.
    fn connect(&mut self, waker: &crate::wake::Waker) -> Result<(), wlr_platform::OutputsError> {
        self.watched = Some(Watched::new((self.connect)(waker.task())?));
        Ok(())
    }

    /// What the watch knows at this moment, taken or not; `None` without one.
    fn now(&self) -> Option<WatchedOutputs> {
        let watched = self.watched.as_ref()?;
        Some(watched.live.snapshot().outputs)
    }

    /// Whether a display process can show anything now. Without a watch
    /// nothing says it cannot.
    fn usable(&self) -> bool {
        !matches!(
            self.now(),
            Some(WatchedOutputs::CompositorLost | WatchedOutputs::SessionOver)
        )
    }

    /// Whether the session this service belongs to has ended.
    fn session_over(&self) -> bool {
        self.now() == Some(WatchedOutputs::SessionOver)
    }

    /// Takes the watch away, to be stopped off this thread.
    pub(crate) fn close(&mut self) -> Option<Box<dyn LiveOutputs>> {
        self.watched.take().map(|watched| watched.live)
    }
}

/// Runs on the thread of the watch: the loop can be busy for seconds, with a
/// slow disk say, while the next session already starts the service.
fn session_over() {
    #[cfg(target_os = "linux")]
    crate::service_supervisor::NOTICES.stopping();
}

impl Default for OutputSource {
    fn default() -> Self {
        Self::new(Box::new(|wake| {
            let watch = wlr_platform::OutputWatch::start(Some(wake), session_over)?;
            Ok(Box::new(watch))
        }))
    }
}

/// The latest one-shot enumeration, waiting for the dispatch loop.
#[derive(Clone, Default)]
pub(crate) struct OutputOffer(Arc<Mutex<Option<Vec<OutputInfo>>>>);

impl OutputOffer {
    /// Hands `outputs` over; a newer offer replaces an untaken one.
    pub(crate) fn offer(&self, outputs: Vec<OutputInfo>) {
        *self.0.lock().expect("output offer poisoned") = Some(outputs);
    }

    pub(crate) fn take(&self) -> Option<Vec<OutputInfo>> {
        self.0.lock().expect("output offer poisoned").take()
    }
}

impl super::Server {
    /// Loads the registry from where it is saved (`serve`, once the
    /// intent directory is known), keeping what this run already learned.
    pub(crate) fn load_output_registry(&mut self) -> Result<()> {
        let (mut saved, mut changed) = if let Some(intent) = &mut self.intent {
            let state = intent
                .take_saved_outputs()
                .context("the saved output registry is loaded once per intent directory")?;
            match state {
                VersionedState::Current(registry) => (registry, false),
                // Keep the clean start authoritative after setting aside a file.
                VersionedState::SetAside => (OutputRegistry::default(), true),
                VersionedState::Missing => {
                    let boot = OutputRegistry::load(&self.store)?;
                    let seeded = !boot.seen.is_empty();
                    (boot, seeded)
                }
            }
        } else {
            (OutputRegistry::load(&self.store)?, false)
        };

        let observed = std::mem::take(&mut self.seen_outputs);
        for (name, facts) in observed.seen {
            let room = saved.seen.len() < MAX_OUTPUTS;
            match saved.seen.entry(name) {
                Entry::Occupied(mut entry) if entry.get() != &facts => {
                    entry.insert(facts);
                    changed = true;
                }
                Entry::Vacant(entry) if room => {
                    entry.insert(facts);
                    changed = true;
                }
                _ => {}
            }
        }
        saved.connected = observed.connected;
        self.seen_outputs = saved;
        if changed {
            self.save_output_registry()?;
        }
        self.output_source.registry_loaded = true;
        Ok(())
    }

    /// Saves the registry: next to the saved intent through the intent
    /// writer when the manager has the boot-independent directory (a
    /// failure is journaled there), else synchronously in the boot Store.
    pub(crate) fn save_output_registry(&self) -> Result<()> {
        let bytes = self.seen_outputs.encode()?;
        let Some(intent) = &self.intent else {
            return match self.store.replace_outputs(&bytes)? {
                crate::config::Durability::Durable => Ok(()),
                crate::config::Durability::VisibleNotSynced(reason) => {
                    anyhow::bail!(
                        "the output registry is saved but its durability is unknown: {reason}"
                    )
                }
            };
        };
        intent.save_outputs(bytes);
        Ok(())
    }

    /// Remembers which outputs the last command left stopped. `all`: it was a
    /// stop of everything.
    pub(super) fn note_stopped(&mut self, all: bool) {
        // Before the settings are read, nothing is known about the outputs.
        if self.settings.is_none() || !self.output_source.registry_loaded {
            return;
        }
        let stopped = if all && self.enabled.is_empty() {
            Stopped::All
        } else {
            let registry = &self.seen_outputs;
            registry.stopped.after(self.desired.keys(), &self.enabled)
        };
        if stopped == self.seen_outputs.stopped {
            return;
        }
        self.seen_outputs.stopped = stopped;
        if let Err(error) = self.save_output_registry() {
            eprintln!("manager: saving which outputs are stopped: {error:#}");
        }
    }

    /// Starts the live output watch; without one (no display named, another
    /// OS) the registry learns from one-shot enumerations instead, the
    /// first one right now on its own thread.
    pub(crate) fn start_output_watch(&mut self) {
        let Err(error) = self.output_source.connect(&self.waker) else {
            if self.output_source.session_over() {
                eprintln!("manager: nobody listens on the display of this session");
            }
            return;
        };
        eprintln!("manager: no output watch ({error}); outputs are learned from enumerations");
        let offer = self.output_source.offered.clone();
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("output-enumerate".into())
            .spawn(move || {
                if let Ok(outputs) = crate::outputs::list(ENUMERATION_WAIT) {
                    offer.offer(outputs);
                    waker.wake();
                }
            });
        if let Err(error) = spawned {
            eprintln!("manager: start-up output enumeration not started: {error}");
        }
    }

    /// Every launch waits for a display (decision
    /// `manager/compositor-loss-is-a-restart`). The one question about it:
    /// whoever starts a display process asks here and otherwise leaves the
    /// launch owed or the restart pending. The watch answers as of now, so it
    /// does not matter what the loop has read before. The watch wakes the loop
    /// that takes the launches.
    pub(crate) fn launches_wait_for_display(&self) -> bool {
        !self.output_source.usable()
    }

    /// The failure of `worker` says nothing about its wallpaper: the process
    /// lost the compositor, or there is none now. The one rule for every
    /// process whose failure could refuse an accepted change: the change is
    /// kept and shown by the next display. A process that lost the compositor
    /// need not say so (a driver can end it), and one that found none cannot
    /// tell a lost display from a wrong name. A resource limit is a reason of
    /// its own.
    pub(super) fn failed_for_the_display(&self, worker: &super::Worker) -> bool {
        worker.compositor_lost || (worker.exhausted.is_none() && self.launches_wait_for_display())
    }

    /// The display of this session is gone for good, and the service leaves
    /// with it (decision `manager/service-leaves-with-the-session`).
    pub(crate) fn session_over(&self) -> bool {
        self.output_source.session_over()
    }

    /// The `list-outputs` lister of `serve`: every answer also reaches the
    /// registry.
    pub(crate) fn registry_lister(&self) -> super::control::Lister {
        let offer = self.output_source.offered.clone();
        let waker = self.waker.clone();
        Box::new(move |wait| {
            let outputs = crate::outputs::list(wait)?;
            offer.offer(outputs.clone());
            waker.wake();
            Ok(outputs)
        })
    }

    /// Takes what the sources reported since the last iteration into the
    /// registry and saves it when a monitor or its facts are new. The watch
    /// is authoritative while it runs; one-shot offers only add facts. Whether
    /// a display can be used is not decided here
    /// ([`Self::launches_wait_for_display`]).
    pub(crate) fn poll_outputs(&mut self) -> Result<()> {
        let mut changed = false;
        let watched = self.output_source.watched.as_mut();
        if let Some(outputs) = watched.and_then(Watched::take_changed) {
            match outputs {
                WatchedOutputs::Connected(outputs) => {
                    let outputs: Vec<OutputInfo> =
                        outputs.into_iter().map(crate::outputs::info).collect();
                    changed |= self.seen_outputs.observe(&outputs, true);
                }
                WatchedOutputs::Unknown | WatchedOutputs::CompositorLost => {
                    self.seen_outputs.lost();
                }
                WatchedOutputs::SessionOver => {
                    self.seen_outputs.lost();
                    // What was shown in time still counts.
                    self.settle_transactions();
                    if let Some(settings) = &self.settings {
                        settings.wait_no_more();
                    }
                    self.fail_waiting_transactions("the desktop session ended");
                }
            }
        }
        if let Some(outputs) = self.output_source.offered.take() {
            changed |= self.seen_outputs.observe(&outputs, false);
        }
        if let Some(settings) = &self.settings {
            settings.set_monitors(self.seen_outputs.monitors());
        }
        if changed && self.output_source.registry_loaded {
            self.save_output_registry()?;
        }
        Ok(())
    }
}

/// Bound of the start-up enumeration without a watch.
const ENUMERATION_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(test)]
#[path = "../tests/manager/output_registry.rs"]
pub(super) mod server_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, model: &str, refresh: u32) -> OutputInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "make": "Dell Inc.", "model": model,
            "physical": {"width": 2560, "height": 1440}, "scale": 1.0,
            "refresh_mhz": refresh, "transform": "normal"
        }))
        .unwrap()
    }

    #[test]
    fn a_live_round_sets_connected_and_keeps_the_disconnected_facts() {
        let mut registry = OutputRegistry::default();
        assert_eq!(registry.connected("DP-1"), None, "no live source yet");
        assert!(registry.observe(
            &[
                info("DP-1", "U2720Q", 59_997),
                info("HDMI-A-1", "P2419H", 60_000)
            ],
            true
        ));
        assert_eq!(registry.connected("DP-1"), Some(true));
        assert!(
            !registry.observe(&[info("DP-1", "U2720Q", 59_997)], true),
            "facts unchanged"
        );
        assert_eq!(registry.connected("HDMI-A-1"), Some(false));
        let gone = registry.get("HDMI-A-1").unwrap();
        assert_eq!(gone.model.as_deref(), Some("P2419H"));
        assert_eq!(gone.refresh_mhz, Some(60_000));
        assert!(
            registry.observe(&[info("DP-1", "U2720Q", 143_998)], true),
            "a new mode is saved"
        );
        registry.lost();
        assert_eq!(registry.connected("DP-1"), None);
    }

    #[test]
    fn a_one_shot_enumeration_records_facts_only() {
        let mut registry = OutputRegistry::default();
        assert!(registry.observe(&[info("DP-1", "U2720Q", 59_997)], false));
        assert!(registry.contains("DP-1"));
        assert_eq!(registry.connected("DP-1"), None);
    }

    #[test]
    fn the_file_round_trips_and_rejects_unknown_fields() {
        let mut registry = OutputRegistry::default();
        registry.observe(&[info("DP-1", "U2720Q", 59_997)], true);
        let bytes = registry.encode().unwrap();
        let read = OutputRegistry::decode(serde_json::from_slice(&bytes).unwrap()).unwrap();
        assert_eq!(read.get("DP-1"), registry.get("DP-1"));
        assert_eq!(read.connected("DP-1"), None, "connection is not saved");
        assert!(
            OutputRegistry::decode(serde_json::json!({"version":SCHEMA,"outputs":{},"x":1}))
                .is_err()
        );
    }

    #[test]
    fn long_text_is_cut_and_the_bound_holds() {
        let mut registry = OutputRegistry::default();
        let mut long = info("DP-1", &"é".repeat(400), 1);
        long.description = Some("x".repeat(1000));
        registry.observe(&[long], false);
        let seen = registry.get("DP-1").unwrap();
        assert!(seen.model.as_ref().unwrap().len() <= MAX_TEXT_BYTES);
        assert_eq!(seen.description.as_ref().unwrap().len(), MAX_TEXT_BYTES);
        let many: Vec<_> = (0..MAX_OUTPUTS + 3)
            .map(|index| info(&format!("OUT-{index}"), "m", 1))
            .collect();
        registry.observe(&many, true);
        assert_eq!(registry.names().count(), MAX_OUTPUTS);
    }
}
