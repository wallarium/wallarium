//! Presentation of status problems shared by the window and the tray.
//!
//! See decision `gui/problem-codes-and-typed-properties` and
//! `docs/behavior/control.md`.

use wlr_control::protocol::{Problem, ProblemCode};

use crate::{errors::ErrorKey, tr};

/// Selects the text for a status problem code.
pub fn key(code: &ProblemCode) -> ErrorKey {
    match code {
        ProblemCode::ProcessExited => ErrorKey::ProcessExited,
        ProblemCode::ResourceExhausted => ErrorKey::ResourceExhausted,
        ProblemCode::GpuLost => ErrorKey::GpuLost,
        ProblemCode::GpuOutOfMemory => ErrorKey::GpuOutOfMemory,
        ProblemCode::LaunchFailed => ErrorKey::LaunchFailed,
        ProblemCode::ActivationFailed => ErrorKey::ActivationFailed,
        ProblemCode::ActivationTimeout => ErrorKey::ActivationTimeout,
        ProblemCode::ScriptWorkerMissing => ErrorKey::ScriptWorkerMissing,
        ProblemCode::ObservationFailed => ErrorKey::ObservationFailed,
        ProblemCode::CleanupUnconfirmed => ErrorKey::CleanupUnconfirmed,
        ProblemCode::PreviousManagerUnconfirmed => ErrorKey::PreviousManagerUnconfirmed,
        ProblemCode::DesktopEnded => ErrorKey::DesktopEnded,
        ProblemCode::RestartExhausted => ErrorKey::RestartExhausted,
        ProblemCode::RestartBlocked => ErrorKey::StartBlocked,
        ProblemCode::AudioDisabledAfterFailures => ErrorKey::AudioDisabled,
        ProblemCode::AudioFailed => ErrorKey::AudioFailed,
        ProblemCode::RestoreFailed => ErrorKey::RestoreFailed,
        ProblemCode::DesktopPolicyFailed => ErrorKey::DesktopPolicyFailed,
        ProblemCode::ShutdownIncomplete => ErrorKey::ShutdownIncomplete,
        ProblemCode::InternalError => ErrorKey::InternalProblem,
    }
}

/// Returns the localized status explanation shared with the window's error table.
pub fn what(key: ErrorKey) -> &'static str {
    match key {
        ErrorKey::ScriptWorkerMissing => {
            tr!("The wallpaper runs scripts, but the engine started it without the script worker.")
        }
        ErrorKey::StartBlocked => tr!(
            "The wallpaper failed before showing its first frame; a restart would fail the same way."
        ),
        ErrorKey::RestartExhausted => {
            tr!("The wallpaper or the desktop kept crashing, so automatic restart stopped.")
        }
        ErrorKey::CleanupUnconfirmed => {
            tr!(
                "The wallpaper service could not confirm that an earlier wallpaper process had ended."
            )
        }
        ErrorKey::NeedsRecovery => {
            tr!("The wallpaper stopped after a failure and waits for recovery.")
        }
        ErrorKey::DisplayFailed => tr!("The wallpaper failed to start or stopped with an error."),
        ErrorKey::ProcessExited => tr!("The wallpaper process ended unexpectedly."),
        ErrorKey::ResourceExhausted => {
            tr!("The wallpaper was stopped because its browser reached its memory limit.")
        }
        ErrorKey::GpuLost => tr!(
            "The graphics card was reset twice while this wallpaper was running. It is stopped so that it does not disturb the desktop. The cause may be another wallpaper, a game or the driver."
        ),
        ErrorKey::DesktopEnded => tr!(
            "The desktop ended several times in a row soon after wallpapers were started. They do not start by themselves now, so that you can log in. The cause may be something else, such as an update of the graphics driver."
        ),
        ErrorKey::GpuOutOfMemory => tr!("There was not enough video memory."),
        ErrorKey::LaunchFailed => tr!("The engine could not start the wallpaper process."),
        ErrorKey::ActivationFailed => {
            tr!("The new wallpaper failed before showing its first frame.")
        }
        ErrorKey::ActivationTimeout => tr!("The new wallpaper did not get ready in time."),
        ErrorKey::ObservationFailed => {
            tr!("The wallpaper service lost contact with the wallpaper process.")
        }
        ErrorKey::PreviousManagerUnconfirmed => {
            tr!(
                "Wallpapers from the previous run of the wallpaper service are still closing. Yours will start by themselves once they are gone."
            )
        }
        ErrorKey::AudioDisabled => tr!("Sound kept failing, so the wallpaper plays without sound."),
        ErrorKey::AudioFailed => tr!("Sound failed, and the wallpaper could not go on without it."),
        ErrorKey::RestoreFailed => {
            tr!("This monitor's saved wallpaper could not be opened; its folder may be gone.")
        }
        ErrorKey::DesktopPolicyFailed => {
            tr!("The wallpaper service could not apply the desktop settings.")
        }
        ErrorKey::ShutdownIncomplete => {
            tr!(
                "While shutting down, the wallpaper service could not confirm that all wallpaper processes had ended."
            )
        }
        ErrorKey::InternalProblem => {
            tr!(
                "The wallpaper service encountered an internal error. Wallpapers on other monitors keep running."
            )
        }
        ErrorKey::BrowserPackageMissing => {
            tr!(
                "Web wallpapers need the browser package. It is not installed or is from another version of Wallarium."
            )
        }
        _ => "",
    }
}

