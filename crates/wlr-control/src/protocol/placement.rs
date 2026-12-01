//! How a wallpaper picture is placed on its output: `fit` and `position`.
//!
//! The same idea as CSS `object-fit` and `object-position`. `cover` fills
//! the output and crops what does not fit, `contain` shows the whole picture
//! with black bars, `stretch` fills the output and distorts the aspect ratio.
//! `position` picks which part of a `cover` picture stays visible; it means
//! nothing to the other two modes and is refused with them by the manager.

use std::fmt;

use serde::{Deserialize, Serialize};

/// `fit`: how the picture fills the output (desired config version 7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum Fit {
    /// Fill the output, keep the aspect ratio, crop the excess (default;
    /// omitted from the JSON).
    #[default]
    Cover,
    /// Show the whole picture, keep the aspect ratio, black bars around it.
    Contain,
    /// Fill the output exactly, the aspect ratio is not kept.
    Stretch,
}

closed_code_enum!(Fit {
    Cover => "cover",
    Contain => "contain",
    Stretch => "stretch",
});

impl Fit {
    /// Every mode this crate knows, in the order inspect lists them.
    pub const ALL: [Self; 3] = [Self::Cover, Self::Contain, Self::Stretch];

    /// Whether this is the default [`Fit::Cover`].
    pub fn is_cover(&self) -> bool {
        *self == Self::Cover
    }

    /// Whether `position` means anything with this mode: only `cover` crops,
    /// so only `cover` takes a position; `contain` and `stretch` show the
    /// whole picture and accept only the centre.
    pub fn takes_position(&self) -> bool {
        self.is_cover()
    }

    /// Whether `position` may go with this mode: any position when it
    /// [takes one](Self::takes_position), otherwise only the centre.
    pub fn accepts_position(&self, position: Position) -> bool {
        self.takes_position() || position.is_center()
    }

    /// The spelling used in JSON and on the worker command line.
    pub fn name(&self) -> &str {
        self.code()
    }

    /// The mode spelled `name`, if this crate knows it.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::from_code(name)
    }
}

impl fmt::Display for Fit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// `position`: the point of a `cover` picture that stays at the same point
/// of the output, `[x, y]` with each coordinate in `0..=1` (`[0, 0]` the top
/// left corner, `[0.5, 0.5]` the centre, the default and omitted from the
/// JSON). Desired config version 7.
///
/// Stored in whole ten-thousandths so that assignments stay `Eq` and compare
/// exactly; a written value is rounded to the nearest ten-thousandth (a
/// hundredth of a pixel on an 8K output), a value outside `0..=1` is refused,
/// never clamped (decision `protocol/playback-rate-field`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "[f64; 2]", into = "[f64; 2]")]
pub struct Position {
    x: u16,
    y: u16,
}

impl Position {
    /// Units per 1.0 of a coordinate.
    pub const SCALE: u16 = 10_000;
    /// The default: the centre of the picture at the centre of the output.
    pub const CENTER: Self = Self {
        x: Self::SCALE / 2,
        y: Self::SCALE / 2,
    };

    /// A position from coordinates in `0..=1`, rounded to ten-thousandths.
    ///
    /// # Errors
    ///
    /// A coordinate is not finite or lies outside `0..=1`.
    pub fn new(x: f64, y: f64) -> Result<Self, PositionError> {
        Ok(Self {
            x: units(x)?,
            y: units(y)?,
        })
    }

    /// A position from whole ten-thousandths, each `0..=10000`.
    pub fn from_units(x: u16, y: u16) -> Option<Self> {
        (x <= Self::SCALE && y <= Self::SCALE).then_some(Self { x, y })
    }

    /// Whether this is the default [`Position::CENTER`].
    pub fn is_center(&self) -> bool {
        *self == Self::CENTER
    }

    /// Horizontal coordinate in ten-thousandths.
    pub fn x_units(self) -> u16 {
        self.x
    }

    /// Vertical coordinate in ten-thousandths.
    pub fn y_units(self) -> u16 {
        self.y
    }

    /// Horizontal coordinate, `0..=1`.
    pub fn x(self) -> f64 {
        f64::from(self.x) / f64::from(Self::SCALE)
    }

    /// Vertical coordinate, `0..=1`.
    pub fn y(self) -> f64 {
        f64::from(self.y) / f64::from(Self::SCALE)
    }
}

impl Default for Position {
    fn default() -> Self {
        Self::CENTER
    }
}

/// `X,Y` with a dot as the decimal separator: the worker's `--position`.
impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.x(), self.y())
    }
}

/// A `position` coordinate that is not a number in `0..=1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionError;

impl fmt::Display for PositionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("position coordinates must be numbers in 0..=1")
    }
}

impl std::error::Error for PositionError {}

fn units(value: f64) -> Result<u16, PositionError> {
    if !(0.0..=1.0).contains(&value) {
        // Also NaN: no range contains it.
        return Err(PositionError);
    }
    let scaled = (value * f64::from(Position::SCALE)).round();
    // In 0..=10000 after the range check, so the cast is exact.
    Ok(scaled as u16)
}

impl TryFrom<[f64; 2]> for Position {
    type Error = PositionError;

    fn try_from([x, y]: [f64; 2]) -> Result<Self, PositionError> {
        Self::new(x, y)
    }
}

impl From<Position> for [f64; 2] {
    fn from(position: Position) -> Self {
        [position.x(), position.y()]
    }
}

/// `capabilities.fit` of inspect: whether `fit` and `position` can be set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FitSupport {
    /// The listed modes may be set; `position` goes with `cover`.
    Supported {
        /// Accepted modes.
        modes: Vec<Fit>,
    },
    /// Only the default `cover` at the centre is accepted.
    Unsupported {
        /// Machine-readable category (`web-unsupported`, `kind-unsupported`,
        /// `unsupported-wallpaper`).
        code: String,
        /// Human-readable reason.
        reason: String,
    },
}
