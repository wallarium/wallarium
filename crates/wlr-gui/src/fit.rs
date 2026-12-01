//! Placement of a wallpaper on its monitor (`fit`, `position`): what the
//! settings card offers and how a change of wallpaper keeps the choice valid.
//!
//! Protocol rules:
//! - `cover` and the centre `[0.5, 0.5]` are defaults and are not written;
//! - `position` with `contain` or `stretch` is refused `invalid-request`, so
//!   the window never sends it;
//! - a wallpaper whose `capabilities.fit` is `unsupported` refuses any `fit`
//!   other than `cover` and any `position`, so a change to such a wallpaper
//!   drops them, and [`Memory`] brings them back when the monitor returns to a
//!   wallpaper that takes them.
//!
//! The card is shown when the wallpaper offers a choice: at
//! least two modes (`cover` at the centre is always taken, so Web, whose
//! `capabilities.fit` is `unsupported`, has none). Which mode takes a
//! `position` is the shared rule [`Fit::takes_position`].

use std::collections::BTreeMap;

use wlr_control::protocol::{Assignment, Fit, FitSupport, InspectV1, Position, Request, StatusV1};

/// Placement of one assignment, canonical: `position` only with `cover` and
/// never the centre.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FitChoice {
    /// Placement mode.
    pub mode: Fit,
    /// What `cover` keeps when it crops; [`Position::CENTER`] by default.
    pub position: Position,
}

impl FitChoice {
    /// `mode` with `position` where it means something (`cover`); the centre otherwise.
    pub fn new(mode: Fit, position: Position) -> Self {
        let position = if mode.takes_position() {
            position
        } else {
            Position::CENTER
        };
        Self { mode, position }
    }

    /// The placement an assignment has.
    pub fn of(assignment: &Assignment) -> Self {
        Self::new(assignment.fit.clone(), assignment.position)
    }

    /// Writes the placement into `assignment` (defaults as absent fields).
    pub fn write_to(&self, assignment: &mut Assignment) {
        let canonical = Self::new(self.mode.clone(), self.position);
        assignment.fit = canonical.mode;
        assignment.position = canonical.position;
    }

    /// Whether this is `cover` at the centre, which writes nothing.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// UI code of a mode: 0 cover, 1 contain, 2 stretch.
pub fn mode_code(mode: &Fit) -> i32 {
    match mode {
        Fit::Cover => 0,
        Fit::Contain => 1,
        Fit::Stretch => 2,
    }
}

/// Mode of a UI code (anything else is `cover`).
pub fn mode_from(code: i32) -> Fit {
    match code {
        1 => Fit::Contain,
        2 => Fit::Stretch,
        _ => Fit::Cover,
    }
}

/// What a wallpaper takes, from `capabilities.fit`, as a `Copy` summary for
/// [`crate::assign::Content`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Takes {
    /// The wallpaper has not been inspected.
    #[default]
    Uninspected,
    /// These modes; `unsupported` is the empty set (only the default).
    Modes {
        /// `cover` with a `position`.
        cover: bool,
        /// `contain`.
        contain: bool,
        /// `stretch`.
        stretch: bool,
    },
}

impl Takes {
    /// From `capabilities.fit`.
    pub fn of(support: &FitSupport) -> Self {
        match support {
            FitSupport::Supported { modes } => Self::Modes {
                cover: modes.contains(&Fit::Cover),
                contain: modes.contains(&Fit::Contain),
                stretch: modes.contains(&Fit::Stretch),
            },
            FitSupport::Unsupported { .. } => Self::NONE,
        }
    }

    /// `unsupported`: nothing but the default.
    pub const NONE: Self = Self::Modes {
        cover: false,
        contain: false,
        stretch: false,
    };

