//! Human error texts: which message a failed request shows.
//!
//! The manager answers a refusal with a closed [`ErrorCode`] (plus a
//! [`RejectionCode`] for property values) and an English `message` meant for
//! logs. The window shows a "what happened" and "what to do" in the interface
//! language, chosen by code, and keeps the raw message under "Details". The strings live in the
//! Slint UI (`ErrorText` in `ui/errors.slint`, translated with `@tr`); this module
//! only picks the [`ErrorKey`], so every code is covered by an exhaustive
//! `match` and a new protocol code fails the build until it gets a text.

use wlr_control::protocol::{ErrorCode, RejectionCode};
use wlr_host_env::{InstallError, RecordError};

use crate::{
    assign::AssignError,
    link::{Failure, FailureKind},
};

/// Which "what happened / what to do" pair a toast shows.
///
/// The discriminant is the index the UI receives (`ToastData.error`); values
/// are stable only within one build, the UI and this enum ship together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(i32)]
pub enum ErrorKey {
    /// No error text: the toast is not an error.
    None = 0,
    /// An error the window has no specific text for.
    Other,
    // Manager error codes.
    /// [`ErrorCode::Busy`].
    Busy,
    /// [`ErrorCode::Terminating`].
    Terminating,
    /// [`ErrorCode::UnsupportedProtocol`].
    UnsupportedProtocol,
    /// [`ErrorCode::InvalidRequest`].
    InvalidRequest,
    /// [`ErrorCode::NotSupported`].
    NotSupported,
    /// [`ErrorCode::UnknownOutput`].
    UnknownOutput,
    /// [`ErrorCode::NoDisplay`].
    NoDisplay,
    /// [`ErrorCode::DurabilityUncertain`].
    DurabilityUncertain,
    /// [`ErrorCode::PendingTransaction`].
    PendingTransaction,
    /// [`ErrorCode::RecoveryRequired`].
    RecoveryRequired,
    /// [`ErrorCode::PreflightFailed`].
    PreflightFailed,
    /// [`ErrorCode::PropertyRejected`] without a known rejection.
    PropertyRejected,
    /// [`ErrorCode::NotAccepted`].
    NotAccepted,
    /// [`ErrorCode::DeadlineExceeded`].
    DeadlineExceeded,
    /// [`ErrorCode::Internal`].
    Internal,
    // Property rejections (`error.rejection`).
    /// [`RejectionCode::UnknownProperty`].
    UnknownProperty,
    /// [`RejectionCode::TypeMismatch`].
    TypeMismatch,
    /// [`RejectionCode::OutOfRange`].
    OutOfRange,
    /// [`RejectionCode::NoSuchOption`].
    NoSuchOption,
    /// [`RejectionCode::UnknownPreset`].
    UnknownPreset,
    /// [`RejectionCode::NotSupported`].
    PropertyNotLive,
    // Failures without a manager code.
    /// No manager socket, connection refused, or a timeout while offline.
    ManagerUnavailable,
    /// The result after `accept` was lost.
    ResultLost,
    // Requests the window could not build.
    /// No monitor selected.
    NoOutputs,
    /// The monitor has no wallpaper to change.
    NoAssignment,
    // Problems in the status (`recovery`, `last_failure`), picked by their
    // code in [`crate::problem::key`].
    /// `script-worker-missing`: the wallpaper runs scripts and the engine has
    /// no script worker to start it with.
    ScriptWorkerMissing,
    /// `restart-blocked`: the process failed before its first frame, a
    /// restart would repeat it.
    StartBlocked,
    /// `restart-exhausted`: automatic restart gave up after repeated failures.
    RestartExhausted,
    /// `cleanup-unconfirmed`: the end of a display process is unconfirmed.
    CleanupUnconfirmed,
    /// A monitor needs recovery and no problem code is available.
    NeedsRecovery,
    /// A display failed and no problem code is available.
    DisplayFailed,
    // Installation file errors (`wlr_host_env::InstallError`), picked by
    // [`install_key`]; the service is unavailable with this text.
    /// The installation file is a symbolic link (even a dangling one), a
    /// directory, a FIFO or a device.
    InstallNotRegular,
    /// The installation file is larger than the reader accepts.
    InstallTooLarge,
    /// The installation file could not be opened or read.
    InstallUnreadable,
    /// Another schema version.
    InstallVersion,
    /// Not a JSON object, or a field unknown, repeated, missing or mistyped.
    InstallMalformed,
    /// A field of the right type breaks its rule.
    InstallInvalidField,
    /// This operating system has no installation file yet.
    InstallUnsupported,
    /// A key schema 2 does not have: the installer and the app are from
    /// different builds.
    InstallUnknownField,
    /// [`ErrorCode::Conflict`].
    Conflict,
    /// [`ErrorCode::OutputConnected`]: «Forget» of a monitor that is connected.
    OutputConnected,
    // More problem codes of the status ([`crate::problem::key`]).
    /// `process-exited`.
    ProcessExited,
    /// `launch-failed`.
    LaunchFailed,
    /// `activation-failed`.
    ActivationFailed,
    /// `activation-timeout`.
    ActivationTimeout,
    /// `observation-failed`.
    ObservationFailed,
    /// `previous-manager-unconfirmed`.
    PreviousManagerUnconfirmed,
    /// `audio-disabled-after-failures` (a warning: the picture keeps running).
    AudioDisabled,
    /// `audio-failed`.
    AudioFailed,
    /// `restore-failed`.
    RestoreFailed,
    /// `desktop-policy-failed`.
    DesktopPolicyFailed,
    /// `shutdown-incomplete`.
    ShutdownIncomplete,
    /// `internal-error` (a fault of the manager loop, not a refused request).
    InternalProblem,
    /// A command timed out while the picker was online.
    CommandTimedOut,
    /// `resource-exhausted`.
    ResourceExhausted,
    /// [`ErrorCode::DesktopUnsupported`].
    DesktopUnsupported,
    /// A Web wallpaper without the browser package: the manager says only that the
    /// wallpaper failed, its `installation` status says why.
    BrowserPackageMissing,
    /// `gpu-lost`.
    GpuLost,
    /// `gpu-out-of-memory`.
    GpuOutOfMemory,
    /// [`ErrorCode::ChangeRefused`].
    ChangeRefused,
    /// [`ErrorCode::ConfigInvalid`].
    ConfigInvalid,
    /// [`ErrorCode::ConfigReadOnly`].
    ConfigReadOnly,
    /// The service did not find the wallpaper the settings name.
    WallpaperNotFound,
    /// `desktop-ended`.
    DesktopEnded,
}

