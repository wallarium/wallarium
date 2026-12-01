//! Platform-neutral rules of the AppKit backend (decisions `platform/macos-output-name-localized`, `platform/macos-refresh-rate-source`, `platform/macos-display-link-frame-pacing`).
//!
//! Everything here is plain data in, plain data out, so it is compiled and
//! tested on every OS; `appkit.rs` only reads the values from `NSScreen`,
//! `CGDisplayMode` and `NSWindow` and hands them to these functions.

use crate::{LogicalGeometry, OutputDescription, OutputTransform, PhysicalSize, PlatformError};
use crate::{ScaleSource, SurfaceSize};
use std::time::{Duration, Instant};

/// A rectangle in the AppKit global coordinate space: points, origin at the
/// bottom-left corner of the primary screen, y growing upwards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScreenRect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

/// What the backend reads from one `NSScreen` (and its `CGDisplayMode`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScreenInfo {
    /// `CGDirectDisplayID` (`deviceDescription["NSScreenNumber"]`).
    pub(crate) display_id: u32,
    /// `NSScreen.localizedName` (macOS 10.15+).
    pub(crate) localized_name: String,
    /// `NSScreen.frame`.
    pub(crate) frame: ScreenRect,
    /// `NSScreen.backingScaleFactor`.
    pub(crate) backing_scale: f64,
    /// `CGDisplayModeGetRefreshRate` of the current mode; 0 when unknown
    /// (Apple documents 0 for displays such as built-in LCD panels).
    pub(crate) mode_refresh_hz: f64,
    /// `NSScreen.maximumFramesPerSecond` (macOS 12+); 0 when unknown.
    pub(crate) maximum_fps: i64,
    /// Current mode size in pixels (`CGDisplayModeGetPixelWidth/Height`).
    pub(crate) mode_pixels: Option<(usize, usize)>,
}

/// A requested display-link callback that has not arrived after this long
/// grants the frame anyway, so a link that never fires (an undocumented
/// AppKit state) degrades to about one frame a second instead of a frozen
/// wallpaper (decision `platform/macos-display-link-frame-pacing`).
pub(crate) const CALLBACK_STALL: Duration = Duration::from_secs(1);

/// Whether the callback requested at `requested` is overdue at `now`.
pub(crate) fn callback_stalled(requested: Option<Instant>, now: Instant) -> bool {
    requested.is_some_and(|requested| now.saturating_duration_since(requested) >= CALLBACK_STALL)
}

/// Highest refresh rate taken at face value; anything above is a bogus report.
const MAX_REFRESH_HZ: f64 = 1000.0;

/// Base name of a screen: its localized name, or `Display <id>` when the
/// system gives an empty one (nothing could refer to an empty name).
fn base_name(screen: &ScreenInfo) -> String {
    let name = screen.localized_name.trim();
    if name.is_empty() {
        format!("Display {}", screen.display_id)
    } else {
        name.to_owned()
    }
}

/// The qualified form `<name> #<CGDirectDisplayID>`, accepted for every screen.
fn qualified_name(screen: &ScreenInfo) -> String {
    format!("{} #{}", base_name(screen), screen.display_id)
}

/// Output names, in screen order (decision `platform/macos-output-name-localized`).
///
/// The name is the localized name (`Built-in Retina Display`, `DELL U2720Q`)
/// when it is unique among the connected screens; screens sharing a localized
/// name (two identical monitors) all get the qualified `<name> #<id>` form, so
/// a name never silently picks one of several screens.
pub(crate) fn output_names(screens: &[ScreenInfo]) -> Vec<String> {
    let bases: Vec<String> = screens.iter().map(base_name).collect();
    screens
        .iter()
        .zip(&bases)
        .map(|(screen, base)| {
            if bases.iter().filter(|other| *other == base).count() > 1 {
                qualified_name(screen)
            } else {
                base.clone()
            }
        })
        .collect()
}

