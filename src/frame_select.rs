//! The frame drawn over the list to select files: what counts as ground, which
//! files a frame touches and what that does to the selection. All from the
//! geometry, never from what is drawn. No GPUI types.
//!
//! Points are in the content: x from the list's left edge, y from the top of
//! its first row, however far the list is scrolled.

use std::ops::Range;

use crate::grid::{self, Layout};
use crate::listing;
use crate::selection::Selection;
use crate::tabs::{ROW_HEIGHT, Tabs};

/// How far a press moves before it is a frame.
pub const START: f32 = 4.0;
/// This near the top or bottom edge, and beyond it, the list scrolls.
pub const EDGE: f32 = 24.0;
/// Pixels per second of scrolling for each pixel into that zone.
const SPEED: f32 = 25.0;
const FASTEST: f32 = 4000.0;

pub type Point = (f32, f32);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    /// The frame from one corner to the other, whichever way it was drawn.
    pub fn between(a: Point, b: Point) -> Rect {
        Rect {
            left: a.0.min(b.0),
            top: a.1.min(b.1),
            right: a.0.max(b.0),
            bottom: a.1.max(b.1),
        }
    }
}

/// How the files lie.
#[derive(Clone, Copy, Debug)]
pub enum Geometry {
    List,
    Grid(Layout),
}

/// The files a frame touches: the same columns of a run of rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Block {
    lines: Range<usize>,
    columns: Range<usize>,
    /// Files in a row.
    per: usize,
    /// Files in all; the last row need not be full.
    count: usize,
}

impl Block {
    pub fn items(&self) -> Vec<usize> {
        self.minus(&Block::default())
    }

    /// The files of this block that are not in `other`.
    pub fn minus(&self, other: &Block) -> Vec<usize> {
        let mut out = Vec::new();
        for line in self.lines.clone() {
            let shared = other.lines.contains(&line);
            if shared && other.columns == self.columns {
                continue;
            }
            for column in self.columns.clone() {
                let at = line * self.per + column;
                if at < self.count && !(shared && other.columns.contains(&column)) {
                    out.push(at);
                }
            }
        }
        out
    }

    /// The touched file nearest the corner that is being dragged.
    fn nearest(&self, down: bool, right: bool) -> Option<usize> {
        let lines = (0..self.lines.len()).map(move |n| {
            if down {
                self.lines.end - 1 - n
            } else {
                self.lines.start + n
            }
        });
        let columns = move || {
            (0..self.columns.len()).map(move |n| {
                if right {
                    self.columns.end - 1 - n
                } else {
                    self.columns.start + n
                }
            })
        };
        lines
            .flat_map(move |line| columns().map(move |column| line * self.per + column))
            .find(|&at| at < self.count)
    }
}

/// Which of `count` spans, `size` long and `step` apart from `start` on, are
/// touched by `from..=to`.
fn spans(from: f32, to: f32, start: f32, size: f32, step: f32, count: usize) -> Range<usize> {
    // The first that ends after `from`, to the last that begins by `to`.
    let first = ((from - start - size) / step).floor() + 1.0;
    let end = ((to - start) / step).floor() + 1.0;
    let first = (first.max(0.0) as usize).min(count);
    let end = (end.max(0.0) as usize).min(count);
    first..end.max(first)
}

impl Geometry {
    fn per_line(self) -> usize {
        match self {
            Geometry::List => 1,
            Geometry::Grid(layout) => layout.columns.max(1),
        }
    }

    /// What `frame` touches of `count` files.
    pub fn block(self, frame: Rect, count: usize) -> Block {
        let per = self.per_line();
        let lines = grid::lines(count, per);
        let (lines, columns) = match self {
            // A row is touched wherever the frame crosses it.
            Geometry::List => (
                spans(frame.top, frame.bottom, 0.0, ROW_HEIGHT, ROW_HEIGHT, lines),
                0..1,
            ),
            Geometry::Grid(layout) => (
                spans(
                    frame.top,
                    frame.bottom,
                    0.0,
                    layout.height(),
                    layout.pitch(),
                    lines,
                ),
                spans(
                    frame.left,
                    frame.right,
                    grid::LEFT,
                    layout.tile,
                    layout.tile + grid::GAP_X,
                    per,
                ),
            ),
        };
        Block {
            lines,
            columns,
            per,
            count,
        }
    }

