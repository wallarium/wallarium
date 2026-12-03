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

use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::config::{
    CURRENT_VERSION, Durability, INTENT_FILE, MAX_BYTES, RuntimeConfig, STORE_VERSION, Store,
    Wallpapers,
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

/// The intent directory, held for the manager's lifetime.
pub(crate) struct IntentStore {
    store: Store,
    written: Intent,
}

impl IntentStore {
    /// Opens the private intent directory and loads the current intent.
    /// The in-memory intent starts empty when the file is absent or set aside.
    pub(crate) fn open(directory: &Path) -> Result<Self> {
        let store = Store::open(directory).context("opening the intent directory")?;
        let written = store
            .read_current_state(INTENT_FILE, MAX_BYTES, "schema", SCHEMA)?
            .map(Intent::decode)
            .transpose()?
            .unwrap_or_else(Intent::empty);
        Ok(Self { store, written })
    }

    /// The boot-independent directory, which also keeps facts that must
    /// outlive a boot (the registry of seen monitors).
    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) fn intent(&self) -> &Intent {
        &self.written
    }

    /// Records `intent` when it differs from the saved one.
    pub(crate) fn record(&mut self, intent: Intent) -> Result<()> {
        if intent == self.written {
            return Ok(());
        }
        self.write(&intent)
    }

    fn write(&mut self, intent: &Intent) -> Result<()> {
        match self.store.replace_intent(&intent.encode()?)? {
            Durability::Durable => {
                self.written = intent.clone();
                Ok(())
            }
            Durability::VisibleNotSynced(reason) => {
                self.written = intent.clone();
                bail!("saved intent is visible but its durability is unknown: {reason}")
            }
        }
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
        |_, _| Ok(()),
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
mod tests;