impl ErrorKey {
    /// Every key, in discriminant order (checked by a test against the UI table).
    /// A new variant goes last, here as well.
    pub const ALL: [Self; 66] = [
        Self::None,
        Self::Other,
        Self::Busy,
        Self::Terminating,
        Self::UnsupportedProtocol,
        Self::InvalidRequest,
        Self::NotSupported,
        Self::UnknownOutput,
        Self::NoDisplay,
        Self::DurabilityUncertain,
        Self::PendingTransaction,
        Self::RecoveryRequired,
        Self::PreflightFailed,
        Self::PropertyRejected,
        Self::NotAccepted,
        Self::DeadlineExceeded,
        Self::Internal,
        Self::UnknownProperty,
        Self::TypeMismatch,
        Self::OutOfRange,
        Self::NoSuchOption,
        Self::UnknownPreset,
        Self::PropertyNotLive,
        Self::ManagerUnavailable,
        Self::ResultLost,
        Self::NoOutputs,
        Self::NoAssignment,
        Self::ScriptWorkerMissing,
        Self::StartBlocked,
        Self::RestartExhausted,
        Self::CleanupUnconfirmed,
        Self::NeedsRecovery,
        Self::DisplayFailed,
        Self::InstallNotRegular,
        Self::InstallTooLarge,
        Self::InstallUnreadable,
        Self::InstallVersion,
        Self::InstallMalformed,
        Self::InstallInvalidField,
        Self::InstallUnsupported,
        Self::InstallUnknownField,
        Self::Conflict,
        Self::OutputConnected,
        Self::ProcessExited,
        Self::LaunchFailed,
        Self::ActivationFailed,
        Self::ActivationTimeout,
        Self::ObservationFailed,
        Self::PreviousManagerUnconfirmed,
        Self::AudioDisabled,
        Self::AudioFailed,
        Self::RestoreFailed,
        Self::DesktopPolicyFailed,
        Self::ShutdownIncomplete,
        Self::InternalProblem,
        Self::CommandTimedOut,
        Self::ResourceExhausted,
        Self::DesktopUnsupported,
        Self::BrowserPackageMissing,
        Self::GpuLost,
        Self::GpuOutOfMemory,
        Self::ChangeRefused,
        Self::ConfigInvalid,
        Self::ConfigReadOnly,
        Self::WallpaperNotFound,
        Self::DesktopEnded,
    ];

    /// The index the UI table is keyed by.
    pub fn index(self) -> i32 {
        self as i32
    }

