//! "Assignment rejected" banner of a monitor.
//!
//! The manager accepts an assignment, saves it and starts the new wallpaper.
//! If the wallpaper fails before its first frame, the manager saves the
//! previous assignment again and reports the rejected one in the status
//! (`outputs[].last_rejected`) until the next assignment of the same monitor
//! shows its first frame (manager decision
//! `manager/last-rejected-in-status`, `docs/behavior/control.md`).
//!
//! This module turns that record into what the banner shows: which wallpaper
//! was rejected, the "what happened / what to do" text
//! by code ([`RejectedKey`], strings in `ui/rejected.slint`) and the raw
//! diagnostic for "Details". The window also hides the banner as soon as the
//! manager commits a newer assignment of the same monitor ([`Accepted`]): the
//! user moved on, and the record would otherwise stay until the new
//! wallpaper's first frame.

use std::{collections::BTreeMap, path::PathBuf};

use wlr_control::protocol::{
    ProblemCode, RejectedAssignment, RejectedCode, StatusV1, TransactionPhase,
};

/// Which "what happened / what to do" pair the banner shows.
///
/// The discriminant is the index the UI receives (`RejectedData.key`); the UI
/// and this enum ship together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(i32)]
pub enum RejectedKey {
    /// No banner.
    None = 0,
    /// [`RejectedCode::ActivationFailed`]: the wallpaper failed before its
    /// first frame.
    ActivationFailed,
    /// [`RejectedCode::ActivationFailed`] with [`ProblemCode::ScriptWorkerMissing`]
    /// as the output's last failure.
    ScriptWorkerMissing,
    /// [`RejectedCode::ActivationTimeout`]: the new wallpaper did not get
    /// ready in time; the previous one stayed.
    ActivationTimeout,
}

impl RejectedKey {
    /// Every key, in discriminant order (checked by a test against the UI table).
    pub const ALL: [Self; 4] = [
        Self::None,
        Self::ActivationFailed,
        Self::ScriptWorkerMissing,
        Self::ActivationTimeout,
    ];

    /// The index the UI table is keyed by.
    pub fn index(self) -> i32 {
        self as i32
    }
}

/// The text for a rejection code and the optional cause from the output's last failure.
pub fn key(code: RejectedCode, cause: Option<&ProblemCode>) -> RejectedKey {
    match (code, cause) {
        (RejectedCode::ActivationFailed, Some(ProblemCode::ScriptWorkerMissing)) => {
            RejectedKey::ScriptWorkerMissing
        }
        (RejectedCode::ActivationFailed, _) => RejectedKey::ActivationFailed,
        (RejectedCode::ActivationTimeout, _) => RejectedKey::ActivationTimeout,
        (RejectedCode::RecoveryRequired | RejectedCode::Superseded, _) => RejectedKey::None,
    }
}

/// A rejected assignment as the banner shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// The monitor whose assignment it was.
    pub output: String,
    /// Project directory of the rejected assignment.
    pub project: PathBuf,
    /// Preset of the rejected assignment (`last_rejected.preset`); `None`
    /// without a preset.
    pub preset: Option<PathBuf>,
    /// Which text explains it.
    pub key: RejectedKey,
    /// The manager's diagnostic, for "Details".
    pub message: String,
    /// Revision of the manager's saved rollback.
    pub revision: u64,
}

impl Rejection {
    /// The banner of `wire`, with the optional cause from the same output's last failure.
    pub fn new(output: &str, wire: &RejectedAssignment, cause: Option<&ProblemCode>) -> Self {
        Self {
            output: output.to_owned(),
            project: PathBuf::from(&wire.project),
            preset: wire.preset.clone(),
            key: key(wire.code, cause),
            message: wire.message.clone(),
            revision: wire.revision,
        }
    }

    /// The library entry that names the rejected wallpaper: the preset when
    /// the assignment had one (its own title), else the project.
    pub fn catalog_dir(&self) -> &std::path::Path {
        self.preset.as_deref().unwrap_or(&self.project)
    }

    /// The wallpaper's name without a library entry: its folder name.
    pub fn folder_name(&self) -> String {
        self.project
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.project.display().to_string())
    }
}

/// The rejection the card of `output` shows, if any: its `last_rejected`,
/// unless [`Accepted`] says it is outdated.
pub fn for_output(
    status: Option<&StatusV1>,
    output: &str,
    accepted: &Accepted,
) -> Option<Rejection> {
    let entry = status?.outputs.iter().find(|o| o.name == output)?;
    let wire = entry.last_rejected.as_ref()?;
    let cause = entry.last_failure.as_ref().map(|problem| &problem.code);
    let rejection = Rejection::new(output, wire, cause);
    (rejection.key != RejectedKey::None && !accepted.hides(&rejection)).then_some(rejection)
}

