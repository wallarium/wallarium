//! What the monitor settings form was filled with.
//!
//! The form remembers the assignment of each checked monitor ([`Form::fill`]).
//! A save asks only for what differs from it ([`crate::change`]), so a change
//! made elsewhere meanwhile is neither overwritten nor a conflict, and the
//! fields the user did not touch follow it.

use std::collections::{BTreeMap, BTreeSet};

use wlr_control::protocol::{Assignment, Status};

use crate::{
    assign::{self, Settings},
    change::Edit,
    model::OutputView,
    multi_edit::{self, Field},
};

/// The assignments a form was filled from, by output (`None` inside: none).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bases(pub BTreeMap<String, Option<Assignment>>);

impl Bases {
    /// The assignments of `outputs` in `status`.
    pub fn of(status: Option<&Status>, outputs: &[String]) -> Self {
        let bases = outputs.iter().map(|output| {
            let shown = assign::settings_base(status, output);
            (output.clone(), shown)
        });
        Self(bases.collect())
    }
}

/// What the monitor settings form was filled with: the checked monitors that
/// have an assignment, each with its own settings, and the assignments an
/// edit starts from.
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

/// What the fields show after [`Form::follow`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shown {
    /// The value of every field.
    pub settings: Settings,
    /// Fields that show «different» instead.
    pub mixed: BTreeSet<Field>,
    /// Whether something waits for «Apply».
    pub dirty: bool,
}

impl Form {
    /// Fills the form anew and tells what to show. The fields the user has changed
    /// and not applied keep the value of `edit` (with the fields that still showed
    /// «different»); the others follow the status.
    pub fn follow(
        &mut self,
        status: Option<&Status>,
        outputs: &[String],
        edit: Option<(&Settings, &BTreeSet<Field>)>,
    ) -> Shown {
        let changed = edit.map(|(edited, mixed)| self.changed_fields(edited, mixed));
        self.fill(status, outputs);
        let mut shown = Shown {
            settings: self.loaded.clone().unwrap_or_default(),
            mixed: self.mixed.clone(),
            dirty: false,
        };
        if let (Some((edited, _)), Some(changed), false) = (edit, changed, self.own.is_empty()) {
            shown.settings = multi_edit::merged(&shown.settings, edited, &changed);
            shown.mixed.retain(|field| !changed.contains(field));
            shown.dirty = self.changed(&shown.settings, &shown.mixed);
        }
        shown
    }

