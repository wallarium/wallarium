//! Measured frame rates on monitor map tiles (decision `gui/fps-on-monitor-map`).
//! Each tile compares its own measurements (`OutputStatus.frames`) with the
//! rate it aims at (`applied_hz`).
//!
//! The manager measures over a 5 s window and reports a change of at least
//! `max(1 fps, 3 %)` at most once per 5 s (decision `protocol/status-frame-stats`).

use wlr_control::protocol::{FrameSource, FrameStats, PowerEffect};

use crate::model::OutputView;

// Match the FPS pill and corner checkbox geometry in ui/details.slint.
const PILL_HEIGHT: f64 = 18.0;
const PILL_MARGIN: f64 = 5.0;
const PILL_PADDING: f64 = 12.0;
const CORNER_BOX_BOTTOM: f64 = 6.0 + 18.0;
const BADGE_GAP: f64 = 4.0;

/// The FPS label that fits in a monitor tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pill {
    /// The tile has no room for the pill.
    None,
    /// The full frame-rate label fits.
    Full,
    /// Only the compact frame-rate label fits.
    Short,
}

/// Choose a label using measured text widths and the badge width in logical px.
/// A zero badge width means that the tile has no desktop warning.
#[must_use]
pub fn pill(tile_w: f64, tile_h: f64, full_w: f64, short_w: f64, badge_w: f64) -> Pill {
    if tile_h - PILL_MARGIN - PILL_HEIGHT < CORNER_BOX_BOTTOM {
        return Pill::None;
    }
    let badge_room = if badge_w > 0.0 {
        badge_w + BADGE_GAP
    } else {
        0.0
    };
    let room = tile_w - 2.0 * PILL_MARGIN - badge_room;
    if full_w + PILL_PADDING <= room {
        Pill::Full
    } else if short_w + PILL_PADDING <= room {
        Pill::Short
    } else {
        Pill::None
    }
}

/// Frames per second below the target that are not worth a warning yet:
/// the larger of 2 fps and 10 % of the target.
fn tolerance(target: f64) -> f64 {
    (target * 0.10).max(2.0)
}

/// Rates come to 0.1 fps; a difference this small is float noise, not a miss
/// (144 − 129.6 is a hair above 14.4 in `f64`).
const NOISE: f64 = 1e-6;

/// Whether `fps` is noticeably below `target`: lower by more than
/// `max(2 fps, 10 %)` of the target. A target that is not positive (unknown)
/// is never missed.
pub fn below_target(fps: f64, target: f64) -> bool {
    target > 0.0 && target - fps > tolerance(target) + NOISE
}

/// The rate the monitor aims at now: `applied_hz`, which already holds the
/// FPS mode and a power cap. None while the process has not reported it and
/// while the output is paused (then no frames is the intent, not a miss).
pub fn target(view: &OutputView) -> Option<f64> {
    let paused = view.is_paused_manually()
        || view.is_paused_automatically()
        || view
            .power()
            .is_some_and(|power| power.effect == PowerEffect::Pause);
    if paused {
        return None;
    }
    view.applied_hz().filter(|hz| *hz > 0.0)
}

/// Frame measurements on one monitor tile. Default when it reports no frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TileFps {
    /// The number with an optional estimate mark, for narrow tiles.
    pub short: String,
    /// The rate with units and any target or discarded-frame details.
    pub full: String,
    pub below: bool,
    pub description: String,
}

/// A rate for the tile: whole frames from 10 fps up, tenths below
/// (`59.9` → `60`, `0.5` → `0.5`, `5.0` → `5`).
pub fn number(fps: f64) -> String {
    let tenths = (fps * 10.0).round() / 10.0;
    if tenths >= 10.0 {
        format!("{tenths:.0}")
    } else {
        format!("{tenths}")
    }
}

fn frames(view: &OutputView) -> Option<&FrameStats> {
    view.status
        .as_ref()
        .and_then(|status| status.frames.as_ref())
}

/// The missed target, when the monitor is noticeably below it.
fn missed(view: &OutputView, frames: &FrameStats) -> Option<f64> {
    target(view).filter(|target| below_target(frames.fps, *target))
}

