//! The arithmetic of the grid view: how many tiles stand beside each other,
//! where a key moves the cursor and how high a tile is.

use std::ops::Range;

/// What the files are shown as.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Shape {
    #[default]
    List,
    Grid,
}

/// The least a tile is wide, in each of the three sizes.
pub const SIZES: [f32; 3] = [112.0, 164.0, 236.0];
/// The size at first.
pub const MIDDLE: usize = 1;
/// Between two tiles, and between two rows of them.
pub const GAP_X: f32 = 12.0;
pub const GAP_Y: f32 = 16.0;
/// Around the tiles.
pub const LEFT: f32 = 14.0;
pub const RIGHT: f32 = 18.0;
/// The parts of the caption below a face, from top to bottom.
pub const CAPTION_TOP: f32 = 4.0;
pub const NAME_LINE: f32 = 18.0;
pub const VALUE_LINE: f32 = 17.0;
pub const CAPTION_BOTTOM: f32 = 5.0;

/// `size` made `by` steps larger, or smaller if negative.
pub fn resized(size: usize, by: isize) -> usize {
    size.saturating_add_signed(by).min(SIZES.len() - 1)
}

/// How the tiles lie in a given width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub columns: usize,
    /// The width of a tile.
    pub tile: f32,
}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            columns: 2,
            tile: SIZES[MIDDLE],
        }
    }
}

impl Layout {
    /// As many columns of `size` as fit in `width`, never less than two,
    /// stretched to all of it.
    pub fn of(width: f32, size: usize) -> Layout {
        let room = (width - LEFT - RIGHT).max(0.0);
        let least = SIZES[size.min(SIZES.len() - 1)];
        let columns = (((room + GAP_X) / (least + GAP_X)) as usize).max(2);
        let tile = ((room - GAP_X * (columns - 1) as f32) / columns as f32).max(1.0);
        Layout { columns, tile }
    }

    /// The face is 4:3.
    pub fn face(&self) -> f32 {
        (self.tile * 0.75).round()
    }

    /// A face and its caption.
    pub fn height(&self) -> f32 {
        self.face() + CAPTION_TOP + NAME_LINE + VALUE_LINE + CAPTION_BOTTOM
    }

    /// From the top of one row of tiles to the top of the next.
    pub fn pitch(&self) -> f32 {
        self.height() + GAP_Y
    }
}

/// How many rows `count` tiles take.
pub fn lines(count: usize, columns: usize) -> usize {
    count.div_ceil(columns.max(1))
}

/// The tiles in the rows `lines`.
pub fn items(lines: Range<usize>, count: usize, columns: usize) -> Range<usize> {
    (lines.start * columns).min(count)..(lines.end * columns).min(count)
}