/// Index of the screen a `--monitor` name selects: its output name, or its
/// qualified `<name> #<id>` form (which keeps working for a stored name after
/// a duplicate monitor is unplugged). Ambiguity is impossible by construction.
pub(crate) fn find_screen(requested: &str, screens: &[ScreenInfo]) -> Option<usize> {
    let names = output_names(screens);
    names.iter().position(|name| name == requested).or_else(|| {
        screens
            .iter()
            .position(|screen| qualified_name(screen) == requested)
    })
}

/// Refresh rate in mHz (decision `platform/macos-refresh-rate-source`): the current `CGDisplayMode` rate when
/// it reports one (it keeps fractional rates such as 59.94 Hz), otherwise
/// `NSScreen.maximumFramesPerSecond`, otherwise unknown.
pub(crate) fn refresh_mhz(mode_refresh_hz: f64, maximum_fps: i64) -> Option<u32> {
    let mode = (1.0..=MAX_REFRESH_HZ)
        .contains(&mode_refresh_hz)
        .then(|| (mode_refresh_hz * 1000.0).round());
    let screen = (1..=MAX_REFRESH_HZ as i64)
        .contains(&maximum_fps)
        .then_some(maximum_fps as f64 * 1000.0);
    // Both bounded by MAX_REFRESH_HZ * 1000, so the cast is exact.
    mode.or(screen).map(|mhz| mhz as u32)
}

/// `backingScaleFactor` on the 1/120 grid of `SurfaceSize::scale120`; an
/// unusable value reads as 1 (AppKit reports 1, 2 or 3).
pub(crate) fn scale120(backing_scale: f64) -> u32 {
    if backing_scale.is_finite() && (0.25..=8.0).contains(&backing_scale) {
        (backing_scale * 120.0).round() as u32
    } else {
        120
    }
}

/// Points rounded to whole logical units for the surface size.
fn whole_points(points: f64) -> Result<u32, PlatformError> {
    if points.is_finite() && (0.5..=16384.0).contains(&points) {
        Ok(points.round() as u32)
    } else {
        Err(PlatformError::Geometry)
    }
}

/// Surface size of a view `width` × `height` points at `backing_scale`:
/// `css_size` is the size in points, `physical` the pixel size the
/// `CAMetalLayer` drawable has (bounds × contentsScale).
pub(crate) fn surface_size(
    width: f64,
    height: f64,
    backing_scale: f64,
) -> Result<SurfaceSize, PlatformError> {
    let css = (whole_points(width)?, whole_points(height)?);
    let scale120 = scale120(backing_scale);
    Ok(SurfaceSize {
        physical: crate::platform::physical_size(css, scale120)?,
        css_size: [css.0, css.1],
        scale120,
    })
}

/// A screen frame in the top-left-origin logical space of
/// [`LogicalGeometry`]: AppKit's y axis grows upwards from the bottom of the
/// primary screen (`screens[0]`, the one at the origin), so the top edge is
/// `primary_height - (y + height)`.
pub(crate) fn logical_geometry(frame: ScreenRect, primary_height: f64) -> LogicalGeometry {
    let clamp_i32 = |value: f64| {
        value
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    };
    let size = |value: f64| value.round().clamp(1.0, f64::from(u32::MAX)) as u32;
    LogicalGeometry {
        x: clamp_i32(frame.x),
        y: clamp_i32(primary_height - (frame.y + frame.height)),
        width: size(frame.width),
        height: size(frame.height),
    }
}

