//! Accessibility of the picker: the colour theme and its choice, and the
//! contrast checks of the theme tokens (decision `gui/theme-tokens-contrast-test` and the other `gui/` accessibility ones).
//!
//! The tokens themselves live in `ui/theme.slint`, one line per colour with a
//! dark and a light value; the tests here read that file and check the WCAG AA
//! contrast of every pair the interface draws, so a token change that makes
//! text unreadable fails the build's tests, not a user's eyes.

use serde::{Deserialize, Serialize};

/// Light or dark: what the window is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    /// Dark text on light surfaces.
    Light,
    /// Light text on dark surfaces; the picker's original look.
    Dark,
}

impl Scheme {
    /// `Theme.dark` of the window.
    pub fn is_dark(self) -> bool {
        self == Self::Dark
    }
}

/// The theme the user chose in the settings (`gui.json` key `theme`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    /// Always light.
    Light,
    /// Always dark.
    Dark,
    /// Follow the desktop's preference.
    #[default]
    System,
}

impl ThemeChoice {
    /// Position in the settings switch: 0 system, 1 light, 2 dark.
    pub fn index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    /// The choice at a position of the settings switch.
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::System),
            1 => Some(Self::Light),
            2 => Some(Self::Dark),
            _ => None,
        }
    }

    /// The scheme this choice means with the desktop preferring `system`
    /// (`None`: no preference, or it could not be read). Without a preference
    /// the picker stays dark, as it always was.
    pub fn resolve(self, system: Option<Scheme>) -> Scheme {
        match self {
            Self::Light => Scheme::Light,
            Self::Dark => Scheme::Dark,
            Self::System => system.unwrap_or(Scheme::Dark),
        }
    }
}

/// Font scale of the picker in percent (`gui.json` key `font_scale`): every
/// font-size token of `ui/theme.slint` is multiplied by it (decision `gui/font-scale-steps`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct FontScale(u16);

impl FontScale {
    /// The steps the settings offer, smallest first.
    pub const STEPS: [u16; 5] = [90, 100, 110, 120, 130];
    /// 100 %.
    pub const NORMAL: Self = Self(100);

    /// The step nearest to `percent`;
    /// 100 % for something that is not a finite number.
    pub fn nearest(percent: f64) -> Self {
        if !percent.is_finite() {
            return Self::NORMAL;
        }
        let best = Self::STEPS
            .iter()
            .copied()
            .min_by(|a, b| {
                (f64::from(*a) - percent)
                    .abs()
                    .total_cmp(&(f64::from(*b) - percent).abs())
            })
            .unwrap_or(100);
        Self(best)
    }

    /// Percent.
    pub fn percent(self) -> u16 {
        self.0
    }

    /// `Theme.font-scale`: 1.0 for 100 %.
    pub fn factor(self) -> f32 {
        f32::from(self.0) / 100.0
    }

    /// Position in the settings switch.
    pub fn index(self) -> i32 {
        Self::STEPS
            .iter()
            .position(|&step| step == self.0)
            .and_then(|i| i32::try_from(i).ok())
            .unwrap_or(1)
    }

    /// The scale at a position of the settings switch.
    pub fn from_index(index: i32) -> Option<Self> {
        let index = usize::try_from(index).ok()?;
        Self::STEPS.get(index).map(|&step| Self(step))
    }
}

impl Default for FontScale {
    fn default() -> Self {
        Self::NORMAL
    }
}

impl<'de> Deserialize<'de> for FontScale {
    /// Any number snaps to the nearest step; anything else is 100 %, so a bad
    /// value never rejects the rest of `gui.json`.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(f64),
            Other(serde::de::IgnoredAny),
        }
        Ok(match Raw::deserialize(deserializer)? {
            Raw::Number(percent) => Self::nearest(percent),
            Raw::Other(_) => Self::NORMAL,
        })
    }
}

/// The desktop's preference from the XDG portal value
/// `org.freedesktop.appearance color-scheme`: 1 prefers dark, 2 prefers light,
/// 0 and anything else is no preference.
pub fn scheme_of_portal(value: u32) -> Option<Scheme> {
    match value {
        1 => Some(Scheme::Dark),
        2 => Some(Scheme::Light),
        _ => None,
    }
}

