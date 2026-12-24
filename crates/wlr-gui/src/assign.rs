//! What the user picked, as assignments to edit ([`crate::change`]).
//!
//! A chosen wallpaper goes over what each monitor shows: the settings of the
//! monitor stay, those of the wallpaper are its own in the settings file. The
//! manager decides which monitors share a display process (decision
//! `gui/no-groups-in-ui`).

use std::path::{Path, PathBuf};

use wlr_control::protocol::{
    Assignment, FpsMode, OutputPower, PowerMode, PowerPolicy, PresentationMode, Status, VideoColor,
};

use crate::{catalog::scan::CatalogEntry, change::Edit, limits::clamp_fps};

/// A wallpaper the user wants on some outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyChoice {
    /// Absolute project directory (the base project when applying a preset).
    pub project: PathBuf,
    /// Preset project applied over `project`, if the user picked a preset.
    pub preset: Option<PathBuf>,
    /// Target outputs (at least one).
    pub outputs: Vec<String>,
}

impl ApplyChoice {
    /// The catalog's `entry` for `outputs`. A preset goes over its installed
    /// base project.
    pub fn of(entry: &CatalogEntry, outputs: Vec<String>) -> Self {
        let (project, preset) = match entry.preset_base() {
            Some(base) => (base.to_owned(), Some(entry.dir.clone())),
            None => (entry.dir.clone(), None),
        };
        Self {
            project,
            preset,
            outputs,
        }
    }
}

/// Why there is nothing to ask for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssignError {
    /// No output selected.
    #[error("no output selected")]
    NoOutputs,
    /// The output has no assignment to change.
    #[error("output {0} has no wallpaper assigned")]
    NoAssignment(String),
}

/// Puts `choice` on its outputs, each over what it shows in `status`.
///
/// # Errors
///
/// [`AssignError::NoOutputs`].
pub fn apply(status: Option<&Status>, choice: &ApplyChoice) -> Result<Edit, AssignError> {
    if choice.outputs.is_empty() {
        return Err(AssignError::NoOutputs);
    }
    let wanted = choice.outputs.iter().map(|output| {
        let shown = settings_base(status, output);
        let mut wanted = shown.unwrap_or_else(|| Assignment::new(output, PathBuf::new()));
        if wanted.project != choice.project || wanted.preset != choice.preset {
            wanted.properties.clear();
        }
        wanted.project.clone_from(&choice.project);
        wanted.preset.clone_from(&choice.preset);
        wanted
    });
    Ok(Edit::choice(wanted.collect(), |output| {
        settings_base(status, output)
    }))
}

/// Display settings of one output, as edited on the monitor page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Frame-rate cap in `FPS_RANGE` (`cap`: the exact average limit).
    pub fps: u32,
    /// How the frame rate relates to the refresh rate.
    pub fps_mode: FpsMode,
    /// Refreshes per frame 1..=8 in `refresh-divisor`.
    pub divisor: u8,
    /// Frame pacing.
    pub presentation: PresentationMode,
    /// Allow this wallpaper to receive mouse input when the manager also allows it.
    pub pointer: bool,
    /// Color conversion of Video wallpapers.
    pub video_color: VideoColor,
    /// Policy while windows cover almost the whole output.
    pub occluded: PowerPolicy,
    /// Policy while a fullscreen window covers the output.
    pub fullscreen: PowerPolicy,
    /// Placement on the monitor.
    pub fit: crate::fit::FitChoice,
}

/// A policy as the form edits it: `fps` only with `reduce` (the hidden
/// slider value of another mode is dropped) and within `FPS_RANGE`, then in
/// the protocol's canonical form ([`PowerPolicy::canonical`]).
pub(crate) fn edited_policy(policy: PowerPolicy) -> PowerPolicy {
    match policy.mode {
        PowerMode::Reduce => PowerPolicy {
            mode: PowerMode::Reduce,
            fps: policy.fps.map(clamp_fps),
        }
        .canonical(),
        mode @ (PowerMode::Off | PowerMode::Pause) => PowerPolicy { mode, fps: None },
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fps: Assignment::DEFAULT_FPS,
            fps_mode: FpsMode::Cap,
            divisor: 1,
            presentation: PresentationMode::Source,
            pointer: Assignment::DEFAULT_POINTER,
            video_color: VideoColor::Gpu,
            occluded: OutputPower::DEFAULT_OCCLUDED.canonical(),
            fullscreen: OutputPower::DEFAULT_FULLSCREEN.canonical(),
            fit: crate::fit::FitChoice::default(),
        }
    }
}

