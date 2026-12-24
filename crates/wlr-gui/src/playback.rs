//! Playback rate («Скорость эффектов») of a monitor.
//!
//! The card on the monitor page offers a slider and presets inside the range
//! the engine reported for the wallpaper (`inspect` `capabilities.playback_rate`);
//! no limit is built in. Values are whole hundredths (`u16`, 100 = 1×) and
//! turn into a wire number only at the protocol boundary, rounded to two
//! decimals; 1× is an absent field.
//!
//! A change is sent on knob release, a keyboard step, or preset selection.
//! It updates `playback_rate` of the stored assignment and leaves unsaved
//! settings in the draft (decision `gui/knob-single-monitor-and-fullscreen`).
//!
//! A wallpaper keeps its speed in the settings file.

use wlr_control::protocol::{Assignment, PlaybackRate, PlaybackRateSupport, Status};

/// Normal speed in hundredths: the meaning of an absent field.
pub const NORMAL: u16 = 100;

/// Presets offered within the range, in hundredths (0.25×, 0.5×, 1×, 1.5×, 2×).
const PRESETS: [u16; 5] = [25, 50, 100, 150, 200];

/// Accepted rates of one wallpaper, in hundredths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// Lowest rate.
    pub min: u16,
    /// Highest rate.
    pub max: u16,
    /// Grid from `min`, at least 1.
    pub step: u16,
}

impl Range {
    /// The range of a `supported` capability; `None` for limits that are not
    /// positive finite numbers or are reversed.
    pub fn from_wire(min: f64, max: f64, step: f64) -> Option<Self> {
        let min = hundredths(min)?;
        let max = hundredths(max)?;
        // An absent or broken step means the protocol grid, 0.01.
        let step = hundredths(step).unwrap_or(1).max(1);
        (min > 0 && min <= max).then_some(Self { min, max, step })
    }

    /// Whether `value` is inside the range.
    pub fn contains(self, value: u16) -> bool {
        (self.min..=self.max).contains(&value)
    }

    /// `value` held to the range and put on its grid.
    pub fn fit(self, value: u16) -> u16 {
        let value = value.clamp(self.min, self.max);
        let steps = (value - self.min + self.step / 2) / self.step;
        let snapped = self.min.saturating_add(steps.saturating_mul(self.step));
        if snapped > self.max {
            snapped - self.step
        } else {
            snapped
        }
    }

    /// Both ranges at once; `None` when they do not overlap.
    pub fn intersect(self, other: Self) -> Option<Self> {
        let min = self.min.max(other.min);
        let max = self.max.min(other.max);
        (min <= max).then_some(Self {
            min,
            max,
            step: self.step.max(other.step),
        })
    }

    /// Presets inside the range: 0.25×, 0.5×, 1×, 1.5×, 2×, then every whole
    /// rate above 2× up to `max`, and `max` itself when it is above 2×.
    pub fn presets(self) -> Vec<u16> {
        let mut presets: Vec<u16> = PRESETS.to_vec();
        presets.extend((3..=self.max / 100).map(|whole| whole * 100));
        if self.max > 200 {
            presets.push(self.max);
        }
        presets.retain(|&value| self.contains(value) && self.fit(value) == value);
        presets.dedup();
        presets
    }
}

/// Hundredths of a wire rate: `(v · 100).round()`; `None` when not positive
/// or not finite.
fn hundredths(value: f64) -> Option<u16> {
    let scaled = (value * 100.0).round();
    (scaled.is_finite() && scaled >= 1.0 && scaled <= f64::from(u16::MAX)).then_some(scaled as u16)
}

/// What the card offers for the wallpaper of a monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    /// No card while inspection is pending or when its range is unusable.
    Hidden,
    /// A Web wallpaper: «Web wallpapers do not support changing the speed».
    Web,
    /// Another wallpaper without speed control: the engine's reason.
    Unsupported(String),
    /// A slider within the range.
    Adjustable(Range),
}

impl Offer {
    /// The offer for one wallpaper's capability.
    pub fn of(support: &PlaybackRateSupport) -> Self {
        match support {
            PlaybackRateSupport::Supported { min, max, step } => {
                Range::from_wire(*min, *max, *step).map_or(Self::Hidden, Self::Adjustable)
            }
            PlaybackRateSupport::Unsupported { code, .. } if code == "web-unsupported" => Self::Web,
            PlaybackRateSupport::Unsupported { reason, .. } => Self::Unsupported(reason.clone()),
        }
    }

