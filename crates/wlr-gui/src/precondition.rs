//! Precondition of the settings save (decision `protocol/assignment-precondition`; GUI part
//! `gui/settings-save-precondition`).
//!
//! The settings form remembers the target's assignment when it is filled
//! from status ([`Form::fill`]), not when it is saved: a status that arrives
//! later (a CLI change) does not move the base. The save request carries it as
//! `expected_assignment`; the manager refuses with `conflict` when the
//! target's assignment is no longer that, and sends the current one. The form
//! is then filled from it ([`Form::on_failure`]) and the user is told; the
//! change is not sent again by itself.

use std::collections::{BTreeMap, BTreeSet};

use wlr_control::protocol::{Assignment, ErrorCode, Request, StatusV1};

use crate::{
    assign::Settings,
    link::Failure,
    model::OutputView,
    multi_edit::{self, Field},
};

/// The output's desired assignment a form was filled from (`None` inside:
/// the output had none).
#[derive(Debug, Clone, PartialEq)]
pub struct Base(pub Option<Assignment>);

impl Base {
    /// The base of `output` in `status`: `null` is for an output without an
    /// assignment.
    pub fn of(status: Option<&StatusV1>, output: &str) -> Option<Self> {
        Some(Self(status.and_then(|status| {
            status
                .outputs
                .iter()
                .find(|o| o.name == output)
                .and_then(|o| o.desired.clone())
        })))
    }
}

/// The bases of several outputs: per output, its desired assignment when the
/// change was based on it (`None` inside: it had none) — the
/// `expected_assignment` map of one `set-assignment`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bases(pub BTreeMap<String, Option<Assignment>>);

impl Bases {
    /// The bases of `outputs` in `status`.
    pub fn of(status: Option<&StatusV1>, outputs: &[String]) -> Self {
        Self(
            outputs
                .iter()
                .filter_map(|output| Some((output.clone(), Base::of(status, output)?.0)))
                .collect(),
        )
    }

    /// The base of one output.
    pub fn one(output: &str, base: Base) -> Self {
        Self(BTreeMap::from([(output.to_owned(), base.0)]))
    }

    /// The base of `output`, if listed.
    pub fn get(&self, output: &str) -> Option<Base> {
        self.0.get(output).cloned().map(Base)
    }
}

/// Puts `bases` into a `set-assignment` as `expected_assignment` (only the
/// outputs it assigns). Other requests or saves without bases are unchanged.
pub fn stamp(request: &mut Request, bases: Option<&Bases>) {
    let Some(bases) = bases else {
        return;
    };
    if let Request::SetAssignment {
        assignments,
        expected_assignment,
        ..
    } = request
    {
        let expected: BTreeMap<String, Option<Assignment>> = assignments
            .outputs()
            .filter_map(|output| Some((output.clone(), bases.0.get(output)?.clone())))
            .collect();
        *expected_assignment = (!expected.is_empty()).then_some(expected);
    }
}

/// Whether a status that arrives now leaves the form alone: the user has
/// unsaved edits (`dirty`), the refill is not forced (another monitor, «Reset»,
/// a refusal) and the form has settings. Then neither the fields nor the base
/// move: the save still carries the assignment the user started from, and a
/// change made elsewhere meanwhile comes back as `conflict` instead of being
/// overwritten silently (decision `gui/settings-save-precondition`).
pub fn keeps_edits(dirty: bool, force: bool, has_settings: bool) -> bool {
    dirty && !force && has_settings
}

/// What the monitor settings form was filled with: the checked monitors that
/// have an assignment, each with its own settings, and the assignments the
/// save is based on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Form {
    /// The checked set the fields belong to, including outputs without settings.
    outputs: Vec<String>,
    /// Each edited output with the settings it had when filled, in order.
    own: Vec<(String, Settings)>,
    /// The fields show these: the first output's settings.
    loaded: Option<Settings>,
    bases: Option<Bases>,
    /// Fields whose values differed between the outputs when filled.
    mixed: BTreeSet<Field>,
}

