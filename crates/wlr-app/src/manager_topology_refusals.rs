//! The cache of post-prepare Shared refusals (decision `shared/auto-topology`,
//! transition 7).
//!
//! A Shared root that prepared its content and found it unfit for sharing
//! (uniforms that depend on the output, a scripted constant without its live
//! program; `PreparedSource::new`) retires with a typed receipt
//! (`refusal: shared-content`). The manager then:
//! - records the fact under [`refusal_key`]: the effective recipe and the
//!   version of the content; the cache file carries the engine version
//!   ([`EngineVersion`]: package, [`PREDICATE_VERSION`], the executable), and
//!   a cache of another engine is dropped when read;
//! - separates the outputs: the group leaves the topology, each enabled
//!   member gets an owed launch of its own process (a new generation once the
//!   refusing one is gone), the owed `transaction` and the armed fallback move
//!   to each output. No rollback, no `recovery_required`, no `failed`.
//!
//! Failures that are not a property of the content (out of memory, a lost
//! device, a timeout, any other `activation-failed`) carry no refusal kind
//! and never reach the cache.
//!
//! The planner asks the cache through [`RefusalCache::refused`] with the key
//! of an assignment ([`refusal_key`]). The cache is read in
//! `Server::restore`, before the start-up restore plans anything, so a
//! restarted manager does not merge the refused content again.
use std::{
    collections::BTreeSet,
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use wlr_content::ResolvedProject;
use wlr_control::protocol::SeparateReason;

use super::topology::{RefusalCache, RefusalKey};
use super::{Server, Store, bounded};
use crate::config::{Assignment, MAX_BYTES, SetAsideError, TOPOLOGY_REFUSALS_FILE};

/// Version of the post-prepare Shared checks (`PreparedSource::new`). Raise
/// it when they change: every cached refusal is then forgotten.
pub(crate) const PREDICATE_VERSION: u32 = 1;

/// Schema of `topology-refusals.json` (its own file in the state directory,
/// not part of the Store document or the saved intent).
const FILE_VERSION: u64 = 1;

/// The oldest refusal is forgotten beyond this many.
const MAX_ENTRIES: usize = 64;

/// Longest key read from a saved cache (a key is 38 bytes:
/// [`KEY_PREFIX`] and two 64-bit hashes in hex).
const MAX_KEY_BYTES: usize = 64;

/// Prefix of a key: hash algorithm and version of the hashed text.
const KEY_PREFIX: &str = "fnv1a-v2:";

/// The engine a refusal was observed with: package version, predicate
/// version and the identity of the running executable (an install or a
/// rebuild replaces it). A cache of another engine is not used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EngineVersion(String);

impl EngineVersion {
    /// The engine of the executable `engine` (the manager's own, opened at
    /// start: workers run the same installed binary).
    pub(crate) fn of_executable(engine: &File) -> Result<Self> {
        let metadata = engine.metadata().context("reading the engine executable")?;
        Ok(Self(format!(
            "{}/predicate-{PREDICATE_VERSION}/{}:{}:{}:{}.{}",
            env!("CARGO_PKG_VERSION"),
            metadata.dev(),
            metadata.ino(),
            metadata.size(),
            metadata.mtime(),
            metadata.mtime_nsec()
        )))
    }

    #[cfg(test)]
    pub(crate) fn for_test(version: &str) -> Self {
        Self(version.to_owned())
    }
}

/// The cache key of `assignment`: the values `compatible_recipe` compares
/// ([`crate::config::shared::recipe_identity`]: resolved base project,
/// effective project and properties, import closure, dependencies, assets,
/// audio, presentation, placement, rate; not the output, fps or preset path,
/// review K6-2) and the version of its content (identity, size and
/// modification time of the base and dependency roots, their
/// `project.json`, `scene.json`, `scene.pkg` and the base's main file). An updated wallpaper gets
/// another key, so its old refusal no longer applies. A project the resolver
/// refuses is keyed by its raw recipe: it cannot be planned into a group.
///
/// Never fails: the text is hashed to a fixed size (FNV-1a, 128 bits from two
/// fixed offset bases, stable between builds), so a long recipe or a path
/// that is not UTF-8 still has a key and its refusal is always cached (review
/// K6-1). A collision would only keep another recipe separate.
pub(in crate::manager_runtime) fn refusal_key(assignment: &Assignment) -> RefusalKey {
    match crate::project_selection::resolve_assignment(assignment) {
        Ok(source) => resolved_refusal_key(assignment, &source),
        Err(error) => stamp_recipe(
            format!("unresolved={error:#}\n{}", recipe_text(assignment)),
            std::iter::once(&assignment.project)
                .chain(assignment.preset.as_ref())
                .chain(assignment.dependencies.values())
                .map(|root| root.as_path()),
            None,
        ),
    }
}

/// Uses the same key as the recorder with the project already resolved by the planner.
pub(super) fn resolved_refusal_key(
    assignment: &Assignment,
    source: &ResolvedProject,
) -> RefusalKey {
    stamp_recipe(
        crate::config::shared::recipe_identity(assignment, source),
        std::iter::once(source.base_root())
            .chain(assignment.dependencies.values().map(|root| root.as_path())),
        Some(&source.base_root().join(source.project().file())),
    )
}

/// Which files a process showing an assignment read, and their version: the
/// stamps that [`refusal_key`] has, without the recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::manager_runtime) struct FilesVersion {
    roots: Vec<PathBuf>,
    stamps: RefusalKey,
}

