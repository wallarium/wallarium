//! Monitor map: output rectangles scaled into a box, keeping the desktop arrangement.

use wlr_control::protocol::OutputInfo;

/// A rectangle in box units (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

/// Logical size assumed for an output whose geometry the compositor did not report.
const FALLBACK_SIZE: (f32, f32) = (1920.0, 1080.0);

/// Places `outputs` into a `width × height` box with `padding` on every side.
///
/// Outputs with logical geometry keep their relative positions and sizes; the
/// whole arrangement is scaled uniformly and centered. Outputs without
/// geometry are placed in a row to the right of the known ones. The result has
/// one rectangle per output, in input order.
pub fn monitor_map(outputs: &[OutputInfo], width: f32, height: f32, padding: f32) -> Vec<Rect> {
    if outputs.is_empty() || width <= 0.0 || height <= 0.0 {
        return Vec::new();
    }
    let mut desktop: Vec<Rect> = Vec::with_capacity(outputs.len());
    let mut right_edge = f32::MIN;
    for output in outputs {
        if let Some(logical) = output.logical {
            let rect = Rect {
                x: logical.x as f32,
                y: logical.y as f32,
                width: (logical.width as f32).max(1.0),
                height: (logical.height as f32).max(1.0),
            };
            right_edge = right_edge.max(rect.x + rect.width);
            desktop.push(rect);
        } else {
            desktop.push(Rect {
                x: f32::NAN,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            });
        }
    }
    if right_edge == f32::MIN {
        right_edge = 0.0;
    }
    for (rect, output) in desktop.iter_mut().zip(outputs) {
        if rect.x.is_nan() {
            let (w, h) = output
                .physical
                .map(|p| {
                    let scale = if output.scale > 0.0 {
                        output.scale as f32
                    } else {
                        1.0
                    };
                    (p.width as f32 / scale, p.height as f32 / scale)
                })
                .unwrap_or(FALLBACK_SIZE);
            *rect = Rect {
                x: right_edge,
                y: 0.0,
                width: w.max(1.0),
                height: h.max(1.0),
            };
            right_edge += rect.width;
        }
    }

    let min_x = desktop.iter().map(|r| r.x).fold(f32::INFINITY, f32::min);
    let min_y = desktop.iter().map(|r| r.y).fold(f32::INFINITY, f32::min);
    let max_x = desktop
        .iter()
        .map(|r| r.x + r.width)
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = desktop
        .iter()
        .map(|r| r.y + r.height)
        .fold(f32::NEG_INFINITY, f32::max);
    let span_w = (max_x - min_x).max(1.0);
    let span_h = (max_y - min_y).max(1.0);
    let avail_w = (width - 2.0 * padding).max(1.0);
    let avail_h = (height - 2.0 * padding).max(1.0);
    let scale = (avail_w / span_w).min(avail_h / span_h);
    let offset_x = (width - span_w * scale) / 2.0;
    let offset_y = (height - span_h * scale) / 2.0;
    desktop
        .into_iter()
        .map(|r| Rect {
            x: offset_x + (r.x - min_x) * scale,
            y: offset_y + (r.y - min_y) * scale,
            width: r.width * scale,
            height: r.height * scale,
        })
        .collect()
}

/// The monitor map of a list where some monitors are disconnected (`None`):
/// the connected ones laid out by [`monitor_map`], in fractions of the box; a
/// disconnected one gets an empty rectangle — it is only in the list
/// (decision `gui/protocol-2-monitors-page`).
pub fn connected_map(
    outputs: &[Option<OutputInfo>],
    width: f32,
    height: f32,
    padding: f32,
) -> Vec<Rect> {
    const EMPTY: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };
    let connected: Vec<OutputInfo> = outputs.iter().flatten().cloned().collect();
    let mut rects = monitor_map(&connected, width, height, padding)
        .into_iter()
        .map(|r| Rect {
            x: r.x / width,
            y: r.y / height,
            width: r.width / width,
            height: r.height / height,
        });
    outputs
        .iter()
        .map(|info| match info {
            Some(_) => rects.next().unwrap_or(EMPTY),
            None => EMPTY,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{LogicalGeometry, PhysicalSize, Transform};

    use super::*;

    /// A disconnected monitor is not on the map; the connected ones fill it.
    #[test]
    fn a_disconnected_monitor_is_not_on_the_map() {
        let a = output("eDP-1", Some((0, 0, 100, 100)));
        let b = output("DP-1", Some((100, 0, 100, 100)));
        let rects = connected_map(
            &[Some(a.clone()), None, Some(b.clone())],
            1000.0,
            420.0,
            16.0,
        );
        assert_eq!(rects.len(), 3);
        assert_eq!(rects[1].width, 0.0, "DP-2 has no tile");
        let alone = connected_map(&[Some(a), Some(b)], 1000.0, 420.0, 16.0);
        assert_eq!(rects[0], alone[0], "the others are laid out as without it");
        assert_eq!(rects[2], alone[1]);
    }

    fn output(name: &str, logical: Option<(i32, i32, u32, u32)>) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            description: None,
            make: None,
            model: None,
            logical: logical.map(|(x, y, width, height)| LogicalGeometry {
                x,
                y,
                width,
                height,
            }),
            physical: Some(PhysicalSize {
                width: 2560,
                height: 1440,
            }),
            scale: 2.0,
            refresh_mhz: None,
            transform: Transform::Normal,
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn keeps_arrangement_and_proportions() {
        let outputs = [
            output("eDP-1", Some((0, 360, 2304, 1440))),
            output("HDMI-A-1", Some((2304, 0, 2560, 1440))),
        ];
        let rects = monitor_map(&outputs, 400.0, 200.0, 10.0);
        let [a, b] = [rects[0], rects[1]];
        // Span 4864 × 1800 into 380 × 180: limited by width.
        let scale = 380.0 / 4864.0;
        assert!(close(a.width, 2304.0 * scale) && close(b.width, 2560.0 * scale));
        assert!(close(a.x + a.width, b.x), "adjacent outputs stay adjacent");
        assert!(close(a.y - b.y, 360.0 * scale), "vertical offset kept");
        assert!(close(a.x, 10.0));
        // Centered vertically.
        let top = b.y;
        let bottom = a.y + a.height;
        assert!(close(top, 200.0 - bottom));
    }

    #[test]
    fn missing_geometry_goes_to_the_right() {
        let outputs = [output("A", Some((0, 0, 1000, 1000))), output("B", None)];
        let rects = monitor_map(&outputs, 300.0, 300.0, 0.0);
        assert!(close(rects[0].x + rects[0].width, rects[1].x));
        // Physical 2560×1440 at scale 2 → logical 1280×720.
        assert!(close(rects[1].width / rects[0].width, 1.28));
        assert!(monitor_map(&[], 100.0, 100.0, 0.0).is_empty());
    }
}