impl Form {
    /// The form is filled from `status` for `outputs`; an output without an
    /// assignment has no settings to edit and is left out.
    pub fn fill(&mut self, status: Option<&StatusV1>, outputs: &[String]) {
        self.outputs = outputs.to_vec();
        self.own = outputs
            .iter()
            .filter_map(|output| {
                let desired = status?
                    .outputs
                    .iter()
                    .find(|o| &o.name == output)?
                    .desired
                    .as_ref()?;
                Some((output.clone(), Settings::of(desired)))
            })
            .collect();
        self.loaded = self.own.first().map(|(_, settings)| settings.clone());
        self.mixed = multi_edit::mixed(self.own.iter().map(|(_, settings)| settings));
        let edited: Vec<String> = self.own.iter().map(|(name, _)| name.clone()).collect();
        self.bases = Some(Bases::of(status, &edited));
    }

    /// Unsaved edits belong to the outputs that were checked when the form was filled.
    pub fn keeps_edits_for(
        &self,
        outputs: &[String],
        dirty: bool,
        force: bool,
        has_assignment: bool,
    ) -> bool {
        self.is_for(outputs) && keeps_edits(dirty, force, has_assignment)
    }

    /// Whether the form belongs to this checked set, including outputs without assignments.
    pub fn is_for(&self, outputs: &[String]) -> bool {
        self.outputs == outputs
    }

    /// The form is cleared (no monitor).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The settings the fields were filled with (the first output's).
    pub fn loaded(&self) -> Option<&Settings> {
        self.loaded.as_ref()
    }

    /// The bases the save request carries.
    pub fn bases(&self) -> Option<&Bases> {
        self.bases.as_ref()
    }

    /// The edited outputs, each with the settings it was filled with.
    pub fn own(&self) -> &[(String, Settings)] {
        &self.own
    }

    /// Whether the manager is rebuilding any of the outputs this form edits.
    pub fn reconfiguring(&self, views: &[OutputView]) -> bool {
        views.iter().any(|view| {
            view.reconfiguring() && self.own().iter().any(|(name, _)| name == &view.name)
        })
    }

    /// Fields whose values differed between the outputs when filled.
    pub fn mixed(&self) -> &BTreeSet<Field> {
        &self.mixed
    }

    /// The fields `edited` changes; `still_mixed` are the fields whose
    /// control still shows «different» ([`multi_edit::changed`]). Every field
    /// for a form filled without settings.
    pub fn changed_fields(
        &self,
        edited: &Settings,
        still_mixed: &BTreeSet<Field>,
    ) -> BTreeSet<Field> {
        match &self.loaded {
            Some(loaded) => multi_edit::changed(loaded, edited, &self.mixed, still_mixed),
            None => Field::ALL.into_iter().collect(),
        }
    }

    /// Whether `edited` changes anything ([`Self::changed_fields`]).
    pub fn changed(&self, edited: &Settings, still_mixed: &BTreeSet<Field>) -> bool {
        !self.changed_fields(edited, still_mixed).is_empty()
    }

    /// What the save writes: each output's own settings with only the
    /// changed fields taken from `edited`.
    pub fn edits(
        &self,
        edited: &Settings,
        still_mixed: &BTreeSet<Field>,
    ) -> Vec<(String, Settings)> {
        let changed = self.changed_fields(edited, still_mixed);
        self.own
            .iter()
            .map(|(output, own)| (output.clone(), multi_edit::merged(own, edited, &changed)))
            .collect()
    }

    /// A knob of the panel sent `edits` on its own (decision
    /// `gui/multi-knob-slider`, «UI»): those outputs take the sent settings
    /// and the sent assignments (`request`) as their bases, so a later
    /// «Apply» of other fields neither writes the old value back nor meets
    /// its own change as a conflict.
    pub fn committed(&mut self, edits: &[(String, Settings)], request: &Request) {
        for (output, settings) in edits {
            if let Some((_, own)) = self.own.iter_mut().find(|(name, _)| name == output) {
                *own = settings.clone();
            }
        }
        if let Some(bases) = self.bases.as_mut() {
            for sent in crate::assign::assignments_of(request) {
                if let Some(base) = bases.0.get_mut(&sent.output) {
                    *base = Some(sent.clone());
                }
            }
        }
        self.loaded = self.own.first().map(|(_, settings)| settings.clone());
        self.mixed = multi_edit::mixed(self.own.iter().map(|(_, settings)| settings));
    }

