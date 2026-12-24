//! Placement of a wallpaper on its monitor (`fit`, `position`): what the
//! settings card offers. The settings file keeps it per monitor, and it acts on
//! the wallpapers that take it.
//!
//! Protocol rules:
//! - `cover` and the centre `[0.5, 0.5]` are defaults and are not written;
//! - `position` does nothing with `contain` or `stretch`, so the window does not
//!   ask for it with them.
//!
//! The card is shown when the wallpaper offers a choice: at
//! least two modes (`cover` at the centre is always taken, so Web, whose
//! `capabilities.fit` is `unsupported`, has none). Which mode takes a
//! `position` is the shared rule [`Fit::takes_position`].

use wlr_control::protocol::{Assignment, Fit, FitSupport, Inspect, Position};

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

/// What a wallpaper takes, from `capabilities.fit`.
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
pub fn offer(inspect: Option<&Inspect>, current: &Fit) -> Offer {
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

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{
        PlaybackRateSupport, ProjectKind, SharedSupport, Support, Verdict, WallpaperCapabilities,
    };

    use super::*;
    use crate::assign::Settings;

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

    fn inspect(fit: FitSupport) -> Inspect {
        Inspect {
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
        let mut a = placed("DP-1", "/w/a", FitChoice::new(Fit::Cover, top_left()));
        let settings = Settings {
            fit: FitChoice::new(Fit::Contain, top_left()),
            ..Settings::of(&a)
        };
        settings.write_to(&mut a);
        assert_eq!((a.fit, a.position), (Fit::Contain, Position::CENTER));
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
