//! Commands and their execution properties.

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    Capability, Dependency, PropertyValue, Reply, SettingsChange, valid_output_name,
};

/// The `request` member of a client frame.
///
/// Commands addressed by output take a set of outputs, `outputs`
/// ([`OutputSet`], decision `protocol/v2-without-groups`): one command is one
/// accepted revision and ends in one `transaction` event per output of the
/// set. Absent `outputs` on `start`, `stop`, `recover`, `pause` and `resume`
/// selects every assignment.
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
    /// Drop a preview and restore the saved values.
    RevertPreview {
        /// Outputs.
        outputs: OutputSet,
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
    /// The wire `type` of this request.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status {} => "status",
            Self::ListOutputs {} => "list-outputs",
            Self::Inspect { .. } => "inspect",
            Self::Subscribe { .. } => "subscribe",
            Self::Change(_) => "change",
            Self::PreviewProperties { .. } => "preview-properties",
            Self::Start { .. } => "start",
            Self::Stop { .. } => "stop",
            Self::Recover { .. } => "recover",
            Self::Pause { .. } => "pause",
            Self::Resume { .. } => "resume",
            Self::RevertPreview { .. } => "revert-preview",
            Self::ForgetOutput { .. } => "forget-output",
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
            | Self::PreviewProperties { .. }
            | Self::RevertPreview { .. } => Execution::Immediate,
            Self::Change(_)
            | Self::Start { .. }
            | Self::Stop { .. }
            | Self::Recover { .. }
            | Self::ForgetOutput { .. }
            | Self::Quiesce {} => Execution::Offer,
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

    /// The capability the manager must announce for this request, if any.
    pub fn required_capability(&self) -> Option<Capability> {
        match self {
            Self::ListOutputs {} => Some(Capability::ListOutputs),
            Self::Inspect { .. } => Some(Capability::Inspect),
            Self::Subscribe { pictures: true } => Some(Capability::Pictures),
            Self::Subscribe { pictures: false } => Some(Capability::Subscribe),
            Self::Change(_) => Some(Capability::Change),
            Self::PreviewProperties { .. } | Self::RevertPreview { .. } => {
                Some(Capability::PreviewProperties)
            },
            Self::Status {}
            | Self::Start { .. }
            | Self::Stop { .. }
            | Self::Recover { .. }
            | Self::Pause { .. }
            | Self::Resume { .. }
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
            | Self::Resume { .. } => {
                matches!(reply, Reply::Status(_))
            }
            Self::ListOutputs {} => matches!(reply, Reply::Outputs { .. }),
            Self::Inspect { .. } => matches!(reply, Reply::Inspect(_)),
            Self::Subscribe { .. } => false,
            Self::Change(_) => matches!(reply, Reply::Changed { .. }),
            Self::Start { .. }
            | Self::Stop { .. }
            | Self::Recover { .. }
            | Self::ForgetOutput { .. } => matches!(reply, Reply::Accepted { .. }),
            Self::PreviewProperties { .. } | Self::RevertPreview { .. } => matches!(reply, Reply::Property { .. }),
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

/// Why a list is not an [`OutputSet`].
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
