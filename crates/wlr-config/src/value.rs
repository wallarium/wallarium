//! Values of the keys: what each type accepts and how it is written.

use std::num::NonZeroU64;

use toml_edit::{Array, Value};
use wlr_control::{
    fps::RefreshDivisor,
    protocol::{
        FPS_RANGE, Fit, PlaybackRate, Position, PowerMode, PowerPolicy, PresentationMode,
        VideoColor, WebRendererPolicy,
    },
};

use crate::{
    names::{Shown, UserPath, WallpaperName},
    problem::Expected,
};

/// A type of value in the file.
pub(crate) trait Setting: Sized + PartialEq {
    /// What the type accepts, for the error message.
    const EXPECTED: Expected;
    /// The value, if it fits.
    fn read(value: &Value) -> Option<Self>;
    /// The value as the program writes it.
    fn write(&self) -> Value;
}

impl Setting for bool {
    const EXPECTED: Expected = Expected::Switch;
    fn read(value: &Value) -> Option<Self> {
        value.as_bool()
    }
    fn write(&self) -> Value {
        (*self).into()
    }
}

/// A whole number from `MIN` to `MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Whole<const MIN: u32, const MAX: u32>(u32);

impl<const MIN: u32, const MAX: u32> Whole<MIN, MAX> {
    /// `value`, if it is within the range.
    pub fn new(value: u32) -> Option<Self> {
        (MIN..=MAX).contains(&value).then_some(Self(value))
    }

    /// The number.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl<const MIN: u32, const MAX: u32> Setting for Whole<MIN, MAX> {
    const EXPECTED: Expected = Expected::Whole { min: MIN, max: MAX };
    fn read(value: &Value) -> Option<Self> {
        Self::new(u32::try_from(value.as_integer()?).ok()?)
    }
    fn write(&self) -> Value {
        i64::from(self.0).into()
    }
}

/// A time from `MIN` to `MAX` seconds, written `"90 s"`, `"15 min"` or `"2 h"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seconds<const MIN: u32, const MAX: u32>(u32);

/// Units of [`Seconds`], the largest first.
const UNITS: [(&str, u32); 3] = [("h", 3600), ("min", 60), ("s", 1)];

impl<const MIN: u32, const MAX: u32> Seconds<MIN, MAX> {
    /// `seconds`, if it is within the range.
    pub fn new(seconds: u32) -> Option<Self> {
        (MIN..=MAX).contains(&seconds).then_some(Self(seconds))
    }

    /// The seconds.
    pub fn get(self) -> u32 {
        self.0
    }
}

impl<const MIN: u32, const MAX: u32> Setting for Seconds<MIN, MAX> {
    const EXPECTED: Expected = Expected::Duration {
        min_s: MIN,
        max_s: MAX,
    };
    fn read(value: &Value) -> Option<Self> {
        let (count, unit) = quantity(value.as_str()?)?;
        let (_, scale) = UNITS.iter().find(|(name, _)| *name == unit)?;
        Self::new(count.checked_mul(*scale)?)
    }
    fn write(&self) -> Value {
        duration_text(self.0).into()
    }
}

/// `seconds` as the file writes them: `90 s`, `15 min`, `2 h`.
pub fn duration_text(seconds: u32) -> String {
    let (unit, scale) = UNITS
        .into_iter()
        .find(|(_, scale)| seconds.is_multiple_of(*scale))
        .expect("the last unit is one second");
    format!("{} {unit}", seconds / scale)
}

/// `15 fps` as `(15, "fps")`; the space may be missing.
fn quantity(text: &str) -> Option<(u32, &str)> {
    let text = text.trim();
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    Some((text[..digits].parse().ok()?, text[digits..].trim_start()))
}

/// Frame rate of a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fps(Rate);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rate {
    Cap(u32),
    Refresh(RefreshDivisor),
}

impl Fps {
    const REFRESH: &str = "refresh";

    /// At most `fps` frames per second.
    pub fn cap(fps: u32) -> Option<Self> {
        FPS_RANGE.contains(&fps).then_some(Self(Rate::Cap(fps)))
    }

    /// Every `divisor`-th refresh of the screen.
    pub fn refresh(divisor: RefreshDivisor) -> Self {
        Self(Rate::Refresh(divisor))
    }

    /// The cap, unless the rate follows the screen.
    pub fn as_cap(self) -> Option<u32> {
        match self.0 {
            Rate::Cap(fps) => Some(fps),
            Rate::Refresh(_) => None,
        }
    }