    /// The offer for the wallpapers of a monitor (`None`: not
    /// inspected yet). One wallpaper without speed control takes it away from
    /// all; ranges intersect.
    pub fn combine<'a>(
        supports: impl IntoIterator<Item = Option<&'a PlaybackRateSupport>>,
    ) -> Self {
        let offers: Vec<Self> = supports
            .into_iter()
            .map(|support| support.map_or(Self::Hidden, Self::of))
            .collect();
        if offers.is_empty() {
            return Self::Hidden;
        }
        if offers.contains(&Self::Web) {
            return Self::Web;
        }
        if let Some(unsupported) = offers
            .iter()
            .find(|offer| matches!(offer, Self::Unsupported(_)))
        {
            return unsupported.clone();
        }
        let mut range: Option<Range> = None;
        for offer in &offers {
            let Self::Adjustable(next) = offer else {
                return Self::Hidden;
            };
            range = match range {
                None => Some(*next),
                Some(range) => match range.intersect(*next) {
                    Some(common) => Some(common),
                    None => return Self::Unsupported(String::new()),
                },
            };
        }
        range.map_or(Self::Hidden, Self::Adjustable)
    }

    /// The range of an adjustable offer.
    pub fn range(&self) -> Option<Range> {
        match self {
            Self::Adjustable(range) => Some(*range),
            _ => None,
        }
    }

    /// Code for the UI: 0 hidden, 1 Web, 2 unsupported (reason), 3 slider.
    pub fn code(&self) -> i32 {
        match self {
            Self::Hidden => 0,
            Self::Web => 1,
            Self::Unsupported(_) => 2,
            Self::Adjustable(_) => 3,
        }
    }

    /// The engine's reason for [`Offer::Unsupported`].
    pub fn reason(&self) -> &str {
        match self {
            Self::Unsupported(reason) => reason,
            _ => "",
        }
    }
}

/// The wire field for a slider value: `(v · 100).round() / 100`, and no
/// field at 1×.
pub fn field(rate: f64) -> Option<PlaybackRate> {
    let rounded = (rate * 100.0).round() / 100.0;
    PlaybackRate::from_f64(rounded)
        .ok()
        .filter(|rate| !rate.is_normal())
}

/// The wire field for a value in hundredths (no field at 1×).
pub fn field_of(value: u16) -> Option<PlaybackRate> {
    field(f64::from(value) / 100.0)
}

/// The rate of an assignment in hundredths (1× without the field).
pub fn rate_of(assignment: &Assignment) -> u16 {
    assignment
        .playback_rate
        .map_or(NORMAL, PlaybackRate::hundredths)
}

/// Shortest text of a rate in hundredths: `1`, `1.5`, `0.25`.
pub fn text(value: u16) -> String {
    let (whole, fraction) = (value / 100, value % 100);
    match fraction {
        0 => whole.to_string(),
        f if f % 10 == 0 => format!("{whole}.{}", f / 10),
        f => format!("{whole}.{f:02}"),
    }
}

