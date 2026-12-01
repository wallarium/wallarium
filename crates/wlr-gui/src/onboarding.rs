//! First run: what the library looks like to a new user, whether the setup
//! wizard opens, its steps, the recommended first wallpapers and the request
//! that puts one on a monitor.
//!
//! Plain logic without the toolkit; the window (`wallarium-picker`, module
//! `onboarding_ui`) shows it. Behaviour: `docs/behavior/app.md`, «Первый запуск».

use std::path::{Path, PathBuf};

use wlr_control::protocol::{Request, StatusV1};

use crate::{
    assign::{self, ApplyChoice, AssignError, Content},
    catalog::{
        compat::Compat,
        project::{ContentRating, ProjectType},
        scan::{CatalogEntry, EntrySource},
        steam::SteamLibraries,
    },
};

/// How many wallpapers the last step recommends.
pub const PICKS: usize = 6;
/// How many not yet checked candidates the wizard asks the engine about at once.
pub const PICK_CANDIDATES: usize = 18;

/// What the library looks like, from the most to the least serious gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LibraryState {
    /// No Steam library on this machine.
    NoSteam,
    /// Steam is there, Wallpaper Engine is not installed in any library.
    NoEngine,
    /// Wallpaper Engine is installed, but the Workshop has no wallpapers
    /// (nothing subscribed, or the subscriptions are not downloaded yet).
    WorkshopEmpty,
    /// Wallpaper Engine with Workshop wallpapers.
    Ready,
}

impl LibraryState {
    /// The state of `steam` given the entries the catalog found.
    pub fn of(steam: &SteamLibraries, entries: &[CatalogEntry]) -> Self {
        if !steam.steam_found() {
            Self::NoSteam
        } else if !steam.engine_found() {
            Self::NoEngine
        } else if !entries.iter().any(|e| e.source == EntrySource::Workshop) {
            Self::WorkshopEmpty
        } else {
            Self::Ready
        }
    }

    /// Code for the window: 0 ready, 1 no Steam, 2 no Wallpaper Engine, 3 Workshop empty.
    pub fn code(self) -> i32 {
        match self {
            Self::Ready => 0,
            Self::NoSteam => 1,
            Self::NoEngine => 2,
            Self::WorkshopEmpty => 3,
        }
    }
}

/// Whether the wizard opens by itself after the first scan: until it was
/// finished or skipped, and again while the catalog has no source at all
/// (no Steam library with Wallpaper Engine content and no own folder) —
/// then the wizard is the place to fix that, and skipping closes it only
/// for this run.
pub fn should_open(setup_done: bool, sources: usize) -> bool {
    !setup_done || sources == 0
}

/// A step of the wizard, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Step {
    /// Found Steam libraries and own folders, with switches and «Add folder».
    Library,
    /// The shared Wallpaper Engine assets: found or chosen, and why they matter.
    Assets,
    /// The monitor the first wallpaper goes to (from `list-outputs`).
    Monitor,
    /// A few supported wallpapers from the catalog, with «Set».
    FirstWallpaper,
}

impl Step {
    /// All steps in order.
    pub const ALL: [Self; 4] = [
        Self::Library,
        Self::Assets,
        Self::Monitor,
        Self::FirstWallpaper,
    ];

    /// Index for the window (0..4).
    pub fn index(self) -> i32 {
        match self {
            Self::Library => 0,
            Self::Assets => 1,
            Self::Monitor => 2,
            Self::FirstWallpaper => 3,
        }
    }

    /// The step at `index`, if any.
    pub fn from_index(index: i32) -> Option<Self> {
        usize::try_from(index)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
    }
}

/// What a button of the wizard did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// Moved to (or stayed on) this step.
    Step(Step),
    /// The wizard is over: mark the setup done and close.
    Finish,
    /// Closed without finishing: mark the setup done too (the user said
    /// «not now»), it reopens from the settings.
    Skip,
}

/// The wizard's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wizard {
    /// Current step.
    pub step: Step,
    /// The monitor chosen on the monitor step.
    pub output: Option<String>,
    /// The chosen recommended wallpaper (project directory).
    pub pick: Option<PathBuf>,
    /// A wallpaper was set from the last step.
    pub applied: bool,
}