/// The newest committed assignment revision of each target, from the
/// manager's `transaction` events. A rejection older than a commit of the
/// same monitor is outdated: the user assigned something else since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Accepted(BTreeMap<String, u64>);

impl Accepted {
    /// Notes a `transaction` event of `output` with `phase` and `revision`.
    /// Only `committed` counts.
    pub fn note(&mut self, output: &str, phase: TransactionPhase, revision: u64) {
        if phase != TransactionPhase::Committed {
            return;
        }
        let newest = self.0.entry(output.to_owned()).or_insert(revision);
        *newest = (*newest).max(revision);
    }

    /// Whether a commit of the same target came after `rejection`.
    pub fn hides(&self, rejection: &Rejection) -> bool {
        self.0
            .get(&rejection.output)
            .is_some_and(|revision| *revision > rejection.revision)
    }

    /// Forgets every commit (a new manager session: revisions start over
    /// only with a new state directory, but the records are re-read anyway).
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use wlr_control::protocol::{OutputStatus, PauseState, Problem, Stage, Target};

    use super::*;

    fn wire(target: Target, code: RejectedCode, message: &str) -> RejectedAssignment {
        RejectedAssignment {
            target,
            project: "/lib/431960/2001".into(),
            preset: None,
            code,
            message: message.into(),
            revision: 7,
            since_ms: 0,
        }
    }

    fn output(name: &str) -> OutputStatus {
        OutputStatus {
            last_rejected: None,
            desktop: None,
            applied_playback_rate: None,
            frames: None,
            audio: None,
            name: name.into(),
            stage: Stage::Active,
            enabled: true,
            paused: PauseState::default(),
            confirmed: None,
            desired: None,
            last_failure: None,
            recovery: None,
            generation: None,
            power: None,
            applied_interval_ms: None,
            applied_hz: None,
            transition: None,
            ..Default::default()
        }
    }

    fn status(outputs: Vec<OutputStatus>) -> StatusV1 {
        StatusV1 {
            outputs,
            ..crate::test_support::empty_status()
        }
    }

    #[test]
    fn each_rollback_code_has_its_own_text() {
        let mut seen = BTreeSet::new();
        for code in [
            RejectedCode::ActivationFailed,
            RejectedCode::ActivationTimeout,
            RejectedCode::RecoveryRequired,
            RejectedCode::Superseded,
        ] {
            let key = key(code, None);
            match code {
                RejectedCode::ActivationFailed | RejectedCode::ActivationTimeout => {
                    assert_ne!(key, RejectedKey::None);
                    assert!(seen.insert(key), "{code:?} shares a text");
                }
                RejectedCode::RecoveryRequired | RejectedCode::Superseded => {
                    assert_eq!(key, RejectedKey::None);
                }
            }
        }
    }

    #[test]
    fn activation_failed_reads_as_failed_before_the_first_frame() {
        assert_eq!(
            key(RejectedCode::ActivationFailed, None),
            RejectedKey::ActivationFailed
        );
    }

    /// `activation-timeout` (make-before-break): its own text, not the
    /// failure's and not the general one.
    #[test]
    fn activation_timeout_has_its_own_text() {
        let key = key(
            RejectedCode::ActivationTimeout,
            Some(&ProblemCode::ScriptWorkerMissing),
        );
        assert_eq!(key, RejectedKey::ActivationTimeout);
        let what = ui_texts("what");
        let todo = ui_texts("todo");
        assert!(
            what[&key.index()].contains("did not start in time"),
            "{what:?}"
        );
        assert!(todo[&key.index()].contains("Try again"), "{todo:?}");
        assert_ne!(
            what[&key.index()],
            what[&RejectedKey::ActivationFailed.index()]
        );
    }

    #[test]
    fn activation_failed_without_the_script_worker_names_the_cause() {
        let mut entry = output("DP-1");
        entry.last_rejected = Some(wire(
            Target::Output("DP-1".into()),
            RejectedCode::ActivationFailed,
            "scene property modules require an explicit --script-worker",
        ));
        entry.last_failure = Some(Problem::bare(ProblemCode::ScriptWorkerMissing));
        let mut status = status(vec![entry]);
        let accepted = Accepted::default();
        assert_eq!(
            for_output(Some(&status), "DP-1", &accepted)
                .expect("banner")
                .key,
            RejectedKey::ScriptWorkerMissing
        );
        status.outputs[0].last_failure = None;
        assert_eq!(
            for_output(Some(&status), "DP-1", &accepted)
                .expect("banner")
                .key,
            RejectedKey::ActivationFailed
        );
    }

