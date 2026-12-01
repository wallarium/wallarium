//! `playback_rate` of an assignment: the speed of the wallpaper's media clock.
//!
//! On the wire it is a JSON number in `0.25..=4` with at most two decimals
//! (`1.5`); inside it is an exact count of hundredths, so assignments stay
//! `Eq` and clocks scale time with integer arithmetic. A value off the 0.01
//! grid or outside the range is refused, never rounded or clamped.

use std::{fmt, num::NonZeroU16, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Desired config version that adds `playback_rate` to assignments; version
/// 9 ([`super::SHARED_PROCESSES_VERSION`]) follows it.
pub const PLAYBACK_RATE_VERSION: u32 = 8;

/// How far `rate · 100` may be from an integer and still count as on the grid:
/// absorbs the binary representation of decimal input (`0.29 · 100`), never a
/// third decimal (`1.005 · 100` is 0.5 away).
const GRID_TOLERANCE: f64 = 1e-9;

/// Playback speed in hundredths of normal, `25..=400` (0.25×…4×).
///
/// The range is the schema's; a project kind may accept less (inspect
/// reports its `min` and `max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PlaybackRate(NonZeroU16);

impl PlaybackRate {
    /// Lowest rate of the schema, in hundredths.
    pub const MIN_HUNDREDTHS: u16 = 25;
    /// Highest rate of the schema, in hundredths.
    pub const MAX_HUNDREDTHS: u16 = 400;
    /// Normal speed (1×), the meaning of an absent field.
    pub const NORMAL: Self = Self(NonZeroU16::new(100).expect("100 is not zero"));

    /// The rate of `hundredths`, or `None` outside `25..=400`.
    pub const fn from_hundredths(hundredths: u16) -> Option<Self> {
        if hundredths < Self::MIN_HUNDREDTHS || hundredths > Self::MAX_HUNDREDTHS {
            return None;
        }
        match NonZeroU16::new(hundredths) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// The rate in hundredths of normal speed.
    pub const fn hundredths(self) -> u16 {
        self.0.get()
    }

    /// Whether this is normal speed, which is stored as an absent field.
    pub const fn is_normal(self) -> bool {
        self.0.get() == 100
    }

    /// The wire value (`1.5` for 150 hundredths).
    pub fn as_f64(self) -> f64 {
        f64::from(self.hundredths()) / 100.0
    }

    /// Parses a wire value.
    ///
    /// # Errors
    ///
    /// The value is not finite, lies outside `0.25..=4`, or has more than two
    /// decimals.
    pub fn from_f64(value: f64) -> Result<Self, PlaybackRateError> {
        if !value.is_finite() {
            return Err(PlaybackRateError::NotFinite);
        }
        let scaled = value * 100.0;
        let lowest = f64::from(Self::MIN_HUNDREDTHS);
        let highest = f64::from(Self::MAX_HUNDREDTHS);
        if scaled < lowest - GRID_TOLERANCE || scaled > highest + GRID_TOLERANCE {
            return Err(PlaybackRateError::OutOfRange(value));
        }
        let whole = scaled.round();
        if (scaled - whole).abs() > GRID_TOLERANCE {
            return Err(PlaybackRateError::OffStep(value));
        }
        // `whole` is an integer within 25..=400, so the conversion is exact.
        let hundredths = whole as u16;
        Self::from_hundredths(hundredths).ok_or(PlaybackRateError::OutOfRange(value))
    }
}

impl Default for PlaybackRate {
    fn default() -> Self {
        Self::NORMAL
    }
}

/// Shortest decimal form: `1`, `1.5`, `0.25`.
impl fmt::Display for PlaybackRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.hundredths() / 100;
        let fraction = self.hundredths() % 100;
        if fraction == 0 {
            write!(f, "{whole}")
        } else if fraction.is_multiple_of(10) {
            write!(f, "{whole}.{}", fraction / 10)
        } else {
            write!(f, "{whole}.{fraction:02}")
        }
    }
}