    /// Whether a press at `at` may begin a frame. `name_end` is where the text
    /// of the name ends in the pressed row of the list; `None` if the row is
    /// taken whole, as while it is renamed.
    pub fn on_ground(self, at: Point, count: usize, name_end: Option<f32>) -> bool {
        match self {
            Geometry::List => {
                (at.1 / ROW_HEIGHT) as usize >= count || name_end.is_some_and(|end| at.0 > end)
            }
            // Gaps, and the places of missing tiles.
            Geometry::Grid(_) => self.block(Rect::between(at, at), count).items().is_empty(),
        }
    }
}

/// How fast the list scrolls, in pixels a second, up if negative, with the
/// pointer `y` below the top of a list `height` high.
pub fn scroll_speed(y: f32, height: f32) -> f32 {
    let speed = |into: f32| (into * SPEED).min(FASTEST);
    // A very low list keeps a middle where nothing moves.
    let edge = EDGE.min(height / 3.0);
    if y < edge {
        -speed(edge - y)
    } else if y > height - edge {
        speed(y - (height - edge))
    } else {
        0.0
    }
}

/// What is said at the pointer. `bytes` is `None` if no size is known.
pub fn label(count: usize, bytes: Option<u64>) -> String {
    let count = listing::group(count);
    match bytes {
        Some(bytes) => format!("{count} selected, {}", listing::format_size(bytes)),
        None => format!("{count} selected"),
    }
}

/// Where a label of `size` goes: beside the pointer, inside the list.
pub fn label_at(pointer: Point, size: Point, area: Point) -> Point {
    (
        (pointer.0 + 12.0).min(area.0 - size.0).max(0.0),
        (pointer.1 + 16.0).min(area.1 - size.1).max(0.0),
    )
}

/// A press on the ground that has not moved far.
pub struct Press {
    /// The pointer in the window.
    at: Point,
    /// The same place in the content.
    start: Point,
    /// Ctrl or Shift: the frame adds to the selection.
    keep: bool,
    visit: u64,
    /// The selection from before the press.
    old: Selection,
}

pub struct Drag {
    press: Press,
    /// What is selected besides what the frame touches.
    base: Selection,
    pointer: Point,
    block: Block,
    /// The tab's revision as the frame left it.
    revision: u64,
    /// The rows have changed under the frame.
    disturbed: bool,
}

#[derive(Default)]
pub enum Select {
    #[default]
    Idle,
    Pressed(Press),
    Dragging(Box<Drag>),
}

impl Select {
    pub fn dragging(&self) -> bool {
        matches!(self, Select::Dragging(_))
    }

    /// The pointer in the window and where the frame began in the content.
    pub fn ends(&self) -> Option<(Point, Point)> {
        match self {
            Select::Dragging(drag) => Some((drag.pointer, drag.press.start)),
            _ => None,
        }
    }

    /// A press on the ground. Called before the press does anything else, so
    /// that the selection is the old one.
    pub fn press(&mut self, at: Point, start: Point, keep: bool, tabs: &Tabs) {
        let tab = tabs.active();
        *self = Select::Pressed(Press {
            at,
            start,
            keep,
            visit: tab.visit(),
            old: tab.selection().clone(),
        });
    }

