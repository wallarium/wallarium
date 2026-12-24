//! Saved wallpaper records (decision `audio/sound-belongs-to-wallpaper`):
//! the sound of each wallpaper, keyed by its canonical base project
//! directory, and the keys of the assignments that show them.
//!
//! A record outlives the wallpaper's last assignment and lives until the
//! Store's byte limit evicts it (decision
//! `audio/wallpaper-sound-remembered-after-unassign`); [`write_boot_store`]
//! is the one writer of the boot Store that applies that limit.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use wlr_control::protocol::{self, ErrorCode};

use super::{
    ApplyOrigin, ManagerCommand, Server, Stage, Worker, control, group_runtime::GroupWorker,
};
use crate::config::{
    Assignment, Config, Durability, MAX_BYTES, Store, WallpaperAudio, Wallpapers, wallpaper_key,
};

/// How long a live volume or mute change may wait for the process socket.
const LIVE_SOUND_SEND: std::time::Duration = std::time::Duration::from_millis(250);

/// One running generation, by where the manager keeps it.
pub(super) enum Generation {
    Active(String),
    Candidate(String),
    Group(String),
    GroupCandidate(String),
}

impl Worker {
    pub(super) fn wallpaper_sound_disabled(&self) -> bool {
        self.launched.silent || self.audio_detached.is_some()
    }

    /// A command asked for what this process cannot give: its sound back, or the
    /// files as they are now.
    pub(super) fn to_rebuild(&self) -> bool {
        self.sound_rebuild || self.files_changed
    }
}

/// What a wallpaper key is resolved from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Selection {
    project: PathBuf,
    preset: Option<PathBuf>,
    dependencies: BTreeMap<String, PathBuf>,
}

impl Selection {
    fn of(assignment: &Assignment) -> Self {
        Self {
            project: assignment.project.clone(),
            preset: assignment.preset.clone(),
            dependencies: assignment.dependencies.clone(),
        }
    }

    fn matches(&self, assignment: &Assignment) -> bool {
        self.project == assignment.project
            && self.preset == assignment.preset
            && self.dependencies == assignment.dependencies
    }
}

/// Follows symlinks in an absolute path even when a target is missing.
/// Saved record keys are canonical. After a restart with an unavailable
/// project directory, there is no cached key to match them against.
/// Returns `None` on an I/O failure or when an expansion limit is reached.
fn expand_symlinks(path: &Path) -> Option<PathBuf> {
    // Match the Linux symlink traversal limit and the Store's path length limit.
    const MAX_SYMLINKS: usize = 40;
    const MAX_PATH_BYTES: usize = 4096;

    if !path.is_absolute() || path.as_os_str().len() > MAX_PATH_BYTES {
        return None;
    }

    let mut resolved = PathBuf::new();
    let mut pending = path.to_owned();
    let mut missing = false;
    // The last pass can finish the path after following the last allowed link.
    'expand: for _ in 0..=MAX_SYMLINKS {
        let mut components = pending.components();
        while let Some(component) = components.next() {
            match component {
                Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(name) => {
                    resolved.push(name);
                    if missing {
                        continue;
                    }
                    match fs::read_link(&resolved) {
                        Ok(mut target) => {
                            // Relative targets start at the link's parent.
                            resolved.pop();
                            let suffix = components.as_path();
                            if !suffix.as_os_str().is_empty() {
                                target.push(suffix);
                            }
                            if resolved.join(&target).as_os_str().len() > MAX_PATH_BYTES {
                                return None;
                            }
                            pending = target;
                            continue 'expand;
                        }
                        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
                        // Keep the rest of the path lexically after a missing component.
                        Err(error) if error.kind() == ErrorKind::NotFound => missing = true,
                        Err(_) => return None,
                    }
                }
            }
        }
        return Some(resolved);
    }
    None
}

#[derive(Debug, Clone)]
enum SelectionKey {
    Resolved(PathBuf),
    Unresolved(BTreeSet<PathBuf>),
}