impl Settings {
    /// The settings an assignment currently has (defaults for absent fields).
    pub fn of(assignment: &Assignment) -> Self {
        let power = assignment.power.clone().unwrap_or_default();
        Self {
            fps: assignment.fps.unwrap_or(Assignment::DEFAULT_FPS),
            fps_mode: assignment.fps_mode.clone(),
            divisor: assignment.divisor.unwrap_or(1),
            presentation: assignment
                .presentation_mode
                .clone()
                .unwrap_or(PresentationMode::Source),
            pointer: assignment.pointer_or_default(),
            video_color: assignment.video_color.clone(),
            occluded: edited_policy(power.occluded_or_default()),
            fullscreen: edited_policy(power.fullscreen_or_default()),
            fit: crate::fit::FitChoice::of(assignment),
        }
    }

    /// Writes these settings into `assignment`, keeping its other fields.
    pub fn write_to(&self, assignment: &mut Assignment) {
        assignment.fps_mode = self.fps_mode.clone();
        // Refresh-divisor carries `divisor` and cap carries `fps`.
        match self.fps_mode {
            FpsMode::RefreshDivisor => {
                assignment.fps = None;
                assignment.divisor = Some(self.divisor.clamp(1, 8));
            }
            FpsMode::Cap => {
                assignment.fps = Some(clamp_fps(self.fps));
                assignment.divisor = None;
            }
        }
        assignment.presentation_mode = Some(self.presentation.clone());
        assignment.pointer = (!self.pointer).then_some(false);
        assignment.video_color = self.video_color.clone();
        assignment.power = Some(OutputPower {
            occluded: Some(edited_policy(self.occluded.clone())),
            fullscreen: Some(edited_policy(self.fullscreen.clone())),
        });
        self.fit.write_to(assignment);
        normalize(assignment);
    }
}

impl Settings {
    /// Whether `self` and `other` send the same assignment when written over
    /// `base` (the form's base assignment; a fresh one when `None`): compared
    /// in the protocol's canonical form, so a field the wire does not carry
    /// (the cap in `refresh-divisor`, the slider of a `pause` policy) is no
    /// change.
    pub fn same_on_wire(&self, other: &Self, base: Option<&Assignment>) -> bool {
        let written = |settings: &Self| {
            let mut assignment = base
                .cloned()
                .unwrap_or_else(|| Assignment::new(String::new(), PathBuf::new()));
            settings.write_to(&mut assignment);
            assignment
        };
        written(self) == written(other)
    }
}

/// The assignment the settings of `output` are edited over: its desired one.
pub fn settings_base(status: Option<&Status>, output: &str) -> Option<Assignment> {
    status?
        .outputs
        .iter()
        .find(|o| o.name == output)
        .and_then(|o| o.desired.clone())
}

/// In place [`Assignment::canonical`]: values equal to their protocol
/// defaults are left out, including the enabled pointer switch.
pub fn normalize(assignment: &mut Assignment) {
    let owned = std::mem::replace(assignment, Assignment::new(String::new(), PathBuf::new()));
    *assignment = owned.canonical();
}