    /// The key for a failure of a wallpaper that lacks the browser package: the texts of a
    /// failed check or restore blame the project.
    #[must_use]
    pub fn without_browser_package(self) -> Self {
        match self {
            Self::PreflightFailed | Self::RestoreFailed => Self::BrowserPackageMissing,
            other => other,
        }
    }
}

/// The text for a manager error code.
pub fn code_key(code: ErrorCode) -> ErrorKey {
    match code {
        ErrorCode::Busy => ErrorKey::Busy,
        ErrorCode::Terminating => ErrorKey::Terminating,
        ErrorCode::UnsupportedProtocol => ErrorKey::UnsupportedProtocol,
        ErrorCode::InvalidRequest => ErrorKey::InvalidRequest,
        ErrorCode::NotSupported => ErrorKey::NotSupported,
        ErrorCode::UnknownOutput => ErrorKey::UnknownOutput,
        ErrorCode::NoDisplay => ErrorKey::NoDisplay,
        ErrorCode::DurabilityUncertain => ErrorKey::DurabilityUncertain,
        ErrorCode::PendingTransaction => ErrorKey::PendingTransaction,
        ErrorCode::RecoveryRequired => ErrorKey::RecoveryRequired,
        ErrorCode::PreflightFailed => ErrorKey::PreflightFailed,
        ErrorCode::ChangeRefused => ErrorKey::ChangeRefused,
        ErrorCode::ConfigInvalid => ErrorKey::ConfigInvalid,
        ErrorCode::ConfigReadOnly => ErrorKey::ConfigReadOnly,
        ErrorCode::PropertyRejected => ErrorKey::PropertyRejected,
        ErrorCode::NotAccepted => ErrorKey::NotAccepted,
        ErrorCode::DeadlineExceeded => ErrorKey::DeadlineExceeded,
        ErrorCode::Internal => ErrorKey::Internal,
        ErrorCode::Conflict => ErrorKey::Conflict,
        ErrorCode::OutputConnected => ErrorKey::OutputConnected,
        ErrorCode::DesktopUnsupported => ErrorKey::DesktopUnsupported,
    }
}

/// The text for a property rejection.
pub fn rejection_key(rejection: RejectionCode) -> ErrorKey {
    match rejection {
        RejectionCode::UnknownProperty => ErrorKey::UnknownProperty,
        RejectionCode::TypeMismatch => ErrorKey::TypeMismatch,
        RejectionCode::OutOfRange => ErrorKey::OutOfRange,
        RejectionCode::NoSuchOption => ErrorKey::NoSuchOption,
        RejectionCode::UnknownPreset => ErrorKey::UnknownPreset,
        RejectionCode::NotSupported => ErrorKey::PropertyNotLive,
    }
}

/// The text for a failed request: the rejection when the manager gave one,
/// else its error code, else the kind of client failure. The message is never
/// matched (decision `gui/problem-codes-and-typed-properties`).
pub fn failure_key(failure: &Failure) -> ErrorKey {
    if let Some(rejection) = failure.rejection {
        return rejection_key(rejection);
    }
    if let [refused] = &failure.refused[..] {
        match refused.code.as_str() {
            "unknown-property" => return ErrorKey::UnknownProperty,
            "wrong-property-value" => return ErrorKey::TypeMismatch,
            _ => {}
        }
    }
    if let Some(code) = failure.code {
        return code_key(code);
    }
    match failure.kind {
        FailureKind::NotRunning
        | FailureKind::NoAddress
        | FailureKind::Unavailable
        | FailureKind::TimedOut => ErrorKey::ManagerUnavailable,
        FailureKind::Lost => ErrorKey::ResultLost,
        FailureKind::Pending { .. } => ErrorKey::None,
        FailureKind::Refused | FailureKind::Failed | FailureKind::Other => ErrorKey::Other,
    }
}

/// The text for a request the window could not build.
pub fn assign_key(error: &AssignError) -> ErrorKey {
    match error {
        AssignError::NoOutputs => ErrorKey::NoOutputs,
        AssignError::NoAssignment(_) => ErrorKey::NoAssignment,
    }
}

/// The text for an installation file error (decision `gui/install-errors-human-text`):
/// one per kind, since what to do differs. No file at all is not a breakage —
/// [`ErrorKey::None`], its own message says where the file was looked for.
pub fn install_key(error: &InstallError) -> ErrorKey {
    match error {
        InstallError::NotFound { .. } => ErrorKey::None,
        InstallError::NotRegular { .. } => ErrorKey::InstallNotRegular,
        InstallError::TooLarge { .. } => ErrorKey::InstallTooLarge,
        InstallError::Io { .. } => ErrorKey::InstallUnreadable,
        InstallError::Record { source, .. } => match source {
            RecordError::UnsupportedVersion { .. } => ErrorKey::InstallVersion,
            RecordError::Malformed(_) => ErrorKey::InstallMalformed,
            RecordError::UnknownField { .. } => ErrorKey::InstallUnknownField,
            RecordError::InvalidField { .. } => ErrorKey::InstallInvalidField,
        },
        InstallError::Unsupported => ErrorKey::InstallUnsupported,
    }
}