/// Follows the desktop's light/dark preference: calls `changed` with the
/// current one and again whenever it changes, from a thread of its own.
///
/// On Linux the preference comes from the XDG desktop portal (`Settings`
/// interface); without a session bus or a portal `changed` gets `None` once
/// (decision `gui/system-scheme-from-portal`). On Windows and macOS it is
/// re-read from the registry or the user defaults by
/// [`crate::system_scheme::watch`] (decision `gui/system-theme-windows-macos`);
/// on any other OS it is `None`.
pub fn watch_system_scheme(changed: impl Fn(Option<Scheme>) + Send + 'static) {
    #[cfg(target_os = "linux")]
    {
        let spawned = std::thread::Builder::new()
            .name("wlr-gui-appearance".into())
            .spawn(move || {
                if let Err(error) = portal::watch(&changed) {
                    eprintln!("wallarium-picker: system colour scheme unknown: {error}");
                    changed(None);
                }
            });
        if let Err(error) = spawned {
            eprintln!("wallarium-picker: system colour scheme not watched: {error}");
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    crate::system_scheme::watch(changed);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    changed(None);
}

/// A monitor on the desktop map, in fractions of the map (`MonitorData` x, y, w, h).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MapRect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// An arrow key on the desktop map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapDirection {
    /// ←
    Left,
    /// →
    Right,
    /// ↑
    Up,
    /// ↓
    Down,
}

impl MapDirection {
    /// The code `A11y.map-step` passes: 0 left, 1 right, 2 up, 3 down.
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Up),
            3 => Some(Self::Down),
            _ => None,
        }
    }
}

/// The monitor an arrow key moves to from `from` (decision `gui/monitor-map-keyboard`): the nearest
/// one whose centre lies in that direction, a monitor that overlaps `from`
/// across the direction (side by side, one above the other) counting as on
/// the same line, and one off the line paying three times its distance across.
/// `from` itself when there is none; the first monitor when
/// `from` is not a monitor (nothing chosen yet); `None` for an empty map.
pub fn step_on_map(
    rects: &[MapRect],
    from: Option<usize>,
    direction: MapDirection,
) -> Option<usize> {
    if rects.is_empty() {
        return None;
    }
    let Some(origin) = from.and_then(|i| rects.get(i).map(|r| (i, *r))) else {
        return Some(0);
    };
    let (from, a) = origin;
    let centre = |r: &MapRect| (r.x + r.w / 2.0, r.y + r.h / 2.0);
    // Distance across the direction: 0 when the two overlap on that axis
    // (touching edges do not count), else between the centres.
    let across = |a0: f32, a1: f32, b0: f32, b1: f32| {
        if a1.min(b1) - a0.max(b0) > 1e-4 {
            0.0
        } else {
            ((a0 + a1) - (b0 + b1)).abs() / 2.0
        }
    };
    let (ax, ay) = centre(&a);
    let mut best: Option<(f32, usize)> = None;
    for (i, b) in rects.iter().enumerate() {
        if i == from {
            continue;
        }
        let (bx, by) = centre(b);
        let (along, off) = match direction {
            MapDirection::Right => (bx - ax, across(a.y, a.y + a.h, b.y, b.y + b.h)),
            MapDirection::Left => (ax - bx, across(a.y, a.y + a.h, b.y, b.y + b.h)),
            MapDirection::Down => (by - ay, across(a.x, a.x + a.w, b.x, b.x + b.w)),
            MapDirection::Up => (ay - by, across(a.x, a.x + a.w, b.x, b.x + b.w)),
        };
        if along <= 1e-4 {
            continue;
        }
        // Off the line costs more than distance along it.
        let score = along + 3.0 * off;
        if best.is_none_or(|(s, _)| score < s) {
            best = Some((score, i));
        }
    }
    Some(best.map_or(from, |(_, i)| i))
}

#[cfg(target_os = "linux")]
mod portal {
    use zbus::{blocking::Connection, blocking::Proxy, zvariant::Value};

    use super::{Scheme, scheme_of_portal};

    const DESTINATION: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const INTERFACE: &str = "org.freedesktop.portal.Settings";
    const NAMESPACE: &str = "org.freedesktop.appearance";
    const KEY: &str = "color-scheme";

