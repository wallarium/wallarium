//! A single conservative rectangle, accumulated across coalesced CEF callbacks.
use crate::WebError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}
impl Rect {
    pub(crate) fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
    pub(crate) fn validate(self, width: u32, height: u32) -> Result<Self, WebError> {
        if self.width == 0
            || self.height == 0
            || self.x.checked_add(self.width).is_none_or(|end| end > width)
            || self
                .y
                .checked_add(self.height)
                .is_none_or(|end| end > height)
        {
            return Err(WebError::Limit("invalid immutable damage rectangle"));
        }
        Ok(self)
    }
    pub(crate) fn bytes(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }
    /// Packed byte cursor -> full tightly packed BGRA canvas byte cursor.
    pub(crate) fn span(self, cursor: usize, canvas_width: u32, budget: usize) -> (usize, usize) {
        if self.x == 0 && self.width == canvas_width {
            return (
                self.y as usize * canvas_width as usize * 4 + cursor,
                budget.min(self.bytes() - cursor),
            );
        }
        let row_bytes = self.width as usize * 4;
        let row = cursor / row_bytes;
        let column = cursor % row_bytes;
        let offset =
            ((self.y as usize + row) * canvas_width as usize + self.x as usize) * 4 + column;
        (
            offset,
            (row_bytes - column).min(budget).min(self.bytes() - cursor),
        )
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Damage {
    #[default]
    Empty,
    Rect(Rect),
    Full,
}
impl Damage {
    pub(crate) fn from_rects(
        rects: impl IntoIterator<Item = [i32; 4]>,
        width: u32,
        height: u32,
    ) -> Self {
        let mut result = Self::Empty;
        for (count, [x, y, w, h]) in rects.into_iter().enumerate() {
            if count >= 256 || x < 0 || y < 0 || w <= 0 || h <= 0 {
                return Self::Full;
            }
            let Ok(rect) = (Rect {
                x: x as u32,
                y: y as u32,
                width: w as u32,
                height: h as u32,
            })
            .validate(width, height) else {
                return Self::Full;
            };
            result.add(Self::Rect(rect));
        }
        if result == Self::Empty {
            Self::Full
        } else {
            result
        }
    }
    pub(crate) fn add(&mut self, other: Self) {
        *self = match (*self, other) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::Empty, value) | (value, Self::Empty) => value,
            (Self::Rect(a), Self::Rect(b)) => Self::Rect(a.union(b)),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accumulated_disjoint_overlap_edges_and_invalid_damage() {
        assert_eq!(
            Damage::from_rects([[0, 0, 1, 1], [4, 2, 1, 1], [1, 0, 1, 1]], 5, 3),
            Damage::Rect(Rect::full(5, 3))
        );
        for rect in [
            [-1, 0, 1, 1],
            [0, 0, 0, 1],
            [4, 2, 2, 1],
            [i32::MAX, 0, i32::MAX, 1],
        ] {
            assert_eq!(Damage::from_rects([rect], 5, 3), Damage::Full);
        }
        assert_eq!(Damage::from_rects([], 5, 3), Damage::Full);
        assert_eq!(
            Damage::from_rects(std::iter::repeat_n([0, 0, 1, 1], 257), 5, 3),
            Damage::Full
        );
    }
    #[test]
    fn packed_spans_preserve_odd_stride_and_remaining_byte_budget() {
        let rect = Rect {
            x: 1,
            y: 1,
            width: 3,
            height: 2,
        };
        let mut cursor = 0;
        let mut spans = Vec::new();
        while cursor < rect.bytes() {
            let span = rect.span(cursor, 7, 5);
            cursor += span.1;
            spans.push(span);
        }
        assert_eq!(
            spans,
            [(32, 5), (37, 5), (42, 2), (60, 5), (65, 5), (70, 2)]
        );
    }
    #[test]
    fn full_canvas_retains_contiguous_64k_spans_and_exact_partial_tail() {
        let rect = Rect::full(2880, 1800);
        let mut cursor = 0;
        let mut calls = 0;
        while cursor < rect.bytes() {
            let (offset, count) = rect.span(cursor, 2880, 64 * 1024);
            assert_eq!(offset, cursor);
            cursor += count;
            calls += 1;
        }
        assert_eq!(calls, 317);
        assert_eq!(cursor, 20_736_000);
        let rect = Rect {
            x: 0,
            y: 1,
            width: 7,
            height: 3,
        };
        assert_eq!(rect.span(13, 7, 64), (41, 64));
    }
}
