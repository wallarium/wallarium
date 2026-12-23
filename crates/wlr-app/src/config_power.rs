//! Power policies: what an output does while hidden or while the machine is
//! idle, locked or on battery. Per-output policies live in the assignment
//! (`power`), machine-wide ones in the top-level `manager.power` section.
//!
//! Keys are written only when they differ from the defaults, so a config that
//! never touched them stays byte-identical and new defaults apply without edits.
//!
//! Defaults and ranges are the protocol's (`wlr_control::protocol`): the
//! manager applies exactly what a client reads there.
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Map, Value, json};
use std::ops::RangeInclusive;
use wlr_control::protocol::{self as wire, FPS_RANGE, IdlePolicy, PowerMode};

/// One policy: leave the output alone, cap its presented frame rate, or pause it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Off,
    /// Presented frames per second never exceed `fps`; clocks and sound keep going.
    Reduce(u32),
    /// The existing desktop pause: clocks, sound and presentation stop.
    Pause,
}

impl Action {
    fn parse(value: &Value, path: &str, extra: &[&str]) -> Result<Self> {
        let fields = value.as_object().with_context(|| {
            format!("{path} must be an object {{\"mode\":\"off|reduce|pause\"}}")
        })?;
        for key in fields.keys() {
            ensure!(
                key == "mode" || key == "fps" || extra.contains(&key.as_str()),
                "{path}: unknown field {key:?}"
            );
        }
        let mode = fields
            .get("mode")
            .and_then(Value::as_str)
            .and_then(PowerMode::from_code)
            .with_context(|| format!("{path}.mode must be \"off\", \"reduce\" or \"pause\""))?;
        let fps = fields
            .get("fps")
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|fps| u32::try_from(fps).ok())
                    .ok_or_else(|| Self::invalid_fps(path))
            })
            .transpose()?;
        Self::from_wire(&wire::PowerPolicy { mode, fps }, path)
    }

    fn from_wire(policy: &wire::PowerPolicy, path: &str) -> Result<Self> {
        if let Some(fps) = policy.fps {
            if !FPS_RANGE.contains(&fps) {
                return Err(Self::invalid_fps(path));
            }
            ensure!(
                policy.mode == PowerMode::Reduce,
                "{path}.fps is only allowed with mode \"reduce\""
            );
        }
        Ok(Self::with_default_fps(policy))
    }

    fn invalid_fps(path: &str) -> anyhow::Error {
        anyhow!(
            "{path}.fps must be an integer in {}..{}",
            FPS_RANGE.start(),
            FPS_RANGE.end()
        )
    }

    /// Converts a validated policy or a protocol default.
    fn with_default_fps(policy: &wire::PowerPolicy) -> Self {
        match &policy.mode {
            PowerMode::Off => Self::Off,
            PowerMode::Reduce => {
                Self::Reduce(policy.fps.unwrap_or(wire::PowerPolicy::DEFAULT_REDUCE_FPS))
            }
            PowerMode::Pause => Self::Pause,
        }
    }

    fn to_wire(self) -> wire::PowerPolicy {
        match self {
            Self::Off => wire::PowerPolicy::OFF,
            Self::Reduce(fps) => wire::PowerPolicy::reduce(fps),
            Self::Pause => wire::PowerPolicy::PAUSE,
        }
    }

    fn value(self) -> Value {
        match self {
            Self::Off => json!({"mode":"off"}),
            Self::Reduce(fps) => json!({"mode":"reduce","fps":fps}),
            Self::Pause => json!({"mode":"pause"}),
        }
    }
}

/// Per-output policies of an assignment (`power` key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputPower {
    /// Windows cover almost the whole output.
    pub(crate) occluded: Action,
    /// A fullscreen window covers the output.
    pub(crate) fullscreen: Action,
}

impl Default for OutputPower {
    fn default() -> Self {
        Self {
            occluded: Action::with_default_fps(&wire::OutputPower::DEFAULT_OCCLUDED),
            fullscreen: Action::with_default_fps(&wire::OutputPower::DEFAULT_FULLSCREEN),
        }
    }
}