    /// The form is filled from `status` for `outputs`; an output without an
    /// assignment has no settings to edit and is left out.
    pub fn fill(&mut self, status: Option<&Status>, outputs: &[String]) {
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

    /// The assignments an edit starts from.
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
    /// `gui/multi-knob-slider`, «UI»): those outputs take the sent settings and
    /// what was asked for as their start, so a later «Apply» of other fields
    /// does not write the old value back.
    pub fn committed(&mut self, edits: &[(String, Settings)], asked: &Edit) {
        for (output, settings) in edits {
            if let Some((_, own)) = self.own.iter_mut().find(|(name, _)| name == output) {
                *own = settings.clone();
            }
        }
        if let Some(bases) = self.bases.as_mut() {
            for wanted in asked.assignments() {
                if let Some(base) = bases.0.get_mut(&wanted.output) {
                    *base = Some(wanted.clone());
                }
            }
        }
        self.loaded = self.own.first().map(|(_, settings)| settings.clone());
        self.mixed = multi_edit::mixed(self.own.iter().map(|(_, settings)| settings));
    }

    /// Whether the form still edits every one of `outputs`.
    pub fn contains_outputs<'a>(&self, outputs: impl IntoIterator<Item = &'a String>) -> bool {
        let mut outputs = outputs.into_iter().peekable();
        outputs.peek().is_some()
            && outputs.all(|output| self.own.iter().any(|(name, _)| name == output))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wlr_control::protocol::{FpsMode, OutputStatus, Transition};

    use super::*;
    use crate::{knobs::settings_command, test_support::asked};

    fn with_fps(output: &str, fps: u32) -> Assignment {
        Assignment {
            fps: Some(fps),
            ..Assignment::new(output, "/w/scene")
        }
    }

    fn status(assignments: &[Assignment]) -> Status {
        let outputs = assignments.iter().map(|desired| OutputStatus {
            name: desired.output.clone(),
            connected: true,
            desired: Some(desired.clone()),
            ..OutputStatus::default()
        });
        Status {
            outputs: outputs.collect(),
            ..crate::test_support::empty_status()
        }
    }

    fn names(outputs: &[&str]) -> Vec<String> {
        outputs.iter().map(|o| (*o).to_owned()).collect()
    }

    fn filled(status: &Status) -> Form {
        let outputs: Vec<_> = status.outputs.iter().map(|o| o.name.clone()).collect();
        let mut form = Form::default();
        form.fill(Some(status), &outputs);
        form
    }

    const NONE: &BTreeSet<Field> = &BTreeSet::new();

    /// The user's edit: turn off pointer input.
    fn pointer_off(form: &Form) -> Settings {
        Settings {
            pointer: false,
            ..form.loaded().cloned().expect("filled")
        }
    }

    #[test]
    fn settings_wait_for_either_edited_monitor_to_finish_reconfiguring() {
        let mut st = status(&[with_fps("DP-1", 10), with_fps("HDMI-A-1", 20)]);
        let form = filled(&st);
        st.outputs.push(OutputStatus {
            name: "DP-2".into(),
            ..OutputStatus::default()
        });
        for (index, expected) in [(1, true), (0, true), (2, false)] {
            st.outputs[index].transition = Some(Transition::Reconfiguring);
            let views = crate::model::merge(&[], Some(&st));
            assert_eq!(form.reconfiguring(&views), expected, "output {index}");
            st.outputs[index].transition = None;
        }
    }

    /// A knob's own command moves only its outputs: «Apply» of another field
    /// then neither repeats the knob's value nor takes it back.
    #[test]
    fn a_knob_commit_moves_own_settings_and_bases() {
        let st = status(&[with_fps("DP-1", 10), with_fps("HDMI-A-1", 10)]);
        let mut form = filled(&st);
        let settings = Settings {
            fps: 70,
            ..form.own()[0].1.clone()
        };
        let knob = vec![("DP-1".to_owned(), settings)];
        let sent = settings_command(Some(&st), &knob, form.bases()).expect("an edit");
        let fps = json!({"monitors": [{"outputs": ["DP-1"], "set": {"fps": 70}}]});
        assert_eq!(asked(&sent), fps);
        form.committed(&knob, &sent);
        assert!(form.mixed().contains(&Field::FrameRate));
        // The frame rate still shows «different» while the user turns off pointer input.
        let still = BTreeSet::from([Field::FrameRate]);
        let edits = form.edits(&pointer_off(&form), &still);
        let sent = settings_command(Some(&st), &edits, form.bases()).expect("an edit");
        assert_eq!(
            asked(&sent),
            json!({"wallpapers": [{"wallpaper": "scene", "set": {"mouse": false}}]})
        );
    }

    #[test]
    fn the_form_is_changed_only_by_what_reaches_the_wire() {
        let form = filled(&status(&[with_fps("DP-1", 10)]));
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
            ..loaded
        };
        assert!(form.changed(&divisor, NONE));
        let mut on_divisor = with_fps("DP-1", 10);
        divisor.write_to(&mut on_divisor);
        let form = filled(&status(&[on_divisor]));
        assert!(!form.changed(&Settings { fps: 99, ..divisor }, NONE));
        // A form filled without an assignment edits nothing.
        let mut empty = status(&[with_fps("DP-1", 10)]);
        empty.outputs[0].desired = None;
        assert!(filled(&empty).own().is_empty());
    }