impl SelectionKey {
    fn resolved(&self) -> Option<&Path> {
        match self {
            Self::Resolved(path) => Some(path),
            Self::Unresolved(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
struct KeyEntry {
    selection: Selection,
    key: SelectionKey,
}

/// Keys of desired assignments and of the assignments they can roll back to.
#[derive(Debug, Clone, Default)]
pub(super) struct WallpaperKeys {
    desired: BTreeMap<String, KeyEntry>,
    fallbacks: BTreeMap<String, KeyEntry>,
}

impl WallpaperKeys {
    /// Keeps a resolved key as long as the selection is desired or can return.
    pub(super) fn refreshed<'a>(
        &self,
        desired: &BTreeMap<String, Assignment>,
        fallbacks: impl Iterator<Item = &'a Assignment>,
    ) -> Self {
        let entry = |assignment: &Assignment| {
            let output = &assignment.output;
            let selection = Selection::of(assignment);
            let key = self.cached_key(assignment).map(Path::to_owned).or_else(|| {
                wallpaper_key(assignment)
                    .inspect_err(|error| {
                        eprintln!("manager output {output}: wallpaper key unknown, its project does not resolve: {error:#}");
                    })
                    .ok()
            });
            let key = match key {
                Some(key) => SelectionKey::Resolved(key),
                None => {
                    let paths =
                        std::iter::once(&selection.project).chain(selection.dependencies.values());
                    let mut spellings = BTreeSet::new();
                    for path in paths {
                        spellings.insert(path.clone());
                        spellings.extend(expand_symlinks(path));
                    }
                    SelectionKey::Unresolved(spellings)
                }
            };
            (output.clone(), KeyEntry { selection, key })
        };
        Self {
            desired: desired.values().map(entry).collect(),
            fallbacks: fallbacks.map(entry).collect(),
        }
    }

    /// The saved key of `output`.
    pub(super) fn key(&self, output: &str) -> Option<&Path> {
        self.desired.get(output)?.key.resolved()
    }

    /// The key `assignment` would have, from the saved key of an unchanged
    /// selection or by resolving it now.
    pub(super) fn key_of(&self, assignment: &Assignment) -> Option<PathBuf> {
        self.cached_key(assignment)
            .map(Path::to_owned)
            .or_else(|| wallpaper_key(assignment).ok())
    }

    fn cached_key(&self, assignment: &Assignment) -> Option<&Path> {
        // Another output with the same selection shows the same wallpaper
        // (a Shared process's owner, a candidate of a renamed output).
        self.desired
            .get(&assignment.output)
            .into_iter()
            .chain(self.fallbacks.get(&assignment.output))
            .chain(self.entries())
            .filter(|entry| entry.selection.matches(assignment))
            .find_map(|entry| entry.key.resolved())
    }

    /// Test input: `assignment` shows the wallpaper `key`, whether or not
    /// its project resolves.
    #[cfg(test)]
    pub(super) fn pin(&mut self, assignment: &Assignment, key: PathBuf) {
        self.desired.insert(
            assignment.output.clone(),
            KeyEntry {
                selection: Selection::of(assignment),
                key: SelectionKey::Resolved(key),
            },
        );
    }

    fn entries(&self) -> impl Iterator<Item = &KeyEntry> {
        self.desired.values().chain(self.fallbacks.values())
    }

    /// An unresolved selection can match the literal or expanded path of its
    /// project or a dependency.
    pub(super) fn retains(&self, key: &Path) -> bool {
        self.entries().any(|entry| match &entry.key {
            SelectionKey::Resolved(known) => key == known.as_path(),
            SelectionKey::Unresolved(spellings) => spellings.contains(key),
        })
    }
}

/// A boot Store document written by [`write_boot_store`].
pub(super) struct BootStoreWrite {
    pub(super) durability: Durability,
    /// The records the written document holds, in their order of use.
    pub(super) wallpapers: Wallpapers,
}

/// Writes the boot Store document (`manager.json`); every write of it in the
/// manager goes through here. Over [`MAX_BYTES`] the fewest least recently
/// used wallpaper records that fit the document into the limit are evicted
/// (decision `audio/wallpaper-sound-remembered-after-unassign`), measured on
/// the serialization that is written. Records of a wallpaper the document
/// assigns or can roll back to (`desired`, `confirmed`,
/// `previous_confirmed`; `keys` caches their resolution) and the `edits` of
/// the current command are never evicted. `before` sees the document exactly
/// as it is written (a Shared service epoch reserves it).
pub(super) fn write_boot_store(
    store: &Store,
    document: &mut Value,
    keys: &WallpaperKeys,
    edits: Option<&BTreeMap<PathBuf, WallpaperAudio>>,
    before: impl FnOnce(&Store, &Value) -> Result<()>,
) -> Result<BootStoreWrite> {
    let mut wallpapers = Wallpapers::from_saved(document)?;
    let mut bytes = serde_json::to_vec_pretty(document)?;
    let mut evicted = Vec::new();
    if bytes.len() > MAX_BYTES {
        let assigned = saved_assignment_keys(document, keys)?;
        let candidates: Vec<PathBuf> = wallpapers
            .oldest_first()
            .filter(|key| {
                !assigned.iter().any(|keys| keys.retains(key))
                    && !edits.is_some_and(|edits| edits.contains_key(*key))
            })
            .map(Path::to_path_buf)
            .collect();
        // The document without the `count` oldest candidates.
        let mut without = |count: usize| -> Result<(Wallpapers, Vec<u8>)> {
            let mut kept = wallpapers.clone();
            for key in &candidates[..count] {
                kept.remove(key);
            }
            kept.save_into(document)?;
            let bytes = serde_json::to_vec_pretty(document)?;
            Ok((kept, bytes))
        };
        ensure!(
            without(candidates.len())?.1.len() <= MAX_BYTES,
            "manager metadata exceeds byte limit"
        );
        // Fewer evictions never shrink the document: find the fewest that fit.
        let (mut fails, mut fits) = (0, candidates.len());
        while fits - fails > 1 {
            let middle = fails + (fits - fails) / 2;
            if without(middle)?.1.len() <= MAX_BYTES {
                fits = middle;
            } else {
                fails = middle;
            }
        }
        (wallpapers, bytes) = without(fits)?;
        evicted.extend(candidates.into_iter().take(fits));
    }
    before(store, document)?;
    let durability = store.replace(&bytes)?;
    for key in &evicted {
        eprintln!(
            "manager: wallpaper sound record {} evicted: the saved state would exceed {MAX_BYTES} bytes",
            key.display(),
        );
    }
    Ok(BootStoreWrite {
        durability,
        wallpapers,
    })
}

/// The keys of the wallpapers a boot Store document assigns or keeps for
/// rollback (`desired`, `confirmed`, `previous_confirmed`), resolved through
/// `cache`.
fn saved_assignment_keys(document: &Value, cache: &WallpaperKeys) -> Result<Vec<WallpaperKeys>> {
    ["desired", "confirmed", "previous_confirmed"]
        .into_iter()
        .map(|field| {
            let assignments = Config::parse_saved(&serde_json::to_vec(&document[field])?)
                .with_context(|| format!("saved {field} assignments"))?
                .assignments
                .into_iter()
                .map(|assignment| (assignment.output.clone(), assignment))
                .collect();
            Ok(cache.refreshed(&assignments, std::iter::empty()))
        })
        .collect()
}

impl Server {
    /// Selects the requested sound records and adds their enabled outputs to Apply.
    pub(super) fn stage_wallpaper_apply(
        &mut self,
        config: &mut Value,
        origin: ApplyOrigin,
        removed: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>> {
        let invalid = |error: anyhow::Error| {
            control::Refusal::new(ErrorCode::InvalidRequest, format!("{error:#}"))
        };
        let mut edits = Wallpapers::edits_from_document(config).map_err(invalid)?;
        if edits.is_empty() && !matches!(origin, ApplyOrigin::Configuration { .. }) {
            return Ok(BTreeSet::new());
        }
        let assignments = Config::parse(&serde_json::to_vec(config)?)
            .map_err(invalid)?
            .assignments;
        if let ApplyOrigin::Configuration { restricted } = origin {
            let keys: BTreeSet<_> = assignments
                .iter()
                .filter_map(|assignment| wallpaper_key(assignment).ok())
                .collect();
            if restricted {
                edits.retain(|key, _| keys.contains(key));
            }
            for key in keys {
                edits.entry(key).or_default();
            }
        }
        self.check_wallpaper_edits(&assignments, &edits)?;
        let (mut added, mut blocked) = self.wallpaper_sound_outputs(
            &edits,
            &assignments,
            origin == ApplyOrigin::WallpaperAudio,
        );
        // What goes takes no new sound.
        added.retain(|name| !removed.contains(name));
        blocked.retain(|name| !removed.contains(name));
        let values = added
            .iter()
            .map(|name| self.desired[name].value())
            .collect::<Result<Vec<_>>>()?;
        config["assignments"]
            .as_array_mut()
            .expect("the parsed config has an assignments array")
            .extend(values);
        if !edits.is_empty() {
            self.pending_wallpapers = Some(edits);
        }
        self.sound_only_outputs = added.into_iter().collect();
        Ok(blocked)
    }

    /// Writes the boot Store document through [`write_boot_store`], the
    /// command's pending edits protected from eviction; memory then holds the
    /// records the written document holds. With `reserve_epoch` a held
    /// service epoch covers the document before it is written.
    pub(super) fn write_store(
        &mut self,
        document: &mut Value,
        reserve_epoch: bool,
    ) -> Result<Durability> {
        let written = write_boot_store(
            &self.store,
            document,
            &self.wallpaper_keys,
            self.pending_wallpapers.as_ref(),
            |store, document| match &mut self.service_epoch {
                Some(epoch) if reserve_epoch => epoch.prepare_store(store, document),
                _ => Ok(()),
            },
        )?;
        self.wallpapers = written.wallpapers;
        Ok(written.durability)
    }

    /// Combines the saved records and the command's pending edits for the
    /// next Store write; records of assigned and rollback wallpapers become
    /// the most recently used.
    pub(super) fn next_wallpapers(&self) -> (Wallpapers, WallpaperKeys) {
        let keys = self.wallpaper_keys.refreshed(
            &self.desired,
            self.rejections
                .rollback_assignments(&self.desired, &self.enabled),
        );
        let mut next = self.wallpapers.clone();
        if let Some(edits) = &self.pending_wallpapers {
            for (key, sound) in edits {
                next.set(key.clone(), sound.clone());
            }
        }
        next.touch_matching(|key| keys.retains(key));
        (next, keys)
    }

    /// Refuses records whose wallpaper would have no assignment once
    /// `assignments` replace those of the same outputs. A key is compared as
    /// written: another spelling of the directory is not the wallpaper's key.
    pub(super) fn check_wallpaper_edits(
        &self,
        assignments: &[Assignment],
        edits: &BTreeMap<PathBuf, WallpaperAudio>,
    ) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let mut next = self.desired.clone();
        for assignment in assignments {
            next.insert(assignment.output.clone(), assignment.clone());
        }
        let keys: BTreeSet<PathBuf> = next
            .values()
            .filter_map(|assignment| self.wallpaper_keys.key_of(assignment))
            .collect();
        if let Some(key) = edits.keys().find(|key| !keys.contains(*key)) {
            return Err(control::Refusal::new(
                ErrorCode::InvalidRequest,
                format!(
                    "wallpaper {} has no assignment; its key is the canonical base project directory of an assignment",
                    key.display()
                ),
            )
            .into());
        }
        Ok(())
    }

    /// The saved key of the wallpaper `output` shows.
    pub(super) fn wallpaper_key_of(&self, output: &str) -> Option<&Path> {
        self.wallpaper_keys.key(output)
    }

    /// The sound of the wallpaper `output` shows; the default sound when its
    /// key is unknown.
    pub(super) fn wallpaper_audio_of(&self, output: &str) -> WallpaperAudio {
        self.wallpaper_key_of(output)
            .map(|key| self.wallpapers.audio(key))
            .unwrap_or_default()
    }

    /// Expands a wallpaper edit to its enabled outputs, leaving recovery
    /// requirements in effect on outputs the request did not name.
    fn wallpaper_sound_outputs(
        &self,
        edits: &BTreeMap<PathBuf, WallpaperAudio>,
        explicit: &[Assignment],
        include_unchanged: bool,
    ) -> (Vec<String>, BTreeSet<String>) {
        let named: BTreeSet<_> = explicit
            .iter()
            .map(|assignment| assignment.output.as_str())
            .collect();
        let affected = edits
            .iter()
            .filter(|(key, sound)| include_unchanged || **sound != self.wallpapers.audio(key))
            .flat_map(|(key, _)| self.enabled_outputs_of_wallpaper(key))
            .filter(|name| !named.contains(name.as_str()));
        let mut launchable = Vec::new();
        let mut blocked = BTreeSet::new();
        for name in affected {
            if self.output_requires_recovery(&name) {
                blocked.insert(name);
            } else {
                launchable.push(name);
            }
        }
        (launchable, blocked)
    }

    /// `set-wallpaper-audio` (decision `audio/sound-belongs-to-wallpaper`):
    /// replaces the sound of an assigned or remembered wallpaper in one revision.
    /// With no enabled output showing it the record is only stored; else
    /// every such output is rebuilt with the new sound and ends in its own
    /// terminal `transaction` (an output in recovery fails alone with
    /// `recovery-required`).
    pub(super) fn set_wallpaper_audio(
        &mut self,
        conn: &mut control::ControlConn<'_>,
        key: PathBuf,
        audio: &protocol::WallpaperAudio,
        expected: Option<protocol::WallpaperAudio>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let invalid = |message: String| {
            anyhow::Error::new(control::Refusal::new(ErrorCode::InvalidRequest, message))
        };
        let sound =
            WallpaperAudio::from_wire(audio).map_err(|error| invalid(format!("{error:#}")))?;
        if !self.wallpaper_assigned(&key) && !self.wallpapers.contains(&key) {
            return Err(invalid(format!(
                "wallpaper {} has no assignment and no remembered record; its key is status.wallpapers[].key",
                key.display()
            )));
        }
        let current = self.wallpapers.audio(&key).wire();
        // Compared in canonical form: a default written out equals the
        // omitted one, and no record compares as `{}`.
        if let Some(expected) = expected
            && expected.canonical() != current
        {
            let mut refusal = control::Refusal::new(
                ErrorCode::Conflict,
                "the sound of the wallpaper changed since the client read it; reapply the change to the current sound in this error and send it again",
            );
            refusal.audio = Some(current);
            return Err(refusal.into());
        }
        let outputs = self.enabled_outputs_of_wallpaper(&key);
        conn.set_wallpaper_outputs(outputs.clone());
        if outputs.is_empty() {
            anyhow::ensure!(
                !self.uncertain,
                control::Refusal::new(
                    ErrorCode::DurabilityUncertain,
                    "manager durability is uncertain; mutating requests refused",
                )
            );
            self.offer_next_revision(conn, stop)?;
            self.pending_wallpapers = Some(BTreeMap::from([(key, sound)]));
            let saved = self.persist(None, self.runtime_active());
            self.pending_wallpapers = None;
            saved?;
            return conn.finish(self);
        }
        let text = key
            .to_str()
            .context("wallpaper key is not UTF-8")
            .map_err(|error| invalid(format!("{error:#}")))?
            .to_owned();
        let config = json!({"version":protocol::DESIRED_VERSION,"assignments":[],
            "wallpapers":{text:{"audio":sound.value()}}});
        self.request_with(
            conn,
            ManagerCommand::Apply {
                config,
                outputs: None,
                origin: ApplyOrigin::WallpaperAudio,
                removed: BTreeSet::new(),
                chosen: BTreeSet::new(),
            },
            stop,
        )
    }

    /// The sound of the wallpaper `assignment` shows, by its saved key when
    /// its selection is unchanged; the default sound when the key is unknown.
    pub(super) fn wallpaper_audio_for(&self, assignment: &Assignment) -> WallpaperAudio {
        self.wallpaper_audio_with_edits(assignment, None)
    }

    /// Resolves the sound of `assignment` with edits taking precedence over the Store.
    pub(super) fn wallpaper_audio_with_edits(
        &self,
        assignment: &Assignment,
        edits: Option<&BTreeMap<PathBuf, WallpaperAudio>>,
    ) -> WallpaperAudio {
        self.wallpaper_keys
            .key_of(assignment)
            .map(|key| {
                edits
                    .and_then(|edits| edits.get(&key))
                    .cloned()
                    .unwrap_or_else(|| self.wallpapers.audio(&key))
            })
            .unwrap_or_default()
    }

    /// A launch records the configured sound before runtime mute is applied.
    /// A generation plays the wallpaper sound when only its volume (above 0)
    /// or mute differ: those change live (`sync_live_wallpaper_sound`). A
    /// generation whose sound failed, or whose live change failed, rebuilds
    /// for any change (decision `audio/sound-belongs-to-wallpaper`).
    pub(super) fn worker_sound_matches(&self, worker: &Worker, assignment: &Assignment) -> bool {
        !worker.sound_rebuild
            && worker.launched.plays(
                &self.wanted_sound(assignment),
                worker.audio_detached.is_some(),
            )
    }

    /// The sound `assignment` wants now, with edits not yet saved.
    pub(super) fn wanted_sound(&self, assignment: &Assignment) -> WallpaperAudio {
        self.wallpaper_audio_with_edits(assignment, self.pending_wallpapers.as_ref())
    }

    /// Updates running generations with an output eligible for the sound
    /// change when only volume (above 0) or mute differ (decision
    /// `audio/sound-belongs-to-wallpaper`): Scene through its actor
    /// (`SetGain`), Video and Web through their own process
    /// (`wallpaper-sound`). A candidate takes the change too: Scene in the
    /// same actor, Video and Web once running; a candidate that cannot take
    /// it is replaced like any generation with another sound. A failed live
    /// change rebuilds the sound; the picture stays until the rebuilt
    /// generation shows. Runs before transactions settle, so an output
    /// commits `live` only after its sound took the change.
    pub(super) fn sync_live_wallpaper_sound(&mut self) {
        // The rebuild plan uses the same per-output recovery check.
        // One eligible member is enough to update a Shared generation.
        let output_can_apply = |name: &str| !self.output_requires_recovery(name);
        let group_can_apply = |group: &GroupWorker| {
            group
                .shown_members()
                .any(|(name, _)| output_can_apply(name))
        };
        let mut lagging = Vec::new();
        let mut note =
            |generation: Generation, worker: &Worker, assignment: Option<&Assignment>| {
                // A process leaving its output parked takes no sound change.
                let Some(assignment) = assignment.filter(|_| !worker.leaves_parked()) else {
                    return;
                };
                let wanted = self.wallpaper_audio_for(assignment);
                let launched = &worker.launched.sound;
                if *launched != wanted
                    && launched.same_route(&wanted)
                    && !worker.sound_rebuild
                    && !worker.wallpaper_sound_disabled()
                {
                    lagging.push((generation, wanted));
                }
            };
        for (name, worker) in self
            .active
            .iter()
            .filter(|(name, _)| output_can_apply(name))
        {
            let shown = self
                .state
                .outputs
                .get(name)
                .and_then(|state| state.confirmed.as_ref());
            note(Generation::Active(name.clone()), worker, shown);
        }
        for (name, worker) in self
            .candidates
            .iter()
            .filter(|(name, _)| output_can_apply(name))
        {
            let launched = self.candidate_assignment(name, worker.ticket);
            note(Generation::Candidate(name.clone()), worker, launched);
        }
        for (id, group) in self
            .groups
            .iter()
            .filter(|(_, group)| group_can_apply(group))
        {
            note(
                Generation::Group(id.clone()),
                &group.worker,
                group.wallpaper_member(),
            );
        }
        for (id, group) in self
            .group_candidates
            .iter()
            .filter(|(_, group)| group_can_apply(group))
        {
            note(
                Generation::GroupCandidate(id.clone()),
                &group.worker,
                group.wallpaper_member(),
            );
        }
        let mut gained = BTreeSet::new();
        for (generation, wanted) in lagging {
            let Some(worker) = self.live_sound_worker(&generation) else {
                continue;
            };
            let slot = worker.audio_hosted.then(|| worker.output.clone());
            let in_process = !worker.audio_hosted && worker.audio_audible;
            let running = worker.stage == Stage::Active;
            let result = if let Some(key) = slot {
                match self.audio.get_mut(&key) {
                    Some(_) if gained.contains(&key) => Ok(()),
                    Some(actor) => match actor.set_wallpaper_gain(&wanted) {
                        Ok(()) => {
                            gained.insert(key);
                            Ok(())
                        }
                        Err(error) => {
                            if let Err(fault) = self.record_audio_command_failure(&key, &error) {
                                eprintln!(
                                    "manager output {key}: recording the failed live sound change: {fault:#}"
                                );
                            }
                            Err(error)
                        }
                    },
                    // No sound left in the actor (handed over or stopped).
                    None => Ok(()),
                }
            } else if in_process {
                let worker = self
                    .live_sound_worker_mut(&generation)
                    .expect("the lagging generation is still owned");
                if running {
                    worker.command_value(
                        "wallpaper-sound",
                        "sound",
                        json!({"volume":wanted.volume,"mute":wanted.mute}),
                        std::time::Instant::now() + LIVE_SOUND_SEND,
                    )
                } else {
                    Err(anyhow::anyhow!("the process does not run its sound yet"))
                }
            } else {
                Ok(())
            };
            let worker = self
                .live_sound_worker_mut(&generation)
                .expect("the lagging generation is still owned");
            match result {
                Ok(()) => worker.launched.sound = wanted,
                Err(error) => {
                    eprintln!(
                        "manager output {}: live wallpaper sound change failed, rebuilding the sound: {error:#}",
                        worker.output
                    );
                    worker.sound_rebuild = true;
                    // That makes it owed a replacement with the new sound.
                }
            }
        }
    }

    fn live_sound_worker(&self, generation: &Generation) -> Option<&Worker> {
        match generation {
            Generation::Active(name) => self.active.get(name),
            Generation::Candidate(name) => self.candidates.get(name),
            Generation::Group(id) => self.groups.get(id).map(|group| &group.worker),
            Generation::GroupCandidate(id) => {
                self.group_candidates.get(id).map(|group| &group.worker)
            }
        }
    }

    pub(super) fn live_sound_worker_mut(&mut self, generation: &Generation) -> Option<&mut Worker> {
        match generation {
            Generation::Active(name) => self.active.get_mut(name),
            Generation::Candidate(name) => self.candidates.get_mut(name),
            Generation::Group(id) => self.groups.get_mut(id).map(|group| &mut group.worker),
            Generation::GroupCandidate(id) => self
                .group_candidates
                .get_mut(id)
                .map(|group| &mut group.worker),
        }
    }

    /// An output added to the command only for its wallpaper's sound whose
    /// running independent worker shows `assignment` and can take the sound
    /// live. Sound disabled after failures requires a replacement.
    pub(super) fn takes_sound_live(
        &self,
        assignment: &Assignment,
        sound_only_outputs: &BTreeSet<String>,
    ) -> bool {
        let name = assignment.output.as_str();
        sound_only_outputs.contains(name)
            && self.healthy_running_output(name)
            && !self.launch_owed_for(name)
            && self
                .state
                .outputs
                .get(name)
                .is_some_and(|state| state.confirmed.as_ref() == Some(assignment))
            && self.active.get(name).is_some_and(|worker| {
                !worker.wallpaper_sound_disabled() && self.worker_sound_matches(worker, assignment)
            })
    }

    /// Enabled outputs whose wallpaper is `key`, in name order.
    pub(super) fn enabled_outputs_of_wallpaper(&self, key: &Path) -> Vec<String> {
        self.desired
            .keys()
            .filter(|name| self.enabled.contains(*name))
            .filter(|name| self.wallpaper_key_of(name) == Some(key))
            .cloned()
            .collect()
    }

    /// Whether `key` is the wallpaper of some desired assignment.
    pub(super) fn wallpaper_assigned(&self, key: &Path) -> bool {
        self.desired
            .keys()
            .any(|name| self.wallpaper_key_of(name) == Some(key))
    }

    /// `status.wallpapers`: every assigned wallpaper and every remembered record,
    /// in key order, with its saved sound and hosted playback state.
    pub(super) fn wallpaper_statuses(&self) -> Vec<wlr_control::protocol::WallpaperStatus> {
        let mut keys: BTreeSet<&Path> = self
            .desired
            .keys()
            .filter_map(|name| self.wallpaper_key_of(name))
            .collect();
        keys.extend(self.wallpapers.keys());
        keys.into_iter()
            .map(|key| wlr_control::protocol::WallpaperStatus {
                name: None,
                key: key.to_owned(),
                audio: self.wallpapers.audio(key).wire(),
                sound: self.wallpaper_sound_status(key),
            })
            .collect()
    }

    /// Test input: the wallpaper `assignment` shows plays `sound`. The key
    /// is the resolved one, or the project path when the fixture project
    /// does not resolve; it stays pinned while the selection is unchanged.
    #[cfg(test)]
    pub(super) fn set_test_sound(&mut self, assignment: &Assignment, sound: WallpaperAudio) {
        let key = wallpaper_key(assignment).unwrap_or_else(|_| assignment.project.clone());
        self.wallpaper_keys.pin(assignment, key.clone());
        self.wallpapers.set(key, sound);
    }

    /// Test input: [`Self::set_test_sound`] with `volume` and `mute`.
    #[cfg(test)]
    pub(super) fn set_test_volume(&mut self, assignment: &Assignment, volume: u8, mute: bool) {
        self.set_test_sound(
            assignment,
            WallpaperAudio {
                volume,
                mute,
                ..WallpaperAudio::default()
            },
        );
    }

    /// Hosted playback state of the wallpaper `key`; none while the manager
    /// hosts no sound for it.
    fn wallpaper_sound_status(&self, key: &Path) -> Option<wlr_control::protocol::SoundStatus> {
        // One playback lease per wallpaper: at most one of its outputs (or
        // their Shared process) hosts the sound.
        self.desired
            .keys()
            .filter(|name| self.wallpaper_key_of(name) == Some(key))
            .find_map(|name| self.output_sound_status(name))
    }
}

#[cfg(test)]
#[path = "../tests/manager/wallpapers.rs"]
mod tests;
