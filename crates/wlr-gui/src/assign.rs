//! Building manager requests from what the user picked.
//!
//! The GUI builds one `set-assignment` for the selected monitors from the
//! current status. A wallpaper change keeps per-monitor settings and resets
//! wallpaper-specific settings. The manager decides which monitors share a
//! display process (decision `gui/no-groups-in-ui`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use wlr_control::protocol::{
    Assignment, Dependency, FpsMode, OutputAssignments, OutputPower, PowerMode, PowerPolicy,
    PresentationMode, Request, Status, VideoColor,
};

use crate::{
    catalog::{
        project::ProjectType,
        scan::{self, CatalogEntry},
    },
    limits::clamp_fps,
};

/// A wallpaper the user wants on some outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyChoice {
    /// Absolute project directory (the base project when applying a preset).
    pub project: PathBuf,
    /// Preset project applied over `project`, if the user picked a preset.
    pub preset: Option<PathBuf>,
    /// Dependency roots for a preset project.
    pub dependencies: Vec<Dependency>,
    /// Wallpaper Engine assets directory found in the Steam library.
    pub assets: Option<PathBuf>,
    /// Target outputs (at least one).
    pub outputs: Vec<String>,
    /// What the engine reported about the wallpaper (`inspect`), when known.
    pub content: Option<Content>,
}

impl ApplyChoice {
    /// The catalog's `entry` for `outputs`. A preset goes over its installed
    /// base project; `entries` is the catalog it is looked up in.
    pub fn of(
        entry: &CatalogEntry,
        entries: &[CatalogEntry],
        assets: Option<PathBuf>,
        outputs: Vec<String>,
        content: Option<Content>,
    ) -> Self {
        let base = (entry.meta.kind == ProjectType::Preset)
            .then_some(entry.meta.dependency.as_deref())
            .flatten()
            .and_then(|id| scan::find_dependency(entries, id));
        let (project, preset) = match base {
            Some(base) => (base.dir.clone(), Some(entry.dir.clone())),
            None => (entry.dir.clone(), None),
        };
        Self {
            project,
            preset,
            dependencies: scan::dependencies_of(entry, entries),
            assets,
            outputs,
            content,
        }
    }
}

/// The parts of `inspect` that decide which assignment fields apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Content {
    /// It takes pointer input (`capabilities.pointer`).
    pub pointer: bool,
    /// Placement modes it takes (`capabilities.fit`).
    pub fit: crate::fit::Takes,
}

impl Content {
    /// From an `inspect` result.
    pub fn of(inspect: &wlr_control::protocol::Inspect) -> Self {
        Self {
            pointer: crate::capability::pointer_available(Some(inspect)),
            fit: crate::fit::Takes::of(&inspect.capabilities.fit),
        }
    }
}

/// Why a request cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssignError {
    /// No output selected.
    #[error("no output selected")]
    NoOutputs,
    /// The output has no assignment to change.
    #[error("output {0} has no wallpaper assigned")]
    NoAssignment(String),
    /// An output name the protocol refuses (or a repeated one).
    #[error("{0}")]
    BadOutput(String),
}

/// The request that puts `choice` on its outputs: one `set-assignment` whose
/// map names every chosen output with the same wallpaper. Each output keeps its
/// per-monitor settings. A new output inherits the Steam assets directory from
/// another assignment. The current assignment of each output (`null` for none)
/// goes into `expected_assignment`. The manager groups outputs itself when
/// it can; the window does not know (decision `gui/protocol-2-monitors-page`).
///
/// # Errors
///
/// [`AssignError::NoOutputs`], [`AssignError::BadOutput`].
pub fn apply_request(
    status: Option<&Status>,
    choice: &ApplyChoice,
) -> Result<Request, AssignError> {
    if choice.outputs.is_empty() {
        return Err(AssignError::NoOutputs);
    }
    let assignments: Vec<Assignment> = choice
        .outputs
        .iter()
        .map(|output| {
            let mut assignment = base_assignment(status, output);
            put_wallpaper(&mut assignment, choice);
            // Trusted worker and browser paths are the manager's, from its
            // installation (decision `packaging/worker-paths-install-property`).
            normalize(&mut assignment);
            assignment
        })
        .collect();
    let expected = crate::precondition::Bases::of(status, &choice.outputs);
    set_assignment(assignments, Some(&expected))
}

