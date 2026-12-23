//! Ranges of the edit controls, taken from the protocol
//! (`wlr_control::protocol`): the sliders and presets of `ui/*.slint` get them
//! through `Backend`, and the values coming back from the fields are clamped
//! to the same ranges, so the GUI holds no copy of a manager limit.

use std::ops::RangeInclusive;

use wlr_control::protocol::{FPS_RANGE, IdlePolicy, RecentWallpapers};

/// Highest cap of the `reduce` slider of a power policy. A UI choice, not a
/// protocol limit (that is [`wlr_control::protocol::MAX_FPS`]): reducing means
/// fewer frames than a 60 Hz desk shows. A larger saved cap is sent back as
/// it came while the user does not move the slider.
pub const REDUCE_SLIDER_MAX: u32 = 60;

/// Idle delay presets of the settings page, in minutes.
const IDLE_AFTER_MINUTES: [u32; 6] = [1, 5, 10, 15, 30, 60];

/// Presets of «Recent wallpapers kept ready» on the settings page.
const RECENT_PRESETS: [u32; 5] = [0, 4, 8, 16, 32];

/// The numbers of recent wallpapers the settings page offers while `keep` is
/// saved: the presets [`RecentWallpapers::KEEP_RANGE`] accepts, and `keep`.
pub fn recent_choices(keep: u32) -> Vec<u32> {
    let mut choices: Vec<u32> = RECENT_PRESETS
        .into_iter()
        .filter(|count| RecentWallpapers::KEEP_RANGE.contains(count))
        .collect();
    if let Err(index) = choices.binary_search(&keep) {
        choices.insert(index, keep);
    }
    choices
}

/// `fps` within [`FPS_RANGE`].
pub fn clamp_fps(fps: u32) -> u32 {
    clamp(fps, &FPS_RANGE)
}

/// The frame rate a UI slider shows, rounded and within [`FPS_RANGE`].
pub fn fps_from_ui(value: f32) -> u32 {
    // A float→int `as` saturates (NaN gives 0); the clamp follows.
    clamp_fps(value.round() as u32)
}

/// The idle delay from the settings page: [`IdlePolicy::DEFAULT_AFTER_S`]
/// for a negative value, else within [`IdlePolicy::AFTER_S_RANGE`].
pub fn after_s_from_ui(seconds: i32) -> u32 {
    u32::try_from(seconds).map_or(IdlePolicy::DEFAULT_AFTER_S, |s| {
        clamp(s, &IdlePolicy::AFTER_S_RANGE)
    })
}

/// The idle delay presets, in seconds, that [`IdlePolicy::AFTER_S_RANGE`] accepts.
pub fn idle_after_choices() -> Vec<u32> {
    IDLE_AFTER_MINUTES
        .iter()
        .map(|minutes| minutes * 60)
        .filter(|seconds| IdlePolicy::AFTER_S_RANGE.contains(seconds))
        .collect()
}

/// What the controls of `ui/*.slint` accept (`Backend.fps-min` and the rest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiLimits {
    /// Frame-rate slider of the monitor settings, and the lowest `reduce` cap.
    pub fps: RangeInclusive<u32>,
    /// Highest `reduce` cap of a power policy slider.
    pub reduce_fps_max: u32,
    /// Idle delay presets, in seconds.
    pub idle_after_choices: Vec<u32>,
}

impl UiLimits {
    /// The limits the window is set up with.
    pub fn get() -> Self {
        Self {
            fps: FPS_RANGE,
            reduce_fps_max: REDUCE_SLIDER_MAX.min(*FPS_RANGE.end()),
            idle_after_choices: idle_after_choices(),
        }
    }
}

fn clamp(value: u32, range: &RangeInclusive<u32>) -> u32 {
    value.clamp(*range.start(), *range.end())
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{FPS_RANGE, IdlePolicy, MAX_FPS};

    use super::*;

    #[test]
    fn ui_limits_are_the_protocol_ranges() {
        let limits = UiLimits::get();
        assert_eq!(limits.fps, FPS_RANGE);
        assert!(FPS_RANGE.contains(&limits.reduce_fps_max));
        assert!(!limits.idle_after_choices.is_empty());
        assert!(
            limits
                .idle_after_choices
                .iter()
                .all(|s| IdlePolicy::AFTER_S_RANGE.contains(s))
        );
        // The default delay is one of the presets, so a fresh setup shows it chosen.
        assert!(
            limits
                .idle_after_choices
                .contains(&IdlePolicy::DEFAULT_AFTER_S)
        );
    }

    #[test]
    fn recent_choices_show_the_saved_number() {
        assert!(RECENT_PRESETS.contains(&RecentWallpapers::DEFAULT_KEEP));
        assert_eq!(recent_choices(8), RECENT_PRESETS);
        assert_eq!(recent_choices(12), [0, 4, 8, 12, 16, 32]);
    }

    #[test]
    fn values_from_the_fields_stay_in_the_protocol_ranges() {
        assert_eq!(fps_from_ui(0.0), *FPS_RANGE.start());
        assert_eq!(fps_from_ui(-3.0), *FPS_RANGE.start());
        assert_eq!(fps_from_ui(f32::NAN), *FPS_RANGE.start());
        assert_eq!(fps_from_ui(59.6), 60);
        assert_eq!(fps_from_ui(1e9), MAX_FPS);
        assert_eq!(clamp_fps(MAX_FPS + 1), MAX_FPS);
        assert_eq!(after_s_from_ui(-1), IdlePolicy::DEFAULT_AFTER_S);
        assert_eq!(after_s_from_ui(0), *IdlePolicy::AFTER_S_RANGE.start());
        assert_eq!(after_s_from_ui(i32::MAX), *IdlePolicy::AFTER_S_RANGE.end());
    }
}