/// The rows a page key moves over, in a list `height` high. One stays in sight.
pub fn page(height: f32, pitch: f32) -> usize {
    ((height / pitch) as usize).saturating_sub(1).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// The tile a key leads to from `cursor`; `None` if it does nothing.
pub fn step(
    cursor: Option<usize>,
    count: usize,
    columns: usize,
    page: usize,
    step: Step,
) -> Option<usize> {
    let last = count.checked_sub(1)?;
    let columns = columns.max(1);
    match step {
        Step::Home => return Some(0),
        Step::End => return Some(last),
        _ => {}
    }
    let Some(at) = cursor.map(|at| at.min(last)) else {
        return Some(0);
    };
    let (line, column) = (at / columns, at % columns);
    // The last row need not be full.
    let to = |line: usize| (line * columns + column).min(last);
    match step {
        Step::Left => at.checked_sub(1),
        Step::Right => (at < last).then(|| at + 1),
        Step::Up => at.checked_sub(columns),
        Step::Down => (line < last / columns).then(|| to(line + 1)),
        Step::PageUp => Some(to(line.saturating_sub(page))),
        Step::PageDown => Some(to((line + page).min(last / columns))),
        Step::Home | Step::End => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_columns_fill_a_narrow_and_a_wide_window() {
        // The files column: 398 px of room.
        let narrow = Layout::of(430.0, MIDDLE);
        assert_eq!(narrow.columns, 2);
        assert_eq!(narrow.tile, 193.0);
        let wide = Layout::of(1308.0, MIDDLE);
        assert_eq!(wide.columns, 7);
        let room = 1308.0 - LEFT - RIGHT;
        let used = wide.tile * 7.0 + GAP_X * 6.0;
        assert!((used - room).abs() < 0.01);
        assert!(wide.tile >= SIZES[MIDDLE]);
        assert_eq!(Layout::of(1308.0, 0).columns, 10);
        assert_eq!(Layout::of(1308.0, 2).columns, 5);
    }

    #[test]
    fn grid_columns_are_never_less_than_two() {
        for width in [0.0, 100.0, 300.0, 430.0] {
            let layout = Layout::of(width, 2);
            assert_eq!(layout.columns, 2);
            assert!(layout.tile >= 1.0);
        }
    }

    #[test]
    fn grid_tiles_are_four_to_three_over_their_caption() {
        let layout = Layout {
            columns: 3,
            tile: 200.0,
        };
        assert_eq!(layout.face(), 150.0);
        assert_eq!(layout.height(), 194.0);
        assert_eq!(layout.pitch(), 210.0);
    }

    #[test]
    fn grid_has_three_sizes() {
        assert_eq!(resized(MIDDLE, -1), 0);
        assert_eq!(resized(0, -1), 0);
        assert_eq!(resized(MIDDLE, 1), 2);
        assert_eq!(resized(2, 1), 2);
    }

    #[test]
    fn grid_moves_stop_at_the_edges() {
        let go = |at, key| step(Some(at), 11, 4, 2, key);
        assert_eq!(go(0, Step::Left), None);
        assert_eq!(go(4, Step::Left), Some(3));
        assert_eq!(go(3, Step::Right), Some(4));
        assert_eq!(go(10, Step::Right), None);
        for first in 0..4 {
            assert_eq!(go(first, Step::Up), None);
        }
        assert_eq!(go(6, Step::Up), Some(2));
        assert_eq!(go(1, Step::Down), Some(5));
        assert_eq!(go(5, Step::Home), Some(0));
        assert_eq!(go(5, Step::End), Some(10));
    }

    #[test]
    fn grid_moves_into_and_within_a_last_row_that_is_not_full() {
        let go = |at, key| step(Some(at), 11, 4, 2, key);
        assert_eq!(go(6, Step::Down), Some(10));
        // There is no tile below: the last one.
        assert_eq!(go(7, Step::Down), Some(10));
        for last in 8..11 {
            assert_eq!(go(last, Step::Down), None);
        }
        assert_eq!(go(10, Step::Up), Some(6));
    }

    #[test]
    fn grid_page_moves_keep_the_column() {
        let go = |at, key| step(Some(at), 30, 4, 3, key);
        assert_eq!(go(1, Step::PageDown), Some(13));
        assert_eq!(go(25, Step::PageDown), Some(29));
        assert_eq!(go(19, Step::PageDown), Some(29));
        assert_eq!(go(13, Step::PageUp), Some(1));
        assert_eq!(go(6, Step::PageUp), Some(2));
    }

    #[test]
    fn grid_moves_without_a_cursor_or_tiles() {
        assert_eq!(step(None, 5, 4, 1, Step::Down), Some(0));
        assert_eq!(step(None, 5, 4, 1, Step::End), Some(4));
        assert_eq!(step(None, 0, 4, 1, Step::Down), None);
    }

    #[test]
    fn grid_rows_hold_their_tiles() {
        assert_eq!(lines(0, 4), 0);
        assert_eq!(lines(9, 4), 3);
        assert_eq!(items(0..1, 9, 4), 0..4);
        assert_eq!(items(2..3, 9, 4), 8..9);
        assert_eq!(page(800.0, 200.0), 3);
        assert_eq!(page(100.0, 200.0), 1);
    }
}