    /// The divisor, if the rate follows the screen.
    pub fn as_divisor(self) -> Option<RefreshDivisor> {
        match self.0 {
            Rate::Cap(_) => None,
            Rate::Refresh(divisor) => Some(divisor),
        }
    }
}

impl Setting for Fps {
    const EXPECTED: Expected = Expected::Fps;
    fn read(value: &Value) -> Option<Self> {
        if let Some(fps) = value.as_integer() {
            return Self::cap(u32::try_from(fps).ok()?);
        }
        let rest = value.as_str()?.strip_prefix(Self::REFRESH)?;
        let divisor = if rest.is_empty() {
            1
        } else {
            // `refresh/1` and `refresh/02` are not second spellings.
            let digits = rest.strip_prefix('/')?;
            let divisor = digits.parse::<u32>().ok()?;
            (divisor > 1 && divisor.to_string() == digits).then_some(divisor)?
        };
        RefreshDivisor::new(divisor).map(Self::refresh)
    }
    fn write(&self) -> Value {
        match self.0 {
            Rate::Cap(fps) => i64::from(fps).into(),
            Rate::Refresh(divisor) if divisor.get() == 1 => Self::REFRESH.into(),
            Rate::Refresh(divisor) => format!("{}/{}", Self::REFRESH, divisor.get()).into(),
        }
    }
}

/// What happens to a picture in some condition: `"play"`, `"pause"`, `"15 fps"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule(PowerPolicy);

impl Rule {
    /// The rule of `policy`; `None` for a policy the service refuses.
    pub fn new(policy: PowerPolicy) -> Option<Self> {
        let valid = match policy.mode {
            PowerMode::Off | PowerMode::Pause => policy.fps.is_none(),
            PowerMode::Reduce => policy.fps.is_none_or(|fps| FPS_RANGE.contains(&fps)),
        };
        valid.then_some(Self(policy))
    }

    /// The policy of the service.
    pub fn policy(&self) -> &PowerPolicy {
        &self.0
    }
}

impl Setting for Rule {
    const EXPECTED: Expected = Expected::Rule;
    fn read(value: &Value) -> Option<Self> {
        Self::new(match value.as_str()? {
            "play" => PowerPolicy::OFF,
            "pause" => PowerPolicy::PAUSE,
            text => match quantity(text)? {
                (fps, "fps") => PowerPolicy::reduce(fps),
                _ => return None,
            },
        })
    }
    fn write(&self) -> Value {
        match self.0.reduce_fps() {
            Some(fps) => format!("{fps} fps").into(),
            None if self.0.mode == PowerMode::Pause => "pause".into(),
            None => "play".into(),
        }
    }
}

impl Setting for PlaybackRate {
    const EXPECTED: Expected = Expected::Speed;
    fn read(value: &Value) -> Option<Self> {
        Self::from_f64(number(value)?).ok()
    }
    fn write(&self) -> Value {
        number_value(self.as_f64())
    }
}

impl Setting for Position {
    const EXPECTED: Expected = Expected::Position;
    fn read(value: &Value) -> Option<Self> {
        let array = value.as_array()?;
        let mut coordinates = array.iter().map(number);
        let (x, y) = (coordinates.next()??, coordinates.next()??);
        coordinates.next().is_none().then_some(())?;
        Self::new(x, y).ok()
    }
    fn write(&self) -> Value {
        Value::Array(Array::from_iter([
            number_value(self.x()),
            number_value(self.y()),
        ]))
    }
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|whole| whole as f64))
        .filter(|number| number.is_finite())
}

/// `2` rather than `2.0`.
fn number_value(number: f64) -> Value {
    const EXACT: f64 = 9_007_199_254_740_992.0;
    if number.fract() == 0.0 && number.abs() < EXACT {
        // Whole and below 2^53, so the cast is exact.
        (number as i64).into()
    } else {
        number.into()
    }
}

/// Settings that are one word of a fixed list.
macro_rules! words {
    ($($ty:ty { $($variant:path => $word:literal,)* })*) => {$(
        impl Setting for $ty {
            const EXPECTED: Expected = Expected::OneOf(&[$($word),*]);
            fn read(value: &Value) -> Option<Self> {
                match value.as_str()? {
                    $($word => Some($variant),)*
                    _ => None,
                }
            }
            fn write(&self) -> Value {
                match self {
                    $($variant => $word.into(),)*
                }
            }
        }
    )*};
}

/// Colour theme of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    /// As the desktop.
    System,
    /// Light.
    Light,
    /// Dark.
    Dark,
}

/// Language of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// As the system.
    System,
    /// English.
    English,
    /// Russian.
    Russian,
}