impl Default for Wizard {
    fn default() -> Self {
        Self::new()
    }
}

impl Wizard {
    /// A wizard on its first step.
    pub fn new() -> Self {
        Self {
            step: Step::Library,
            output: None,
            pick: None,
            applied: false,
        }
    }

    /// «Next»: the following step; on the last one, finish.
    pub fn advance(&mut self) -> Transition {
        match self.step {
            Step::Library => self.go(Step::Assets),
            Step::Assets => self.go(Step::Monitor),
            Step::Monitor => self.go(Step::FirstWallpaper),
            Step::FirstWallpaper => Transition::Finish,
        }
    }

    /// «Back»: the previous step; the first one stays.
    pub fn back(&mut self) -> Transition {
        match self.step {
            Step::Library | Step::Assets => self.go(Step::Library),
            Step::Monitor => self.go(Step::Assets),
            Step::FirstWallpaper => self.go(Step::Monitor),
        }
    }

    /// A step chosen directly (the step header, or a screenshot script).
    pub fn go(&mut self, step: Step) -> Transition {
        self.step = step;
        Transition::Step(step)
    }

    /// Keeps the chosen monitor if it is still connected, else takes the
    /// first connected one; `None` without monitors.
    pub fn fit_output(&mut self, connected: &[String]) {
        if !self
            .output
            .as_ref()
            .is_some_and(|output| connected.contains(output))
        {
            self.output = connected.first().cloned();
        }
    }

    /// Why «Set» cannot be pressed yet.
    pub fn apply_block(&self, online: bool, busy: bool) -> ApplyBlock {
        if !online {
            ApplyBlock::Offline
        } else if self.output.is_none() {
            ApplyBlock::NoMonitor
        } else if self.pick.is_none() {
            ApplyBlock::NoPick
        } else if busy {
            ApplyBlock::Busy
        } else {
            ApplyBlock::Ready
        }
    }

    /// The wizard's own wallpaper reached the screen. Returns its label for
    /// the success message on the last step.
    pub fn apply_notice<'a>(&mut self, notice: &'a crate::apply_truth::Notice) -> Option<&'a str> {
        use crate::apply_truth::{Kind, Notice};
        if let Notice::Applied {
            kind: Kind::FirstWallpaper,
            label,
        } = notice
        {
            self.applied = true;
            Some(label)
        } else {
            None
        }
    }
}

/// Why the last step cannot set the wallpaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyBlock {
    /// It can.
    Ready,
    /// No connection to the manager.
    Offline,
    /// No monitor known or chosen.
    NoMonitor,
    /// No wallpaper chosen.
    NoPick,
    /// A request is on its way.
    Busy,
}

impl ApplyBlock {
    /// Code for the window: 0 ready, 1 offline, 2 no monitor, 3 no pick, 4 busy.
    pub fn code(self) -> i32 {
        match self {
            Self::Ready => 0,
            Self::Offline => 1,
            Self::NoMonitor => 2,
            Self::NoPick => 3,
            Self::Busy => 4,
        }
    }
}

/// Whether `entry` can be offered to a new user at all: it has a preview to
/// show, is not rated questionable or mature, and is a project of its own (not a preset over
/// another project, not an application).
fn offerable(entry: &CatalogEntry) -> bool {
    entry.meta.preview.is_some()
        && !matches!(
            entry.meta.rating,
            ContentRating::Questionable | ContentRating::Mature
        )
        && matches!(
            entry.meta.kind,
            ProjectType::Scene | ProjectType::Video | ProjectType::Web
        )
}

/// Order of kinds in each round of the recommendations: video and scenes
/// first (they show what live wallpapers are), then Web.
fn kind_rank(kind: ProjectType) -> u8 {
    match kind {
        ProjectType::Video => 0,
        ProjectType::Scene => 1,
        _ => 2,
    }
}