    /// The pointer moved with the button held. True if this began the frame.
    pub fn moved(&mut self, to: Point, tabs: &mut Tabs) -> bool {
        match self {
            Select::Dragging(drag) => drag.pointer = to,
            Select::Pressed(press) if (to.0 - press.at.0).hypot(to.1 - press.at.1) >= START => {
                let Select::Pressed(press) = std::mem::take(self) else {
                    return false;
                };
                if press.visit != tabs.active().visit() {
                    return false;
                }
                let mut base = press.old.clone();
                if !press.keep {
                    base.none();
                }
                tabs.frame_set(&base, &[], None);
                *self = Select::Dragging(Box::new(Drag {
                    press,
                    base,
                    pointer: to,
                    block: Block::default(),
                    revision: tabs.active().revision(),
                    disturbed: false,
                }));
                return true;
            }
            _ => {}
        }
        false
    }

    /// Selects what the frame to `here` touches. Only the files that enter or
    /// leave it are looked at, unless the rows have changed.
    pub fn follow(&mut self, tabs: &mut Tabs, geometry: Geometry, here: Point) {
        let Select::Dragging(drag) = self else {
            return;
        };
        let tab = tabs.active();
        if tab.visit() != drag.press.visit {
            *self = Select::Idle;
            return;
        }
        let count = tab
            .rows()
            .and_then(|rows| rows.as_ref().ok())
            .map_or(0, |rows| rows.len());
        let start = drag.press.start;
        let block = geometry.block(Rect::between(start, here), count);
        let lead = block.nearest(here.1 >= start.1, here.0 >= start.0);
        if tab.revision() != drag.revision {
            drag.disturbed = true;
            tabs.frame_set(&drag.base, &block.items(), lead);
        } else {
            let gone = drag.block.minus(&block);
            let came = block.minus(&drag.block);
            if !gone.is_empty() || !came.is_empty() {
                tabs.frame_step(&drag.base, &gone, &came, lead);
            }
        }
        drag.revision = tabs.active().revision();
        drag.block = block;
    }

    /// The button was let go: the selection stays. True if there was a frame.
    pub fn release(&mut self) -> bool {
        matches!(std::mem::take(self), Select::Dragging(_))
    }