impl OutputPower {
    /// Absent `power` means the defaults; so does an absent key inside it.
    pub(crate) fn from_wire(value: Option<&wire::OutputPower>) -> Result<Self> {
        let mut power = Self::default();
        let Some(value) = value else {
            return Ok(power);
        };
        if let Some(policy) = &value.occluded {
            power.occluded = Action::from_wire(policy, "power.occluded")?;
        }
        if let Some(policy) = &value.fullscreen {
            power.fullscreen = Action::from_wire(policy, "power.fullscreen")?;
        }
        Ok(power)
    }

    /// The `power` object, or `None` when everything is the default.
    pub(crate) fn to_wire(self) -> Option<wire::OutputPower> {
        let default = Self::default();
        let occluded = (self.occluded != default.occluded).then(|| self.occluded.to_wire());
        let fullscreen = (self.fullscreen != default.fullscreen).then(|| self.fullscreen.to_wire());
        (occluded.is_some() || fullscreen.is_some()).then_some(wire::OutputPower {
            occluded,
            fullscreen,
        })
    }
}

/// Machine-wide settings in the `manager` section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ManagerPower {
    /// No user input for `idle_after_s` (idle inhibitors respected).
    pub(crate) idle: Action,
    pub(crate) idle_after_s: u32,
    /// The session is locked.
    pub(crate) locked: Action,
    /// The machine runs on battery.
    pub(crate) battery: Action,
    /// `manager.shared_processes`: identical wallpapers share one Shared
    /// process the manager chooses (decision `shared/auto-topology`).
    pub(crate) shared_processes: bool,
    /// Allow wallpaper input when the wallpaper's own pointer switch is on.
    pub(crate) pointer: bool,
    /// `manager.audio.automute`: mute wallpaper audio while another application
    /// plays sound (decision `audio/audio-duck-others`).
    pub(crate) automute: bool,
    /// `manager.recent`: the wallpapers kept ready after a change.
    pub(crate) recent: Recent,
}

/// `manager.recent` with its defaults filled in (decision
/// `manager/recent-wallpapers-setting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Recent {
    /// Parked processes of this manager, on every output together.
    pub(crate) keep: u32,
    /// How long they stay after the last change of an output.
    pub(crate) for_s: u32,
}

impl Default for Recent {
    fn default() -> Self {
        Self {
            keep: wire::RecentWallpapers::DEFAULT_KEEP,
            for_s: wire::RecentWallpapers::DEFAULT_FOR_S,
        }
    }
}

impl Recent {
    fn parse(value: &Value) -> Result<Self> {
        let fields = object(value, "manager.recent", &["keep", "for_s"])?;
        let mut recent = Self::default();
        for (key, slot, range) in [
            ("keep", &mut recent.keep, wire::RecentWallpapers::KEEP_RANGE),
            (
                "for_s",
                &mut recent.for_s,
                wire::RecentWallpapers::FOR_S_RANGE,
            ),
        ] {
            if let Some(value) = fields.get(key) {
                *slot = integer_in(value, &format!("manager.recent.{key}"), &range)?;
            }
        }
        Ok(recent)
    }

    /// Only the keys that differ from the default.
    fn value(self) -> Value {
        let default = Self::default();
        let mut section = Map::new();
        if self.keep != default.keep {
            section.insert("keep".into(), json!(self.keep));
        }
        if self.for_s != default.for_s {
            section.insert("for_s".into(), json!(self.for_s));
        }
        Value::Object(section)
    }
}

/// `value`, an integer within `range`; `path` names it in the refusal.
fn integer_in(value: &Value, path: &str, range: &RangeInclusive<u32>) -> Result<u32> {
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| range.contains(value))
        .with_context(|| {
            format!(
                "{path} must be an integer in {}..{}",
                range.start(),
                range.end()
            )
        })
}

impl Default for ManagerPower {
    fn default() -> Self {
        Self {
            idle: Action::with_default_fps(&wire::ManagerPower::DEFAULT_IDLE.policy()),
            idle_after_s: wire::ManagerPower::DEFAULT_IDLE.after_s_or_default(),
            locked: Action::with_default_fps(&wire::ManagerPower::DEFAULT_LOCKED),
            battery: Action::with_default_fps(&wire::ManagerPower::DEFAULT_BATTERY),
            shared_processes: wire::ManagerSettings::DEFAULT_SHARED_PROCESSES,
            pointer: wire::ManagerSettings::DEFAULT_POINTER,
            automute: wire::ManagerAudio::DEFAULT_AUTOMUTE,
            recent: Recent::default(),
        }
    }
}