    /// The person edits config.toml while the form has an unsaved change: the
    /// save asks for that change alone.
    #[test]
    fn a_save_keeps_what_was_changed_elsewhere_meanwhile() {
        let form = filled(&status(&[with_fps("DP-1", 10)]));
        let later = status(&[with_fps("DP-1", 77)]);
        let edits = form.edits(&pointer_off(&form), NONE);
        let sent = settings_command(Some(&later), &edits, form.bases()).expect("an edit");
        assert_eq!(
            asked(&sent),
            json!({"wallpapers": [{"wallpaper": "scene", "set": {"mouse": false}}]})
        );
    }

    /// Two checked monitors with different wallpapers and frame rates; the
    /// user sets 30 fps for both: one key, and nothing about the pointer.
    #[test]
    fn a_frame_rate_change_on_two_monitors_changes_only_fps() {
        let hdmi = Assignment {
            pointer: Some(false),
            ..with_fps("HDMI-A-1", 60)
        };
        let mut dp = Assignment::new("DP-1", "/w/other");
        dp.fps = Some(24);
        let st = status(&[hdmi, dp]);
        let form = filled(&st);
        assert!(form.mixed().contains(&Field::FrameRate));
        assert!(form.mixed().contains(&Field::Pointer));
        let edited = Settings {
            fps: 48,
            ..form.loaded().cloned().expect("filled")
        };
        let mut still = form.mixed().clone();
        still.remove(&Field::FrameRate);
        let edits = form.edits(&edited, &still);
        let sent = settings_command(Some(&st), &edits, form.bases()).expect("an edit");
        assert_eq!(
            asked(&sent),
            json!({"monitors": [{"outputs": ["DP-1", "HDMI-A-1"], "set": {"fps": 48}}]})
        );
    }

    #[test]
    fn the_form_knows_the_monitors_it_edits() {
        let form = filled(&status(&[with_fps("DP-1", 10), with_fps("DP-2", 20)]));
        assert!(form.is_for(&names(&["DP-1", "DP-2"])));
        assert!(!form.is_for(&names(&["DP-2"])));
        assert!(form.contains_outputs(&names(&["DP-2"])));
        assert!(!form.contains_outputs(&names(&["DP-2", "DP-3"])));
        assert!(!form.contains_outputs(&names(&[])));
    }

    /// «Apply» sent the frame rate, and the user went on with the pointer before
    /// the answer; meanwhile the person's editor changed the placement.
    #[test]
    fn an_edit_made_before_the_answer_waits_for_the_next_apply() {
        let outputs = names(&["DP-1"]);
        let mut form = filled(&status(&[with_fps("DP-1", 10)]));
        let edited = Settings {
            fps: 48,
            ..pointer_off(&form)
        };
        let answer = Assignment {
            fit: wlr_control::protocol::Fit::Contain,
            ..with_fps("DP-1", 48)
        };
        let answer = status(&[answer]);
        let shown = form.follow(Some(&answer), &outputs, Some((&edited, NONE)));
        assert!(shown.dirty, "the pointer waits");
        assert_eq!((shown.settings.fps, shown.settings.pointer), (48, false));
        assert_eq!(
            shown.settings.fit.mode,
            wlr_control::protocol::Fit::Contain,
            "a field nobody touched here"
        );
        let edits = form.edits(&shown.settings, &shown.mixed);
        let sent = settings_command(Some(&answer), &edits, form.bases()).expect("an edit");
        assert_eq!(
            asked(&sent),
            json!({"wallpapers": [{"wallpaper": "scene", "set": {"mouse": false}}]})
        );
        // The answer has all of it: nothing waits.
        let all = Assignment {
            pointer: Some(false),
            ..with_fps("DP-1", 48)
        };
        let shown = form.follow(
            Some(&status(&[all])),
            &outputs,
            Some((&shown.settings, NONE)),
        );
        assert!(!shown.dirty);
    }
}