/// The directory a user sees as "the wallpaper" of an assignment: its preset, else its project.
pub fn shown_dir(assignment: &Assignment) -> &Path {
    assignment.preset.as_deref().unwrap_or(&assignment.project)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wlr_control::protocol::{OutputStatus, PropertyValue};

    use super::*;
    use crate::test_support::asked;

    #[test]
    fn absent_settings_read_as_the_protocol_defaults() {
        let settings = Settings::of(&Assignment::new("DP-1", "/w/scene"));
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.fps, Assignment::DEFAULT_FPS);
        assert_eq!(
            settings.occluded.reduce_fps(),
            OutputPower::DEFAULT_OCCLUDED.reduce_fps()
        );
        assert_eq!(settings.fullscreen, OutputPower::DEFAULT_FULLSCREEN);
        // The defaults are not written back.
        let mut assignment = Assignment::new("DP-1", "/w/scene");
        settings.write_to(&mut assignment);
        assert_eq!(assignment, Assignment::new("DP-1", "/w/scene").canonical());
    }

    fn configured(output: &str) -> Assignment {
        Assignment {
            fps: Some(60),
            pointer: Some(false),
            ..Assignment::new(output, "/w/old")
        }
    }

    fn status_with(outputs: Vec<(&str, Option<Assignment>)>) -> Status {
        let outputs = outputs.into_iter().map(|(name, desired)| OutputStatus {
            name: name.into(),
            desired,
            ..OutputStatus::default()
        });
        Status {
            outputs: outputs.collect(),
            ..crate::test_support::empty_status()
        }
    }

    fn choice(project: &str, outputs: &[&str]) -> ApplyChoice {
        ApplyChoice {
            project: project.into(),
            preset: None,
            outputs: outputs.iter().map(|o| (*o).to_owned()).collect(),
        }
    }

    /// One change names the wallpaper for both monitors, and nothing else: each
    /// keeps its settings, also the one that had no wallpaper.
    #[test]
    fn a_wallpaper_for_two_monitors_is_asked_for_by_name_alone() {
        let status = status_with(vec![("A", Some(configured("A"))), ("B", None)]);
        let edit = apply(Some(&status), &choice("/w/new", &["A", "B"])).expect("an edit");
        assert_eq!(
            asked(&edit),
            json!({"monitors": [{"outputs": ["A", "B"], "set": {"wallpaper": "new"}}]})
        );
        let preset = ApplyChoice {
            preset: Some("/w/night".into()),
            ..choice("/w/old", &["A"])
        };
        let edit = apply(Some(&status), &preset).expect("an edit");
        assert_eq!(
            asked(&edit),
            json!({"monitors": [{"outputs": ["A"], "set": {"wallpaper": "night"}}]})
        );
        assert_eq!(
            apply(None, &choice("/w/new", &[])),
            Err(AssignError::NoOutputs)
        );
    }

    /// Values typed for another wallpaper do not go to the new one.
    #[test]
    fn own_values_stay_only_with_the_same_wallpaper() {
        let mut old = configured("A");
        let value = PropertyValue::Number(2.0);
        old.properties.insert("rays".into(), value);
        let status = status_with(vec![("A", Some(old))]);
        for (project, kept) in [("/w/old", 1), ("/w/new", 0)] {
            let edit = apply(Some(&status), &choice(project, &["A"])).expect("an edit");
            let wanted = crate::test_support::of(&edit, "A");
            assert_eq!(wanted.properties.len(), kept, "{project}");
        }
    }

    #[test]
    fn a_policy_and_a_divisor_are_written_in_the_form_of_the_protocol() {
        let settings = Settings {
            fps: Assignment::DEFAULT_FPS,
            video_color: VideoColor::Cpu,
            fullscreen: PowerPolicy::reduce(5),
            occluded: PowerPolicy::reduce(PowerPolicy::DEFAULT_REDUCE_FPS),
            ..Settings::of(&configured("DP-1"))
        };
        let mut written = configured("DP-1");
        settings.write_to(&mut written);
        assert_eq!(written.fps, None);
        assert_eq!(written.video_color, VideoColor::Cpu);
        let power = written.power.clone().expect("a fullscreen policy");
        assert_eq!(power.occluded, None, "reduce 15 is the default");
        assert_eq!(power.fullscreen, Some(PowerPolicy::reduce(5)));

        let divisor = Settings {
            fps_mode: FpsMode::RefreshDivisor,
            divisor: 2,
            ..settings.clone()
        };
        divisor.write_to(&mut written);
        assert_eq!((written.fps, written.divisor), (None, Some(2)));
        settings.write_to(&mut written);
        assert_eq!(written.divisor, None, "divisor only with refresh-divisor");
    }
}