impl ManagerPower {
    /// Reads the optional top-level `manager` section of a config document.
    /// `None`: the document does not mention machine-wide settings, so an
    /// apply leaves them unchanged. A present section is complete: absent
    /// keys inside it mean the defaults.
    pub(crate) fn from_document(document: &Value) -> Result<Option<Self>> {
        let Some(manager) = document.get("manager") else {
            return Ok(None);
        };
        let fields = object(
            manager,
            "manager",
            &["power", "shared_processes", "pointer", "audio", "recent"],
        )?;
        let mut power = Self::default();
        if let Some(value) = fields.get("shared_processes") {
            // A document without a version is a `set-settings` section: the
            // current version. Older documents read the key as unknown.
            let version = document
                .get("version")
                .and_then(Value::as_u64)
                .unwrap_or(super::CURRENT_VERSION);
            ensure!(
                version >= super::SHARED_PROCESSES_VERSION,
                "manager.shared_processes requires config version {}",
                super::SHARED_PROCESSES_VERSION
            );
            power.shared_processes = value
                .as_bool()
                .context("manager.shared_processes must be a boolean")?;
        }
        if let Some(value) = fields.get("pointer") {
            power.pointer = value
                .as_bool()
                .context("manager.pointer must be a boolean")?;
        }
        if let Some(value) = fields.get("audio") {
            let audio = object(value, "manager.audio", &["automute"])?;
            if let Some(automute) = audio.get("automute") {
                power.automute = automute
                    .as_bool()
                    .context("manager.audio.automute must be a boolean")?;
            }
        }
        if let Some(value) = fields.get("recent") {
            power.recent = Recent::parse(value)?;
        }
        if let Some(value) = fields.get("power") {
            let fields = object(value, "manager.power", &["idle", "locked", "battery"])?;
            if let Some(value) = fields.get("idle") {
                power.idle = Action::parse(value, "manager.power.idle", &["after_s"])?;
                if let Some(after) = value.get("after_s") {
                    power.idle_after_s = integer_in(
                        after,
                        "manager.power.idle.after_s",
                        &IdlePolicy::AFTER_S_RANGE,
                    )?;
                }
            }
            if let Some(value) = fields.get("locked") {
                power.locked = Action::parse(value, "manager.power.locked", &[])?;
            }
            if let Some(value) = fields.get("battery") {
                power.battery = Action::parse(value, "manager.power.battery", &[])?;
            }
        }
        Ok(Some(power))
    }

    /// The `manager` section with only the non-default keys: `{"power":{}}`
    /// when everything is the default.
    pub(crate) fn value(&self) -> Value {
        let default = Self::default();
        let mut power = Map::new();
        if self.idle != default.idle || self.idle_after_s != default.idle_after_s {
            let mut idle = self.idle.value();
            if self.idle_after_s != default.idle_after_s {
                idle["after_s"] = json!(self.idle_after_s);
            }
            power.insert("idle".into(), idle);
        }
        if self.locked != default.locked {
            power.insert("locked".into(), self.locked.value());
        }
        if self.battery != default.battery {
            power.insert("battery".into(), self.battery.value());
        }
        let mut section = json!({"power":power});
        if self.shared_processes != default.shared_processes {
            section["shared_processes"] = json!(self.shared_processes);
        }
        if !self.pointer {
            section["pointer"] = json!(false);
        }
        if self.automute != default.automute {
            section["audio"] = json!({"automute":self.automute});
        }
        if self.recent != default.recent {
            section["recent"] = self.recent.value();
        }
        section
    }

    /// Writes the section into a saved document only when it differs from
    /// the defaults, so default state files stay byte-identical.
    pub(crate) fn store_into(&self, document: &mut Value) {
        if let Some(fields) = document.as_object_mut() {
            if *self == Self::default() {
                fields.remove("manager");
            } else {
                fields.insert("manager".into(), self.value());
            }
        }
    }
}

fn object<'a>(value: &'a Value, path: &str, allowed: &[&str]) -> Result<&'a Map<String, Value>> {
    let fields = value
        .as_object()
        .with_context(|| format!("{path} must be an object"))?;
    for key in fields.keys() {
        ensure!(
            allowed.contains(&key.as_str()),
            "{path}: unknown field {key:?}"
        );
    }
    Ok(fields)
}

#[cfg(test)]
#[path = "../tests/config/power.rs"]
mod tests;