pub fn tile(view: &OutputView) -> TileFps {
    let Some(frames) = frames(view) else {
        return TileFps::default();
    };
    let fps = number(frames.fps);
    let estimate = frames.source == FrameSource::Commit;
    let target = missed(view, frames).map(number);
    let mut full = match &target {
        Some(target) => crate::tr!("{} of {} fps", fps, target),
        None => crate::tr!("{} fps", fps),
    };
    let mut parts = vec![crate::tr!("Shown {} frames/s", fps)];
    let short = if estimate {
        full.insert_str(0, "≈ ");
        parts.push(crate::tr!("estimate").to_owned());
        format!("≈{fps}")
    } else {
        fps
    };
    if let Some(discarded) = frames.discarded_fps.filter(|fps| *fps > 0.0) {
        let discarded = number(discarded);
        full.push_str(" · ");
        full.push_str(&crate::tr!("discarded {}", discarded));
        parts.push(crate::tr!("discarded {} frames/s", discarded));
    }
    if let Some(target) = &target {
        parts.push(crate::tr!("below target ({} frames/s)", target));
    }
    TileFps {
        short,
        full,
        below: target.is_some(),
        description: parts.join(" · "),
    }
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{OutputStatus, PauseState, PowerState, Stage};

    use super::*;

    #[test]
    fn fps_pill_clears_the_corner_marks_and_desktop_badge() {
        for (height, expected) in [(40.0, Pill::None), (46.0, Pill::None), (47.0, Pill::Full)] {
            assert_eq!(pill(120.0, height, 70.0, 18.0, 20.0), expected);
        }

        // Tile coordinates as drawn by MonitorMap, in (left, top, right, bottom) order.
        let intersects = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| {
            a.0 < b.2 && a.2 > b.0 && a.1 < b.3 && a.3 > b.1
        };
        for height in (30..=80).map(f64::from) {
            for tile_w in [38.0, 45.0, 64.0, 95.0, 130.0, 200.0] {
                for badge_w in [0.0, 20.0, 60.0] {
                    let text_w = match pill(tile_w, height, 70.0, 18.0, badge_w) {
                        Pill::None => continue,
                        Pill::Full => 70.0,
                        Pill::Short => 18.0,
                    };
                    let rect = (5.0, height - 23.0, 5.0 + text_w + 12.0, height - 5.0);
                    let context = format!("{tile_w}×{height} tile, badge width {badge_w}");
                    assert!(!intersects(rect, (6.0, 6.0, 24.0, 24.0)), "{context}");
                    assert!(!intersects(rect, (5.0, 5.0, 21.0, 21.0)), "{context}");
                    assert!(rect.2 <= tile_w - 5.0, "{context}");
                    if badge_w > 0.0 {
                        let badge = (
                            tile_w - 5.0 - badge_w,
                            height - 23.0,
                            tile_w - 5.0,
                            height - 5.0,
                        );
                        assert!(!intersects(rect, badge), "{context}");
                    }
                }
            }
        }
    }

    #[test]
    fn fps_pill_shortens_or_hides_as_width_runs_out() {
        assert_eq!(pill(92.0, 60.0, 70.0, 18.0, 0.0), Pill::Full);
        assert_eq!(pill(40.0, 60.0, 70.0, 18.0, 0.0), Pill::Short);
        assert_eq!(pill(39.0, 60.0, 70.0, 18.0, 0.0), Pill::None);
        assert_eq!(pill(92.0, 60.0, 70.0, 18.0, 20.0), Pill::Short);
        assert_eq!(pill(63.0, 60.0, 70.0, 18.0, 20.0), Pill::None);
        assert_eq!(pill(64.0, 60.0, 70.0, 18.0, 20.0), Pill::Short);
    }

    fn view(name: &str, applied_hz: Option<f64>, frames: Option<FrameStats>) -> OutputView {
        OutputView {
            name: name.into(),
            info: None,
            status: Some(OutputStatus {
                name: name.into(),
                connected: true,
                stage: Stage::Active,
                enabled: true,
                applied_hz,
                frames,
                ..OutputStatus::default()
            }),
        }
    }

    fn shown(fps: f64) -> Option<FrameStats> {
        Some(FrameStats {
            fps,
            discarded_fps: Some(0.0),
            source: FrameSource::Presentation,
        })
    }

    #[test]
    fn unknown_frame_source_is_a_status_decode_error() {
        let status = wlr_control::protocol::StatusV1 {
            outputs: vec![view("DP-1", Some(60.0), shown(60.0)).status.unwrap()],
            ..crate::test_support::empty_status()
        };
        let mut wire = serde_json::to_value(status).unwrap();
        assert!(serde_json::from_value::<wlr_control::protocol::StatusV1>(wire.clone()).is_ok());
        wire["outputs"][0]["frames"]["source"] = serde_json::json!("vrr-scanout");
        assert!(serde_json::from_value::<wlr_control::protocol::StatusV1>(wire).is_err());
    }

    #[test]
    fn below_target_starts_past_the_larger_of_2_fps_and_10_percent() {
        // 60 fps: 10 % (6) is larger than 2.
        assert!(!below_target(54.0, 60.0), "exactly 6 below is within");
        assert!(below_target(53.9, 60.0));
        assert!(!below_target(60.0, 60.0));
        assert!(!below_target(61.0, 60.0), "above the target is no miss");
        // 144 fps: 14.4.
        assert!(!below_target(129.6, 144.0));
        assert!(below_target(129.5, 144.0));
        // 15 fps: 10 % is 1.5, so 2 fps decide.
        assert!(!below_target(13.0, 15.0), "exactly 2 below is within");
        assert!(below_target(12.9, 15.0));
        // 20 fps: both are 2.
        assert!(!below_target(18.0, 20.0));
        assert!(below_target(17.9, 20.0));
        // No target known: never a miss.
        assert!(!below_target(0.0, 0.0));
        assert!(!below_target(0.0, -1.0));
    }

    #[test]
    fn presentation_at_the_target_shows_the_rate() {
        assert_eq!(
            tile(&view("DP-1", Some(120.0), shown(120.0))),
            TileFps {
                short: "120".into(),
                full: "120 fps".into(),
                below: false,
                description: "Shown 120 frames/s".into(),
            }
        );
    }

    #[test]
    fn the_tile_warns_only_past_the_threshold() {
        let behind = view("DP-1", Some(120.0), shown(82.0));
        assert_eq!(
            tile(&behind),
            TileFps {
                short: "82".into(),
                full: "82 of 120 fps".into(),
                below: true,
                description: "Shown 82 frames/s · below target (120 frames/s)".into(),
            }
        );
        let keeping = view("DP-2", Some(60.0), shown(54.0));
        assert!(!tile(&keeping).below);
        let just_behind = view("DP-2", Some(60.0), shown(53.9));
        assert_eq!(tile(&just_behind).full, "54 of 60 fps");
        // The target is applied_hz, rounded the same way.
        let capped = view("DP-3", Some(143.999), shown(100.0));
        assert_eq!(tile(&capped).full, "100 of 144 fps");
    }

    #[test]
    fn no_frames_means_no_tile_text() {
        let silent = view("DP-1", Some(60.0), None);
        assert_eq!(tile(&silent), TileFps::default());
        let unknown = OutputView {
            name: "DP-2".into(),
            info: None,
            status: None,
        };
        assert_eq!(tile(&unknown), TileFps::default());
    }

    #[test]
    fn commit_is_marked_as_an_estimate() {
        let committed = view(
            "DP-1",
            Some(120.0),
            Some(FrameStats {
                fps: 82.0,
                discarded_fps: None,
                source: FrameSource::Commit,
            }),
        );
        let fps = tile(&committed);
        assert_eq!(fps.short, "≈82");
        assert_eq!(fps.full, "≈ 82 of 120 fps");
        assert_eq!(
            fps.description,
            "Shown 82 frames/s · estimate · below target (120 frames/s)"
        );
    }

    #[test]
    fn discarded_frames_are_named_only_when_there_are_some() {
        for (discarded_fps, full, description) in [
            (None, "58 fps", "Shown 58 frames/s"),
            (Some(0.0), "58 fps", "Shown 58 frames/s"),
            (
                Some(2.0),
                "58 fps · discarded 2",
                "Shown 58 frames/s · discarded 2 frames/s",
            ),
            (
                Some(1.5),
                "58 fps · discarded 1.5",
                "Shown 58 frames/s · discarded 1.5 frames/s",
            ),
        ] {
            let output = view(
                "DP-1",
                Some(60.0),
                Some(FrameStats {
                    fps: 58.0,
                    discarded_fps,
                    source: FrameSource::Presentation,
                }),
            );
            let fps = tile(&output);
            assert_eq!(fps.short, "58");
            assert_eq!(fps.full, full);
            assert_eq!(fps.description, description);
        }
    }

    #[test]
    fn a_paused_monitor_or_an_unreported_target_is_never_behind() {
        let mut paused = view("DP-1", Some(120.0), shown(5.0));
        for manual in [true, false] {
            paused.status.as_mut().unwrap().paused = PauseState {
                manual,
                automatic: !manual,
            };
            let fps = tile(&paused);
            assert!(!fps.below);
            assert_eq!(fps.full, "5 fps");
            assert_eq!(fps.description, "Shown 5 frames/s");
        }
        let mut power_paused = view("DP-1", Some(60.0), shown(0.0));
        power_paused.status.as_mut().unwrap().power = Some(PowerState {
            effect: PowerEffect::Pause,
            cap: None,
            reasons: vec!["fullscreen".into()],
            summary: "paused: fullscreen".into(),
        });
        assert!(!tile(&power_paused).below);
        let unreported = view("DP-1", None, shown(10.0));
        assert!(!tile(&unreported).below);
        assert_eq!(tile(&unreported).full, "10 fps");
    }

    #[test]
    fn numbers_are_whole_from_10_fps_and_tenths_below() {
        assert_eq!(number(59.9), "60");
        assert_eq!(number(143.999), "144");
        assert_eq!(number(10.0), "10");
        assert_eq!(number(9.94), "9.9");
        assert_eq!(number(5.0), "5");
        assert_eq!(number(0.5), "0.5");
        assert_eq!(number(0.0), "0");
        assert_eq!(tile(&view("DP-1", None, shown(5.04))).short, "5");
        assert_eq!(tile(&view("DP-1", None, shown(0.46))).short, "0.5");
    }
}
