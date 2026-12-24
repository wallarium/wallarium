//! Commands and their execution properties.

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    Assignment, Capability, Dependency, DesiredConfig, ManagerSettings, PropertyValue, Reply,
    SettingsChange, WallpaperAudio, WallpaperSettings, valid_output_name,
};

/// The `request` member of a client frame.
///
/// Commands addressed by output take a set of outputs, `outputs`
/// ([`OutputSet`], decision `protocol/v2-without-groups`): one command is one
/// accepted revision and ends in one `transaction` event per output of the
/// set. Absent `outputs` on `apply`, `start`, `stop`, `recover`, `pause` and
/// `resume` selects every assignment (for `apply`, every assignment in
/// `config`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    /// Typed status snapshot.
    Status {},
    /// Outputs of the desktop, independent of assignments.
    ListOutputs {},
    /// Offline-equivalent analysis of a project or of the saved assignment of
    /// an output (exactly one of `project` and `output`).
    Inspect {
        /// Absolute project directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
        /// Output whose saved assignment is analysed, with effective values;
        /// `dependencies` and `assets` then come from the assignment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// Explicit dependency roots for presets.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dependencies: Vec<Dependency>,
        /// Shared Wallpaper Engine assets directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assets: Option<PathBuf>,
    },
    /// Open an event stream on this connection.
    Subscribe {
        /// Also send `wallpaper-shown` with pictures (capability
        /// `pictures`). Pictures are taken only while a subscriber asks.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pictures: bool,
    },
    /// Add or replace assignments from a whole desired state.
    Apply {
        /// Desired state in the `desired.json` format.
        config: DesiredConfig,
        /// Restrict to these outputs of `config`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<OutputSet>,
    },
    /// Replace or add the assignments of the listed outputs, atomically, in
    /// one revision; other outputs do not change.
    SetAssignment {
        /// Output name to its new assignment (whose `output` is that name);
        /// at least one.
        assignments: OutputAssignments,
        /// Precondition (capability `assignment-precondition`): per output,
        /// the assignment the client based the change on, `null` when it saw
        /// none; every key is one of `assignments`, else `invalid-request`.
        /// Any other current assignment refuses the whole request with
        /// `conflict`, changing nothing. Absent: no check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_assignment: Option<BTreeMap<String, Option<Assignment>>>,
        /// Wallpaper records to replace by key in the same revision as the
        /// assignments. The manager requires each key to have an assignment
        /// after the change; otherwise it refuses the request with `invalid-request`.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        wallpapers: BTreeMap<PathBuf, WallpaperSettings>,
    },
    /// Replace the wallpaper's full audio record (offer/accept; decision
    /// `audio/sound-belongs-to-wallpaper`). The key is an assigned wallpaper
    /// or a remembered one without an assignment (one of `status.wallpapers`);
    /// a remembered key is only saved and answered with `applied: stored`.
    /// Any other key is refused with `invalid-request`.
    SetWallpaperAudio {
        /// Absolute path to the canonical base project directory.
        wallpaper: PathBuf,
        /// Complete replacement; `{}` restores the defaults.
        audio: WallpaperAudio,
        /// Audio seen by the client, compared in canonical form. An absent
        /// saved record compares as `{}`. A mismatch returns `conflict`
        /// without applying any change. Omit the field to skip the check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_audio: Option<WallpaperAudio>,
    },
    /// Change settings, key by key (offer/accept): the one command for
    /// everything the settings file holds. All of it is accepted as one
    /// revision, or nothing: `change-refused` then names every key that does
    /// not fit. A wallpaper named here is a choice even if the file already
    /// says so: a new try, and the start of a stopped monitor.
    Change(SettingsChange),
    /// Show property values without saving them (last value wins);
    /// `revert-preview` takes them back.
    PreviewProperties {
        /// Outputs.
        outputs: OutputSet,
        /// Property name to typed value.
        values: BTreeMap<String, PropertyValue>,
    },
    /// Remove outputs from the desired state and stop their wallpapers.
    RemoveAssignment {
        /// Outputs.
        outputs: OutputSet,
    },
    /// Enable saved assignments.
    Start {
        /// Restrict to these outputs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<OutputSet>,
    },
    /// Disable assignments and stop this manager's processes for them.
    Stop {
        /// Restrict to these outputs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<OutputSet>,
    },
    /// Restart the last confirmed state.
    Recover {
        /// Restrict to these outputs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<OutputSet>,
    },
    /// Set the manual pause reason.
    Pause {
        /// Restrict to these outputs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<OutputSet>,
    },
    /// Clear the manual pause reason.
    Resume {
        /// Restrict to these outputs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<OutputSet>,
    },
    /// Set and persist the desktop policy.
    DesktopPolicy {
        /// Policy mode.
        mode: DesktopMode,
    },
    /// Change wallpaper property values.
    SetProperty {
        /// Outputs.
        outputs: OutputSet,
        /// Property name to typed value.
        values: BTreeMap<String, PropertyValue>,
        /// Live preview or persisted commit.
        mode: ApplyMode,
    },
    /// Select a preset, or clear the selection with `None`.
    SelectPreset {
        /// Outputs.
        outputs: OutputSet,
        /// Preset project directory; `null` clears the selection.
        preset: Option<PathBuf>,
        /// Live preview or persisted commit.
        mode: ApplyMode,
    },
    /// Remove user values so the preset or project default applies again
    /// (offer/accept, then live or through a re-preparation, as a
    /// `set-property` commit). A name without a user value is skipped.
    ResetProperties {
        /// Outputs.
        outputs: OutputSet,
        /// Property names to reset; absent resets every user value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        names: Option<Vec<String>>,
    },
    /// Drop a preview and restore the saved values.
    RevertPreview {
        /// Outputs.
        outputs: OutputSet,
    },
    /// Replace the machine-wide manager settings (offer/accept). Power
    /// policies apply live. Setting `shared_processes` to `true` merges
    /// eligible outputs, and setting it to `false` separates them. Changing
    /// `pointer` replaces only processes whose effective input mode changes,
    /// including any resulting transition into or out of a shared process.
    /// Each output whose process changes receives a terminal `transaction`
    /// event with the accepted revision. A failure before the first frame
    /// restores the setting that required the replacement. The same holds
    /// for `apply` with a `manager` section.
    SetSettings {
        /// The complete `manager` section; `{}` resets every setting.
        manager: ManagerSettings,
    },
    /// Forget disconnected monitors (offer/accept): their entry in the
    /// manager's registry of seen outputs and their assignment, in one
    /// accepted revision. Only for outputs that are not connected
    /// (`connected: false` in status): one connected output refuses the
    /// whole set with `invalid-request` naming it, changing nothing. Nothing
    /// runs on them, so no `transaction` event follows; a change they still
    /// owed one for ends silently. The manager never forgets by itself.
    ForgetOutput {
        /// Disconnected outputs.
        outputs: OutputSet,
    },
    /// Stop the manager, keeping its saved intent.
    Quiesce {},
}