    /// Escape, or the window was left: the old selection comes back.
    pub fn cancel(&mut self, tabs: &mut Tabs) {
        let Select::Dragging(drag) = std::mem::take(self) else {
            return;
        };
        if tabs.active().visit() != drag.press.visit {
            return;
        }
        let mut old = drag.press.old;
        if drag.disturbed {
            tabs.drop_gone(&mut old);
        }
        tabs.frame_set(&old, &[], None);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::listing::Row;

    fn folder(count: usize) -> Tabs {
        let mut tabs = Tabs::new("/nowhere".into());
        for (visit, _) in tabs.take_reads() {
            let rows = (0..count)
                .map(|ix| Row::new(0, format!("{ix:06}").into(), false))
                .collect();
            tabs.finish_read(visit, Ok(rows));
        }
        tabs
    }

    fn picked(tabs: &Tabs) -> Vec<usize> {
        (0..tabs
            .active()
            .rows()
            .map_or(0, |rows| rows.as_ref().unwrap().len()))
            .filter(|&ix| tabs.active().is_picked_at(ix))
            .collect()
    }

    /// Three columns of 100, tiles 144 high, 160 from row to row.
    fn tiles() -> Geometry {
        let layout = Layout {
            columns: 3,
            tile: 100.0,
        };
        assert_eq!((layout.height(), layout.pitch()), (119.0, 135.0));
        Geometry::Grid(layout)
    }

    /// Presses at `from` and drags the frame to `to`, without scrolling.
    fn drag(tabs: &mut Tabs, geometry: Geometry, from: Point, to: Point, keep: bool) -> Select {
        let mut select = Select::default();
        select.press(from, from, keep, tabs);
        assert!(select.moved(to, tabs));
        select.follow(tabs, geometry, to);
        select
    }

    #[test]
    fn frame_select_list_takes_every_row_it_crosses() {
        let mut tabs = folder(10);
        drag(
            &mut tabs,
            Geometry::List,
            (300.0, 40.0),
            (320.0, 100.0),
            false,
        );
        assert_eq!(picked(&tabs), [1, 2, 3]);
        assert_eq!(tabs.active().count(), 3);
        assert_eq!(tabs.active().cursor(), Some(3));
        // Upwards, from below the last row.
        drag(
            &mut tabs,
            Geometry::List,
            (300.0, 500.0),
            (10.0, 260.0),
            false,
        );
        assert_eq!(picked(&tabs), [8, 9]);
        assert_eq!(tabs.active().cursor(), Some(8));
    }

    #[test]
    fn frame_select_grid_takes_the_same_tiles_drawn_in_each_direction() {
        // Over the second and third column of the first two rows.
        let (a, b) = ((150.0, 50.0), (250.0, 200.0));
        for (from, to) in [
            (a, b),
            (b, a),
            ((a.0, b.1), (b.0, a.1)),
            ((b.0, a.1), (a.0, b.1)),
        ] {
            let mut tabs = folder(9);
            drag(&mut tabs, tiles(), from, to, false);
            assert_eq!(picked(&tabs), [1, 2, 4, 5], "{from:?} {to:?}");
        }
    }

    #[test]
    fn frame_select_grid_gaps_touch_nothing() {
        // Between the first and second column, and between two rows.
        let block = tiles().block(Rect::between((116.0, 0.0), (124.0, 300.0)), 9);
        assert!(block.items().is_empty());
        let block = tiles().block(Rect::between((0.0, 122.0), (400.0, 132.0)), 9);
        assert!(block.items().is_empty());
    }

    #[test]
    fn frame_select_a_last_row_that_is_not_full() {
        let mut tabs = folder(7);
        drag(&mut tabs, tiles(), (340.0, 300.0), (130.0, 140.0), false);
        // The last row has one tile, in the first column.
        assert_eq!(picked(&tabs), [4, 5]);
        drag(&mut tabs, tiles(), (340.0, 300.0), (20.0, 140.0), false);
        assert_eq!(picked(&tabs), [3, 4, 5, 6]);
        assert_eq!(tabs.active().cursor(), Some(3));
    }

    #[test]
    fn frame_select_follows_scrolled_content() {
        let mut tabs = folder(1000);
        let mut select = drag(
            &mut tabs,
            Geometry::List,
            (300.0, 10.0),
            (300.0, 100.0),
            false,
        );
        assert_eq!(picked(&tabs), [0, 1, 2, 3]);
        // The list scrolled: the pointer is further down the content.
        select.follow(&mut tabs, Geometry::List, (300.0, 3210.0));
        assert_eq!(picked(&tabs), (0..=100).collect::<Vec<_>>());
        select.follow(&mut tabs, Geometry::List, (300.0, 40.0));
        assert_eq!(picked(&tabs), [0, 1]);
        assert_eq!(tabs.active().count(), 2);
    }

    #[test]
    fn frame_select_ctrl_adds_to_the_selection() {
        let mut tabs = folder(10);
        tabs.select(1);
        tabs.toggle(8);
        let mut select = drag(
            &mut tabs,
            Geometry::List,
            (300.0, 40.0),
            (300.0, 100.0),
            true,
        );
        assert_eq!(picked(&tabs), [1, 2, 3, 8]);
        // What the frame gives up again stays if it was selected before.
        select.follow(&mut tabs, Geometry::List, (300.0, 170.0));
        select.follow(&mut tabs, Geometry::List, (300.0, 41.0));
        assert_eq!(picked(&tabs), [1, 8]);
        assert_eq!(tabs.active().count(), 2);
        // Without a key the frame replaces it.
        drag(
            &mut tabs,
            Geometry::List,
            (300.0, 100.0),
            (300.0, 110.0),
            false,
        );
        assert_eq!(picked(&tabs), [3]);
    }

    #[test]
    fn frame_select_escape_brings_the_old_selection_back() {
        let mut tabs = folder(10);
        tabs.select(7);
        let mut select = drag(
            &mut tabs,
            Geometry::List,
            (300.0, 0.0),
            (300.0, 100.0),
            false,
        );
        assert_eq!(picked(&tabs), [0, 1, 2, 3]);
        select.cancel(&mut tabs);
        assert!(!select.dragging());
        assert_eq!(picked(&tabs), [7]);
        assert_eq!(tabs.active().cursor(), Some(7));
        assert_eq!(tabs.active().selected(), Some(7));
    }

    #[test]
    fn frame_select_begins_after_four_pixels() {
        let mut tabs = folder(3);
        tabs.select(2);
        let mut select = Select::default();
        select.press((300.0, 10.0), (300.0, 10.0), false, &tabs);
        assert!(!select.moved((302.0, 12.0), &mut tabs));
        assert_eq!(picked(&tabs), [2]);
        assert!(!select.release());
        select.press((300.0, 10.0), (300.0, 10.0), false, &tabs);
        assert!(select.moved((300.0, 14.0), &mut tabs));
        assert!(select.release());
    }

    #[test]
    fn frame_select_a_press_on_a_name_begins_none() {
        let list = Geometry::List;
        // The name of the pressed row ends 120 pixels from the left.
        assert!(!list.on_ground((60.0, 40.0), 10, Some(120.0)));
        assert!(list.on_ground((121.0, 40.0), 10, Some(120.0)));
        // A row being renamed, and the room below the last row.
        assert!(!list.on_ground((300.0, 40.0), 10, None));
        assert!(list.on_ground((60.0, 321.0), 10, None));
        // A tile, the gaps around it and the place of a missing one.
        assert!(!tiles().on_ground((20.0, 20.0), 4, None));
        assert!(!tiles().on_ground((225.0, 118.0), 4, None));
        for at in [
            (5.0, 20.0),
            (120.0, 20.0),
            (20.0, 125.0),
            (150.0, 150.0),
            (340.0, 20.0),
        ] {
            assert!(tiles().on_ground(at, 4, None), "{at:?}");
        }
    }

    #[test]
    fn frame_select_scrolls_faster_the_farther() {
        assert_eq!(scroll_speed(300.0, 600.0), 0.0);
        assert!(scroll_speed(20.0, 600.0) < 0.0);
        assert!(scroll_speed(590.0, 600.0) > 0.0);
        assert!(scroll_speed(700.0, 600.0) > scroll_speed(610.0, 600.0));
        assert_eq!(scroll_speed(9000.0, 600.0), FASTEST);
    }

    #[test]
    fn frame_select_label_is_told_and_kept_inside() {
        assert_eq!(label(3, None), "3 selected");
        let size = listing::format_size(2048);
        assert_eq!(label(7, Some(2048)), format!("7 selected, {size}"));
        let area = (400.0, 600.0);
        assert_eq!(label_at((10.0, 10.0), (100.0, 20.0), area), (22.0, 26.0));
        assert_eq!(
            label_at((399.0, 599.0), (100.0, 20.0), area),
            (300.0, 580.0)
        );
    }

    /// How long the slowest move of a frame takes over 100,000 rows; under
    /// 5 ms in release. It is printed with `--release -- --nocapture`.
    #[test]
    fn frame_select_100000_rows_move_quickly() {
        let mut tabs = folder(100_000);
        let mut select = drag(
            &mut tabs,
            Geometry::List,
            (300.0, 0.0),
            (300.0, 40.0),
            false,
        );
        let mut slowest = Duration::ZERO;
        let mut y = 40.0;
        // A fast autoscroll: 100 rows a move, to the end and back.
        for step in [3200.0, -3200.0] {
            for _ in 0..1000 {
                y += step;
                let before = Instant::now();
                select.follow(&mut tabs, Geometry::List, (300.0, y));
                slowest = slowest.max(before.elapsed());
            }
        }
        assert_eq!(tabs.active().count(), 2);
        println!("frame over 100000 rows, slowest move: {slowest:?}");
        if !cfg!(debug_assertions) {
            assert!(slowest < Duration::from_millis(5), "{slowest:?}");
        }
    }
}