/// Offerable entries that pass `keep`, by title within each kind, the kinds
/// taking turns (video, scene, Web, video, …) so the first few show variety.
fn ranked(entries: &[CatalogEntry], keep: impl Fn(usize) -> bool) -> Vec<usize> {
    let mut by_kind: [Vec<usize>; 3] = Default::default();
    for i in (0..entries.len()).filter(|&i| offerable(&entries[i]) && keep(i)) {
        by_kind[usize::from(kind_rank(entries[i].meta.kind))].push(i);
    }
    for list in &mut by_kind {
        list.sort_by(|&a, &b| {
            let (a, b) = (&entries[a], &entries[b]);
            a.meta
                .title
                .to_lowercase()
                .cmp(&b.meta.title.to_lowercase())
                .then_with(|| a.dir.cmp(&b.dir))
        });
    }
    let longest = by_kind.iter().map(Vec::len).max().unwrap_or(0);
    (0..longest)
        .flat_map(|round| {
            by_kind
                .iter()
                .filter_map(move |list| list.get(round).copied())
        })
        .collect()
}

/// Up to `limit` wallpapers to recommend: the engine said they are fully
/// supported (`inspect`), they have a preview and are not rated 18+; video,
/// scene and Web take turns, each kind by title. Indexes into `entries`; `compat` is
/// parallel to it.
pub fn recommend(entries: &[CatalogEntry], compat: &[Compat], limit: usize) -> Vec<usize> {
    let mut picks = ranked(entries, |i| compat.get(i) == Some(&Compat::Supported));
    picks.truncate(limit);
    picks
}

/// Candidates the engine has not checked yet, in the order of
/// [`recommend`], for the wizard to `inspect` while fewer than [`PICKS`]
/// are known to be supported.
pub fn unchecked_candidates(
    entries: &[CatalogEntry],
    compat: &[Compat],
    limit: usize,
) -> Vec<usize> {
    let mut found = ranked(entries, |i| compat.get(i) == Some(&Compat::Unknown));
    found.truncate(limit);
    found
}

/// What «Set» on the last step applies: `entry` alone on `output`,
/// independent, with the assets of the found (or chosen) library.
pub fn first_wallpaper(
    entry: &CatalogEntry,
    output: &str,
    assets: Option<&Path>,
    content: Option<Content>,
) -> ApplyChoice {
    ApplyChoice {
        project: entry.dir.clone(),
        preset: None,
        dependencies: Vec::new(),
        assets: assets.map(Path::to_path_buf),
        outputs: vec![output.to_owned()],
        content,
    }
}

/// The request «Set» sends: built like any apply from the current status
/// (`set-assignment` when the manager has it).
///
/// # Errors
///
/// As [`assign::apply_request`].
pub fn first_wallpaper_request(
    status: Option<&StatusV1>,
    choice: &ApplyChoice,
) -> Result<Request, AssignError> {
    assign::apply_request(status, choice)
}

/// A place the wizard puts the keyboard focus itself (decision
/// `gui/wizard-focus-trap`). Every other stop is reached with Tab in the
/// order of the window: the close button, the step titles, the step's own
/// controls, «Skip setup», «Back», «Next».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusStop {
    /// The close button in the header: the first stop.
    Close,
    /// «Next» («Finish» on the last step): the last stop and the primary action.
    Next,
    /// The folder field of the library step.
    FolderInput,
    /// The folder field of the assets step.
    AssetsInput,
}

impl FocusStop {
    /// Code for the window: 0 close, 1 next, 2 folder field, 3 assets field.
    pub fn code(self) -> i32 {
        match self {
            Self::Close => 0,
            Self::Next => 1,
            Self::FolderInput => 2,
            Self::AssetsInput => 3,
        }
    }
}

/// An invisible stop at an end of the wizard's Tab order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapEdge {
    /// Before the first stop: Shift+Tab from the first stop lands here.
    Head,
    /// After the last stop: Tab from the last stop lands here. Tab with no
    /// focus at all (the focused control was removed) is sent here too.
    Tail,
}

impl TrapEdge {
    /// The edge with the window's code (0 head, 1 tail).
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::Head),
            1 => Some(Self::Tail),
            _ => None,
        }
    }
}

/// Where the focus goes from an edge: to the other end, so Tab and Shift+Tab
/// cycle inside the wizard and never reach the window under it.
pub fn wrap_focus(edge: TrapEdge) -> FocusStop {
    match edge {
        TrapEdge::Head => FocusStop::Next,
        TrapEdge::Tail => FocusStop::Close,
    }
}