/// Puts the chosen wallpaper into `assignment`, keeping per-monitor settings.
/// Properties and the pointer switch belong to the wallpaper.
fn put_wallpaper(assignment: &mut Assignment, choice: &ApplyChoice) {
    if assignment.project != choice.project || assignment.preset != choice.preset {
        assignment.properties.clear();
        assignment.pointer = None;
    }
    assignment.project.clone_from(&choice.project);
    assignment.preset.clone_from(&choice.preset);
    assignment.dependencies.clone_from(&choice.dependencies);
    if assignment.assets.is_none() {
        assignment.assets.clone_from(&choice.assets);
    }
    if let Some(content) = choice.content {
        fit_content(assignment, content);
    }
}

/// Keeps pointer and placement settings that apply to the wallpaper.
fn fit_content(assignment: &mut Assignment, content: Content) {
    if !content.pointer {
        assignment.pointer = None;
    }
    crate::fit::follow_content(assignment, content.fit);
}

/// One `set-assignment` of `assignments` (each keyed by its own output);
/// `expected` goes in as `expected_assignment` ([`crate::precondition::stamp`]).
pub(crate) fn set_assignment(
    assignments: Vec<Assignment>,
    expected: Option<&crate::precondition::Bases>,
) -> Result<Request, AssignError> {
    if assignments.is_empty() {
        return Err(AssignError::NoOutputs);
    }
    let mut request = Request::SetAssignment {
        assignments: OutputAssignments::new(assignments)
            .map_err(|e| AssignError::BadOutput(e.to_string()))?,
        expected_assignment: None,
        wallpapers: BTreeMap::new(),
    };
    crate::precondition::stamp(&mut request, expected);
    Ok(request)
}

/// Runs `edit` over every assignment in a `set-assignment` request.
/// `edit` must not change `output` (the map key):
/// an edit that does is dropped.
pub fn edit_assignments(request: &mut Request, mut edit: impl FnMut(&mut Assignment)) {
    if let Request::SetAssignment { assignments, .. } = request {
        let mut map: BTreeMap<String, Assignment> = assignments.clone().into();
        map.values_mut().for_each(&mut edit);
        if let Ok(edited) = OutputAssignments::try_from(map) {
            *assignments = edited;
        }
    }
}