    /// Whether the form still edits every output of a sent request.
    pub fn contains_outputs(&self, outputs: &[&str]) -> bool {
        !outputs.is_empty()
            && outputs
                .iter()
                .all(|&output| self.own.iter().any(|(name, _)| name.as_str() == output))
    }

    /// Refills the form after a `conflict` for its outputs and returns `true`.
    /// A single-output form takes the current assignment from the refusal.
    /// A multi-output form takes its assignments from `status` because the
    /// refusal only reports the first difference. Other refusals leave the
    /// form alone and return `false`.
    pub fn on_failure(
        &mut self,
        failure: &Failure,
        request_outputs: &[&str],
        status: Option<&StatusV1>,
    ) -> bool {
        if failure.code != Some(ErrorCode::Conflict)
            || !self.contains_outputs(request_outputs)
            || failure
                .current
                .as_deref()
                .is_some_and(|current| !request_outputs.contains(&current.output.as_str()))
        {
            return false;
        }
        let outputs: Vec<String> = self.own.iter().map(|(name, _)| name.clone()).collect();
        if let [output] = outputs.as_slice() {
            let current = failure.current.as_deref().cloned();
            self.own = current
                .as_ref()
                .map(|a| vec![(output.clone(), Settings::of(a))])
                .unwrap_or_default();
            self.loaded = current.as_ref().map(Settings::of);
            self.mixed.clear();
            self.bases = Some(Bases::one(output, Base(current)));
        } else {
            self.fill(status, &outputs);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{FpsMode, OutputStatus, Stage};

    use super::*;
    use crate::{
        assign::settings_request_for,
        errors::{ErrorKey, failure_key},
        link::FailureKind,
    };

    fn with_fps(output: &str, fps: u32) -> Assignment {
        let mut a = Assignment::new(output, "/w/scene");
        a.fps = Some(fps);
        a
    }

    fn status(outputs: &[(&str, Option<Assignment>)]) -> StatusV1 {
        StatusV1 {
            outputs: outputs
                .iter()
                .map(|(name, desired)| OutputStatus {
                    name: (*name).into(),
                    connected: true,
                    stage: Stage::Active,
                    enabled: true,
                    confirmed: desired.clone(),
                    desired: desired.clone(),
                    ..OutputStatus::default()
                })
                .collect(),
            ..crate::test_support::empty_status()
        }
    }

    fn names(outputs: &[&str]) -> Vec<String> {
        outputs.iter().map(|o| (*o).to_owned()).collect()
    }

    const NONE: &BTreeSet<Field> = &BTreeSet::new();

    /// The user's edit: turn off pointer input.
    fn pointer_off(form: &Form) -> Settings {
        Settings {
            pointer: false,
            ..form.loaded().cloned().expect("filled")
        }
    }

    /// The save of `edited` from `form` over `st`.
    fn save(form: &Form, st: &StatusV1, edited: &Settings) -> Request {
        settings_request_for(Some(st), &form.edits(edited, NONE), form.bases()).expect("request")
    }

    #[test]
    fn settings_wait_for_either_edited_monitor_to_finish_reconfiguring() {
        use wlr_control::protocol::Transition;

        let first = with_fps("DP-1", 10);
        let second = with_fps("HDMI-A-1", 20);
        let mut st = status(&[
            ("DP-1", Some(first.clone())),
            ("HDMI-A-1", Some(second.clone())),
            ("DP-2", Some(with_fps("DP-2", 30))),
        ]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["DP-1", "HDMI-A-1"]));

        for (index, expected) in [(1, true), (0, true), (2, false)] {
            st.outputs[index].transition = Some(Transition::Reconfiguring);
            let views = crate::model::merge(&[], Some(&st));
            assert_eq!(
                form.reconfiguring(&views),
                expected,
                "only {} is reconfiguring",
                st.outputs[index].name
            );
            st.outputs[index].transition = None;
        }
        assert!(!form.reconfiguring(&crate::model::merge(&[], Some(&st))));

        st.outputs[1].desired = Some(with_fps("HDMI-A-1", 40));
        let edits = form.edits(&pointer_off(&form), NONE);
        let request = crate::knobs::settings_command(Some(&st), &edits, form.bases())
            .expect("settings request after the restart");
        let Request::SetAssignment {
            expected_assignment: Some(expected),
            ..
        } = request
        else {
            panic!("settings request should carry the original assignments");
        };
        assert_eq!(
            expected,
            BTreeMap::from([
                ("DP-1".to_owned(), Some(first)),
                ("HDMI-A-1".to_owned(), Some(second)),
            ])
        );
    }

    /// A knob's own command moves only its outputs: «Apply» of another
    /// field then keeps the knob's value and expects what the knob sent.
    #[test]
    fn a_knob_commit_moves_own_settings_and_bases() {
        let st = status(&[
            ("DP-1", Some(with_fps("DP-1", 10))),
            ("HDMI-A-1", Some(with_fps("HDMI-A-1", 10))),
        ]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["DP-1", "HDMI-A-1"]));
        let knob = vec![(
            "DP-1".to_owned(),
            Settings {
                fps: 70,
                ..form.own()[0].1.clone()
            },
        )];
        let sent = settings_request_for(Some(&st), &knob, form.bases()).expect("request");
        form.committed(&knob, &sent);
        assert!(form.mixed().contains(&Field::FrameRate));
        // The frame rate still shows «different» while the user turns off pointer input.
        let still = BTreeSet::from([Field::FrameRate]);
        let request = settings_request_for(
            Some(&st),
            &form.edits(&pointer_off(&form), &still),
            form.bases(),
        )
        .expect("request");
        let dp = crate::test_support::of(&request, "DP-1");
        let hdmi = crate::test_support::of(&request, "HDMI-A-1");
        assert_eq!((dp.fps, dp.pointer), (Some(70), Some(false)));
        assert_eq!((hdmi.fps, hdmi.pointer), (Some(10), Some(false)));
        let Request::SetAssignment {
            expected_assignment: Some(expected),
            ..
        } = &request
        else {
            panic!("set-assignment with expected: {request:?}");
        };
        let base = expected["DP-1"].as_ref().expect("DP-1 base");
        assert_eq!(base.fps, Some(70));
    }

