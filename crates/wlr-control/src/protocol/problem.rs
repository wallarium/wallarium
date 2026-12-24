//! Problems the status reports: a stable code and a diagnostic
//! (decision `protocol/status-error-codes`).

use serde::{Deserialize, Serialize};

/// Longest `message` the manager writes, in bytes.
pub const MAX_PROBLEM_MESSAGE_BYTES: usize = 4096;

/// A problem the status reports (`last_error`, `outputs[].last_failure`,
/// `outputs[].recovery`, `process.restart.reason`): a stable code a client
/// shows in its own words, and a diagnostic for a log.
///
/// A client chooses its text by `code`. The manager supplies `message`
/// as an English diagnostic of up to [`MAX_PROBLEM_MESSAGE_BYTES`] bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Problem {
    /// Stable cause.
    pub code: ProblemCode,
    /// Diagnostic for a log or "Details"; absent when the code says all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Problem {
    /// A problem with a diagnostic.
    pub fn new(code: ProblemCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: Some(message.into()),
        }
    }

    /// A problem whose code says all.
    pub fn bare(code: ProblemCode) -> Self {
        Self {
            code,
            message: None,
        }
    }
}

/// Stable cause of a [`Problem`]: one vocabulary for every problem field of
/// the status.
///
/// Which field carries which codes: `recovery` — the causes that need
/// `recover` (stage `recovery-required`); `last_failure` — any output cause,
/// kept after recovery until the next success, and the warning
/// `audio-disabled-after-failures`; `process.restart.reason` — the cause of
/// the last failure of a Shared process; `last_error` — the manager-wide
/// codes (`restore-failed`, `launch-failed`, `desktop-policy-failed`,
/// `shutdown-incomplete`, `internal-error`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProblemCode {
    /// The display process ended unexpectedly (crash, killed, exit with an
    /// error) after it showed its wallpaper.
    ProcessExited,
    /// The display process stopped because its browser scope reached its memory limit.
    ResourceExhausted,
    /// The graphics device was lost twice while this wallpaper showed, so it is
    /// stopped until the user starts it. The first loss is `process-exited`:
    /// the wallpaper starts once more. Not a verdict on the wallpaper: a reset
    /// takes the device from every process that uses it.
    GpuLost,
    /// Video memory ran out and the display process could not go on. An
    /// ordinary failure: the usual restarts and their limit apply.
    GpuOutOfMemory,
    /// The display process could not be started (helper missing or refused,
    /// process scope not created, spawn failed).
    LaunchFailed,
    /// The new wallpaper failed before its first frame.
    ActivationFailed,
    /// The new wallpaper did not get ready in time.
    ActivationTimeout,
    /// The wallpaper runs SceneScript, but the manager has no trusted script
    /// worker to start it with. The most specific cause: it replaces
    /// `activation-failed` or `restart-blocked` when this is why.
    ScriptWorkerMissing,
    /// The manager lost the control channel of a running display process
    /// and cannot tell what it does.
    ObservationFailed,
    /// The end of a display process (its exit, scope or surfaces) is not
    /// confirmed; nothing new starts on the output before `recover`.
    CleanupUnconfirmed,
    /// Cleanup of the previous manager is unconfirmed: its processes may
    /// still run (`previous_owner_unconfirmed` is set as well).
    PreviousManagerUnconfirmed,
    /// The desktop ended several times soon after wallpapers were started: none
    /// starts without `start`, `recover` or a choice of a wallpaper.
    DesktopEnded,
    /// Automatic restart of the failed process stopped at its limit
    /// (`process.restart.state: exhausted`).
    RestartExhausted,
    /// The process failed before its first frame, so a restart would repeat
    /// it (`process.restart.state: blocked`, or a separate output whose
    /// automatic restart is blocked): fix the cause, then `recover`.
    RestartBlocked,
    /// Sound failed too often; the picture keeps running without sound until
    /// apply, start, recover, another wallpaper or a volume change. A
    /// warning: the stage stays as it is.
    AudioDisabledAfterFailures,
    /// Sound failed and its display process could not go on without it.
    AudioFailed,
    /// Restoring the saved intent at start-up failed; the manager runs and
    /// answers. On an output: its saved wallpaper cannot be shown now (its
    /// directory is gone); the assignment is kept, the other outputs start.
    RestoreFailed,
    /// Applying the desktop policy failed.
    DesktopPolicyFailed,
    /// Shutdown could not confirm that every process ended.
    ShutdownIncomplete,
    /// An internal fault of the manager loop (a store write, a worker poll);
    /// unrelated outputs keep running.
    InternalError,
}

closed_code_enum!(ProblemCode {
    ProcessExited => "process-exited",
    ResourceExhausted => "resource-exhausted",
    GpuLost => "gpu-lost",
    GpuOutOfMemory => "gpu-out-of-memory",
    LaunchFailed => "launch-failed",
    ActivationFailed => "activation-failed",
    ActivationTimeout => "activation-timeout",
    ScriptWorkerMissing => "script-worker-missing",
    ObservationFailed => "observation-failed",
    CleanupUnconfirmed => "cleanup-unconfirmed",
    PreviousManagerUnconfirmed => "previous-manager-unconfirmed",
    DesktopEnded => "desktop-ended",
    RestartExhausted => "restart-exhausted",
    RestartBlocked => "restart-blocked",
    AudioDisabledAfterFailures => "audio-disabled-after-failures",
    AudioFailed => "audio-failed",
    RestoreFailed => "restore-failed",
    DesktopPolicyFailed => "desktop-policy-failed",
    ShutdownIncomplete => "shutdown-incomplete",
    InternalError => "internal-error",
});

impl ProblemCode {
    /// Every known code, in declaration order.
    pub const KNOWN: [Self; 20] = [
        Self::ProcessExited,
        Self::ResourceExhausted,
        Self::GpuLost,
        Self::GpuOutOfMemory,
        Self::LaunchFailed,
        Self::ActivationFailed,
        Self::ActivationTimeout,
        Self::ScriptWorkerMissing,
        Self::ObservationFailed,
        Self::CleanupUnconfirmed,
        Self::PreviousManagerUnconfirmed,
        Self::DesktopEnded,
        Self::RestartExhausted,
        Self::RestartBlocked,
        Self::AudioDisabledAfterFailures,
        Self::AudioFailed,
        Self::RestoreFailed,
        Self::DesktopPolicyFailed,
        Self::ShutdownIncomplete,
        Self::InternalError,
    ];
}
