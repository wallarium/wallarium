//! Keyboard navigation in the catalog grid.
//!
//! The grid fills rows left to right, `cols` cards per row (the count follows
//! the window width), and the last row may be partial. Movement never leaves
//! the grid and never wraps from the last card to the first: a key that has
//! nowhere to go keeps the selection.

/// A navigation key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    /// Previous card (the end of the previous row from a row start).
    Left,
    /// Next card (the start of the next row from a row end).
    Right,
    /// Same column, previous row.
    Up,
    /// Same column, next row; the last card when that row is shorter.
    Down,
    /// First card.
    Home,
    /// Last card.
    End,
    /// `page_rows` rows up, same column; the first row at most.
    PageUp,
    /// `page_rows` rows down, same column; the last card at most.
    PageDown,
}

impl Nav {
    /// The key for a code the window sends (`catalog.slint`): 0 left, 1 right,
    /// 2 up, 3 down, 4 Home, 5 End, 6 PageUp, 7 PageDown.
    pub fn from_code(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::Left,
            1 => Self::Right,
            2 => Self::Up,
            3 => Self::Down,
            4 => Self::Home,
            5 => Self::End,
            6 => Self::PageUp,
            7 => Self::PageDown,
            _ => return None,
        })
    }
}

/// The card selected after `nav` in a grid of `len` cards, `cols` per row,
/// with `page_rows` rows on screen; `current` is the selection (none or out
/// of range: the first key selects the first card, End the last).
/// `None` only for an empty grid.
pub fn step(
    current: Option<usize>,
    len: usize,
    cols: usize,
    page_rows: usize,
    nav: Nav,
) -> Option<usize> {
    let last = len.checked_sub(1)?;
    let cols = cols.max(1);
    let page = cols * page_rows.max(1);
    let Some(at) = current.filter(|at| *at <= last) else {
        return Some(if nav == Nav::End { last } else { 0 });
    };
    Some(match nav {
        Nav::Left => at.saturating_sub(1),
        Nav::Right => (at + 1).min(last),
        Nav::Up => at.checked_sub(cols).unwrap_or(at),
        Nav::Down if at / cols == last / cols => at,
        Nav::Down => (at + cols).min(last),
        Nav::Home => 0,
        Nav::End => last,
        Nav::PageUp => at.checked_sub(page).unwrap_or(at % cols),
        Nav::PageDown => (at + page).min(last),
    })
}

