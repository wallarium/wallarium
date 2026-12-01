//! Local positioned-curve adapter over the existing coverage rasterizer.
//! Coordinates, operation order and fractional floor/ceil policy retain the
//! former ab_glyph 0.2.32 wrapper's behavior without its font-parser dependency.
//!
//! Bounds/draw adaptation: ab_glyph 0.2.32, src/outlined.rs, Alex Butler,
//! Apache-2.0: <https://docs.rs/crate/ab_glyph/0.2.32/source/src/outlined.rs>.
//! The migration source packet retains the upstream license and source hashes.
// SPDX-License-Identifier: Apache-2.0
use ab_glyph_rasterizer::Rasterizer;
pub(super) use ab_glyph_rasterizer::{Point, point};

#[derive(Clone, Copy, Default)]
pub(super) struct Rect {
    pub min: Point,
    pub max: Point,
}
#[derive(Clone, Copy)]
pub(super) struct Glyph {
    pub position: Point,
}
#[derive(Clone, Copy)]
pub(super) struct PxScaleFactor {
    pub horizontal: f32,
    pub vertical: f32,
}
#[derive(Clone, Copy)]
pub(super) enum OutlineCurve {
    Line(Point, Point),
    Quad(Point, Point, Point),
    Cubic(Point, Point, Point, Point),
}
pub(super) struct Outline {
    pub bounds: Rect,
    pub curves: Vec<OutlineCurve>,
}
pub(super) struct OutlinedGlyph {
    position: Point,
    bounds: Rect,
    scale: PxScaleFactor,
    curves: Vec<OutlineCurve>,
}
impl OutlinedGlyph {
    pub fn new(glyph: Glyph, outline: Outline, scale: PxScaleFactor) -> Self {
        // Split the fractional placement before floor/ceil, including negative
        // placements. Combining it into one addition can change edge pixels.
        let p = glyph.position;
        let bounds = Rect {
            min: point(
                (outline.bounds.min.x * scale.horizontal + p.x.fract()).floor() + p.x.trunc(),
                (outline.bounds.min.y * -scale.vertical + p.y.fract()).floor() + p.y.trunc(),
            ),
            max: point(
                (outline.bounds.max.x * scale.horizontal + p.x.fract()).ceil() + p.x.trunc(),
                (outline.bounds.max.y * -scale.vertical + p.y.fract()).ceil() + p.y.trunc(),
            ),
        };
        Self {
            position: p,
            bounds,
            scale,
            curves: outline.curves,
        }
    }
    pub fn px_bounds(&self) -> Rect {
        self.bounds
    }
    pub fn draw(&self, callback: impl FnMut(u32, u32, f32)) {
        let offset = self.position - self.bounds.min;
        let transform =
            |p: Point| point(p.x * self.scale.horizontal, p.y * -self.scale.vertical) + offset;
        let mut raster = Rasterizer::new(
            (self.bounds.max.x - self.bounds.min.x) as usize,
            (self.bounds.max.y - self.bounds.min.y) as usize,
        );
        for curve in &self.curves {
            match *curve {
                OutlineCurve::Line(a, b) => raster.draw_line(transform(a), transform(b)),
                OutlineCurve::Quad(a, b, c) => {
                    raster.draw_quad(transform(a), transform(b), transform(c))
                }
                OutlineCurve::Cubic(a, b, c, d) => {
                    raster.draw_cubic(transform(a), transform(b), transform(c), transform(d))
                }
            }
        }
        raster.for_each_pixel_2d(callback);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fractional_bounds_and_curve_transform_preserve_negative_baseline_placement() {
        let glyph = OutlinedGlyph::new(
            Glyph {
                position: point(-0.25, 0.75),
            },
            Outline {
                bounds: Rect {
                    min: point(0., 2.),
                    max: point(2., 0.),
                },
                curves: vec![
                    OutlineCurve::Line(point(0., 0.), point(2., 0.)),
                    OutlineCurve::Line(point(2., 0.), point(2., 2.)),
                    OutlineCurve::Line(point(2., 2.), point(0., 2.)),
                    OutlineCurve::Line(point(0., 2.), point(0., 0.)),
                ],
            },
            PxScaleFactor {
                horizontal: 1.,
                vertical: 1.,
            },
        );
        let bounds = glyph.px_bounds();
        assert_eq!(
            [bounds.min.x, bounds.min.y, bounds.max.x, bounds.max.y],
            [-1., -2., 2., 1.]
        );
        let mut sum = 0.;
        glyph.draw(|_, _, coverage| sum += coverage.clamp(0., 1.));
        assert_eq!(sum, 4.0, "translated 2x2 rectangle retains its area");
    }
}
