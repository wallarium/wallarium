//! Compositor-neutral coverage geometry shared by the layout adapters.
//!
//! An adapter turns its compositor's layout into rectangles in logical
//! pixels; this module decides how much of an output they hide. An adapter
//! that knows where the windows stand builds an [`OutputView`] and calls
//! [`OutputView::classify`]. Only niri before 26.12 does not say where its
//! tiles stand: its estimate of the scrolling strip uses [`RectUnion`].
use super::{Size, Visibility};

impl Size {
    /// Whether both logical dimensions are finite and positive.
    pub(crate) fn valid(self) -> bool {
        self.width.is_finite() && self.height.is_finite() && self.width > 0. && self.height > 0.
    }
}

/// Share of the output area that windows must cover for `Occluded`.
pub(crate) const OCCLUDED_COVERAGE: f64 = 0.90;
/// Rectangles beyond this count are ignored, largest kept (coverage only
/// shrinks, so the estimate leans towards `Open`). Bounds the union cost.
pub(crate) const MAX_RECTS: usize = 64;

/// `(x0, y0, x1, y1)` in logical pixels.
pub(crate) type Rect = (f64, f64, f64, f64);

/// Union of rectangles as a vertical profile: between consecutive `xs` the
/// union covers `heights[i]` logical pixels of height.
#[derive(Debug, Default)]
pub(crate) struct RectUnion {
    pub(crate) xs: Vec<f64>,
    heights: Vec<f64>,
}
impl RectUnion {
    /// Exact union by coordinate compression of at most [`MAX_RECTS`]
    /// non-empty rectangles.
    pub(crate) fn new(mut rects: Vec<Rect>) -> Self {
        rects.retain(|r| r.2 > r.0 && r.3 > r.1);
        if rects.len() > MAX_RECTS {
            let area = |r: &Rect| (r.2 - r.0) * (r.3 - r.1);
            rects.sort_by(|a, b| area(b).total_cmp(&area(a)));
            rects.truncate(MAX_RECTS);
        }
        let mut xs: Vec<f64> = rects.iter().flat_map(|r| [r.0, r.2]).collect();
        let mut ys: Vec<f64> = rects.iter().flat_map(|r| [r.1, r.3]).collect();
        xs.sort_by(f64::total_cmp);
        xs.dedup();
        ys.sort_by(f64::total_cmp);
        ys.dedup();
        let heights = xs
            .windows(2)
            .map(|x| {
                let cx = (x[0] + x[1]) / 2.;
                ys.windows(2)
                    .filter(|y| {
                        let cy = (y[0] + y[1]) / 2.;
                        rects
                            .iter()
                            .any(|r| r.0 <= cx && cx < r.2 && r.1 <= cy && cy < r.3)
                    })
                    .map(|y| y[1] - y[0])
                    .sum()
            })
            .collect();
        Self { xs, heights }
    }

    pub(crate) fn area(&self) -> f64 {
        self.area_in(f64::NEG_INFINITY, f64::INFINITY)
    }

    /// Union area between the vertical lines `left` and `right`.
    pub(crate) fn area_in(&self, left: f64, right: f64) -> f64 {
        self.xs
            .windows(2)
            .zip(&self.heights)
            .map(|(x, height)| (x[1].min(right) - x[0].max(left)).max(0.) * height)
            .sum()
    }
}

/// What a compositor shows on one output, in the logical coordinates that the
/// adapter uses for both the output and its windows: the output rectangle, the
/// windows of the visible workspace(s), and whether one of them is fullscreen
/// on it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutputView {
    pub(crate) area: Rect,
    pub(crate) fullscreen: bool,
    pub(crate) windows: Vec<Rect>,
}
impl OutputView {
    pub(crate) fn new(area: Rect) -> Self {
        Self {
            area,
            fullscreen: false,
            windows: Vec::new(),
        }
    }

    /// `Fullscreen` when the compositor flags a fullscreen window here;
    /// `Occluded` when the windows, clipped to the output, cover at least
    /// [`OCCLUDED_COVERAGE`] of it; otherwise `Open`. A degenerate output
    /// rectangle is `Unknown`.
    pub(crate) fn classify(&self) -> Visibility {
        let (x0, y0, x1, y1) = self.area;
        let total = (x1 - x0) * (y1 - y0);
        if !(total.is_finite() && total > 0.) {
            return Visibility::Unknown;
        }
        if self.fullscreen {
            return Visibility::Fullscreen;
        }
        let clipped = self
            .windows
            .iter()
            .map(|window| clip(*window, self.area))
            .collect();
        if RectUnion::new(clipped).area() >= OCCLUDED_COVERAGE * total {
            Visibility::Occluded
        } else {
            Visibility::Open
        }
    }
}

/// The part of `rect` inside `area`; inverted (so empty for [`RectUnion`])
/// when they do not meet.
pub(crate) fn clip(rect: Rect, area: Rect) -> Rect {
    (
        rect.0.max(area.0),
        rect.1.max(area.1),
        rect.2.min(area.2),
        rect.3.min(area.3),
    )
}

/// A rectangle from an origin and a size; `None` unless every value is
/// finite and the size is not negative.
pub(crate) fn rect(x: f64, y: f64, width: f64, height: f64) -> Option<Rect> {
    let rect = (x, y, x + width, y + height);
    let finite = [rect.0, rect.1, rect.2, rect.3]
        .iter()
        .all(|v| v.is_finite());
    (finite && width >= 0. && height >= 0.).then_some(rect)
}
