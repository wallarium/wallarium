//! Capability strings announced by the manager in its `hello`.

use std::{fmt, str::FromStr};

/// An optional protocol feature the manager implements.
///
/// The manager announces only what it executes; a command whose capability is
/// missing is refused with `not-supported`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Capability {
    /// `status` is served out of the command queue from the published snapshot.
    Status,
    /// `subscribe` event streams.
    Subscribe,
    /// `list-outputs`.
    ListOutputs,
    /// `outputs-changed` events in subscriptions.
    OutputEvents,
    /// `inspect`.
    Inspect,
    /// `set-assignment`.
    SetAssignment,
    /// `set-wallpaper-audio`, including its audio precondition.
    WallpaperAudio,
    /// `change`.
    Change,
    /// `remove-assignment`.
    RemoveAssignment,
    /// `set-property` and `revert-preview`.
    SetProperty,
    /// `select-preset`.
    SelectPreset,
    /// `reset-properties`.
    ResetProperties,
    /// `playback_rate` in assignments.
    PlaybackRate,
    /// `set-settings` (machine-wide manager settings).
    Settings,
    /// `fit` and `position` in assignments are rendered.
    Fit,
    /// `expected_assignment` in `set-assignment`, refused with `conflict`
    /// when the output's assignment changed.
    AssignmentPrecondition,
    /// Every accepted change ends in one terminal `transaction` event;
    /// `failed` carries `code`, `committed` carries `applied`.
    TransactionTerminal,
    /// `pictures` in `subscribe`: `wallpaper-shown` events.
    Pictures,
}

closed_code_enum!(Capability {
    Status => "status",
    Subscribe => "subscribe",
    ListOutputs => "list-outputs",
    OutputEvents => "output-events",
    Inspect => "inspect",
    SetAssignment => "set-assignment",
    WallpaperAudio => "wallpaper-audio",
    Change => "change",
    RemoveAssignment => "remove-assignment",
    SetProperty => "set-property",
    SelectPreset => "select-preset",
    ResetProperties => "reset-properties",
    PlaybackRate => "playback-rate",
    Settings => "settings",
    Fit => "fit",
    AssignmentPrecondition => "assignment-precondition",
    TransactionTerminal => "transaction-terminal",
    Pictures => "pictures",
});

impl Capability {
    /// The wire spelling.
    pub fn as_str(&self) -> &str {
        self.code()
    }
}

/// A string outside this release's set of capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown capability")]
pub struct CapabilityParseError;

impl FromStr for Capability {
    type Err = CapabilityParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::from_code(value).ok_or(CapabilityParseError)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