/// How the manager executes a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Execution {
    /// Changes nothing; served out of the command queue when the manager supports it.
    ReadOnly,
    /// Mutating, committed when execution starts; sets an absolute value.
    Immediate,
    /// Mutating, committed only by the client's single `accept` of an offer.
    Offer,
}

impl Request {
    /// `set-assignment` of `assignment` to its own output, without a
    /// precondition. Fails when the output name is not valid.
    pub fn set_assignment(assignment: Assignment) -> Result<Self, OutputSetError> {
        Ok(Self::SetAssignment {
            assignments: OutputAssignments::new(vec![assignment])?,
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        })
    }

    /// The wire `type` of this request.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status {} => "status",
            Self::ListOutputs {} => "list-outputs",
            Self::Inspect { .. } => "inspect",
            Self::Subscribe { .. } => "subscribe",
            Self::Apply { .. } => "apply",
            Self::SetAssignment { .. } => "set-assignment",
            Self::SetWallpaperAudio { .. } => "set-wallpaper-audio",
            Self::Change(_) => "change",
            Self::PreviewProperties { .. } => "preview-properties",
            Self::RemoveAssignment { .. } => "remove-assignment",
            Self::Start { .. } => "start",
            Self::Stop { .. } => "stop",
            Self::Recover { .. } => "recover",
            Self::Pause { .. } => "pause",
            Self::Resume { .. } => "resume",
            Self::DesktopPolicy { .. } => "desktop-policy",
            Self::SetProperty { .. } => "set-property",
            Self::SelectPreset { .. } => "select-preset",
            Self::ResetProperties { .. } => "reset-properties",
            Self::RevertPreview { .. } => "revert-preview",
            Self::ForgetOutput { .. } => "forget-output",
            Self::SetSettings { .. } => "set-settings",
            Self::Quiesce {} => "quiesce",
        }
    }

    /// Whether the request is read-only, immediate or offer-based.
    pub fn execution(&self) -> Execution {
        match self {
            Self::Status {}
            | Self::ListOutputs {}
            | Self::Inspect { .. }
            | Self::Subscribe { .. } => Execution::ReadOnly,
            Self::Pause { .. }
            | Self::Resume { .. }
            | Self::DesktopPolicy { .. }
            | Self::PreviewProperties { .. }
            | Self::RevertPreview { .. } => Execution::Immediate,
            Self::SetProperty { mode, .. } | Self::SelectPreset { mode, .. } => match mode {
                ApplyMode::Preview => Execution::Immediate,
                ApplyMode::Commit => Execution::Offer,
            },
            Self::Apply { .. }
            | Self::Change(_)
            | Self::SetAssignment { .. }
            | Self::SetWallpaperAudio { .. }
            | Self::RemoveAssignment { .. }
            | Self::Start { .. }
            | Self::Stop { .. }
            | Self::Recover { .. }
            | Self::SetSettings { .. }
            | Self::ForgetOutput { .. }
            | Self::Quiesce {}
            | Self::ResetProperties { .. } => Execution::Offer,
        }
    }

    /// Whether the request may be sent again after the connection closed
    /// before any reply byte arrived.
    ///
    /// True for every current command: read-only ones change nothing, immediate ones
    /// set an absolute value, and offer-based ones commit only on `accept`,
    /// which is never re-sent. A future command that is none of these must
    /// return `false` here.
    pub fn replayable_before_reply(&self) -> bool {
        match self.execution() {
            Execution::ReadOnly | Execution::Immediate | Execution::Offer => true,
        }
    }

    /// The `expected_assignment` precondition of `set-assignment`: `None`
    /// without one; per output, `None` when the client expects no assignment.
    pub fn expected_assignment(&self) -> Option<&BTreeMap<String, Option<Assignment>>> {
        match self {
            Self::SetAssignment {
                expected_assignment,
                ..
            } => expected_assignment.as_ref(),
            _ => None,
        }
    }

    /// The capability the manager must announce for this request, if any.
    pub fn required_capability(&self) -> Option<Capability> {
        match self {
            Self::ListOutputs {} => Some(Capability::ListOutputs),
            Self::Inspect { .. } => Some(Capability::Inspect),
            Self::Subscribe { pictures: true } => Some(Capability::Pictures),
            Self::Subscribe { pictures: false } => Some(Capability::Subscribe),
            Self::SetAssignment { .. } => Some(Capability::SetAssignment),
            Self::SetWallpaperAudio { .. } => Some(Capability::WallpaperAudio),
            Self::RemoveAssignment { .. } => Some(Capability::RemoveAssignment),
            Self::Change(_) => Some(Capability::Change),
            Self::SetProperty { .. }
            | Self::PreviewProperties { .. }
            | Self::RevertPreview { .. } => Some(Capability::SetProperty),
            Self::SelectPreset { .. } => Some(Capability::SelectPreset),
            Self::ResetProperties { .. } => Some(Capability::ResetProperties),
            Self::SetSettings { .. } => Some(Capability::Settings),
            Self::Status {}
            | Self::Apply { .. }
            | Self::Start { .. }
            | Self::Stop { .. }
            | Self::Recover { .. }
            | Self::Pause { .. }
            | Self::Resume { .. }
            | Self::DesktopPolicy { .. }
            | Self::ForgetOutput { .. }
            | Self::Quiesce {} => None,
        }
    }

    /// Whether `reply` is the result type this request produces.
    ///
    /// `subscribe` has no result: it is answered with events.
    pub fn expects(&self, reply: &Reply) -> bool {
        match self {
            Self::Status {}
            | Self::Pause { .. }
            | Self::Resume { .. }
            | Self::DesktopPolicy { .. }
            | Self::SetSettings { .. } => {
                matches!(reply, Reply::Status(_))
            }
            Self::ListOutputs {} => matches!(reply, Reply::Outputs { .. }),
            Self::Inspect { .. } => matches!(reply, Reply::Inspect(_)),
            Self::Subscribe { .. } => false,
            Self::SetWallpaperAudio { .. } => matches!(reply, Reply::WallpaperAudio { .. }),
            Self::Change(_) => matches!(reply, Reply::Changed { .. }),
            Self::Apply { .. }
            | Self::SetAssignment { .. }
            | Self::RemoveAssignment { .. }
            | Self::Start { .. }
            | Self::Stop { .. }
            | Self::Recover { .. }
            | Self::ForgetOutput { .. } => matches!(reply, Reply::Accepted { .. }),
            Self::SetProperty { .. }
            | Self::PreviewProperties { .. }
            | Self::SelectPreset { .. }
            | Self::ResetProperties { .. }
            | Self::RevertPreview { .. } => matches!(reply, Reply::Property { .. }),
            Self::Quiesce {} => matches!(reply, Reply::Quiesced { .. }),
        }
    }
}

