//! Closed error codes and the `error` body of a reply.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{Assignment, RefusedKey, RejectionCode, WallpaperAudio, envelope::ProtocolRange};

/// Longest `message` the manager sends, in bytes.
pub const MAX_ERROR_MESSAGE_BYTES: usize = 2048;

/// Why the manager refused or failed a request.
/// New codes appear only in replies to commands of a new capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCode {
    /// Queue full, waited too long, out-of-queue pool or subscriber limit exhausted.
    /// The request was not executed and may be sent again.
    Busy,
    /// The manager is shutting down; mutations are refused.
    Terminating,
    /// The protocol version is not supported; `supported` gives the range.
    UnsupportedProtocol,
    /// Malformed frame or JSON, unknown field or type, violated limit.
    InvalidRequest,
    /// Command without the capability, or not allowed for this target.
    NotSupported,
    /// No such output or assignment.
    UnknownOutput,
    /// The window system is unavailable (`list-outputs`).
    NoDisplay,
    /// Store durability is unconfirmed; mutations are refused.
    DurabilityUncertain,
    /// The output has an unfinished transaction; stop it first.
    PendingTransaction,
    /// The output or the manager requires explicit recovery.
    RecoveryRequired,
    /// The project did not pass preflight.
    PreflightFailed,
    /// Keys of a `change` do not fit; `refused` names each. Nothing changed.
    ChangeRefused,
    /// The settings file has a mistake (`status.config`): the service changes
    /// nothing in it until the person corrects it.
    ConfigInvalid,
    /// The settings file is not for the service to change.
    ConfigReadOnly,
    /// A property value, property or preset did not pass validation.
    PropertyRejected,
    /// The offer was not accepted (wrong token, silence, disconnect).
    NotAccepted,
    /// An internal operation missed its deadline.
    DeadlineExceeded,
    /// A manager defect.
    Internal,
    /// The target's current assignment is not the request's
    /// `expected_assignment`: it changed since the client read it. Nothing
    /// changed; `assignment` carries the current one. Only for capability
    /// `assignment-precondition`.
    Conflict,
    /// `forget-output` named a monitor that is connected now: only a
    /// disconnected one can be forgotten. Nothing changed for any output of
    /// the set; the message names the connected one.
    OutputConnected,
    /// This desktop cannot show a background now (GNOME without the engine's
    /// extension or older than 49). Nothing changed; the message says what is
    /// missing.
    DesktopUnsupported,
}

impl ErrorCode {
    /// Whether a request refused with this code was never executed and may be resent.
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Busy)
    }

    /// The wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Terminating => "terminating",
            Self::UnsupportedProtocol => "unsupported-protocol",
            Self::InvalidRequest => "invalid-request",
            Self::NotSupported => "not-supported",
            Self::UnknownOutput => "unknown-output",
            Self::NoDisplay => "no-display",
            Self::DurabilityUncertain => "durability-uncertain",
            Self::PendingTransaction => "pending-transaction",
            Self::RecoveryRequired => "recovery-required",
            Self::PreflightFailed => "preflight-failed",
            Self::ChangeRefused => "change-refused",
            Self::ConfigInvalid => "config-invalid",
            Self::ConfigReadOnly => "config-read-only",
            Self::PropertyRejected => "property-rejected",
            Self::NotAccepted => "not-accepted",
            Self::DeadlineExceeded => "deadline-exceeded",
            Self::Internal => "internal",
            Self::Conflict => "conflict",
            Self::OutputConnected => "output-connected",
            Self::DesktopUnsupported => "desktop-unsupported",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The `error` member of a server frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Machine-readable reason.
    pub code: ErrorCode,
    /// What is wrong, where, and what to do; at most [`MAX_ERROR_MESSAGE_BYTES`].
    pub message: String,
    /// Hint: `true` when the request was not executed and may be repeated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
    /// Supported protocol range; only with [`ErrorCode::UnsupportedProtocol`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported: Option<ProtocolRange>,
    /// Which check failed; only with [`ErrorCode::PropertyRejected`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<RejectionCode>,
    /// The keys that do not fit; only with [`ErrorCode::ChangeRefused`].
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub refused: Box<[RefusedKey]>,
    /// The target's current assignment; only with [`ErrorCode::Conflict`],
    /// absent there when the target has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<Box<Assignment>>,
    /// The wallpaper's current saved audio; only with [`ErrorCode::Conflict`]
    /// of `set-wallpaper-audio`, `{}` when the wallpaper has no record
    /// (decision `audio/sound-belongs-to-wallpaper`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<Box<WallpaperAudio>>,
}

impl ErrorBody {
    /// An error with `message` truncated to [`MAX_ERROR_MESSAGE_BYTES`] on a char boundary.
    ///
    /// `retry` is set to `Some(true)` for retryable codes.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > MAX_ERROR_MESSAGE_BYTES {
            let mut end = MAX_ERROR_MESSAGE_BYTES;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        Self {
            code,
            message,
            retry: code.is_retryable().then_some(true),
            supported: None,
            rejection: None,
            refused: Box::default(),
            assignment: None,
            audio: None,
        }
    }
}

impl fmt::Display for ErrorBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
