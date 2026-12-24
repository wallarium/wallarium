//! Typed `result` of a request.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Inspect, OutputInfo, ProjectKind, Status};

/// The `result` member of a server frame; `type` names the variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Reply {
    /// Status snapshot (`status`, `pause`, `resume`, `desktop-policy`).
    Status(Status),
    /// Desktop outputs (`list-outputs`).
    Outputs {
        /// Outputs in compositor order.
        outputs: Vec<OutputInfo>,
    },
    /// Project analysis (`inspect`).
    Inspect(Inspect),
    /// Intent saved durably after `accept`. Not readiness and not display.
    Accepted {
        /// Revision of the saved intent.
        revision: u64,
        /// Status right after the commit.
        status: Status,
    },
    /// Settings accepted (`change`). `status` says what they ask for;
    /// whether they are in the file yet is its `config`.
    Changed {
        /// Revision of the change.
        revision: u64,
        /// Outputs whose picture or sound it touches, in name order: each ends
        /// in one `transaction` with a revision at least as high.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        outputs: Vec<String>,
        /// Accepted keys that do nothing for a wallpaper of their kind.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        without_effect: Vec<WithoutEffect>,
        /// Status right after the commit.
        status: Status,
    },
    /// Values shown or taken back (`preview-properties`, `revert-preview`).
    Property {
        /// How it was applied.
        outcome: PropertyOutcome,
        /// Revision of each value sent to the running wallpaper; its own
        /// result arrives as a `property-applied` event with that revision.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        revisions: BTreeMap<String, u64>,
    },
    /// The manager stopped its work and saved its intent; the process exits next.
    Quiesced {
        /// Whether saved state existed.
        state_present: bool,
        /// Revision before quiescence.
        from_revision: u64,
        /// Revision after quiescence (`from_revision + 1` when state existed, else 0).
        revision: u64,
    },
}

/// An accepted key that does nothing for the wallpaper it is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithoutEffect {
    /// Its full name in the file (`wallpaper.aurora.speed`).
    pub key: String,
    /// Kind of the wallpaper.
    pub kind: ProjectKind,
}

/// How a property change took effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PropertyOutcome {
    /// Applied live, without restarting the wallpaper.
    Applied,
    /// Preview only: merged into a newer preview of the same target before it
    /// ran; the newer request's reply tells the outcome.
    Superseded,
}