/// Output descriptions for `enumerate_outputs`, in `NSScreen.screens` order.
pub(crate) fn describe(screens: &[ScreenInfo]) -> Vec<OutputDescription> {
    let primary_height = screens.first().map_or(0.0, |screen| screen.frame.height);
    output_names(screens)
        .into_iter()
        .zip(screens)
        .map(|(name, screen)| OutputDescription {
            name,
            description: Some(base_name(screen)),
            make: None,
            model: None,
            logical: Some(logical_geometry(screen.frame, primary_height)),
            physical: screen.mode_pixels.and_then(|(width, height)| {
                Some(PhysicalSize {
                    width: u32::try_from(width).ok().filter(|width| *width > 0)?,
                    height: u32::try_from(height).ok().filter(|height| *height > 0)?,
                })
            }),
            scale: f64::from(scale120(screen.backing_scale)) / 120.0,
            scale_source: ScaleSource::Backing,
            refresh_mhz: refresh_mhz(screen.mode_refresh_hz, screen.maximum_fps),
            // The frame AppKit reports is already rotated; the rotation itself
            // is not read in this step.
            transform: OutputTransform::Normal,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u32, name: &str, frame: (f64, f64, f64, f64)) -> ScreenInfo {
        ScreenInfo {
            display_id: id,
            localized_name: name.into(),
            frame: ScreenRect {
                x: frame.0,
                y: frame.1,
                width: frame.2,
                height: frame.3,
            },
            backing_scale: 2.0,
            mode_refresh_hz: 60.0,
            maximum_fps: 60,
            mode_pixels: Some((3024, 1964)),
        }
    }

    #[test]
    fn only_an_overdue_requested_callback_stalls() {
        let requested = Instant::now();
        assert!(!callback_stalled(None, requested + CALLBACK_STALL * 10));
        assert!(!callback_stalled(Some(requested), requested));
        assert!(!callback_stalled(
            Some(requested),
            requested + CALLBACK_STALL - Duration::from_millis(1)
        ));
        assert!(callback_stalled(
            Some(requested),
            requested + CALLBACK_STALL
        ));
        // A clock reading before the request is not overdue.
        assert!(!callback_stalled(
            Some(requested + CALLBACK_STALL),
            requested
        ));
    }

    #[test]
    fn unique_localized_names_are_output_names() {
        let screens = [
            screen(1, "Built-in Retina Display", (0.0, 0.0, 1512.0, 982.0)),
            screen(5, "DELL U2720Q", (1512.0, 0.0, 1920.0, 1080.0)),
        ];
        assert_eq!(
            output_names(&screens),
            ["Built-in Retina Display", "DELL U2720Q"]
        );
        assert_eq!(find_screen("DELL U2720Q", &screens), Some(1));
        // The qualified form selects too, even without a duplicate.
        assert_eq!(find_screen("DELL U2720Q #5", &screens), Some(1));
        assert_eq!(find_screen("DELL U2720Q #1", &screens), None);
        assert_eq!(find_screen("dell u2720q", &screens), None);
        assert_eq!(find_screen("", &screens), None);
    }

    #[test]
    fn duplicate_names_are_qualified_and_never_ambiguous() {
        let screens = [
            screen(1, "Built-in Retina Display", (0.0, 0.0, 1512.0, 982.0)),
            screen(7, "DELL U2720Q", (1512.0, 0.0, 1920.0, 1080.0)),
            screen(9, "DELL U2720Q", (3432.0, 0.0, 1920.0, 1080.0)),
        ];
        assert_eq!(
            output_names(&screens),
            [
                "Built-in Retina Display",
                "DELL U2720Q #7",
                "DELL U2720Q #9"
            ]
        );
        // The bare shared name selects nothing rather than the first match.
        assert_eq!(find_screen("DELL U2720Q", &screens), None);
        assert_eq!(find_screen("DELL U2720Q #9", &screens), Some(2));
    }

    #[test]
    fn empty_localized_name_falls_back_to_the_display_id() {
        let screens = [screen(42, "  ", (0.0, 0.0, 800.0, 600.0))];
        assert_eq!(output_names(&screens), ["Display 42"]);
        assert_eq!(find_screen("Display 42", &screens), Some(0));
        assert_eq!(find_screen("Display 42 #42", &screens), Some(0));
    }

    #[test]
    fn refresh_prefers_the_display_mode_then_the_screen_maximum() {
        assert_eq!(refresh_mhz(59.94, 60), Some(59_940));
        assert_eq!(refresh_mhz(120.0, 120), Some(120_000));
        // Built-in panels report a 0 Hz mode; NSScreen still knows the rate.
        assert_eq!(refresh_mhz(0.0, 120), Some(120_000));
        assert_eq!(refresh_mhz(f64::NAN, 60), Some(60_000));
        assert_eq!(refresh_mhz(0.0, 0), None);
        assert_eq!(refresh_mhz(-1.0, -5), None);
        assert_eq!(refresh_mhz(5000.0, 5000), None);
    }

    #[test]
    fn scale_and_surface_size_follow_the_backing_factor() {
        assert_eq!(scale120(1.0), 120);
        assert_eq!(scale120(2.0), 240);
        assert_eq!(scale120(3.0), 360);
        assert_eq!(scale120(0.0), 120);
        assert_eq!(scale120(f64::INFINITY), 120);
        let size = surface_size(1512.0, 982.0, 2.0).expect("size");
        assert_eq!(size.css_size, [1512, 982]);
        assert_eq!(size.scale120, 240);
        assert_eq!(
            size.physical,
            PhysicalSize {
                width: 3024,
                height: 1964
            }
        );
        assert!(matches!(
            surface_size(0.0, 982.0, 2.0),
            Err(PlatformError::Geometry)
        ));
        assert!(matches!(
            surface_size(10_000.0, 982.0, 2.0),
            Err(PlatformError::Geometry)
        ));
    }

    #[test]
    fn geometry_flips_to_a_top_left_origin() {
        // Primary 1512x982 at the origin; a 1920x1080 screen to its right,
        // bottom-aligned, and one above the primary.
        assert_eq!(
            logical_geometry(
                ScreenRect {
                    x: 0.0,
                    y: 0.0,
                    width: 1512.0,
                    height: 982.0
                },
                982.0
            ),
            LogicalGeometry {
                x: 0,
                y: 0,
                width: 1512,
                height: 982
            }
        );
        assert_eq!(
            logical_geometry(
                ScreenRect {
                    x: 1512.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0
                },
                982.0
            ),
            LogicalGeometry {
                x: 1512,
                y: -98,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            logical_geometry(
                ScreenRect {
                    x: -200.0,
                    y: 982.0,
                    width: 1920.0,
                    height: 1080.0
                },
                982.0
            ),
            LogicalGeometry {
                x: -200,
                y: -1080,
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn descriptions_carry_names_scale_and_refresh() {
        let mut builtin = screen(1, "Built-in Retina Display", (0.0, 0.0, 1512.0, 982.0));
        builtin.mode_refresh_hz = 0.0;
        builtin.maximum_fps = 120;
        let mut external = screen(3, "LG", (1512.0, 0.0, 2560.0, 1440.0));
        external.backing_scale = 1.0;
        external.mode_pixels = Some((0, 1440));
        let outputs = describe(&[builtin, external]);
        assert_eq!(outputs[0].name, "Built-in Retina Display");
        assert_eq!(outputs[0].scale, 2.0);
        assert_eq!(outputs[0].scale_source, ScaleSource::Backing);
        assert_eq!(outputs[0].refresh_mhz, Some(120_000));
        assert_eq!(
            outputs[0].physical,
            Some(PhysicalSize {
                width: 3024,
                height: 1964
            })
        );
        assert_eq!(outputs[1].scale, 1.0);
        assert_eq!(outputs[1].refresh_mhz, Some(60_000));
        assert_eq!(outputs[1].physical, None, "a zero mode size is unknown");
        assert_eq!(
            outputs[1].logical,
            Some(LogicalGeometry {
                x: 1512,
                y: -458,
                width: 2560,
                height: 1440
            })
        );
        assert!(describe(&[]).is_empty());
    }
}