/// A non-empty set of distinct, valid output names in request order
/// (`outputs`); an empty list, a repeated or an invalid name is
/// `invalid-request`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct OutputSet(Vec<String>);

impl OutputSet {
    /// The set of `outputs`, checked like a request.
    pub fn new(outputs: Vec<String>) -> Result<Self, OutputSetError> {
        if outputs.is_empty() {
            return Err(OutputSetError("outputs must name at least one output"));
        }
        if !outputs.iter().all(|name| valid_output_name(name)) {
            return Err(OutputSetError(
                "outputs must be valid output names (ASCII letters, digits, '-', '_', '.', ':')",
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        if !outputs.iter().all(|name| seen.insert(name.as_str())) {
            return Err(OutputSetError("outputs must not repeat an output"));
        }
        Ok(Self(outputs))
    }

    /// A set of one output.
    pub fn one(output: impl Into<String>) -> Result<Self, OutputSetError> {
        Self::new(vec![output.into()])
    }

    /// The outputs in request order.
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    /// The only output of a set of one.
    pub fn single(&self) -> Option<&str> {
        match self.0.as_slice() {
            [output] => Some(output),
            _ => None,
        }
    }

    /// Whether `output` is in the set.
    pub fn contains(&self, output: &str) -> bool {
        self.0.iter().any(|name| name == output)
    }
}

impl TryFrom<Vec<String>> for OutputSet {
    type Error = OutputSetError;

    fn try_from(outputs: Vec<String>) -> Result<Self, OutputSetError> {
        Self::new(outputs)
    }
}

impl From<OutputSet> for Vec<String> {
    fn from(set: OutputSet) -> Self {
        set.0
    }
}

/// The `assignments` of `set-assignment`: output name to its assignment, at
/// least one, each keyed by its own valid `output`; otherwise
/// `invalid-request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "BTreeMap<String, Assignment>",
    into = "BTreeMap<String, Assignment>"
)]
pub struct OutputAssignments(BTreeMap<String, Assignment>);

impl OutputAssignments {
    /// The assignments, keyed by their `output`.
    pub fn new(assignments: Vec<Assignment>) -> Result<Self, OutputSetError> {
        let mut map = BTreeMap::new();
        for assignment in assignments {
            if map.insert(assignment.output.clone(), assignment).is_some() {
                return Err(OutputSetError("assignments must not repeat an output"));
            }
        }
        Self::try_from(map)
    }