/// The field an installation file error names, for the human text: taken from
/// the error's own data, never parsed from its message.
pub fn install_field(error: &InstallError) -> Option<&str> {
    match error {
        InstallError::Record {
            source: RecordError::UnknownField { field },
            ..
        } => Some(field),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// Every protocol error code.
    fn all_codes() -> Vec<ErrorCode> {
        vec![
            ErrorCode::Busy,
            ErrorCode::Terminating,
            ErrorCode::UnsupportedProtocol,
            ErrorCode::InvalidRequest,
            ErrorCode::NotSupported,
            ErrorCode::UnknownOutput,
            ErrorCode::NoDisplay,
            ErrorCode::DurabilityUncertain,
            ErrorCode::PendingTransaction,
            ErrorCode::RecoveryRequired,
            ErrorCode::PreflightFailed,
            ErrorCode::ChangeRefused,
            ErrorCode::ConfigInvalid,
            ErrorCode::ConfigReadOnly,
            ErrorCode::PropertyRejected,
            ErrorCode::NotAccepted,
            ErrorCode::DeadlineExceeded,
            ErrorCode::Internal,
            ErrorCode::Conflict,
            ErrorCode::OutputConnected,
            ErrorCode::DesktopUnsupported,
        ]
    }

    fn all_rejections() -> Vec<RejectionCode> {
        let rejections = vec![
            RejectionCode::UnknownProperty,
            RejectionCode::TypeMismatch,
            RejectionCode::OutOfRange,
            RejectionCode::NoSuchOption,
            RejectionCode::UnknownPreset,
            RejectionCode::NotSupported,
        ];
        for rejection in &rejections {
            match rejection {
                RejectionCode::UnknownProperty
                | RejectionCode::TypeMismatch
                | RejectionCode::OutOfRange
                | RejectionCode::NoSuchOption
                | RejectionCode::UnknownPreset
                | RejectionCode::NotSupported => {}
            }
        }
        rejections
    }

    /// The msgid of each index in the UI function `name` of `global ErrorText`.
    fn ui_texts(name: &str) -> BTreeMap<i32, String> {
        let ui = include_str!("../ui/errors.slint");
        let start = ui
            .find(&format!("function {name}("))
            .unwrap_or_else(|| panic!("ErrorText.{name} missing in errors.slint"));
        let body = &ui[start..];
        let body = &body[..body.find("\n    }").expect("function end")];
        body.lines()
            .filter_map(|line| {
                let index = line
                    .split("key == ")
                    .nth(1)?
                    .split(' ')
                    .next()?
                    .parse()
                    .ok()?;
                let text = line.split("@tr(\"").nth(1)?.split('"').next()?;
                Some((index, text.to_owned()))
            })
            .collect()
    }

    /// Indices with an entry in the UI function `name` of `global ErrorText`.
    fn ui_indices(name: &str) -> BTreeSet<i32> {
        ui_texts(name).into_keys().collect()
    }

    #[test]
    fn every_error_code_and_rejection_has_its_own_text() {
        let mut seen = BTreeSet::new();
        for code in all_codes() {
            let key = code_key(code);
            assert_ne!(key, ErrorKey::Other, "{code} has no specific text");
            assert!(seen.insert(key), "{code} shares a text with another code");
        }
        for rejection in all_rejections() {
            let key = rejection_key(rejection);
            assert_ne!(key, ErrorKey::Other);
            assert!(seen.insert(key), "{rejection:?} shares a text");
        }
    }

    /// «Forget» of a connected monitor reads as that, not as an app bug.
    #[test]
    fn output_connected_reads_as_a_connected_monitor() {
        assert_eq!(
            code_key(ErrorCode::OutputConnected),
            ErrorKey::OutputConnected
        );
        let english = "The monitor is connected — only a disconnected monitor can be forgotten.";
        assert_eq!(
            ui_texts("what")[&ErrorKey::OutputConnected.index()],
            english
        );
        let russian = crate::i18n::translate_in(crate::i18n::Language::Russian, english);
        assert_eq!(
            russian,
            "Монитор подключён — забыть можно только отключённый; уберите обои."
        );
    }

    #[test]
    fn every_key_has_a_what_and_a_todo_in_the_ui() {
        let what = ui_indices("what");
        let todo = ui_indices("todo");
        assert_eq!(
            ErrorKey::DesktopEnded.index() + 1,
            ErrorKey::ALL.len() as i32,
            "ALL ends with the last variant"
        );
        for (index, key) in ErrorKey::ALL.iter().enumerate() {
            assert_eq!(key.index(), index as i32, "{key:?} out of order in ALL");
            if *key == ErrorKey::None {
                continue;
            }
            assert!(what.contains(&key.index()), "no ErrorText.what for {key:?}");
            assert!(todo.contains(&key.index()), "no ErrorText.todo for {key:?}");
        }
    }

    #[test]
    fn every_key_reads_in_english_and_in_russian() {
        use crate::i18n::{Language, translate_in};
        for name in ["what", "todo"] {
            let texts = ui_texts(name);
            for key in ErrorKey::ALL.iter().filter(|key| **key != ErrorKey::None) {
                let english = texts
                    .get(&key.index())
                    .unwrap_or_else(|| panic!("no ErrorText.{name} for {key:?}"));
                let russian = translate_in(Language::Russian, english);
                assert!(!english.trim().is_empty(), "empty {name} for {key:?}");
                assert!(
                    russian != english && !russian.trim().is_empty(),
                    "no Russian {name} for {key:?}: {english:?}"
                );
            }
        }
    }

    #[test]
    fn every_install_error_has_its_own_text_but_no_file() {
        use std::path::PathBuf;
        let path = PathBuf::from("/x/install.json");
        let record = |source| InstallError::Record {
            path: path.clone(),
            source,
        };
        let errors = [
            InstallError::NotRegular {
                path: path.clone(),
                kind: "symbolic link",
            },
            InstallError::TooLarge { path: path.clone() },
            InstallError::Io {
                path: path.clone(),
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            },
            record(RecordError::UnsupportedVersion { found: None }),
            record(RecordError::Malformed("duplicate field `version`".into())),
            record(RecordError::UnknownField {
                field: "workers.extra".into(),
            }),
            record(RecordError::InvalidField {
                field: "service_unit",
                reason: "bad".into(),
            }),
            InstallError::Unsupported,
        ];
        let mut seen = BTreeSet::new();
        for error in &errors {
            let key = install_key(error);
            assert!(!matches!(key, ErrorKey::None | ErrorKey::Other), "{error}");
            assert!(seen.insert(key), "{error} shares a text");
        }
        assert_eq!(
            install_key(&InstallError::NotFound {
                searched: vec![path]
            }),
            ErrorKey::None
        );
    }

    #[test]
    fn failures_pick_rejection_then_code_then_kind() {
        let failure = |kind, code, rejection| Failure {
            kind,
            code,
            rejection,
            message: "raw".into(),
            refused: Vec::new(),
        };
        assert_eq!(
            failure_key(&failure(
                FailureKind::Refused,
                Some(ErrorCode::PropertyRejected),
                Some(RejectionCode::OutOfRange)
            )),
            ErrorKey::OutOfRange
        );
        assert_eq!(
            failure_key(&failure(FailureKind::Refused, Some(ErrorCode::Busy), None)),
            ErrorKey::Busy
        );
        assert_eq!(
            failure_key(&failure(FailureKind::Unavailable, None, None)),
            ErrorKey::ManagerUnavailable
        );
        assert_eq!(
            failure_key(&failure(FailureKind::Lost, None, None)),
            ErrorKey::ResultLost
        );
        assert_eq!(
            failure_key(&failure(FailureKind::Other, None, None)),
            ErrorKey::Other
        );
        assert_eq!(assign_key(&AssignError::NoOutputs), ErrorKey::NoOutputs);
    }

    #[test]
    fn a_refusal_is_explained_by_its_code_not_its_message() {
        let failure = Failure {
            kind: FailureKind::Refused,
            code: Some(ErrorCode::RecoveryRequired),
            rejection: None,
            message: "SceneScript scenes require an explicit --script-worker".into(),
            refused: Vec::new(),
        };
        assert_eq!(failure_key(&failure), ErrorKey::RecoveryRequired);
    }

    /// The unsupported OS hint names the supported service managers
    /// (decision `gui/service-texts-neutral`).
    #[test]
    fn the_unsupported_os_hint_names_every_supported_service_manager() {
        let todo = ui_texts("todo");
        let hint = &todo[&ErrorKey::InstallUnsupported.index()];
        for word in ["systemd", "Linux", "launchd", "macOS"] {
            assert!(hint.contains(word), "{word}: {hint}");
        }
        assert!(!hint.contains("only with systemd"), "{hint}");
    }
}