    #[test]
    fn the_form_is_changed_only_by_what_reaches_the_wire() {
        let opened = with_fps("DP-1", 10);
        let st = status(&[("DP-1", Some(opened.clone()))]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["DP-1"]));
        let loaded = form.loaded().cloned().expect("filled");
        assert!(!form.changed(&loaded, NONE));
        assert!(form.changed(&pointer_off(&form), NONE));
        // The hidden slider of a pause policy and the cap of refresh-divisor
        // are not written: no change.
        let hidden = Settings {
            fullscreen: wlr_control::protocol::PowerPolicy {
                fps: Some(5),
                ..wlr_control::protocol::PowerPolicy::PAUSE
            },
            ..loaded.clone()
        };
        assert!(!form.changed(&hidden, NONE));
        let divisor = Settings {
            fps_mode: FpsMode::RefreshDivisor,
            ..loaded.clone()
        };
        assert!(form.changed(&divisor, NONE));
        let mut on_divisor = opened.clone();
        divisor.write_to(&mut on_divisor);
        let st = status(&[("DP-1", Some(on_divisor))]);
        form.fill(Some(&st), &names(&["DP-1"]));
        assert!(!form.changed(&Settings { fps: 99, ..divisor }, NONE));
        // A form filled without an assignment edits nothing.
        let empty = status(&[("DP-1", None)]);
        form.fill(Some(&empty), &names(&["DP-1"]));
        assert!(form.own().is_empty());
    }

    /// While the user edits, a newer status does not move the base.
    #[test]
    fn the_base_stays_while_the_form_is_edited() {
        let opened = with_fps("DP-1", 10);
        let mut form = Form::default();
        form.fill(
            Some(&status(&[("DP-1", Some(opened.clone()))])),
            &names(&["DP-1"]),
        );
        let later = status(&[("DP-1", Some(with_fps("DP-1", 77)))]);
        // The window's rule for a status that arrives mid-edit.
        if !keeps_edits(true, false, true) {
            form.fill(Some(&later), &names(&["DP-1"]));
        }
        assert_eq!(
            form.bases().and_then(|b| b.get("DP-1")),
            Some(Base(Some(opened))),
            "the save still expects what the user started from"
        );
        assert!(
            !keeps_edits(false, false, true),
            "no edits: follow the status"
        );
        assert!(!keeps_edits(true, true, true), "forced: refill");
        assert!(!keeps_edits(true, false, false), "nothing to keep");
    }

    #[test]
    fn a_dirty_form_follows_a_new_set_of_checked_monitors() {
        let st = status(&[
            ("DP-1", Some(with_fps("DP-1", 10))),
            ("DP-2", Some(with_fps("DP-2", 20))),
        ]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["DP-1"]));

        for targets in [names(&["DP-1", "DP-2"]), names(&["DP-2"])] {
            if !form.keeps_edits_for(&targets, true, false, true) {
                form.fill(Some(&st), &targets);
            }
            let request = save(&form, &st, &pointer_off(&form));
            let Request::SetAssignment { assignments, .. } = request else {
                panic!("expected set-assignment");
            };
            assert_eq!(assignments.outputs().cloned().collect::<Vec<_>>(), targets);
        }
    }

    #[test]
    fn the_save_carries_the_assignment_the_form_was_filled_from() {
        let opened = with_fps("DP-1", 10);
        let before = status(&[("DP-1", Some(opened.clone()))]);
        let mut form = Form::default();
        form.fill(Some(&before), &names(&["DP-1"]));
        // The CLI changes the frame rate; the status arrives while the user edits.
        let after = status(&[("DP-1", Some(with_fps("DP-1", 77)))]);
        let request = save(&form, &after, &pointer_off(&form));
        let expected = request.expected_assignment().expect("expected_assignment");
        assert_eq!(expected.get("DP-1"), Some(&Some(opened)));
        let wire = serde_json::to_value(&request).expect("serializes");
        assert_eq!(wire["expected_assignment"]["DP-1"]["fps"], 10);
    }

    #[test]
    fn an_output_without_an_assignment_is_expected_as_null() {
        let empty = status(&[("DP-1", None)]);
        let bases = Bases::of(Some(&empty), &names(&["DP-1"]));
        assert_eq!(bases.get("DP-1"), Some(Base(None)));
        let mut request =
            Request::set_assignment(Assignment::new("DP-1", "/w/new")).expect("valid output");
        stamp(&mut request, Some(&bases));
        let wire = serde_json::to_value(&request).expect("serializes");
        assert_eq!(wire["expected_assignment"]["DP-1"], serde_json::Value::Null);
        assert!(
            wire["expected_assignment"].get("DP-1").is_some(),
            "null, not absent"
        );
    }

    /// Two checked monitors with different wallpapers and frame rates; the
    /// user sets 30 fps for both: ONE `set-assignment`, each monitor keeps
    /// its own wallpaper and pointer setting, only `fps` changes; `expected` for each.
    #[test]
    fn a_frame_rate_change_on_two_monitors_is_one_request_changing_only_fps() {
        let mut hdmi = with_fps("HDMI-A-1", 60);
        hdmi.pointer = Some(false);
        let mut dp = Assignment::new("DP-1", "/w/other");
        dp.fps = Some(24);
        let st = status(&[("HDMI-A-1", Some(hdmi.clone())), ("DP-1", Some(dp.clone()))]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["HDMI-A-1", "DP-1"]));
        assert!(form.mixed().contains(&Field::FrameRate));
        assert!(form.mixed().contains(&Field::Pointer));
        // The user moved the slider: its mark is gone, one value for all; the
        // pointer switch still shows «different».
        let edited = Settings {
            fps: 30,
            ..form.loaded().cloned().expect("filled")
        };
        let mut still = form.mixed().clone();
        still.remove(&Field::FrameRate);
        let edits = form.edits(&edited, &still);
        let request = settings_request_for(Some(&st), &edits, form.bases()).expect("request");
        let Request::SetAssignment {
            assignments,
            expected_assignment,
            ..
        } = &request
        else {
            panic!("one set-assignment expected, got {request:?}");
        };
        assert_eq!(assignments.len(), 2);
        let mut want_hdmi = hdmi.clone();
        want_hdmi.fps = Some(30);
        let mut want_dp = dp.clone();
        want_dp.fps = Some(30);
        let canonical = |a: &Assignment| a.clone().canonical();
        assert_eq!(
            assignments.get("HDMI-A-1").map(canonical),
            Some(canonical(&want_hdmi))
        );
        assert_eq!(
            assignments.get("DP-1").map(canonical),
            Some(canonical(&want_dp)),
            "DP-1 keeps its wallpaper and pointer setting"
        );
        let expected = expected_assignment.as_ref().expect("expected for each");
        assert_eq!(expected.get("HDMI-A-1"), Some(&Some(hdmi)));
        assert_eq!(expected.get("DP-1"), Some(&Some(dp)));
    }

    #[test]
    fn a_conflict_refills_the_form_and_says_so() {
        let opened = with_fps("DP-1", 10);
        let st = status(&[("DP-1", Some(opened.clone()))]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["DP-1"]));
        let current = with_fps("DP-1", 77);
        let conflict = Failure {
            kind: FailureKind::Refused,
            code: Some(ErrorCode::Conflict),
            rejection: None,
            message: "the assignment changed".into(),
            current: Some(Box::new(current.clone())),
            audio: None,
        };
        assert!(
            form.on_failure(&conflict, &["DP-1"], Some(&st)),
            "the window refills its fields"
        );
        assert_eq!(form.loaded(), Some(&Settings::of(&current)));
        assert_eq!(
            form.bases().and_then(|b| b.get("DP-1")),
            Some(Base(Some(current.clone())))
        );
        assert_eq!(failure_key(&conflict), ErrorKey::Conflict, "the notice");
        // The next save is based on the current assignment.
        let request = save(&form, &st, &pointer_off(&form));
        assert_eq!(
            request.expected_assignment().and_then(|e| e.get("DP-1")),
            Some(&Some(current.clone()))
        );
        // Several monitors: filled again from the status.
        let two = status(&[
            ("DP-1", Some(current.clone())),
            ("HDMI-A-1", Some(with_fps("HDMI-A-1", 5))),
        ]);
        form.fill(Some(&two), &names(&["DP-1", "HDMI-A-1"]));
        let newer = status(&[
            ("DP-1", Some(with_fps("DP-1", 1))),
            ("HDMI-A-1", Some(with_fps("HDMI-A-1", 5))),
        ]);
        assert!(form.on_failure(&conflict, &["DP-1"], Some(&newer)));
        assert_eq!(form.loaded().map(|s| s.fps), Some(1));

        // Another refusal leaves the form alone.
        let busy = Failure {
            code: Some(ErrorCode::Busy),
            current: None,
            ..conflict
        };
        let before = form.clone();
        assert!(!form.on_failure(&busy, &["DP-1"], Some(&st)));
        assert_eq!(form, before);
    }

    #[test]
    fn a_conflict_only_refills_the_form_for_its_target_output() {
        let st = status(&[("HDMI-1", Some(with_fps("HDMI-1", 10)))]);
        let mut form = Form::default();
        form.fill(Some(&st), &names(&["HDMI-1"]));
        let before = form.clone();
        let conflict = Failure {
            kind: FailureKind::Refused,
            code: Some(ErrorCode::Conflict),
            rejection: None,
            message: "the assignment changed".into(),
            current: Some(Box::new(with_fps("DP-1", 77))),
            audio: None,
        };
        assert!(!form.on_failure(&conflict, &["DP-1"], Some(&st)));
        assert_eq!(
            form, before,
            "the foreign reply leaves the form and base alone"
        );
        assert!(!form.on_failure(&conflict, &["HDMI-1"], Some(&st)));
        assert_eq!(form, before, "current must also belong to the request");

        let current = with_fps("HDMI-1", 77);
        let conflict = Failure {
            current: Some(Box::new(current.clone())),
            ..conflict
        };
        assert!(form.on_failure(&conflict, &["HDMI-1"], Some(&st)));
        assert_eq!(form.loaded(), Some(&Settings::of(&current)));
        assert_eq!(
            form.bases().and_then(|bases| bases.get("HDMI-1")),
            Some(Base(Some(current)))
        );
    }
}