/// The rate the process applies now for `output`: its
/// `applied_playback_rate` in hundredths. `None` (no process report yet,
/// Web, or a value off the 0.01 grid the shared types drop) hides «Applied».
pub fn applied(status: Option<&Status>, output: &str) -> Option<u16> {
    let rate = status?
        .outputs
        .iter()
        .find(|o| o.name == output)?
        .applied_playback_rate?;
    Some(rate.hundredths())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;

    const SCENE: &str = "/w/scene";
    const VIDEO: &str = "/w/video";
    const WEB: &str = "/w/web";
    const APP: &str = "/w/app";

    /// The engine's answer for the test projects (as fake_manager gives it).
    fn support(project: &Path) -> Option<PlaybackRateSupport> {
        Some(match project.to_str() {
            Some(SCENE) => PlaybackRateSupport::Supported {
                min: 0.25,
                max: 4.0,
                step: 0.01,
            },
            Some(VIDEO) => PlaybackRateSupport::Supported {
                min: 0.25,
                max: 2.0,
                step: 0.01,
            },
            Some(WEB) => PlaybackRateSupport::Unsupported {
                code: "web-unsupported".into(),
                reason: "web wallpapers control their own timing".into(),
            },
            Some(APP) => PlaybackRateSupport::Unsupported {
                code: "kind-unsupported".into(),
                reason: "only Scene and Video wallpapers change playback speed".into(),
            },
            // Not inspected (or an answer this client cannot read).
            _ => return None,
        })
    }

    fn offer(project: &Path) -> Offer {
        Offer::combine([support(project).as_ref()])
    }

    fn assignment(output: &str, project: &str, rate: Option<f64>) -> serde_json::Value {
        let mut value = json!({"output": output, "project": project});
        if let Some(rate) = rate {
            value["playback_rate"] = json!(rate);
        }
        value
    }

    /// A status of outputs (`desired` as wire JSON).
    fn status(outputs: &[(&str, serde_json::Value)]) -> Status {
        let outputs: Vec<serde_json::Value> = outputs
            .iter()
            .map(|(name, desired)| {
                json!({"name": name, "connected": true, "stage": "active", "enabled": true,
                    "paused": {"manual": false, "automatic": false},
                    "confirmed": desired, "desired": desired, "last_failure": null,
                    "recovery": null, "generation": 1})
            })
            .collect();
        Status {
            outputs: serde_json::from_value(json!(outputs)).expect("valid outputs"),
            ..crate::test_support::empty_status()
        }
    }

    #[test]
    fn the_wire_value_is_rounded_to_hundredths_and_normal_speed_is_left_out() {
        let mut a = Assignment::new("DP-1", SCENE);
        for (rate, wire) in [
            (1.5, Some(json!(1.5))),
            (1.234, Some(json!(1.23))),
            (1.235_000_1, Some(json!(1.24))),
            (0.25, Some(json!(0.25))),
            (2.0, Some(json!(2.0))),
            (1.0, None),
            (0.999, None),
            (1.004, None),
        ] {
            a.playback_rate = field(rate);
            let json = serde_json::to_value(&a).unwrap();
            assert_eq!(json.get("playback_rate"), wire.as_ref(), "rate {rate}");
        }
        // The text form is the shortest decimal, as the server prints it.
        assert_eq!(serde_json::to_string(&field(1.1)).unwrap(), "1.1");
        assert_eq!(field_of(NORMAL), None);
        assert_eq!(text(150), "1.5");
        assert_eq!(text(25), "0.25");
        assert_eq!(text(100), "1");
    }

    #[test]
    fn presets_are_filtered_by_the_reported_range() {
        let range = |min, max| Range::from_wire(min, max, 0.01).unwrap();
        assert_eq!(
            range(0.25, 4.0).presets(),
            [25, 50, 100, 150, 200, 300, 400]
        );
        assert_eq!(range(0.25, 2.0).presets(), [25, 50, 100, 150, 200]);
        assert_eq!(range(0.5, 1.5).presets(), [50, 100, 150]);
        assert_eq!(range(0.1, 2.5).presets(), [25, 50, 100, 150, 200, 250]);
        assert_eq!(
            range(0.25, 8.0).presets().last(),
            Some(&800),
            "no built-in top"
        );
        // A coarser grid offers only presets on it.
        let coarse = Range::from_wire(0.25, 2.0, 0.25).unwrap();
        assert_eq!(coarse.presets(), [25, 50, 100, 150, 200]);
        let tenths = Range::from_wire(0.3, 2.0, 0.1).unwrap();
        assert_eq!(tenths.presets(), [50, 100, 150, 200]);
        assert_eq!(Range::from_wire(2.0, 1.0, 0.01), None);
        assert_eq!(Range::from_wire(f64::NAN, 1.0, 0.01), None);
    }

    #[test]
    fn the_card_follows_wallpaper_support() {
        assert_eq!(
            offer(Path::new(SCENE)),
            Offer::Adjustable(Range {
                min: 25,
                max: 400,
                step: 1
            })
        );
        assert_eq!(offer(Path::new(VIDEO)).range().map(|r| r.max), Some(200));
        assert_eq!(offer(Path::new(WEB)), Offer::Web);
        assert_eq!(
            offer(Path::new(APP)),
            Offer::Unsupported("only Scene and Video wallpapers change playback speed".into())
        );
        assert_eq!(
            offer(Path::new("/w/uninspected")),
            Offer::Hidden,
            "not inspected yet"
        );
        assert_eq!(Offer::combine([None]), Offer::Hidden);
        let codes: Vec<i32> = [SCENE, WEB, APP, "/w/uninspected"]
            .iter()
            .map(|p| offer(Path::new(p)).code())
            .collect();
        assert_eq!(codes, [3, 1, 2, 0]);
    }

    /// «Applied: N×» comes from `applied_playback_rate` of the output.
    #[test]
    fn applied_is_shown_when_reported() {
        let mut at = status(&[("DP-1", assignment("DP-1", SCENE, None))]);
        at.outputs[0].applied_playback_rate =
            wlr_control::protocol::PlaybackRate::from_hundredths(150);
        assert_eq!(applied(Some(&at), "DP-1"), Some(150));
    }

    /// No reported rate hides «Applied».
    #[test]
    fn applied_is_hidden_without_a_reported_rate() {
        let at = status(&[("DP-1", assignment("DP-1", SCENE, None))]);
        assert_eq!(applied(Some(&at), "DP-1"), None);
        assert_eq!(applied(None, "DP-1"), None);
    }
}