/// The first meaningful stop when the wizard opens on `step`: the field that
/// fixes what is missing (no source at all — a folder; no assets — their
/// folder), else «Next». Never the close button: Enter there would skip
/// the setup.
pub fn focus_on_open(step: Step, sources: usize, assets_found: bool) -> FocusStop {
    match step {
        Step::Library if sources == 0 => FocusStop::FolderInput,
        Step::Assets if !assets_found => FocusStop::AssetsInput,
        _ => FocusStop::Next,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        catalog::{
            scan,
            steam::{Source, SourceKind, discover},
        },
        test_support::TempDir,
    };

    fn project(root: &Path, name: &str, json: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("project.json"), json).expect("write");
        fs::write(dir.join("preview.jpg"), b"jpg").expect("write preview");
    }

    fn entries_in(workshop: &Path) -> Vec<CatalogEntry> {
        let mut entries = scan::scan(
            &[Source {
                kind: SourceKind::Workshop,
                path: workshop.to_path_buf(),
            }],
            &[],
        )
        .entries;
        entries.sort_by(|a, b| a.dir.cmp(&b.dir));
        entries
    }

    #[test]
    fn library_states_from_no_steam_to_ready() {
        let home = TempDir::new();
        let steam = home.path().join("Steam");
        let state = |entries: &[CatalogEntry]| {
            LibraryState::of(&discover(std::slice::from_ref(&steam)), entries)
        };
        assert_eq!(state(&[]), LibraryState::NoSteam);
        fs::create_dir_all(steam.join("steamapps/common/Portal")).expect("mkdir");
        assert_eq!(state(&[]), LibraryState::NoEngine);
        fs::create_dir_all(steam.join("steamapps/common/wallpaper_engine/assets")).expect("mkdir");
        let workshop = steam.join("steamapps/workshop/content/431960");
        fs::create_dir_all(&workshop).expect("mkdir");
        assert_eq!(state(&[]), LibraryState::WorkshopEmpty);
        project(
            &workshop,
            "111",
            r#"{"title":"A","type":"video","preview":"preview.jpg"}"#,
        );
        assert_eq!(state(&entries_in(&workshop)), LibraryState::Ready);
        assert_eq!(LibraryState::NoEngine.code(), 2);
    }

    #[test]
    fn the_wizard_opens_until_done_and_while_nothing_is_found() {
        assert!(should_open(false, 3), "new user");
        assert!(should_open(false, 0));
        assert!(!should_open(true, 2), "set up, with a library");
        assert!(should_open(true, 0), "set up, but no source at all");
    }

    #[test]
    fn steps_go_forward_back_and_finish() {
        let mut wizard = Wizard::new();
        assert_eq!(wizard.back(), Transition::Step(Step::Library));
        assert_eq!(wizard.advance(), Transition::Step(Step::Assets));
        assert_eq!(wizard.advance(), Transition::Step(Step::Monitor));
        assert_eq!(wizard.back(), Transition::Step(Step::Assets));
        assert_eq!(wizard.advance(), Transition::Step(Step::Monitor));
        assert_eq!(wizard.advance(), Transition::Step(Step::FirstWallpaper));
        assert_eq!(wizard.advance(), Transition::Finish);
        assert_eq!(wizard.step, Step::FirstWallpaper, "finishing stays put");
        assert_eq!(wizard.go(Step::Library), Transition::Step(Step::Library));
        for step in Step::ALL {
            assert_eq!(Step::from_index(step.index()), Some(step));
        }
        assert_eq!(Step::from_index(4), None);
        assert_eq!(Step::from_index(-1), None);
    }

    #[test]
    fn the_monitor_follows_the_connected_ones_and_set_waits_for_everything() {
        let mut wizard = Wizard::new();
        wizard.fit_output(&[]);
        assert_eq!(wizard.output, None);
        assert_eq!(wizard.apply_block(false, false), ApplyBlock::Offline);
        assert_eq!(wizard.apply_block(true, false), ApplyBlock::NoMonitor);
        let both = ["eDP-1".to_owned(), "HDMI-A-1".to_owned()];
        wizard.fit_output(&both);
        assert_eq!(wizard.output.as_deref(), Some("eDP-1"), "first by default");
        wizard.output = Some("HDMI-A-1".into());
        wizard.fit_output(&both);
        assert_eq!(
            wizard.output.as_deref(),
            Some("HDMI-A-1"),
            "the choice stays"
        );
        wizard.fit_output(&both[..1]);
        assert_eq!(
            wizard.output.as_deref(),
            Some("eDP-1"),
            "unplugged: back to the first"
        );
        assert_eq!(wizard.apply_block(true, false), ApplyBlock::NoPick);
        wizard.pick = Some("/w/1".into());
        assert_eq!(wizard.apply_block(true, true), ApplyBlock::Busy);
        assert_eq!(wizard.apply_block(true, false), ApplyBlock::Ready);
        assert!(!wizard.applied);
    }

    #[test]
    fn the_wizard_waits_for_its_own_terminal_outcome() {
        use crate::apply_truth::{Feedback, Kind, Notice, Sent, Transaction};
        use wlr_control::protocol::{Assignment, OutputAssignments, TransactionPhase};

        let request = Request::SetAssignment {
            assignments: OutputAssignments::new(vec![Assignment::new("DP-1", "/w/first")]).unwrap(),
            expected_assignment: None,
            wallpapers: std::collections::BTreeMap::new(),
        };
        for phase in [TransactionPhase::Failed, TransactionPhase::Committed] {
            let mut wizard = Wizard::new();
            wizard.go(Step::FirstWallpaper);
            let mut feedback = Feedback::default();
            let sent = Sent::of(&request).unwrap();
            let label = "First → DP-1";
            let batch = feedback.begin(label.into(), Kind::FirstWallpaper, sent.outputs().cloned());
            for notice in feedback.accepted_in(batch, &sent, 11) {
                wizard.apply_notice(&notice);
            }
            assert!(!wizard.applied);
            assert!(feedback.is_waiting(batch));
            assert_eq!(
                wizard.apply_notice(&Notice::Applied {
                    kind: Kind::Wallpaper,
                    label: label.into(),
                }),
                None
            );
            let notices = feedback.transaction(
                None,
                Transaction {
                    output: "DP-1",
                    phase,
                    revision: 11,
                    message: Some("test outcome"),
                    code: None,
                },
            );
            let message = notices
                .iter()
                .find_map(|notice| wizard.apply_notice(notice));
            assert_eq!(wizard.step, Step::FirstWallpaper);
            assert!(!feedback.is_waiting(batch));
            if phase == TransactionPhase::Committed {
                assert_eq!(message, Some(label));
                assert!(wizard.applied);
            } else {
                assert!(matches!(notices.as_slice(), [Notice::NotStarted { .. }]));
                assert_eq!(message, None);
                assert!(!wizard.applied);
            }
        }
    }

    #[test]
    fn recommendations_are_supported_for_everyone_with_a_preview() {
        let root = TempDir::new();
        let w = root.path();
        project(
            w,
            "1",
            r#"{"title":"b scene","type":"scene","preview":"preview.jpg"}"#,
        );
        project(
            w,
            "2",
            r#"{"title":"a scene","type":"scene","preview":"preview.jpg"}"#,
        );
        project(
            w,
            "3",
            r#"{"title":"z video","type":"video","preview":"preview.jpg"}"#,
        );
        project(
            w,
            "4",
            r#"{"title":"web","type":"web","preview":"preview.jpg"}"#,
        );
        project(
            w,
            "5",
            r#"{"title":"mature","type":"video","preview":"preview.jpg","contentrating":"Mature"}"#,
        );
        project(w, "6", r#"{"title":"no preview","type":"video"}"#);
        fs::remove_file(w.join("6/preview.jpg")).expect("rm");
        project(
            w,
            "7",
            r#"{"title":"preset","dependency":"1","preview":"preview.jpg"}"#,
        );
        project(
            w,
            "8",
            r#"{"title":"partial","type":"scene","preview":"preview.jpg"}"#,
        );
        project(
            w,
            "9",
            r#"{"title":"unchecked","type":"video","preview":"preview.jpg"}"#,
        );
        let entries = entries_in(w);
        let title = |i: usize| entries[i].meta.title.as_str();
        let compat: Vec<Compat> = entries
            .iter()
            .map(|e| match e.meta.title.as_str() {
                "partial" => Compat::Partial {
                    reasons: vec!["x".into()],
                },
                "unchecked" => Compat::Unknown,
                _ => Compat::Supported,
            })
            .collect();
        let picks: Vec<&str> = recommend(&entries, &compat, PICKS)
            .into_iter()
            .map(title)
            .collect();
        assert_eq!(picks, ["z video", "a scene", "web", "b scene"]);
        assert_eq!(recommend(&entries, &compat, 2).len(), 2);
        let ask: Vec<&str> = unchecked_candidates(&entries, &compat, PICK_CANDIDATES)
            .into_iter()
            .map(title)
            .collect();
        assert_eq!(ask, ["unchecked"]);
    }

    #[test]
    fn set_builds_set_assignment_with_the_found_assets() {
        let home = TempDir::new();
        let steam = home.path().join("Steam");
        fs::create_dir_all(steam.join("steamapps/common/wallpaper_engine/assets/materials"))
            .expect("mkdir");
        let workshop = steam.join("steamapps/workshop/content/431960");
        project(
            &workshop,
            "111",
            r#"{"title":"A","type":"scene","preview":"preview.jpg"}"#,
        );
        let found = discover(std::slice::from_ref(&steam));
        let entries = scan::scan(&found.sources, &[]).entries;
        let entry = &entries[0];
        let content = Some(Content {
            pointer: true,
            fit: crate::fit::Takes::Uninspected,
        });
        let choice = first_wallpaper(entry, "HDMI-A-1", found.assets.as_deref(), content);
        // A new user: no assignment yet.
        let assignment = crate::test_support::single(first_wallpaper_request(None, &choice));
        assert_eq!(assignment.output, "HDMI-A-1");
        assert_eq!(assignment.project, entry.dir);
        assert_eq!(assignment.assets, found.assets);
        assert!(assignment.assets.is_some());
        assert_eq!(assignment.preset, None);
        assert!(
            first_wallpaper_request(
                None,
                &ApplyChoice {
                    outputs: Vec::new(),
                    ..choice
                }
            )
            .is_err(),
            "no monitor, no request"
        );
    }

    /// Tab past «Next» goes to the close button, Shift+Tab before the close
    /// button to «Next»: the focus cycles inside the wizard.
    #[test]
    fn wizard_focus_wraps_to_the_other_end() {
        assert_eq!(wrap_focus(TrapEdge::Tail), FocusStop::Close);
        assert_eq!(wrap_focus(TrapEdge::Head), FocusStop::Next);
        assert_eq!(TrapEdge::from_code(0), Some(TrapEdge::Head));
        assert_eq!(TrapEdge::from_code(1), Some(TrapEdge::Tail));
        assert_eq!(TrapEdge::from_code(2), None);
        assert_eq!(TrapEdge::from_code(-1), None);
    }

    /// The wizard opens with the focus on what fixes the gap, else on «Next»;
    /// never on the close button.
    #[test]
    fn wizard_focus_on_open_by_step_and_gaps() {
        assert_eq!(
            focus_on_open(Step::Library, 0, true),
            FocusStop::FolderInput
        );
        assert_eq!(focus_on_open(Step::Library, 2, false), FocusStop::Next);
        assert_eq!(
            focus_on_open(Step::Assets, 2, false),
            FocusStop::AssetsInput
        );
        assert_eq!(focus_on_open(Step::Assets, 0, true), FocusStop::Next);
        for step in [Step::Monitor, Step::FirstWallpaper] {
            assert_eq!(focus_on_open(step, 0, false), FocusStop::Next);
        }
        for step in Step::ALL {
            for sources in [0, 1] {
                for assets in [false, true] {
                    assert_ne!(focus_on_open(step, sources, assets), FocusStop::Close);
                }
            }
        }
        let codes: Vec<i32> = [
            FocusStop::Close,
            FocusStop::Next,
            FocusStop::FolderInput,
            FocusStop::AssetsInput,
        ]
        .map(FocusStop::code)
        .to_vec();
        assert_eq!(codes, [0, 1, 2, 3]);
    }
}