/// The explanation and diagnostic a client can display for a status problem.
#[derive(Debug, PartialEq, Eq)]
pub struct Shown {
    /// Key for the localized explanation.
    pub key: ErrorKey,
    /// Manager diagnostic.
    pub detail: String,
}

/// Prepares the localized text key and the diagnostic shown under Details.
pub fn shown(problem: &Problem) -> Shown {
    Shown {
        key: key(&problem.code),
        detail: problem.message.as_deref().unwrap_or_default().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::i18n::{Language, set_language, translate_in};

    #[test]
    fn status_requires_a_known_problem_code_even_without_a_message() {
        use wlr_control::protocol::Status;

        let mut wire = serde_json::to_value(crate::test_support::empty_status()).unwrap();
        wire["last_error"] = serde_json::json!({"code": "restart-blocked"});
        let parsed: Status = serde_json::from_value(wire.clone()).unwrap();
        let problem = parsed.last_error.unwrap();
        assert_eq!(problem.message, None);
        assert_eq!(shown(&problem).key, ErrorKey::StartBlocked);
        wire["last_error"]["code"] = serde_json::json!("future-problem");
        assert!(serde_json::from_value::<Status>(wire).is_err());
    }

    fn problem_keys() -> impl Iterator<Item = ErrorKey> {
        ProblemCode::KNOWN
            .into_iter()
            .map(|code| key(&code))
            .chain([
                ErrorKey::NeedsRecovery,
                ErrorKey::DisplayFailed,
                ErrorKey::BrowserPackageMissing,
            ])
    }

    #[test]
    fn every_known_code_has_its_own_text() {
        assert_eq!(ProblemCode::KNOWN.len(), 20);
        assert_eq!(
            key(&ProblemCode::ResourceExhausted),
            ErrorKey::ResourceExhausted
        );
        let mut keys = BTreeSet::from([
            ErrorKey::None,
            ErrorKey::Other,
            ErrorKey::NeedsRecovery,
            ErrorKey::DisplayFailed,
        ]);
        let mut texts = BTreeSet::new();
        for code in &ProblemCode::KNOWN {
            let expected = key(code);
            assert!(keys.insert(expected), "{code:?} shares key {expected:?}");
            assert!(texts.insert(what(expected)), "{code:?} shares text");
        }
    }

    #[test]
    fn the_message_never_replaces_the_text() {
        let diagnostic = "SceneScript scenes require an explicit --script-worker";
        let failure = Problem::new(ProblemCode::ActivationFailed, diagnostic);
        assert_eq!(
            shown(&failure),
            Shown {
                key: ErrorKey::ActivationFailed,
                detail: diagnostic.into(),
            }
        );
        let exit = Problem::bare(ProblemCode::ProcessExited);
        assert_eq!(
            shown(&exit),
            Shown {
                key: ErrorKey::ProcessExited,
                detail: String::new(),
            }
        );
    }

    #[test]
    fn the_tray_says_what_the_window_says() {
        set_language(Language::English);
        let ui = include_str!("../ui/errors.slint");
        let (_, body) = ui.split_once("function what(").expect("ErrorText.what");
        let (body, _) = body.split_once("\n    }").expect("function end");
        for key in problem_keys() {
            let prefix = format!("if key == {} {{ return @tr(\"", key.index());
            let msgid = body
                .lines()
                .find_map(|line| {
                    line.trim()
                        .strip_prefix(prefix.as_str())?
                        .strip_suffix("\"); }")
                })
                .unwrap_or_else(|| panic!("no ErrorText.what for {key:?}"));
            assert_eq!(what(key), msgid, "{key:?}");
            if key == ErrorKey::ResourceExhausted {
                assert_eq!(
                    msgid,
                    "The wallpaper was stopped because its browser reached its memory limit."
                );
                assert_eq!(
                    translate_in(Language::Russian, msgid),
                    "Обои остановлены, потому что их браузер достиг лимита памяти."
                );
            }
        }
    }

    #[test]
    fn every_problem_text_reads_in_russian() {
        for key in problem_keys() {
            let english = what(key);
            let russian = translate_in(Language::Russian, english);
            assert!(!russian.trim().is_empty(), "{key:?} is empty in Russian");
            assert_ne!(russian, english, "{key:?} has no Russian text");
        }
    }

    #[test]
    fn restart_blocked_with_or_without_a_diagnostic() {
        for (value, detail) in [
            (
                serde_json::json!({"code": "restart-blocked", "message": "x"}),
                "x",
            ),
            (serde_json::json!({"code": "restart-blocked"}), ""),
        ] {
            let problem: Problem = serde_json::from_value(value).expect("status problem");
            assert_eq!(
                shown(&problem),
                Shown {
                    key: ErrorKey::StartBlocked,
                    detail: detail.into(),
                }
            );
        }
    }
}