/// The assignments in a `set-assignment` request.
pub fn assignments_of(request: &Request) -> Vec<&Assignment> {
    match request {
        Request::SetAssignment { assignments, .. } => assignments.iter().collect(),
        _ => Vec::new(),
    }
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

/// The request that stores `settings` for `output` alone ([`settings_request_for`]
/// with one output).
///
/// # Errors
///
/// As [`settings_request_for`].
pub fn settings_request(
    status: Option<&Status>,
    output: &str,
    settings: &Settings,
    base: Option<&crate::precondition::Base>,
) -> Result<Request, AssignError> {
    let bases = base.map(|base| crate::precondition::Bases::one(output, base.clone()));
    settings_request_for(
        status,
        &[(output.to_owned(), settings.clone())],
        bases.as_ref(),
    )
}

/// The one request that stores the settings of several outputs: each written
/// over that output's own assignment ([`settings_base`]) — one
/// `set-assignment` whose map names every output (decision
/// `gui/protocol-2-monitors-page`). It carries `bases` (the assignments the form
/// was filled from) as `expected_assignment` ([`crate::precondition`]).
///
/// # Errors
///
/// [`AssignError::NoOutputs`] for no output, [`AssignError::NoAssignment`]
/// when an output has no assignment.
pub fn settings_request_for(
    status: Option<&Status>,
    edits: &[(String, Settings)],
    bases: Option<&crate::precondition::Bases>,
) -> Result<Request, AssignError> {
    let assignments = edits
        .iter()
        .map(|(output, settings)| {
            let mut assignment = settings_base(status, output)
                .ok_or_else(|| AssignError::NoAssignment(output.clone()))?;
            settings.write_to(&mut assignment);
            Ok(assignment)
        })
        .collect::<Result<Vec<_>, AssignError>>()?;
    set_assignment(assignments, bases)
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

/// The assignment a new wallpaper goes over: the output's current one
/// ([`settings_base`]), or a new one that inherits the Steam assets directory
/// of another assignment. Worker and browser paths are the manager's own
/// (decision `packaging/worker-paths-install-property`).
fn base_assignment(status: Option<&Status>, output: &str) -> Assignment {
    if let Some(existing) = settings_base(status, output) {
        return existing;
    }
    let mut fresh = Assignment::new(output, PathBuf::new());
    if let Some(donor) = status
        .map_or(&[][..], |s| &s.outputs)
        .iter()
        .filter_map(|o| o.desired.as_ref())
        .find(|a| a.assets.is_some())
    {
        fresh.assets.clone_from(&donor.assets);
    }
    fresh
}

/// The directory a user sees as "the wallpaper" of an assignment: its preset, else its project.
pub fn shown_dir(assignment: &Assignment) -> &Path {
    assignment.preset.as_deref().unwrap_or(&assignment.project)
}

/// Dependency roots for a preset project: `[[id, root]]` when the base is known.
pub fn dependencies_for(dependency: Option<(&str, &Path)>) -> Vec<Dependency> {
    dependency
        .map(|(id, root)| {
            vec![Dependency {
                id: id.to_owned(),
                root: root.to_owned(),
            }]
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{OutputStatus, PauseState, Stage};

    use super::*;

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
        normalize(&mut assignment);
        assert_eq!(assignment.power, None);
        assert_eq!(assignment.fps, None);
        assert!(settings.pointer);
        assert_eq!(assignment.pointer, None);
    }

    /// An off pointer switch and an empty `web` object survive a save
    /// (`Assignment::canonical`, decision `protocol/assignment-precondition`).
    #[test]
    fn pointer_off_and_empty_web_survive_a_save() {
        let mut a = configured("DP-1");
        a.pointer = Some(false);
        a.web = Some(wlr_control::protocol::WebSettings::default());
        let status = status_with(vec![("DP-1", Some(a.clone()))]);
        let settings = Settings {
            fps: 70,
            ..Settings::of(&a)
        };
        let assignment =
            crate::test_support::single(settings_request(Some(&status), "DP-1", &settings, None));
        assert_eq!(assignment.pointer, Some(false));
        assert_eq!(
            assignment.web,
            Some(wlr_control::protocol::WebSettings::default())
        );
        assert_eq!(assignment.fps, Some(70));
    }

    fn status_with(outputs: Vec<(&str, Option<Assignment>)>) -> Status {
        Status {
            revision: 3,
            outputs: outputs
                .into_iter()
                .map(|(name, desired)| OutputStatus {
                    last_rejected: None,
                    audio: None,
                    name: name.into(),
                    stage: Stage::Active,
                    enabled: true,
                    paused: PauseState::default(),
                    confirmed: desired.clone(),
                    desired,
                    last_failure: None,
                    recovery: None,
                    generation: Some(1),
                    power: None,
                    applied_interval_ms: None,
                    applied_hz: None,
                    transition: None,
                    ..Default::default()
                })
                .collect(),
            ..crate::test_support::empty_status()
        }
    }

    fn configured(output: &str) -> Assignment {
        let mut a = Assignment::new(output, "/w/old");
        a.fps = Some(60);
        a.assets = Some("/steam/assets".into());
        a
    }

    /// The request of a choice.
    fn apply_one(status: Option<&Status>, choice: &ApplyChoice) -> Result<Request, AssignError> {
        apply_request(status, choice)
    }

    fn choice(outputs: &[&str]) -> ApplyChoice {
        ApplyChoice {
            project: "/w/new".into(),
            preset: None,
            dependencies: Vec::new(),
            assets: Some("/steam/assets".into()),
            outputs: outputs.iter().map(|o| (*o).to_owned()).collect(),
            content: None,
        }
    }

    #[test]
    fn single_output_keeps_its_settings() {
        let status = status_with(vec![("DP-1", Some(configured("DP-1")))]);
        let assignment = crate::test_support::single(apply_one(Some(&status), &choice(&["DP-1"])));
        assert_eq!(assignment.project, PathBuf::from("/w/new"));
        assert_eq!(assignment.fps, Some(60));
        assert_eq!(assignment.assets, Some("/steam/assets".into()));
    }

    #[test]
    fn new_wallpaper_drops_properties_and_pointer_but_reapply_keeps_them() {
        let mut old = configured("DP-1");
        old.pointer = Some(false);
        old.properties.insert(
            "speed".into(),
            wlr_control::protocol::PropertyValue::Number(2.0),
        );
        old.preset = Some("/w/old-preset".into());
        let same = ApplyChoice {
            project: old.project.clone(),
            preset: old.preset.clone(),
            ..choice(&["DP-1"])
        };
        let new_project = ApplyChoice {
            project: "/w/new".into(),
            ..same.clone()
        };
        let new_preset = ApplyChoice {
            preset: Some("/w/new-preset".into()),
            ..same.clone()
        };
        let status = status_with(vec![("DP-1", Some(old))]);
        for choice in [&new_project, &new_preset] {
            let assignment = crate::test_support::single(apply_one(Some(&status), choice));
            assert!(assignment.properties.is_empty());
            assert_eq!(assignment.pointer, None);
        }
        let assignment = crate::test_support::single(apply_one(Some(&status), &same));
        assert_eq!(
            assignment.properties.len(),
            1,
            "same wallpaper keeps user values"
        );
        assert_eq!(assignment.pointer, Some(false));
    }

    #[test]
    fn new_output_inherits_assets() {
        let status = status_with(vec![("DP-1", Some(configured("DP-1")))]);
        let a = crate::test_support::single(apply_one(Some(&status), &choice(&["HDMI-A-1"])));
        assert_eq!(a.output, "HDMI-A-1");
        assert_eq!(a.assets, Some("/steam/assets".into()));
        assert_eq!(a.fps, None, "fresh assignment uses defaults");
    }

    fn kind(request: &Request) -> String {
        serde_json::to_value(request).expect("serializes")["type"]
            .as_str()
            .expect("tagged")
            .to_owned()
    }

    /// A web wallpaper on two monitors (in train H the "desk" pair): one
    /// `set-assignment` naming both monitors, nothing refused or dropped by
    /// the window — the Web settings travel as they are.
    #[test]
    fn a_web_wallpaper_on_two_monitors_is_one_set_assignment() {
        let mut web = configured("eDP-1");
        web.web = Some(wlr_control::protocol::WebSettings {
            timezone: Some("Asia/Yekaterinburg".into()),
            renderer_policy: None,
        });
        let mut second = web.clone();
        second.output = "HDMI-A-1".into();
        let status = status_with(vec![("eDP-1", Some(web)), ("HDMI-A-1", Some(second))]);
        let request =
            apply_request(Some(&status), &choice(&["eDP-1", "HDMI-A-1"])).expect("no refusal");
        assert_eq!(kind(&request), "set-assignment");
        for output in ["eDP-1", "HDMI-A-1"] {
            let assignment = crate::test_support::of(&request, output);
            assert_eq!(assignment.project, PathBuf::from("/w/new"));
            assert!(assignment.web.is_some(), "kept: {assignment:?}");
        }
    }

    /// «Apply» to two monitors is ONE `set-assignment` whose map names both
    /// (the same wallpaper repeated, each over its own settings), with the
    /// `expected_assignment` of each — `null` for the monitor without one.
    /// The manager decides whether they share a process.
    #[test]
    fn apply_to_two_monitors_is_one_set_assignment_with_both_and_expected_for_each() {
        let status = status_with(vec![("A", Some(configured("A"))), ("B", None)]);
        let request = apply_request(Some(&status), &choice(&["A", "B"])).expect("request");
        let Request::SetAssignment {
            assignments,
            expected_assignment,
            ..
        } = &request
        else {
            panic!("one set-assignment expected, got {request:?}");
        };
        assert_eq!(
            assignments.outputs().collect::<Vec<_>>(),
            ["A", "B"],
            "both monitors in one map"
        );
        let a = assignments.get("A").expect("A");
        let b = assignments.get("B").expect("B");
        assert_eq!(
            (a.project.as_path(), a.fps),
            (Path::new("/w/new"), Some(60))
        );
        assert_eq!((b.project.as_path(), b.fps), (Path::new("/w/new"), None));
        assert_eq!(b.assets, Some("/steam/assets".into()));
        let expected = expected_assignment.as_ref().expect("expected for each");
        assert_eq!(expected.get("A"), Some(&Some(configured("A"))));
        assert_eq!(expected.get("B"), Some(&None), "B had none: null");
        let wire = serde_json::to_value(&request).expect("serializes");
        assert!(wire["expected_assignment"]["B"].is_null());
        assert_eq!(
            apply_request(None, &choice(&[])),
            Err(AssignError::NoOutputs)
        );
    }

    #[test]
    fn per_kind_fields_follow_what_the_engine_reported() {
        let mut video = Assignment::new("A", "/w/video");
        video.pointer = Some(false);
        let reapply = ApplyChoice {
            project: video.project.clone(),
            content: Some(Content {
                pointer: false,
                fit: crate::fit::Takes::Uninspected,
            }),
            ..choice(&["A"])
        };
        let status = status_with(vec![("A", Some(video))]);
        let assignment = crate::test_support::single(apply_one(Some(&status), &reapply));
        assert_eq!(assignment.pointer, None, "Video takes no pointer");
        // No worker paths on the wire at all: the manager owns them (decision `packaging/worker-paths-install-property`).
        let wire = serde_json::to_value(&*assignment).unwrap();
        assert!(wire.get("shader_worker").is_none() && wire.get("script_worker").is_none());
    }

    #[test]
    fn settings_change_and_defaults_are_not_written() {
        let status = status_with(vec![("DP-1", Some(configured("DP-1")))]);
        let mut settings = Settings::of(&configured("DP-1"));
        assert_eq!(settings.fps, 60);
        settings.fps = Assignment::DEFAULT_FPS;
        settings.fps_mode = FpsMode::Cap;
        settings.video_color = VideoColor::Cpu;
        settings.fullscreen = PowerPolicy {
            mode: PowerMode::Reduce,
            fps: Some(5),
        };
        settings.occluded = PowerPolicy {
            mode: PowerMode::Reduce,
            fps: Some(PowerPolicy::DEFAULT_REDUCE_FPS),
        };
        let assignment =
            crate::test_support::single(settings_request(Some(&status), "DP-1", &settings, None));
        assert_eq!(assignment.fps, None);
        assert_eq!(assignment.fps_mode, FpsMode::Cap);
        assert_eq!(assignment.presentation_mode, None);
        assert_eq!(assignment.video_color, VideoColor::Cpu);
        let power = assignment
            .power
            .clone()
            .expect("non-default fullscreen policy");
        assert_eq!(
            power.occluded, None,
            "reduce 15 is the default and is not written"
        );
        assert_eq!(
            power.fullscreen,
            Some(PowerPolicy {
                mode: PowerMode::Reduce,
                fps: Some(5)
            })
        );
        assert_eq!(Settings::of(&assignment).fullscreen.fps, Some(5));

        assert_eq!(
            settings_request(Some(&status), "HDMI-A-1", &settings, None),
            Err(AssignError::NoAssignment("HDMI-A-1".into()))
        );
    }

    #[test]
    fn refresh_divisor_is_sent_as_divisor_and_never_with_fps() {
        let status = status_with(vec![("DP-1", Some(configured("DP-1")))]);
        let settings = Settings {
            fps_mode: FpsMode::RefreshDivisor,
            divisor: 2,
            ..Settings::of(&configured("DP-1"))
        };
        let assignment =
            crate::test_support::single(settings_request(Some(&status), "DP-1", &settings, None));
        assert_eq!((assignment.fps, assignment.divisor), (None, Some(2)));
        assert_eq!(Settings::of(&assignment).divisor, 2);
        let back = Settings {
            fps_mode: FpsMode::Cap,
            ..Settings::of(&assignment)
        };
        let mut cap = (*assignment).clone();
        back.write_to(&mut cap);
        assert_eq!(cap.divisor, None, "divisor only with refresh-divisor");
    }

    #[test]
    fn preset_dependencies() {
        assert!(dependencies_for(None).is_empty());
        let deps = dependencies_for(Some(("555", Path::new("/w/555"))));
        assert_eq!(deps[0].id, "555");
    }
}