    /// The assignments in output name order.
    pub fn iter(&self) -> impl Iterator<Item = &Assignment> {
        self.0.values()
    }

    /// The outputs in name order.
    pub fn outputs(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    /// The assignment of `output`, if listed.
    pub fn get(&self, output: &str) -> Option<&Assignment> {
        self.0.get(output)
    }

    /// How many outputs are listed.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Never true: at least one output is listed.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl TryFrom<BTreeMap<String, Assignment>> for OutputAssignments {
    type Error = OutputSetError;

    fn try_from(map: BTreeMap<String, Assignment>) -> Result<Self, OutputSetError> {
        if map.is_empty() {
            return Err(OutputSetError("assignments must name at least one output"));
        }
        if !map.keys().all(|name| valid_output_name(name)) {
            return Err(OutputSetError(
                "assignments must be keyed by valid output names (ASCII letters, digits, '-', '_', '.', ':')",
            ));
        }
        if !map
            .iter()
            .all(|(name, assignment)| *name == assignment.output)
        {
            return Err(OutputSetError(
                "every assignment must be keyed by its own output",
            ));
        }
        Ok(Self(map))
    }
}

impl From<OutputAssignments> for BTreeMap<String, Assignment> {
    fn from(assignments: OutputAssignments) -> Self {
        assignments.0
    }
}

/// Why a list is not an [`OutputSet`] or [`OutputAssignments`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputSetError(&'static str);

impl std::fmt::Display for OutputSetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for OutputSetError {}

/// The output a property event or a rejection is about: `{"output":"DP-1"}`.
///
/// Only outputs are addressed: whether an output runs in a Shared process is
/// the manager's choice (decision `shared/auto-topology`), never a protocol
/// address.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Target {
    /// An output.
    Output(String),
}

impl Target {
    /// The addressed output.
    pub fn output(&self) -> &str {
        match self {
            Self::Output(name) => name,
        }
    }
}

/// Whether a property change is a live preview or a persisted commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApplyMode {
    /// Apply live without saving and without an offer; last value wins.
    Preview,
    /// Offer/accept, save, then apply live or through a re-preparation transaction.
    Commit,
}

/// Desktop policy mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopMode {
    /// No desktop-driven pause.
    Off,
    /// Automatic pause reasons are on. The former name `niri` is refused.
    Auto,
}

impl<'de> Deserialize<'de> for DesktopMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "niri" => Err(serde::de::Error::custom(
                "desktop-policy mode \"niri\" was renamed to \"auto\"",
            )),
            mode => Err(serde::de::Error::unknown_variant(mode, &["off", "auto"])),
        }
    }
}