    /// Whether `mode` is listed (`None` before inspection).
    pub fn lists(self, mode: &Fit) -> Option<bool> {
        match self {
            Self::Uninspected => None,
            Self::Modes {
                cover,
                contain,
                stretch,
            } => match mode {
                Fit::Cover => Some(cover),
                Fit::Contain => Some(contain),
                Fit::Stretch => Some(stretch),
            },
        }
    }

    /// Whether the wallpaper takes `choice` (`None` before inspection). The
    /// default is always taken.
    pub fn allows(self, choice: &FitChoice) -> Option<bool> {
        if choice.is_default() {
            return Some(true);
        }
        self.lists(&choice.mode)
    }

    /// The modes the wallpaper may be shown with: `cover` (at the centre it
    /// is always taken) and the listed others. Empty before inspection.
    pub fn modes(self) -> Vec<Fit> {
        match self {
            Self::Uninspected => Vec::new(),
            Self::Modes {
                contain, stretch, ..
            } => [
                (Fit::Cover, true),
                (Fit::Contain, contain),
                (Fit::Stretch, stretch),
            ]
            .into_iter()
            .filter_map(|(mode, taken)| taken.then_some(mode))
            .collect(),
        }
    }

    /// Whether some placement can be chosen at all (a mode is listed).
    pub fn any(self) -> bool {
        [Fit::Cover, Fit::Contain, Fit::Stretch]
            .into_iter()
            .any(|mode| self.lists(&mode) == Some(true))
    }
}

/// The placement card of the monitor settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Offer {
    /// Whether the card is shown.
    pub visible: bool,
    /// Which mode buttons are shown.
    pub cover: bool,
    /// See `cover`.
    pub contain: bool,
    /// See `cover`.
    pub stretch: bool,
}

/// What the card offers for a wallpaper with `inspect` (when known): nothing
/// before `inspect` or without a choice (fewer than two modes, e.g. Web: only
/// `cover`); otherwise the wallpaper’s modes. The current mode stays visible.
pub fn offer(inspect: Option<&InspectV1>, current: &Fit) -> Offer {
    let modes = inspect.map_or_else(Vec::new, |i| Takes::of(&i.capabilities.fit).modes());
    if modes.is_empty() {
        return Offer::default();
    }
    let shown = |mode: Fit| modes.contains(&mode) || mode == *current;
    let offer = Offer {
        visible: true,
        cover: shown(Fit::Cover),
        contain: shown(Fit::Contain),
        stretch: shown(Fit::Stretch),
    };
    let buttons = [offer.cover, offer.contain, offer.stretch]
        .into_iter()
        .filter(|&shown| shown)
        .count();
    if buttons < 2 {
        return Offer::default();
    }
    Offer {
        visible: true,
        ..offer
    }
}

/// Makes the placement of `assignment` fit the new wallpaper: a placement it
/// does not take falls back to the default (otherwise the change is
/// refused). Called by [`crate::assign`] when the wallpaper changes.
pub fn follow_content(assignment: &mut Assignment, takes: Takes) {
    if takes.allows(&FitChoice::of(assignment)) == Some(false) {
        FitChoice::default().write_to(assignment);
    }
}

/// Placements dropped by a change to a wallpaper that does not take them,
/// per output, to bring back when the output returns to one that does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Memory(BTreeMap<String, FitChoice>);

impl Memory {
    /// The remembered placement of `output`.
    pub fn get(&self, output: &str) -> Option<FitChoice> {
        self.0.get(output).cloned()
    }

    /// The user set the placement of `output` themselves: nothing to bring back.
    pub fn forget(&mut self, output: &str) {
        self.0.remove(output);
    }