    #[test]
    fn an_independent_output_shows_its_own_record() {
        let mut dp1 = output("DP-1");
        dp1.last_rejected = Some(wire(
            Target::Output("DP-1".into()),
            RejectedCode::ActivationFailed,
            "boom",
        ));
        let st = status(vec![dp1, output("DP-2")]);
        let accepted = Accepted::default();
        let rejection = for_output(Some(&st), "DP-1", &accepted).expect("banner");
        assert_eq!(rejection.output, "DP-1");
        assert_eq!(rejection.key, RejectedKey::ActivationFailed);
        assert_eq!(rejection.message, "boom");
        assert_eq!(rejection.folder_name(), "2001");
        assert_eq!(for_output(Some(&st), "DP-2", &accepted), None);
        assert_eq!(for_output(None, "DP-1", &accepted), None);
    }

    #[test]
    fn the_banner_goes_when_the_manager_clears_the_record() {
        let mut dp1 = output("DP-1");
        dp1.last_rejected = Some(wire(
            Target::Output("DP-1".into()),
            RejectedCode::ActivationFailed,
            "boom",
        ));
        let mut st = status(vec![dp1]);
        assert!(for_output(Some(&st), "DP-1", &Accepted::default()).is_some());
        st.outputs[0].last_rejected = None;
        assert_eq!(for_output(Some(&st), "DP-1", &Accepted::default()), None);
    }

    #[test]
    fn the_banner_goes_when_a_newer_assignment_of_the_target_is_committed() {
        let mut dp1 = output("DP-1");
        dp1.last_rejected = Some(wire(
            Target::Output("DP-1".into()),
            RejectedCode::ActivationFailed,
            "boom",
        ));
        let st = status(vec![dp1]);
        let mut accepted = Accepted::default();
        // The commit of the rejected assignment itself, the rollback, another
        // output, a non-committed phase: the banner stays.
        accepted.note("DP-1", TransactionPhase::Committed, 6);
        accepted.note("DP-1", TransactionPhase::Committed, 7);
        accepted.note("DP-2", TransactionPhase::Committed, 9);
        accepted.note("DP-1", TransactionPhase::Failed, 9);
        assert!(for_output(Some(&st), "DP-1", &accepted).is_some());
        accepted.note("DP-1", TransactionPhase::Committed, 8);
        assert_eq!(for_output(Some(&st), "DP-1", &accepted), None);
        // A new session forgets the commits; the manager's record decides.
        accepted.clear();
        assert!(for_output(Some(&st), "DP-1", &accepted).is_some());
    }

    /// `last_rejected.preset` (manager decision
    /// `manager/transaction-committed-and-rejected-preset`): the banner names
    /// the preset's library entry when present, otherwise the project's entry.
    #[test]
    fn the_banner_takes_the_preset_of_the_record() {
        let with: RejectedAssignment = serde_json::from_value(serde_json::json!({
            "target": {"output": "DP-1"}, "project": "/lib/431960/2001",
            "preset": "/presets/2001-night", "code": "activation-failed",
            "message": "boom", "revision": 7, "since_ms": 0
        }))
        .expect("record with preset");
        let rejection = Rejection::new("DP-1", &with, None);
        assert_eq!(
            rejection.preset.as_deref(),
            Some(std::path::Path::new("/presets/2001-night"))
        );
        assert_eq!(
            rejection.catalog_dir(),
            std::path::Path::new("/presets/2001-night")
        );
        let without = RejectedAssignment {
            preset: None,
            ..with
        };
        let rejection = Rejection::new("DP-1", &without, None);
        assert_eq!(rejection.preset, None);
        assert_eq!(
            rejection.catalog_dir(),
            std::path::Path::new("/lib/431960/2001")
        );
    }

    /// The msgid of each index in the UI function `name` of `global RejectedText`.
    fn ui_texts(name: &str) -> BTreeMap<i32, String> {
        let ui = include_str!("../ui/rejected.slint");
        let start = ui
            .find(&format!("function {name}("))
            .unwrap_or_else(|| panic!("RejectedText.{name} missing in rejected.slint"));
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
                let text = line.split("@tr(\"").nth(1)?.split("\")").next()?;
                Some((index, text.to_owned()))
            })
            .collect()
    }

    #[test]
    fn every_key_reads_in_english_and_in_russian() {
        use crate::i18n::{Language, translate_in};
        for (index, key) in RejectedKey::ALL.iter().enumerate() {
            assert_eq!(key.index(), index as i32, "{key:?} out of order in ALL");
        }
        for name in ["what", "todo"] {
            let texts = ui_texts(name);
            for key in RejectedKey::ALL.iter().filter(|k| **k != RejectedKey::None) {
                let english = texts
                    .get(&key.index())
                    .unwrap_or_else(|| panic!("no RejectedText.{name} for {key:?}"));
                let russian = translate_in(Language::Russian, english);
                assert!(!english.trim().is_empty(), "empty {name} for {key:?}");
                assert!(
                    russian != english && !russian.trim().is_empty(),
                    "no Russian {name} for {key:?}: {english:?}"
                );
            }
        }
    }
}