    /// The color-scheme setting in a portal reply or change signal.
    pub(super) fn scheme_of_value(value: &Value<'_>) -> Option<Scheme> {
        match value {
            Value::U32(v) => scheme_of_portal(*v),
            _ => None,
        }
    }

    pub fn watch(changed: &dyn Fn(Option<Scheme>)) -> zbus::Result<()> {
        let connection = Connection::session()?;
        let proxy = Proxy::new(&connection, DESTINATION, PATH, INTERFACE)?;
        // Subscribe before reading: a change in between is not lost.
        let signals = proxy.receive_signal("SettingChanged")?;
        let current =
            proxy.call::<_, _, zbus::zvariant::OwnedValue>("ReadOne", &(NAMESPACE, KEY))?;
        changed(scheme_of_value(&current));
        for message in signals {
            let Ok((namespace, key, value)) =
                message
                    .body()
                    .deserialize::<(String, String, zbus::zvariant::OwnedValue)>()
            else {
                continue;
            };
            if namespace == NAMESPACE && key == KEY {
                changed(scheme_of_value(&value));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn theme_choice_resolves_against_the_system() {
        for system in [None, Some(Scheme::Light), Some(Scheme::Dark)] {
            assert_eq!(ThemeChoice::Light.resolve(system), Scheme::Light);
            assert_eq!(ThemeChoice::Dark.resolve(system), Scheme::Dark);
        }
        assert_eq!(
            ThemeChoice::System.resolve(Some(Scheme::Light)),
            Scheme::Light
        );
        assert_eq!(
            ThemeChoice::System.resolve(Some(Scheme::Dark)),
            Scheme::Dark
        );
        assert_eq!(
            ThemeChoice::System.resolve(None),
            Scheme::Dark,
            "no preference keeps the original dark look"
        );
        for choice in [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark] {
            assert_eq!(ThemeChoice::from_index(choice.index()), Some(choice));
        }
        assert_eq!(ThemeChoice::from_index(3), None);
        assert_eq!(ThemeChoice::from_index(-1), None);
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> MapRect {
        MapRect { x, y, w, h }
    }

    #[test]
    fn arrows_move_between_monitors_by_their_place() {
        use MapDirection::{Down, Left, Right, Up};
        // Laptop under the middle of two monitors side by side, a third one
        // to the right and lower:  [0][1]   [3]
        //                            [2]
        let map = [
            rect(0.0, 0.0, 0.3, 0.4),
            rect(0.3, 0.0, 0.3, 0.4),
            rect(0.2, 0.4, 0.2, 0.3),
            rect(0.7, 0.2, 0.3, 0.4),
        ];
        assert_eq!(step_on_map(&map, Some(0), Right), Some(1));
        assert_eq!(step_on_map(&map, Some(1), Right), Some(3));
        assert_eq!(step_on_map(&map, Some(3), Left), Some(1));
        assert_eq!(step_on_map(&map, Some(1), Left), Some(0));
        assert_eq!(step_on_map(&map, Some(0), Left), Some(0), "edge: stays");
        assert_eq!(step_on_map(&map, Some(0), Down), Some(2));
        assert_eq!(step_on_map(&map, Some(1), Down), Some(2));
        assert_eq!(
            step_on_map(&map, Some(2), Up),
            Some(0),
            "both overlap: the nearer centre"
        );
        assert_eq!(step_on_map(&map, Some(2), Right), Some(3));
        assert_eq!(
            step_on_map(&map, Some(3), Up),
            Some(1),
            "the higher one to the left"
        );
        assert_eq!(
            step_on_map(&map, Some(2), Down),
            Some(2),
            "nothing below: stays"
        );
    }

    #[test]
    fn map_step_without_a_starting_monitor() {
        let map = [rect(0.0, 0.0, 0.5, 1.0), rect(0.5, 0.0, 0.5, 1.0)];
        assert_eq!(step_on_map(&map, None, MapDirection::Left), Some(0));
        assert_eq!(step_on_map(&map, Some(9), MapDirection::Right), Some(0));
        assert_eq!(step_on_map(&[], Some(0), MapDirection::Right), None);
        let one = [rect(0.0, 0.0, 1.0, 1.0)];
        assert_eq!(step_on_map(&one, Some(0), MapDirection::Up), Some(0));
        for code in 0..4 {
            assert!(MapDirection::from_code(code).is_some());
        }
        assert_eq!(MapDirection::from_code(4), None);
    }

    #[test]
    fn font_scale_snaps_to_its_steps() {
        assert_eq!(FontScale::default().percent(), 100);
        assert!((FontScale::default().factor() - 1.0).abs() < f32::EPSILON);
        assert_eq!(FontScale::nearest(130.0).percent(), 130);
        assert_eq!(FontScale::nearest(500.0).percent(), 130, "clamped up");
        assert_eq!(FontScale::nearest(10.0).percent(), 90, "clamped down");
        assert_eq!(FontScale::nearest(112.0).percent(), 110);
        assert_eq!(FontScale::nearest(f64::NAN), FontScale::NORMAL);
        for (i, step) in FontScale::STEPS.iter().enumerate() {
            let scale = FontScale::from_index(i32::try_from(i).expect("small")).expect("step");
            assert_eq!(scale.percent(), *step);
            assert_eq!(FontScale::from_index(scale.index()), Some(scale));
        }
        assert_eq!(FontScale::from_index(5), None);
        assert_eq!(FontScale::from_index(-1), None);
        for (json, percent) in [
            ("120", 120),
            ("126.0", 130),
            ("\"big\"", 100),
            ("null", 100),
            ("[1]", 100),
        ] {
            let scale: FontScale = serde_json::from_str(json).expect(json);
            assert_eq!(scale.percent(), percent, "{json}");
        }
        assert_eq!(
            serde_json::to_string(&FontScale::nearest(110.0)).expect("json"),
            "110"
        );
    }

    #[test]
    fn portal_values_map_to_schemes() {
        assert_eq!(scheme_of_portal(0), None);
        assert_eq!(scheme_of_portal(1), Some(Scheme::Dark));
        assert_eq!(scheme_of_portal(2), Some(Scheme::Light));
        assert_eq!(scheme_of_portal(7), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_value_must_be_an_unsigned_integer() {
        use zbus::zvariant::Value;
        assert_eq!(portal::scheme_of_value(&Value::U32(2)), Some(Scheme::Light));
        assert_eq!(portal::scheme_of_value(&Value::Str("dark".into())), None);
    }

    #[test]
    fn theme_choice_round_trips_and_rejects_unknown_values() {
        for (choice, text) in [
            (ThemeChoice::System, "\"system\""),
            (ThemeChoice::Light, "\"light\""),
            (ThemeChoice::Dark, "\"dark\""),
        ] {
            assert_eq!(serde_json::to_string(&choice).expect("serialize"), text);
            assert_eq!(
                serde_json::from_str::<ThemeChoice>(text).expect("parse"),
                choice
            );
        }
        assert!(
            serde_json::from_str::<ThemeChoice>("\"sepia\"").is_err(),
            "an unknown theme must fail to deserialize"
        );
    }

    // --- WCAG contrast of the theme tokens -------------------------------

    /// Straight-alpha sRGB colour, components 0–1.
    #[derive(Debug, Clone, Copy)]
    struct Rgba([f64; 4]);

    impl Rgba {
        fn parse(hex: &str) -> Self {
            let hex = hex.strip_prefix('#').expect("colour starts with #");
            assert!(hex.len() == 6 || hex.len() == 8, "#rrggbb[aa]: {hex}");
            let channel = |i: usize| {
                f64::from(u8::from_str_radix(&hex[i..i + 2], 16).expect("hex digits")) / 255.0
            };
            let alpha = if hex.len() == 8 { channel(6) } else { 1.0 };
            Self([channel(0), channel(2), channel(4), alpha])
        }

        /// `self` composited over an opaque `below`.
        fn over(self, below: Self) -> Self {
            let a = self.0[3];
            let mix = |i: usize| self.0[i] * a + below.0[i] * (1.0 - a);
            Self([mix(0), mix(1), mix(2), 1.0])
        }

        /// WCAG 2.x relative luminance of an opaque colour.
        fn luminance(self) -> f64 {
            let linear = |c: f64| {
                if c <= 0.040_45 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(self.0[0]) + 0.7152 * linear(self.0[1]) + 0.0722 * linear(self.0[2])
        }
    }

    fn ratio(a: Rgba, b: Rgba) -> f64 {
        let (la, lb) = (a.luminance(), b.luminance());
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn contrast_math_matches_wcag_reference_values() {
        let black = Rgba::parse("#000000");
        let white = Rgba::parse("#ffffff");
        assert!((ratio(black, white) - 21.0).abs() < 1e-9);
        // #767676 on white is the classic 4.54:1 grey.
        assert!((ratio(Rgba::parse("#767676"), white) - 4.54).abs() < 0.01);
        // Half-transparent black over white is #808080.
        let half = Rgba::parse("#00000080").over(white);
        assert!((half.0[0] - 0.498).abs() < 0.01);
    }

    /// `name -> (dark, light)` of every colour token in `ui/theme.slint`.
    fn tokens() -> HashMap<String, (Rgba, Rgba)> {
        let source = include_str!("../ui/theme.slint");
        let mut tokens = HashMap::new();
        for line in source.lines() {
            let Some(rest) = line.trim().strip_prefix("out property <color> ") else {
                continue;
            };
            let (name, value) = rest
                .split_once(':')
                .unwrap_or_else(|| panic!("token line without a value: {line}"));
            let value = value.trim().trim_end_matches(';');
            let (dark, light) = value
                .strip_prefix("dark ? ")
                .and_then(|v| v.split_once(" : "))
                .unwrap_or_else(|| panic!("token {name} is not `dark ? #D : #L`: {line}"));
            tokens.insert(
                name.trim().to_owned(),
                (Rgba::parse(dark.trim()), Rgba::parse(light.trim())),
            );
        }
        tokens
    }

    /// Normal text: WCAG 1.4.3 AA.
    const TEXT: f64 = 4.5;
    /// Large text, icons and the parts of controls that convey state: WCAG 1.4.3
    /// (large text) and 1.4.11 AA.
    const GRAPHIC: f64 = 3.0;

    /// Pairs the interface draws: (foreground, background layers from the top,
    /// last one opaque, minimum ratio). A name starting with `#` is a fixed colour.
    const PAIRS: &[(&str, &[&str], f64)] = &[
        // Body, secondary and tertiary text on every surface.
        ("text", &["bg"], TEXT),
        ("text", &["sidebar"], TEXT),
        ("text", &["surface"], TEXT),
        ("text", &["surface2"], TEXT),
        ("text", &["surface3"], TEXT),
        ("muted", &["bg"], TEXT),
        ("muted", &["sidebar"], TEXT),
        ("muted", &["surface"], TEXT),
        ("muted", &["surface2"], TEXT),
        ("muted", &["surface3"], TEXT),
        ("faint", &["bg"], TEXT),
        ("faint", &["sidebar"], TEXT),
        ("faint", &["surface"], TEXT),
        ("faint", &["surface2"], TEXT),
        ("faint", &["surface3"], TEXT),
        // Hovered rows keep their text readable.
        ("text", &["hover", "surface"], TEXT),
        ("muted", &["hover", "surface2"], TEXT),
        // Selected navigation item, chips and tiles.
        ("text", &["accent-soft", "sidebar"], TEXT),
        ("text", &["accent-soft", "surface"], TEXT),
        ("muted", &["accent-soft", "surface2"], TEXT),
        // Links and disclosure ("Details") in the accent colour.
        ("accent", &["surface"], TEXT),
        ("accent", &["surface2"], TEXT),
        ("accent", &["surface3"], TEXT),
        // Primary button, current wizard step, badge counts.
        ("on-accent", &["accent-fill"], TEXT),
        ("on-danger", &["danger"], TEXT),
        // Status text: errors, warnings, "applies live", the info line.
        ("danger", &["surface"], TEXT),
        ("danger", &["surface2"], TEXT),
        ("danger", &["danger-soft", "surface"], TEXT),
        ("warning", &["surface"], TEXT),
        ("warning", &["surface2"], TEXT),
        ("warning", &["warning-soft", "bg"], TEXT),
        ("success", &["surface"], TEXT),
        ("success", &["surface2"], TEXT),
        ("info", &["surface"], TEXT),
        ("info", &["surface2"], TEXT),
        // Text of a callout sits on its tint at 10 % over the page.
        ("muted", &["warning-soft", "surface"], TEXT),
        ("text", &["danger-soft", "surface"], TEXT),
        // The X11 desktop badge on the map: page colour on the warning fill.
        ("bg", &["warning"], TEXT),
        // Monitor names on the desktop map are white on the screen colour.
        ("#ffffff", &["screen"], TEXT),
        ("#ffffffb0", &["screen"], TEXT),
        // Measured FPS pill and its warning border on the desktop map.
        ("map-pill-text", &["map-pill", "screen"], TEXT),
        ("map-pill-warning", &["map-pill", "screen"], TEXT),
        ("map-pill-warning", &["screen"], GRAPHIC),
        // Icons and state graphics.
        ("muted", &["surface3"], GRAPHIC),
        ("accent", &["accent-soft", "sidebar"], GRAPHIC),
        ("accent-fill", &["surface"], GRAPHIC),
        ("track", &["surface"], GRAPHIC),
        ("track", &["surface2"], GRAPHIC),
        ("#ffffff", &["track"], GRAPHIC),
        ("#ffffff", &["accent-fill"], GRAPHIC),
        ("success", &["surface2"], GRAPHIC),
        ("warning", &["surface2"], GRAPHIC),
        ("danger", &["surface2"], GRAPHIC),
        ("info", &["surface2"], GRAPHIC),
        // The keyboard focus ring against everything it is drawn over.
        ("focus", &["bg"], GRAPHIC),
        ("focus", &["sidebar"], GRAPHIC),
        ("focus", &["surface"], GRAPHIC),
        ("focus", &["surface2"], GRAPHIC),
        ("focus", &["surface3"], GRAPHIC),
        ("focus", &["accent-soft", "sidebar"], GRAPHIC),
        // Monitor colours: short labels under the knobs, frames on the map,
        // check marks on them (decision `gui/multi-knob-slider`, «UI»).
        ("monitor-0", &["surface"], TEXT),
        ("monitor-1", &["surface"], TEXT),
        ("monitor-2", &["surface"], TEXT),
        ("monitor-3", &["surface"], TEXT),
        ("monitor-4", &["surface"], TEXT),
        ("monitor-0", &["bg"], GRAPHIC),
        ("monitor-1", &["bg"], GRAPHIC),
        ("monitor-2", &["bg"], GRAPHIC),
        ("monitor-3", &["bg"], GRAPHIC),
        ("monitor-4", &["bg"], GRAPHIC),
        ("on-monitor", &["monitor-0"], GRAPHIC),
        ("on-monitor", &["monitor-1"], GRAPHIC),
        ("on-monitor", &["monitor-2"], GRAPHIC),
        ("on-monitor", &["monitor-3"], GRAPHIC),
        ("on-monitor", &["monitor-4"], GRAPHIC),
    ];

    #[test]
    fn theme_tokens_meet_wcag_aa_in_both_themes() {
        let tokens = tokens();
        assert!(tokens.len() >= 25, "theme.slint parsed: {}", tokens.len());
        let pick = |name: &str, dark: bool| -> Rgba {
            if name.starts_with('#') {
                return Rgba::parse(name);
            }
            let (d, l) = tokens
                .get(name)
                .unwrap_or_else(|| panic!("no token {name} in theme.slint"));
            if dark { *d } else { *l }
        };
        let mut failures = Vec::new();
        for dark in [true, false] {
            for (fg, layers, min) in PAIRS {
                let (base, above) = layers.split_last().expect("at least one background");
                let base = pick(base, dark);
                assert!(
                    (base.0[3] - 1.0).abs() < 1e-9,
                    "{fg}: the last background is opaque"
                );
                let background = above
                    .iter()
                    .rev()
                    .fold(base, |below, layer| pick(layer, dark).over(below));
                let got = ratio(pick(fg, dark).over(background), background);
                if got < *min {
                    failures.push(format!(
                        "{} theme: {fg} on {} = {got:.2}, needs {min}",
                        if dark { "dark" } else { "light" },
                        layers.join(" over ")
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
