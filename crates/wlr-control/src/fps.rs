//! Frame-rate modes: how a configured rate maps onto the output refresh.
//!
//! The vocabulary of `fps_mode` and `divisor` in the desired configuration and
//! the one rule that decides whether a cap is a whole number of refreshes or an
//! exact average ([`cap_divisor`], [`cap_rate`]). It lives here, in the
//! portable protocol crate, so the engine (through `wlr-platform`) and the
//! picker share it on every OS without the picker pulling in Wayland
//! (decisions `gui/rate-divisor-selector` and `platform/wlr-gui-cross-check`).

/// How the frame-rate limit relates to the output's refresh rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FpsMode {
    /// `max_fps` is an exact limit on the average presented frames per second:
    /// on a known refresh the average is min(`max_fps`, refresh), each frame
    /// held for the whole refreshes around refresh / `max_fps` (100 on 144 Hz:
    /// one or two). A cap within 0.5 % of a whole number of refreshes keeps
    /// that whole number ([`cap_divisor`]), so a cap equal to a dirty refresh
    /// presents on every refresh (decision `power/cap-exact-average`).
    #[default]
    Cap,
    /// Present on every n-th refresh for a fixed n; `max_fps` does not limit it.
    /// While the output reports no refresh rate the spacing is n / 60 s.
    RefreshDivisor(RefreshDivisor),
}

impl FpsMode {
    /// Stable configuration and CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Cap => "cap",
            Self::RefreshDivisor(_) => "refresh-divisor",
        }
    }

    /// Parses [`Self::name`] together with the divisor that `refresh-divisor`
    /// requires and the other modes refuse.
    ///
    /// # Errors
    /// An unknown name, a missing or out-of-range divisor with
    /// `refresh-divisor`, or a divisor with another mode.
    pub fn parse(value: &str, divisor: Option<u64>) -> Result<Self, &'static str> {
        let mode = match value {
            "cap" => Self::Cap,
            "refresh-divisor" => {
                let divisor =
                    divisor.ok_or("fps_mode \"refresh-divisor\" requires divisor 1..8")?;
                return u32::try_from(divisor)
                    .ok()
                    .and_then(RefreshDivisor::new)
                    .map(Self::RefreshDivisor)
                    .ok_or("divisor must be in 1..8");
            }
            _ => return Err("fps_mode must be \"cap\" or \"refresh-divisor\""),
        };
        match divisor {
            None => Ok(mode),
            Some(_) => Err("divisor is only valid with fps_mode \"refresh-divisor\""),
        }
    }

    /// The divisor of [`Self::RefreshDivisor`].
    pub fn divisor(self) -> Option<RefreshDivisor> {
        match self {
            Self::RefreshDivisor(divisor) => Some(divisor),
            Self::Cap => None,
        }
    }
}

/// Refreshes per presented frame in [`FpsMode::RefreshDivisor`], 1..=8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RefreshDivisor(u8);

impl RefreshDivisor {
    /// Largest accepted divisor: 240 Hz / 8 = 30 frames per second.
    pub const MAX: u32 = 8;

    /// `None` outside 1..=[`Self::MAX`].
    pub fn new(divisor: u32) -> Option<Self> {
        (1..=Self::MAX)
            .contains(&divisor)
            .then(|| u8::try_from(divisor).ok().map(Self))
            .flatten()
    }

    /// The divisor value.
    pub fn get(self) -> u32 {
        u32::from(self.0)
    }

    /// Smallest number of refreshes per frame that keeps `refresh / n` within
    /// `fps`, unclamped and at least 1. A refresh up to 0.5 % above `fps` counts
    /// as `fps`: modes advertise 144.001 Hz, and a strict ceil would read
    /// 144.001 Hz under 144 as two refreshes per frame (72 fps). 0.5 % stays
    /// far below the next whole step.
    pub fn under_cap(refresh_mhz: u32, fps: u32) -> u32 {
        let tolerant_cap = u64::from(fps.max(1)) * u64::from(1000 + TOLERANCE_PER_MILLE);
        let divisor = u64::from(refresh_mhz).div_ceil(tolerant_cap).max(1);
        u32::try_from(divisor).unwrap_or(u32::MAX)
    }

    /// Upper bound on presented frames per second for producers that need a
    /// rate before the refresh is known: the fastest refresh the engine
    /// accepts ([`MAX_FPS`](crate::protocol::MAX_FPS) Hz) divided by n,
    /// rounded up.
    pub fn producer_fps(self) -> u32 {
        crate::protocol::MAX_FPS.div_ceil(self.get())
    }
}

