//! Power policies: what an output does while hidden or while the machine is
//! idle, locked or on battery. Per-output policies live in the assignment
//! (`power`), machine-wide ones in the top-level `manager.power` section.
//!
//! Keys are written only when they differ from the defaults, so a config that
//! never touched them stays byte-identical and new defaults apply without edits.
//!
//! Defaults and ranges are the protocol's (`wlr_control::protocol`): the
//! manager applies exactly what a client reads there.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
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
            .with_context(|| format!("{path}.mode must be \"off\", \"reduce\" or \"pause\""))?;
        let fps = fields
            .get("fps")
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|fps| u32::try_from(fps).ok())
                    .filter(|fps| FPS_RANGE.contains(fps))
                    .with_context(|| {
                        format!(
                            "{path}.fps must be an integer in {}..{}",
                            FPS_RANGE.start(),
                            FPS_RANGE.end()
                        )
                    })
            })
            .transpose()?;
        match mode {
            "off" | "pause" => {
                ensure!(
                    fps.is_none(),
                    "{path}.fps is only allowed with mode \"reduce\""
                );
                Ok(if mode == "off" {
                    Self::Off
                } else {
                    Self::Pause
                })
            }
            "reduce" => Ok(Self::Reduce(
                fps.unwrap_or(wire::PowerPolicy::DEFAULT_REDUCE_FPS),
            )),
            _ => bail!("{path}.mode must be \"off\", \"reduce\" or \"pause\""),
        }
    }

    /// The manager form of a protocol default policy.
    fn default_of(policy: &wire::PowerPolicy) -> Self {
        match &policy.mode {
            PowerMode::Off => Self::Off,
            PowerMode::Reduce => Self::Reduce(
                policy
                    .reduce_fps()
                    .unwrap_or(wire::PowerPolicy::DEFAULT_REDUCE_FPS),
            ),
            PowerMode::Pause => Self::Pause,
            // Protocol defaults are constants of the same build and name
            // only the modes above; `defaults_are_the_protocol_ones` pins it.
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
            occluded: Action::default_of(&wire::OutputPower::DEFAULT_OCCLUDED),
            fullscreen: Action::default_of(&wire::OutputPower::DEFAULT_FULLSCREEN),
        }
    }
}

impl OutputPower {
    /// Absent `power` means the defaults; so does an absent key inside it.
    pub(crate) fn parse(value: Option<&Value>) -> Result<Self> {
        let mut power = Self::default();
        let Some(value) = value else {
            return Ok(power);
        };
        let fields = object(value, "power", &["occluded", "fullscreen"])?;
        if let Some(value) = fields.get("occluded") {
            power.occluded = Action::parse(value, "power.occluded", &[])?;
        }
        if let Some(value) = fields.get("fullscreen") {
            power.fullscreen = Action::parse(value, "power.fullscreen", &[])?;
        }
        Ok(power)
    }

    /// The `power` object, or `None` when everything is the default.
    pub(crate) fn value(&self) -> Option<Value> {
        let default = Self::default();
        let mut fields = Map::new();
        if self.occluded != default.occluded {
            fields.insert("occluded".into(), self.occluded.value());
        }
        if self.fullscreen != default.fullscreen {
            fields.insert("fullscreen".into(), self.fullscreen.value());
        }
        (!fields.is_empty()).then_some(Value::Object(fields))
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
}

impl Default for ManagerPower {
    fn default() -> Self {
        Self {
            idle: Action::default_of(&wire::ManagerPower::DEFAULT_IDLE.policy()),
            idle_after_s: wire::ManagerPower::DEFAULT_IDLE.after_s_or_default(),
            locked: Action::default_of(&wire::ManagerPower::DEFAULT_LOCKED),
            battery: Action::default_of(&wire::ManagerPower::DEFAULT_BATTERY),
            shared_processes: wire::ManagerSettings::DEFAULT_SHARED_PROCESSES,
            pointer: wire::ManagerSettings::DEFAULT_POINTER,
            automute: wire::ManagerAudio::DEFAULT_AUTOMUTE,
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
            &["power", "shared_processes", "pointer", "audio"],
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
        if let Some(value) = fields.get("power") {
            let fields = object(value, "manager.power", &["idle", "locked", "battery"])?;
            if let Some(value) = fields.get("idle") {
                power.idle = Action::parse(value, "manager.power.idle", &["after_s"])?;
                if let Some(after) = value.get("after_s") {
                    let range = IdlePolicy::AFTER_S_RANGE;
                    power.idle_after_s = after
                        .as_u64()
                        .and_then(|after| u32::try_from(after).ok())
                        .filter(|after| range.contains(after))
                        .with_context(|| {
                            format!(
                                "manager.power.idle.after_s must be an integer in {}..{}",
                                range.start(),
                                range.end()
                            )
                        })?;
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
