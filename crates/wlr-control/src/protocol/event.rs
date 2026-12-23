//! Subscription events.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{LiveOutcome, OutputInfo, PropertyValue, RejectedCode, Status, Target};

/// The `event` member of a server frame on a subscription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Event {
    /// Full snapshot: first after `subscribe` and right after `lagged`.
    Snapshot {
        /// Strictly increasing within one manager lifetime.
        seq: u64,
        /// The snapshot.
        status: Status,
    },
    /// Status changed; intermediate states may be coalesced (last wins).
    StatusChanged {
        /// Strictly increasing within one manager lifetime.
        seq: u64,
        /// The new snapshot.
        status: Status,
    },
    /// Offer, commit or failure of a mutating command for an output. With
    /// capability `transaction-terminal` every accepted change that wants
    /// its outputs shown ends in exactly one `committed` or `failed` per
    /// output the command touched (decision
    /// `protocol/v2-without-groups`): outputs sharing one process each get
    /// their own event. A client waits for the first event of its output
    /// with `revision` ≥ the accepted revision.
    Transaction {
        /// The output this event ends the change of.
        output: String,
        /// Transaction phase.
        phase: TransactionPhase,
        /// The accepted revision of the change this event ends, or the
        /// revision of the saved rollback for a `failed` with rollback.
        revision: u64,
        /// Failure detail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// `failed` only: why. A rollback uses the same code as
        /// `last_rejected.code`. `superseded` and `recovery-required` are only
        /// used in this event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<RejectedCode>,
        /// `committed` only: how the change reached the screen.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        applied: Option<Applied>,
    },
    /// The set or parameters of desktop outputs changed (capability `output-events`).
    OutputsChanged {
        /// Current outputs.
        outputs: Vec<OutputInfo>,
    },
    /// The running wallpaper reported what it did with one sent value
    /// (preview, commit applied live, or revert).
    PropertyApplied {
        /// Output.
        target: Target,
        /// Revision from the `property` reply that sent the value.
        revision: u64,
        /// Property name.
        name: String,
        /// The sent value; absent when the manager no longer remembers it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<PropertyValue>,
        /// `true` for a preview (or revert) value that is not saved.
        preview: bool,
        /// What the wallpaper did.
        outcome: LiveOutcome,
    },
    /// A wallpaper is on an output and has settled, with a picture of it
    /// (decision `manager/pictures-in-the-subscription`). Only for a
    /// subscriber that asked for `pictures`. The current one of every output
    /// follows each `snapshot`; whether the output still shows it is in the
    /// status.
    WallpaperShown {
        /// The output.
        output: String,
        /// Project of the wallpaper.
        project: PathBuf,
        /// Preset applied over it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<PathBuf>,
        /// JPEG of the wallpaper as this output shows it. Another wallpaper
        /// has another path. The file stays while the output shows the
        /// wallpaper and for a few changes after.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picture: Option<PathBuf>,
        /// Why there is no picture (English, free text).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The subscriber fell behind and events were dropped; a snapshot follows.
    Lagged {},
    /// An event of a newer manager. [`crate::client::Subscription`] skips it.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// Phase of a transaction event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransactionPhase {
    /// The manager offered a commit.
    Offered,
    /// The intent was committed.
    Committed,
    /// The transaction failed; previous state kept.
    Failed,
}

/// How a committed change reached the screen (`transaction.applied`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Applied {
    /// A new display process showed its first frame.
    FirstFrame,
    /// The running display process took the change (or nothing had to
    /// change): no restart.
    Live,
}