impl FilesVersion {
    pub(in crate::manager_runtime) fn of(assignment: &Assignment) -> Self {
        let source = crate::project_selection::resolve_assignment(assignment).ok();
        let base = source
            .as_ref()
            .map_or(assignment.project.as_path(), |source| source.base_root());
        let roots: Vec<PathBuf> = std::iter::once(base)
            .chain(assignment.dependencies.values().map(|root| root.as_path()))
            .map(Path::to_owned)
            .collect();
        let main = source
            .as_ref()
            .map(|source| base.join(source.project().file()));
        let stamps = stamp_recipe(
            String::new(),
            roots.iter().map(PathBuf::as_path),
            main.as_deref(),
        );
        Self { roots, stamps }
    }

    /// The same files are there in another version `now`.
    pub(in crate::manager_runtime) fn is_outdated(&self, now: &Self) -> bool {
        self.roots == now.roots && self.stamps != now.stamps
    }
}

/// `main`: the file the project shows (a video, a page), which can be replaced
/// under the same name.
fn stamp_recipe<'a>(
    mut text: String,
    roots: impl Iterator<Item = &'a Path>,
    main: Option<&Path>,
) -> RefusalKey {
    for root in roots {
        text.push('\n');
        text.push_str(&content_stamp(root).to_string());
    }
    if let Some(main) = main {
        text.push('\n');
        text.push_str(&json!(file_stamp(main)).to_string());
    }
    hashed(&text)
}

/// The raw recipe fields of an `assignment` the resolver refused, losslessly
/// (`Debug` keeps every byte of a path that is not UTF-8).
fn recipe_text(assignment: &Assignment) -> String {
    format!(
        "project={:?}\npreset={:?}\nproperties={:?}\ndependencies={:?}\nassets={:?}\n\
         web={:?}\nvideo_color={:?}\npresentation={:?}\nfit={:?}\n\
         position={:?}\nrate={:?}",
        assignment.project,
        assignment.preset,
        assignment.properties,
        assignment.dependencies,
        assignment.assets,
        assignment.web,
        assignment.video_color,
        assignment.presentation_mode,
        assignment.fit,
        assignment.position,
        assignment.playback_rate,
    )
}

/// [`KEY_PREFIX`] and the FNV-1a hash of `text` from two offset bases.
fn hashed(text: &str) -> RefusalKey {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    const BASES: [u64; 2] = [0xcbf2_9ce4_8422_2325, 0x6c62_272e_07bb_0142];
    let [first, second] = BASES.map(|base| {
        text.bytes().fold(base, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(PRIME)
        })
    });
    RefusalKey(format!("{KEY_PREFIX}{first:016x}{second:016x}"))
}

/// Which version of `path` is there, without reading it: its identity, size and
/// modification time. A missing file has no stamp.
fn file_stamp(path: &Path) -> Option<Value> {
    std::fs::metadata(path).ok().map(|metadata| {
        json!([
            metadata.dev(),
            metadata.ino(),
            metadata.size(),
            metadata.mtime(),
            metadata.mtime_nsec()
        ])
    })
}

/// Version stamp of one content root.
fn content_stamp(root: &Path) -> Value {
    let mut stamp = json!({ "root": file_stamp(root) });
    if root.is_dir() {
        for name in ["project.json", "scene.json", "scene.pkg"] {
            if let Some(file) = file_stamp(&root.join(name)) {
                stamp[name] = file;
            }
        }
    }
    stamp
}

impl RefusalCache {
    /// Whether the planner can skip computing the keys of its assignments.
    pub(in crate::manager_runtime) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Why the content of `key` runs separately: it is known to be refused
    /// by a Shared process after preparation. `None`: not known as refused.
    pub(in crate::manager_runtime) fn refused(&self, key: &RefusalKey) -> Option<SeparateReason> {
        self.keys
            .contains(key)
            .then_some(SeparateReason::RefusedAfterPrepare)
    }
}