words! {
    Theme { Theme::System => "system", Theme::Light => "light", Theme::Dark => "dark", }
    Language { Language::System => "system", Language::English => "en", Language::Russian => "ru", }
    Fit { Fit::Cover => "cover", Fit::Contain => "contain", Fit::Stretch => "stretch", }
    VideoColor { VideoColor::Gpu => "gpu", VideoColor::Cpu => "cpu", }
    WebRendererPolicy {
        WebRendererPolicy::Hardware => "hardware",
        WebRendererPolicy::Software => "software",
    }
    PresentationMode {
        PresentationMode::Source => "source",
        PresentationMode::Fixed => "fixed",
    }
}

/// Short text without control characters: a device or a time zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name(String);

impl Name {
    const MAX_BYTES: usize = 255;

    /// `text`, if it is 1 to 255 bytes without control characters.
    pub fn new(text: impl Into<String>) -> Option<Self> {
        let text = text.into();
        (!text.is_empty() && text.len() <= Self::MAX_BYTES && !text.chars().any(char::is_control))
            .then_some(Self(text))
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Setting for Name {
    const EXPECTED: Expected = Expected::Text;
    fn read(value: &Value) -> Option<Self> {
        Self::new(value.as_str()?)
    }
    fn write(&self) -> Value {
        self.0.as_str().into()
    }
}

impl Setting for UserPath {
    const EXPECTED: Expected = Expected::Path;
    fn read(value: &Value) -> Option<Self> {
        Self::new(value.as_str()?)
    }
    fn write(&self) -> Value {
        self.as_str().into()
    }
}

/// A list of paths, at most [`UserPaths::MAX`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPaths(Vec<UserPath>);

impl UserPaths {
    /// Most paths of one list.
    pub const MAX: usize = 64;

    /// `paths`, unless there are too many.
    pub fn new(paths: Vec<UserPath>) -> Option<Self> {
        (paths.len() <= Self::MAX).then_some(Self(paths))
    }

    /// The paths in their order.
    pub fn as_slice(&self) -> &[UserPath] {
        &self.0
    }
}

impl Setting for UserPaths {
    const EXPECTED: Expected = Expected::Paths;
    fn read(value: &Value) -> Option<Self> {
        Self::new(
            value
                .as_array()?
                .iter()
                .map(UserPath::read)
                .collect::<Option<_>>()?,
        )
    }
    fn write(&self) -> Value {
        Value::Array(self.0.iter().map(Setting::write).collect())
    }
}

impl Setting for Shown {
    const EXPECTED: Expected = Expected::Wallpaper;
    fn read(value: &Value) -> Option<Self> {
        if let Some(id) = value.as_integer() {
            let id = NonZeroU64::new(u64::try_from(id).ok()?)?;
            return Some(Self::Wallpaper(WallpaperName::Workshop(id)));
        }
        match value.as_str()? {
            WallpaperName::NONE => Some(Self::Nothing),
            name => WallpaperName::parse(name).map(Self::Wallpaper),
        }
    }
    fn write(&self) -> Value {
        match self {
            Self::Nothing => WallpaperName::NONE.into(),
            Self::Wallpaper(WallpaperName::Workshop(id)) => match i64::try_from(id.get()) {
                Ok(id) => id.into(),
                Err(_) => id.to_string().into(),
            },
            Self::Wallpaper(name) => name.to_string().into(),
        }
    }
}

/// A number that is neither infinite nor NaN.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Finite(f64);

impl Finite {
    /// `number`, if it is finite.
    pub fn new(number: f64) -> Option<Self> {
        number.is_finite().then_some(Self(number))
    }

    /// The number.
    pub fn get(self) -> f64 {
        self.0
    }
}

/// A property value as written. Its real type (a colour, an option, a file) is
/// known only next to the wallpaper.
#[derive(Debug, Clone, PartialEq)]
pub enum Property {
    /// `true` or `false`.
    Switch(bool),
    /// A number.
    Number(Finite),
    /// Text, a colour, an option or a path.
    Text(String),
}

impl Setting for Property {
    const EXPECTED: Expected = Expected::Property;
    fn read(value: &Value) -> Option<Self> {
        value
            .as_bool()
            .map(Self::Switch)
            .or_else(|| number(value).and_then(Finite::new).map(Self::Number))
            .or_else(|| value.as_str().map(|text| Self::Text(text.to_owned())))
    }
    fn write(&self) -> Value {
        match self {
            Self::Switch(on) => (*on).into(),
            Self::Number(number) => number_value(number.get()),
            Self::Text(text) => text.as_str().into(),
        }
    }
}