impl FromStr for PlaybackRate {
    type Err = PlaybackRateError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let value: f64 = text
            .trim()
            .parse()
            .map_err(|_| PlaybackRateError::NotFinite)?;
        Self::from_f64(value)
    }
}

impl Serialize for PlaybackRate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.as_f64())
    }
}

impl<'de> Deserialize<'de> for PlaybackRate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        Self::from_f64(value).map_err(de::Error::custom)
    }
}

/// Why a value is not a [`PlaybackRate`].
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum PlaybackRateError {
    /// Not a finite number.
    #[error("playback_rate must be a finite number")]
    NotFinite,
    /// Outside the schema range.
    #[error("playback_rate {0} is outside 0.25..=4")]
    OutOfRange(f64),
    /// More than two decimals.
    #[error("playback_rate {0} is not a multiple of 0.01")]
    OffStep(f64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_values_on_the_grid_parse_to_exact_hundredths() {
        let cases = [
            (0.25, 25),
            (0.29, 29),
            (1.0, 100),
            (1.1, 110),
            (1.5, 150),
            (2.0, 200),
            (3.99, 399),
            (4.0, 400),
        ];
        for (value, hundredths) in cases {
            let rate =
                PlaybackRate::from_f64(value).unwrap_or_else(|error| panic!("{value}: {error}"));
            assert_eq!(rate.hundredths(), hundredths, "value {value}");
        }
    }

    #[test]
    fn off_grid_and_out_of_range_values_are_refused_not_rounded() {
        let cases = [
            (0.24, PlaybackRateError::OutOfRange(0.24)),
            (4.01, PlaybackRateError::OutOfRange(4.01)),
            (0.0, PlaybackRateError::OutOfRange(0.0)),
            (-1.0, PlaybackRateError::OutOfRange(-1.0)),
            (1.005, PlaybackRateError::OffStep(1.005)),
            (0.255, PlaybackRateError::OffStep(0.255)),
            (f64::NAN, PlaybackRateError::NotFinite),
            (f64::INFINITY, PlaybackRateError::NotFinite),
        ];
        for (value, error) in cases {
            match PlaybackRate::from_f64(value) {
                Err(got) if value.is_nan() => assert_eq!(got, PlaybackRateError::NotFinite),
                got => assert_eq!(got, Err(error), "value {value}"),
            }
        }
    }

    #[test]
    fn every_grid_value_round_trips_through_json_and_text() {
        for hundredths in PlaybackRate::MIN_HUNDREDTHS..=PlaybackRate::MAX_HUNDREDTHS {
            let rate = PlaybackRate::from_hundredths(hundredths).expect("in range");
            let json = serde_json::to_string(&rate).expect("serializes");
            let back: PlaybackRate = serde_json::from_str(&json).expect("parses back");
            assert_eq!(back, rate, "json {json}");
            let text = rate.to_string();
            assert_eq!(text.parse::<PlaybackRate>(), Ok(rate), "text {text}");
        }
    }

    #[test]
    fn display_and_json_use_the_shortest_decimal() {
        for (hundredths, text) in [
            (100, "1"),
            (150, "1.5"),
            (25, "0.25"),
            (105, "1.05"),
            (400, "4"),
        ] {
            let rate = PlaybackRate::from_hundredths(hundredths).expect("in range");
            assert_eq!(rate.to_string(), text);
        }
        let rate = PlaybackRate::from_hundredths(110).expect("in range");
        assert_eq!(serde_json::to_string(&rate).expect("serializes"), "1.1");
    }

    #[test]
    fn hundredths_outside_the_schema_are_not_rates() {
        for hundredths in [0, 24, 401, u16::MAX] {
            assert_eq!(
                PlaybackRate::from_hundredths(hundredths),
                None,
                "{hundredths}"
            );
        }
    }
}