/// The manager's refusal cache and the engine it belongs to.
#[derive(Debug)]
pub(crate) struct Refusals {
    engine: EngineVersion,
    /// Oldest first; the cache holds the same keys.
    order: Vec<RefusalKey>,
    cache: RefusalCache,
}

impl Refusals {
    /// Loads the cache for this engine. An unreadable cache or invalid entries
    /// are logged and treated as empty so planning can recompute the refusals.
    /// The engine that these refusals are of.
    pub(crate) fn engine(&self) -> &str {
        &self.engine.0
    }

    pub(crate) fn load(store: &Store, engine: EngineVersion) -> Result<Self> {
        let decoded = match store.read_current_state(
            TOPOLOGY_REFUSALS_FILE,
            MAX_BYTES,
            "version",
            FILE_VERSION,
        ) {
            Ok(document) => document.map(|value| decode(value, &engine)).transpose(),
            Err(error) if error.is::<SetAsideError>() => return Err(error),
            Err(error) => Err(error),
        };
        let order = match decoded {
            Ok(order) => order.unwrap_or_default(),
            Err(error) => {
                eprintln!("manager: topology refusal cache dropped: {error:#}");
                Vec::new()
            }
        };
        let cache = RefusalCache {
            keys: order.iter().cloned().collect(),
        };
        Ok(Self {
            engine,
            order,
            cache,
        })
    }

    /// The cache the planner reads.
    pub(in crate::manager_runtime) fn cache(&self) -> &RefusalCache {
        &self.cache
    }

    /// Records `key` as refused and saves the cache in `store`. The memory
    /// copy holds it even when the write fails (the error is returned).
    pub(in crate::manager_runtime) fn record(
        &mut self,
        store: &Store,
        key: RefusalKey,
    ) -> Result<()> {
        if self.cache.keys.contains(&key) {
            return Ok(());
        }
        if self.order.len() >= MAX_ENTRIES {
            let oldest = self.order.remove(0);
            self.cache.keys.remove(&oldest);
        }
        self.cache.keys.insert(key.clone());
        self.order.push(key);
        let bytes = serde_json::to_vec(&json!({
            "version": FILE_VERSION,
            "engine": self.engine.0,
            "refused": self.order.iter().map(|key| &key.0).collect::<Vec<_>>(),
        }))?;
        store.replace_topology_refusals(&bytes).map(drop)
    }
}

/// The keys of a saved cache, oldest first; empty for another engine.
fn decode(value: Value, engine: &EngineVersion) -> Result<Vec<RefusalKey>> {
    let saved = value["engine"].as_str().context("cache engine missing")?;
    if saved != engine.0 {
        eprintln!("manager: topology refusal cache of another engine ({saved}) dropped");
        return Ok(Vec::new());
    }
    let entries = value["refused"]
        .as_array()
        .context("cache entries missing")?;
    ensure!(entries.len() <= MAX_ENTRIES, "too many cached refusals");
    let mut seen = BTreeSet::new();
    entries
        .iter()
        .map(|entry| {
            let key = entry.as_str().context("invalid cached refusal")?;
            ensure!(
                key.starts_with(KEY_PREFIX) && key.len() <= MAX_KEY_BYTES && seen.insert(key),
                "invalid cached refusal"
            );
            Ok(RefusalKey(key.to_owned()))
        })
        .collect()
}

impl Server {
    /// Group `id` refused its prepared content (`reason`): the refusal of
    /// `recipe` (its members' common assignment) is cached and the `members`
    /// leave the Shared process for processes of their own. The group's
    /// generation retires by itself (the caller stops it); each member's
    /// owed launch starts once its output is free.
    pub(super) fn separate_refused_group(
        &mut self,
        id: &str,
        members: &[String],
        recipe: &Assignment,
        reason: &str,
    ) -> Result<()> {
        eprintln!(
            "manager shared group {id}: content unfit for a Shared process, outputs {} run separately: {reason}",
            members.join(", ")
        );
        let recorded = self.refusals.record(&self.store, refusal_key(recipe));
        if let Err(error) = recorded {
            // The in-memory cache still carries the refusal.
            eprintln!(
                "manager shared group {id}: saving the refusal cache: {}",
                bounded(&error)
            );
        }
        // Per-output debts and fallbacks follow the assignments unchanged
        // when their Shared process gives way to separate processes.
        let mut next = self.desired_edit();
        next.groups.retain(|group| group.id != id);
        self.set_desired(&next)?;
        let mut result = Ok(());
        for name in members {
            // A merge can leave the output showing beside the refused
            // candidate in another Shared process. Detach just this member.
            if let Some((process, _)) = self.live_member(name).filter(|(process, _)| process != id)
                && self.desired_group_of(name).is_none()
            {
                result = crate::web::finish(result, self.apply_detach(&process, name));
            }
        }
        result
    }
}