    /// Settles `request` (built by [`crate::assign::apply_request`] for a
    /// wallpaper that takes `takes`) against the memory: a placement the
    /// change drops is remembered; a remembered one comes back into a
    /// default assignment when the new wallpaper takes it. `status` is the
    /// state before the change.
    pub fn settle(&mut self, status: Option<&StatusV1>, takes: Takes, request: &mut Request) {
        if takes == Takes::Uninspected {
            return;
        }
        crate::assign::edit_assignments(request, |assignment| {
            let output = assignment.output.clone();
            let before = status
                .and_then(|s| s.outputs.iter().find(|o| o.name == output))
                .and_then(|o| o.desired.as_ref())
                .map(FitChoice::of)
                .unwrap_or_default();
            let after = FitChoice::of(assignment);
            if takes.allows(&before) == Some(false) {
                // Dropped by `follow_content`.
                self.0.insert(output, before);
                return;
            }
            if !takes.any() {
                // Still a wallpaper without placement: keep what is remembered.
                return;
            }
            let Some(saved) = self.get(&output) else {
                return;
            };
            if !after.is_default() {
                // A placement of its own stands: nothing to bring back.
                self.forget(&output);
            } else if takes.allows(&saved) == Some(true) {
                saved.write_to(assignment);
                self.forget(&output);
            }
            // Otherwise this wallpaper does not take it either: keep waiting.
        });
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{
        OutputStatus, PauseState, PlaybackRateSupport, ProjectKind, SharedSupport, Stage, Support,
        Verdict, WallpaperCapabilities,
    };

    use super::*;
    use crate::assign::{ApplyChoice, Content, Settings, apply_request, settings_request};

    fn all() -> FitSupport {
        FitSupport::Supported {
            modes: vec![Fit::Cover, Fit::Contain, Fit::Stretch],
        }
    }

    fn web() -> FitSupport {
        FitSupport::Unsupported {
            code: "web-unsupported".into(),
            reason: "web".into(),
        }
    }

    fn inspect(fit: FitSupport) -> InspectV1 {
        InspectV1 {
            kind: ProjectKind::Scene,
            title: None,
            verdict: Verdict::Supported {},
            properties: Vec::new(),
            preset: None,
            capabilities: WallpaperCapabilities {
                playback_rate: PlaybackRateSupport::Unsupported {
                    code: "unsupported-wallpaper".into(),
                    reason: String::new(),
                },
                audio: Support::Supported {},
                audio_reactive: Support::Supported {},
                pointer: Support::Supported {},
                shared: SharedSupport::Supported {},
                fit,
            },
        }
    }

    fn placed(output: &str, project: &str, choice: FitChoice) -> Assignment {
        let mut a = Assignment::new(output, project);
        choice.write_to(&mut a);
        a
    }

    fn status(assignments: Vec<Assignment>) -> StatusV1 {
        StatusV1 {
            outputs: assignments
                .into_iter()
                .map(|desired| OutputStatus {
                    audio: None,
                    desktop: None,
                    last_rejected: None,
                    applied_playback_rate: None,
                    frames: None,
                    name: desired.output.clone(),
                    stage: Stage::Active,
                    enabled: true,
                    paused: PauseState::default(),
                    confirmed: Some(desired.clone()),
                    desired: Some(desired),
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

    fn choice(outputs: &[&str], project: &str, fit: &FitSupport) -> ApplyChoice {
        ApplyChoice {
            project: project.into(),
            preset: None,
            dependencies: Vec::new(),
            assets: None,
            outputs: outputs.iter().map(|o| (*o).to_owned()).collect(),
            content: Some(Content::of(&inspect(fit.clone()))),
        }
    }

    /// The one assignment of the requests of a wallpaper change, settled.
    fn change(
        status: &StatusV1,
        memory: &mut Memory,
        outputs: &[&str],
        project: &str,
        fit: &FitSupport,
    ) -> Assignment {
        let choice = choice(outputs, project, fit);
        let mut request = apply_request(Some(status), &choice).expect("request");
        memory.settle(Some(status), Takes::of(fit), &mut request);
        *crate::test_support::single(Ok::<_, ()>(request))
    }

    fn top_left() -> Position {
        Position::from_units(0, 0).expect("in range")
    }

    #[test]
    fn defaults_are_not_written_and_position_only_goes_with_cover() {
        let mut a = Assignment::new("DP-1", "/w/a");
        FitChoice::new(Fit::Cover, Position::CENTER).write_to(&mut a);
        let wire = serde_json::to_value(&a).unwrap();
        assert!(wire.get("fit").is_none() && wire.get("position").is_none());

        FitChoice::new(Fit::Cover, top_left()).write_to(&mut a);
        let wire = serde_json::to_value(&a).unwrap();
        assert!(wire.get("fit").is_none(), "cover is not written");
        assert_eq!(wire["position"], serde_json::json!([0.0, 0.0]));

        for mode in [Fit::Contain, Fit::Stretch] {
            FitChoice::new(mode.clone(), top_left()).write_to(&mut a);
            let wire = serde_json::to_value(&a).unwrap();
            assert!(wire.get("position").is_none(), "{mode:?}: {wire}");
            assert!(wire.get("fit").is_some());
        }
    }

    #[test]
    fn switching_mode_in_settings_drops_position() {
        let a = placed("DP-1", "/w/a", FitChoice::new(Fit::Cover, top_left()));
        let st = status(vec![a.clone()]);
        let settings = Settings {
            fit: FitChoice::new(Fit::Contain, top_left()),
            ..Settings::of(&a)
        };
        let assignment =
            crate::test_support::single(settings_request(Some(&st), "DP-1", &settings, None));
        assert_eq!(
            (assignment.fit.clone(), assignment.position),
            (Fit::Contain, Position::CENTER)
        );
        // Back to cover: the position the settings kept returns.
        let back = Settings {
            fit: FitChoice::new(Fit::Cover, top_left()),
            ..Settings::of(&assignment)
        };
        let mut again = (*assignment).clone();
        back.write_to(&mut again);
        assert_eq!(again.position, top_left());
    }

    #[test]
    fn the_card_shows_only_listed_modes() {
        let some = inspect(FitSupport::Supported {
            modes: vec![Fit::Cover, Fit::Contain],
        });
        assert_eq!(
            offer(Some(&some), &Fit::Cover),
            Offer {
                visible: true,
                cover: true,
                contain: true,
                stretch: false
            }
        );
        // The current value is never hidden.
        assert!(offer(Some(&some), &Fit::Stretch).stretch);
    }

    #[test]
    fn the_card_needs_multiple_modes() {
        let supported = inspect(all());
        assert!(offer(Some(&supported), &Fit::Cover).visible);
        assert!(!offer(Some(&inspect(web())), &Fit::Cover).visible);
        assert!(
            !offer(
                Some(&inspect(FitSupport::Supported { modes: vec![] })),
                &Fit::Cover
            )
            .visible
        );
        assert!(!offer(None, &Fit::Cover).visible, "not inspected yet");
    }

    #[test]
    fn a_wallpaper_without_placement_drops_it_and_the_return_restores_it() {
        let mut memory = Memory::default();
        let stretched = placed(
            "DP-1",
            "/w/scene",
            FitChoice::new(Fit::Stretch, Position::CENTER),
        );
        let st = status(vec![stretched]);

        let on_web = change(&st, &mut memory, &["DP-1"], "/w/web", &web());
        assert_eq!(FitChoice::of(&on_web), FitChoice::default(), "else refused");
        assert_eq!(
            memory.get("DP-1"),
            Some(FitChoice::new(Fit::Stretch, Position::CENTER))
        );

        // Web to another Web wallpaper: still nothing to place, still remembered.
        let st = status(vec![on_web]);
        let other_web = change(&st, &mut memory, &["DP-1"], "/w/web2", &web());
        assert!(FitChoice::of(&other_web).is_default());
        assert!(memory.get("DP-1").is_some());

        let st = status(vec![other_web]);
        let back = change(&st, &mut memory, &["DP-1"], "/w/scene2", &all());
        assert_eq!(back.fit, Fit::Stretch, "the choice comes back");
        assert_eq!(memory.get("DP-1"), None, "and is used up");
    }

    #[test]
    fn position_on_cover_is_dropped_and_restored_too() {
        let mut memory = Memory::default();
        let st = status(vec![placed(
            "DP-1",
            "/w/scene",
            FitChoice::new(Fit::Cover, top_left()),
        )]);
        let on_web = change(&st, &mut memory, &["DP-1"], "/w/web", &web());
        assert_eq!(on_web.position, Position::CENTER);
        let st = status(vec![on_web]);
        let back = change(&st, &mut memory, &["DP-1"], "/w/scene", &all());
        assert_eq!(back.position, top_left());
    }

    #[test]
    fn a_mode_the_new_wallpaper_does_not_list_falls_back() {
        let mut memory = Memory::default();
        let st = status(vec![placed(
            "DP-1",
            "/w/a",
            FitChoice::new(Fit::Stretch, Position::CENTER),
        )]);
        let only = FitSupport::Supported {
            modes: vec![Fit::Cover, Fit::Contain],
        };
        let a = change(&st, &mut memory, &["DP-1"], "/w/b", &only);
        assert_eq!(a.fit, Fit::Cover);
        // Not restored into a wallpaper that does not list it either.
        let st = status(vec![a]);
        let b = change(&st, &mut memory, &["DP-1"], "/w/c", &only);
        assert_eq!(b.fit, Fit::Cover);
        assert!(memory.get("DP-1").is_some());
    }

    #[test]
    fn an_explicit_choice_is_not_overwritten_by_memory() {
        let mut memory = Memory::default();
        memory.0.insert(
            "DP-1".into(),
            FitChoice::new(Fit::Stretch, Position::CENTER),
        );
        let st = status(vec![placed(
            "DP-1",
            "/w/a",
            FitChoice::new(Fit::Contain, Position::CENTER),
        )]);
        let a = change(&st, &mut memory, &["DP-1"], "/w/b", &all());
        assert_eq!(a.fit, Fit::Contain);
        memory.forget("DP-1");
        assert_eq!(memory.get("DP-1"), None);
    }

    /// Web wallpapers take only `cover` at the centre: nothing to choose, so
    /// no card, and any other placement is refused before it is sent.
    #[test]
    fn web_takes_only_cover() {
        let takes = Takes::of(&web());
        assert_eq!(takes.allows(&FitChoice::default()), Some(true));
        assert_eq!(
            takes.allows(&FitChoice::new(Fit::Contain, Position::CENTER)),
            Some(false)
        );
        assert_eq!(
            takes.allows(&FitChoice::new(Fit::Stretch, Position::CENTER)),
            Some(false)
        );
        assert_eq!(
            takes.allows(&FitChoice::new(Fit::Cover, top_left())),
            Some(false)
        );
        assert!(!offer(Some(&inspect(web())), &Fit::Cover).visible);
        assert_eq!(takes.modes(), [Fit::Cover]);
        assert_eq!(
            Takes::of(&all()).modes(),
            [Fit::Cover, Fit::Contain, Fit::Stretch]
        );
    }

    /// One listed mode is no choice: the card stays hidden (unless the
    /// assignment holds another mode, which must stay reachable).
    #[test]
    fn a_single_mode_shows_no_card() {
        let cover_only = inspect(FitSupport::Supported {
            modes: vec![Fit::Cover],
        });
        assert!(!offer(Some(&cover_only), &Fit::Cover).visible);
        let shown = offer(Some(&cover_only), &Fit::Stretch);
        assert!(shown.visible && shown.cover && shown.stretch && !shown.contain);
    }

    #[test]
    fn ui_codes_round_trip() {
        for mode in [Fit::Cover, Fit::Contain, Fit::Stretch] {
            assert_eq!(mode_from(mode_code(&mode)), mode);
        }
        assert_eq!(mode_from(7), Fit::Cover);
    }
}