/// How far, in thousandths, a refresh may exceed an fps value and still count
/// as that fps in [`RefreshDivisor::under_cap`].
const TOLERANCE_PER_MILLE: u32 = 5;

/// Refreshes per frame when `cap` `fps` is a whole number of refreshes of
/// `refresh_mhz`: refresh / n within 0.5 % of `fps` (60 on 120 Hz, 144 on
/// 144.001 Hz), or a cap at or above the refresh (n = 1). `None`: the cap is
/// kept as an exact average of `fps` with frames held for ⌊refresh / fps⌋ and
/// ⌈refresh / fps⌉ refreshes (decision `power/cap-exact-average`).
pub fn cap_divisor(refresh_mhz: u32, fps: u32) -> Option<u32> {
    let divisor = RefreshDivisor::under_cap(refresh_mhz, fps);
    // refresh / n >= fps * (1 - tolerance), in mHz.
    let whole = u64::from(refresh_mhz)
        >= u64::from(divisor) * u64::from(fps.max(1)) * u64::from(1000 - TOLERANCE_PER_MILLE);
    (divisor == 1 || whole).then_some(divisor)
}

/// Average presented frames per second of `cap` `fps` on `refresh_mhz`:
/// refresh / n for a whole number of refreshes ([`cap_divisor`]), otherwise
/// `fps` itself.
pub fn cap_rate(refresh_mhz: u32, fps: u32) -> f64 {
    match cap_divisor(refresh_mhz, fps) {
        Some(divisor) => f64::from(refresh_mhz) / 1000.0 / f64::from(divisor),
        None => f64::from(fps),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divisor_is_required_only_by_refresh_divisor_and_bounded() {
        let two = RefreshDivisor::new(2).unwrap();
        assert_eq!(
            FpsMode::parse("refresh-divisor", Some(2)),
            Ok(FpsMode::RefreshDivisor(two))
        );
        assert_eq!(FpsMode::parse("cap", None), Ok(FpsMode::Cap));
        for (mode, divisor) in [
            ("refresh-divisor", None),
            ("refresh-divisor", Some(0)),
            ("refresh-divisor", Some(9)),
            ("refresh-divisor", Some(u64::from(u32::MAX) + 1)),
            ("cap", Some(1)),
            ("output", None),
            ("output", Some(1)),
            ("adaptive", None),
        ] {
            assert!(FpsMode::parse(mode, divisor).is_err(), "{mode} {divisor:?}");
        }
        assert_eq!(RefreshDivisor::new(8).map(RefreshDivisor::get), Some(8));
        assert_eq!(RefreshDivisor::new(0), None);
        assert_eq!(RefreshDivisor::new(9), None);
        assert_eq!(RefreshDivisor::new(256 + 2), None);
    }

    #[test]
    fn cap_is_whole_refreshes_only_within_half_a_percent() {
        for (refresh_mhz, fps, expected) in [
            (144_001, 144, Some(1)),
            (144_000, 240, Some(1)),
            (59_940, 60, Some(1)),
            (60_000, 30, Some(2)),
            (120_000, 60, Some(2)),
            (144_000, 72, Some(2)),
            (240_000, 60, Some(4)),
            (60_000, 15, Some(4)),
            // Not a whole number of refreshes: the exact average.
            (144_000, 100, None),
            (144_000, 60, None),
            (144_000, 143, None),
            (120_000, 50, None),
        ] {
            assert_eq!(
                cap_divisor(refresh_mhz, fps),
                expected,
                "{refresh_mhz} mHz, fps {fps}"
            );
        }
        // 143.5 / 2 = 71.75 is within 0.5 % of 72; 144 / 2 is not of 73.
        assert_eq!(cap_divisor(144_000, 73), None);
        assert_eq!(cap_divisor(143_500, 72), Some(2));
        assert_eq!(cap_rate(144_000, 100), 100.0);
        assert_eq!(cap_rate(144_000, 72), 72.0);
        assert_eq!(cap_rate(144_000, 240), 144.0);
    }

    #[test]
    fn under_cap_tolerates_dirty_refresh_and_never_rounds_down() {
        for (refresh_mhz, fps, expected) in [
            (144_001, 144, 1),
            (144_000, 60, 3),
            (120_000, 60, 2),
            (59_940, 60, 1),
            (144_001, 72, 2),
            (240_000, 144, 2),
            (144_720, 144, 1),
            (144_721, 144, 2),
            (240_000, 1, 239),
        ] {
            assert_eq!(
                RefreshDivisor::under_cap(refresh_mhz, fps),
                expected,
                "{refresh_mhz} mHz, fps {fps}"
            );
        }
    }
}