/// Rows of `row_height` that fit in `visible_height` (at least one): the
/// PageUp/PageDown step.
pub fn page_rows(visible_height: f32, row_height: f32) -> usize {
    if row_height <= 0.0 || !visible_height.is_finite() {
        return 1;
    }
    // Rows on screen: a few dozen at most.
    ((visible_height / row_height).floor() as usize).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Grid of 10 cards in 4 columns:
    ///  0  1  2  3
    ///  4  5  6  7
    ///  8  9
    fn ten(at: usize, nav: Nav) -> usize {
        step(Some(at), 10, 4, 2, nav).expect("non-empty")
    }

    #[test]
    fn arrows_move_within_rows_and_columns() {
        assert_eq!(ten(5, Nav::Left), 4);
        assert_eq!(
            ten(4, Nav::Left),
            3,
            "row start goes to the previous row end"
        );
        assert_eq!(ten(0, Nav::Left), 0, "first card stays");
        assert_eq!(ten(3, Nav::Right), 4, "row end goes to the next row start");
        assert_eq!(
            ten(9, Nav::Right),
            9,
            "last card stays, no wrap to the first"
        );
        assert_eq!(ten(5, Nav::Up), 1);
        assert_eq!(ten(2, Nav::Up), 2, "first row stays");
        assert_eq!(ten(1, Nav::Down), 5);
        assert_eq!(ten(5, Nav::Down), 9);
        assert_eq!(ten(6, Nav::Down), 9, "short last row: the last card");
        assert_eq!(ten(8, Nav::Down), 8, "last row stays");
        assert_eq!(ten(9, Nav::Up), 5);
    }

    #[test]
    fn home_end_and_pages() {
        assert_eq!(ten(6, Nav::Home), 0);
        assert_eq!(ten(1, Nav::End), 9);
        // Two rows per page.
        assert_eq!(ten(1, Nav::PageDown), 9, "clamped to the last card");
        assert_eq!(ten(9, Nav::PageUp), 1, "same column two rows up");
        assert_eq!(
            ten(6, Nav::PageUp),
            2,
            "clamped to the first row, same column"
        );
        assert_eq!(ten(2, Nav::PageUp), 2);
        let tall = |at, nav| step(Some(at), 40, 4, 3, nav).expect("non-empty");
        assert_eq!(tall(1, Nav::PageDown), 13);
        assert_eq!(tall(13, Nav::PageUp), 1);
        assert_eq!(tall(38, Nav::PageDown), 39);
    }

    #[test]
    fn the_column_count_changes_with_the_window() {
        // The same card in 1, 3 and 6 columns.
        assert_eq!(step(Some(4), 10, 1, 1, Nav::Down), Some(5));
        assert_eq!(step(Some(4), 10, 1, 1, Nav::Right), Some(5));
        assert_eq!(step(Some(4), 10, 3, 1, Nav::Down), Some(7));
        assert_eq!(step(Some(4), 10, 3, 1, Nav::Up), Some(1));
        assert_eq!(
            step(Some(4), 10, 6, 1, Nav::Down),
            Some(9),
            "short last row"
        );
        assert_eq!(step(Some(4), 10, 6, 1, Nav::Up), Some(4), "first row");
        // More columns than cards: one row.
        assert_eq!(step(Some(1), 3, 8, 1, Nav::Down), Some(1));
        assert_eq!(step(Some(1), 3, 8, 1, Nav::Right), Some(2));
        // Zero columns or page rows act as one.
        assert_eq!(step(Some(1), 3, 0, 0, Nav::Down), Some(2));
        assert_eq!(step(Some(2), 3, 0, 0, Nav::PageUp), Some(1));
    }

    #[test]
    fn no_selection_or_empty_grid() {
        assert_eq!(step(None, 10, 4, 2, Nav::Down), Some(0));
        assert_eq!(step(None, 10, 4, 2, Nav::Left), Some(0));
        assert_eq!(step(None, 10, 4, 2, Nav::End), Some(9));
        assert_eq!(
            step(Some(25), 10, 4, 2, Nav::Up),
            Some(0),
            "stale selection after a filter"
        );
        assert_eq!(step(None, 0, 4, 2, Nav::Down), None);
        assert_eq!(step(Some(0), 0, 4, 2, Nav::End), None);
    }

    #[test]
    fn every_move_stays_in_the_grid() {
        let keys = [
            Nav::Left,
            Nav::Right,
            Nav::Up,
            Nav::Down,
            Nav::Home,
            Nav::End,
            Nav::PageUp,
            Nav::PageDown,
        ];
        for len in 1..=13 {
            for cols in 1..=6 {
                for at in 0..len {
                    for nav in keys {
                        let to = step(Some(at), len, cols, 2, nav).expect("non-empty");
                        assert!(to < len, "{nav:?} from {at} in {len}x{cols} gave {to}");
                        if matches!(nav, Nav::Up | Nav::PageUp) && to != at {
                            assert_eq!(to % cols, at % cols, "vertical keeps the column");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn codes_and_page_rows() {
        assert_eq!(Nav::from_code(0), Some(Nav::Left));
        assert_eq!(Nav::from_code(7), Some(Nav::PageDown));
        assert_eq!(Nav::from_code(8), None);
        assert_eq!(Nav::from_code(-1), None);
        assert_eq!(page_rows(900.0, 206.0), 4);
        assert_eq!(page_rows(100.0, 206.0), 1);
        assert_eq!(page_rows(900.0, 0.0), 1);
        assert_eq!(page_rows(f32::NAN, 206.0), 1);
    }
}
