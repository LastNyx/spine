//! The big folder name: Anybody outlines, sized and widened to fill the column.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Bounds, ContentMask, FillOptions, FillRule, FontWeight, IntoElement, Path, PathBuilder,
    PathStyle, Pixels, Point, SharedString, Styled, TextAlign, TextRun, canvas, div, fill, point,
    prelude::*, px, rgb,
};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, MetadataProvider};

const FONT: &[u8] = include_bytes!("../assets/fonts/Anybody-VF.ttf");
const WEIGHT: f32 = 900.0;
const NARROW: f32 = 50.0;
const WIDE: f32 = 150.0;
const MIN_SIZE: f32 = 20.0;
const MAX_SIZE: f32 = 80.0;
/// Height of the title block, as in the mockup.
const HEIGHT: f32 = 92.0;
/// Capital height as a share of the font size.
const CAP_HEIGHT: f32 = 1350.0 / 2000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    pub size: f32,
    pub width_axis: f32,
}

fn font() -> FontRef<'static> {
    FontRef::new(FONT).expect("bundled font parses")
}

/// Whether Anybody has a glyph for every character of `text`.
pub fn covers(text: &str) -> bool {
    let charmap = font().charmap();
    text.chars()
        .all(|c| !c.is_control() && charmap.map(c).is_some())
}

/// Advance width of `text` in pixels. No kerning.
fn text_width(text: &str, fit: Fit) -> f32 {
    let font = font();
    let location = font
        .axes()
        .location([("wght", WEIGHT), ("wdth", fit.width_axis)]);
    let metrics = font.glyph_metrics(Size::new(fit.size), &location);
    let charmap = font.charmap();
    text.chars()
        .filter_map(|c| charmap.map(c))
        .filter_map(|glyph| metrics.advance_width(glyph))
        .sum()
}

/// The biggest size up to `max_size` that fits at the narrowest width, then
/// the widest axis that still fits at that size. Never below `MIN_SIZE`, so a
/// very long text can overflow; see `shorten`.
pub fn fit(text: &str, column_width: f32, max_size: f32) -> Fit {
    let narrow = |size| Fit {
        size,
        width_axis: NARROW,
    };
    let at_max = text_width(text, narrow(max_size));
    let size = if at_max > 0.0 {
        (max_size * column_width / at_max)
            .floor()
            .min(max_size)
            .max(MIN_SIZE)
    } else {
        max_size
    };
    let (mut low, mut high) = (NARROW, WIDE);
    while high - low > 0.5 {
        let width_axis = (low + high) / 2.0;
        if text_width(text, Fit { size, width_axis }) <= column_width {
            low = width_axis;
        } else {
            high = width_axis;
        }
    }
    Fit {
        size,
        width_axis: low,
    }
}

/// `text`, cut with an ellipsis if it overflows even at the smallest size.
pub fn shorten(text: &str, column_width: f32) -> String {
    let smallest = Fit {
        size: MIN_SIZE,
        width_axis: NARROW,
    };
    if text_width(text, smallest) <= column_width {
        return text.to_string();
    }
    let room = column_width - text_width("…", smallest);
    let mut used = 0.0;
    let mut shown = String::new();
    for c in text.chars() {
        used += text_width(c.encode_utf8(&mut [0; 4]), smallest);
        if used > room {
            break;
        }
        shown.push(c);
    }
    shown.push('…');
    shown
}

#[derive(Clone, Copy, Debug)]
pub enum Segment {
    Move(f32, f32),
    Line(f32, f32),
    Quad(f32, f32, f32, f32),
    Curve(f32, f32, f32, f32, f32, f32),
    Close,
}

struct Pen {
    x: f32,
    segments: Vec<Segment>,
}

// Font coordinates point up, the screen's point down.
impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.segments.push(Segment::Move(self.x + x, -y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.segments.push(Segment::Line(self.x + x, -y));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.segments
            .push(Segment::Quad(self.x + cx, -cy, self.x + x, -y));
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        self.segments.push(Segment::Curve(
            self.x + ax,
            -ay,
            self.x + bx,
            -by,
            self.x + x,
            -y,
        ));
    }

    fn close(&mut self) {
        self.segments.push(Segment::Close);
    }
}

/// The contours of each visible glyph, relative to the start of the baseline.
pub fn outlines(text: &str, fit: Fit) -> Vec<Vec<Segment>> {
    let font = font();
    let location = font
        .axes()
        .location([("wght", WEIGHT), ("wdth", fit.width_axis)]);
    let size = Size::new(fit.size);
    let location = LocationRef::from(&location);
    let metrics = font.glyph_metrics(size, location);
    let charmap = font.charmap();
    let glyphs = font.outline_glyphs();
    let mut pen = Pen {
        x: 0.0,
        segments: Vec::new(),
    };
    let mut drawn = Vec::new();
    for id in text.chars().filter_map(|c| charmap.map(c)) {
        if let Some(glyph) = glyphs.get(id)
            && glyph
                .draw(DrawSettings::unhinted(size, location), &mut pen)
                .is_ok()
            && !pen.segments.is_empty()
        {
            drawn.push(std::mem::take(&mut pen.segments));
        }
        pen.segments.clear();
        pen.x += metrics.advance_width(id).unwrap_or(0.0);
    }
    drawn
}

fn path(segments: &[Segment], origin: Point<Pixels>) -> Option<Path> {
    let at = |x, y| origin + point(px(x), px(y));
    // Variable fonts overlap their contours, which even-odd would leave hollow.
    let mut builder = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    for segment in segments {
        match *segment {
            Segment::Move(x, y) => builder.move_to(at(x, y)),
            Segment::Line(x, y) => builder.line_to(at(x, y)),
            Segment::Quad(cx, cy, x, y) => builder.curve_to(at(x, y), at(cx, cy)),
            Segment::Curve(ax, ay, bx, by, x, y) => {
                builder.cubic_bezier_to(at(x, y), at(ax, ay), at(bx, by))
            }
            Segment::Close => builder.close(),
        }
    }
    builder.build().ok()
}

/// The glyph paths of the last painted title.
#[derive(Default)]
pub struct Cache {
    key: Option<(SharedString, Bounds<Pixels>)>,
    paths: Vec<Path>,
}

impl Cache {
    fn paths(&mut self, text: &SharedString, bounds: Bounds<Pixels>) -> &[Path] {
        let key = Some((text.clone(), bounds));
        if self.key != key {
            let column = f32::from(bounds.size.width);
            let shown = shorten(text, column);
            let fit = fit(&shown, column, MAX_SIZE);
            // Centre the capitals in the block.
            let baseline = (HEIGHT + CAP_HEIGHT * fit.size) / 2.0;
            let origin = bounds.origin + point(px(0.), px(baseline));
            self.paths = outlines(&shown, fit)
                .iter()
                .filter_map(|glyph| path(glyph, origin))
                .collect();
            self.key = key;
        }
        &self.paths
    }
}

/// The most a number in a tile grows to.
const NUMBER_SIZE: f32 = 150.0;

/// A size as big as its block allows, standing on the block's bottom edge.
pub fn number(text: SharedString, cache: Rc<RefCell<Cache>>, color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let mut cache = cache.borrow_mut();
            let key = Some((text.clone(), bounds));
            if cache.key != key {
                let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let max = (height / CAP_HEIGHT).clamp(MIN_SIZE, NUMBER_SIZE);
                let shown = shorten(&text, width);
                let origin = bounds.origin + point(px(0.), px(height));
                cache.paths = outlines(&shown, fit(&shown, width, max))
                    .iter()
                    .filter_map(|glyph| path(glyph, origin))
                    .collect();
                cache.key = key;
            }
            for path in &cache.paths {
                window.paint_path(path.clone(), rgb(color));
            }
        },
    )
    .size_full()
}

/// The title block: full column width, painted in `color`.
pub fn title(text: SharedString, cache: Rc<RefCell<Cache>>, color: u32) -> impl IntoElement {
    let block = div().w_full().h(px(HEIGHT)).flex_shrink_0();
    if !covers(&text) {
        // One line of the text font instead: a name must not lose characters.
        let line: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        return block.flex().items_center().child(
            div()
                .w_full()
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .text_size(px(46.))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(rgb(color))
                .child(line),
        );
    }
    block.child(
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                for path in cache.borrow_mut().paths(&text, bounds) {
                    window.paint_path(path.clone(), rgb(color));
                }
            },
        )
        .size_full(),
    )
}

/// The colours of the search field.
#[derive(Clone, Copy)]
pub struct FieldColors {
    pub text: u32,
    pub hint: u32,
    pub caret: u32,
    pub selection: u32,
}

/// The title as a line being typed.
pub struct Field {
    pub text: SharedString,
    /// Shown, dimmed, while there is no text.
    pub hint: SharedString,
    /// Byte positions in `text`.
    pub caret: usize,
    pub selection: Range<usize>,
    /// What an input method is still composing, underlined.
    pub marked: Option<Range<usize>>,
}

/// How far a line `width` wide moves left so that the caret at `caret` stays
/// within `column`.
fn shift(caret: f32, width: f32, column: f32) -> f32 {
    if width <= column {
        0.0
    } else {
        (caret - column + CARET).max(0.0)
    }
}

const CARET: f32 = 3.0;
/// The size of the text font, for what Anybody cannot draw.
const PLAIN_SIZE: f32 = 46.0;

/// The typed text in the title block, stretched like a title, with its caret.
pub fn field(field: Field, colors: FieldColors) -> impl IntoElement {
    let block = div().w_full().h(px(HEIGHT)).flex_shrink_0();
    block.child(
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let column = f32::from(bounds.size.width);
                let hint = field.text.is_empty();
                let text = if hint { &field.hint } else { &field.text };
                let color = rgb(if hint { colors.hint } else { colors.text });
                // Emoji and other letters Anybody lacks: the text font, which
                // falls back to the system's.
                let plain = (!covers(text)).then(|| {
                    let mut face = window.text_style().font();
                    face.weight = FontWeight::BOLD;
                    let run = TextRun {
                        len: text.len(),
                        font: face,
                        color: color.into(),
                        ..Default::default()
                    };
                    window
                        .text_system()
                        .shape_line(text.clone(), px(PLAIN_SIZE), &[run], None)
                });
                let sized = fit(text, column, MAX_SIZE);
                let x = |at: usize| match &plain {
                    Some(line) => f32::from(line.x_for_index(at)),
                    None => text_width(&text[..at], sized),
                };
                let size = if plain.is_some() {
                    PLAIN_SIZE
                } else {
                    sized.size
                };
                let height = CAP_HEIGHT * size;
                let baseline = (HEIGHT + height) / 2.0;
                let caret = if hint { 0.0 } else { x(field.caret) };
                let origin = bounds.origin - point(px(shift(caret, x(text.len()), column)), px(0.));
                // A bar from `from` to `to`, `top` below the block's top.
                let bar = |from: f32, to: f32, top: f32, tall: f32| {
                    Bounds::new(
                        origin + point(px(from), px(top)),
                        gpui::size(px(to - from), px(tall)),
                    )
                };
                let top = baseline - height - 6.0;
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    if !hint && !field.selection.is_empty() {
                        let (from, to) = (x(field.selection.start), x(field.selection.end));
                        window.paint_quad(fill(
                            bar(from, to, top, height + 12.0),
                            rgb(colors.selection),
                        ));
                    }
                    match &plain {
                        Some(line) => {
                            let tall = px(PLAIN_SIZE * 1.3);
                            let at = origin + point(px(0.), (px(HEIGHT) - tall) / 2.0);
                            if let Err(error) =
                                line.paint(at, tall, TextAlign::Left, None, window, cx)
                            {
                                log::error!("title: {error}");
                            }
                        }
                        None => {
                            let start = origin + point(px(0.), px(baseline));
                            for glyph in outlines(text, sized) {
                                if let Some(path) = path(&glyph, start) {
                                    window.paint_path(path, color);
                                }
                            }
                        }
                    }
                    if let Some(marked) = field.marked.clone().filter(|_| !hint) {
                        let (from, to) = (x(marked.start), x(marked.end));
                        window.paint_quad(fill(bar(from, to, baseline + 5.0, 2.0), color));
                    }
                    window.paint_quad(fill(
                        bar(caret, caret + CARET, top, height + 12.0),
                        rgb(colors.caret),
                    ));
                });
            },
        )
        .size_full(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLUMN: f32 = 398.0;

    #[test]
    fn fit_never_exceeds_the_column() {
        for name in ["Home", "Documents", "experiments", "lost+found"] {
            let fit = fit(name, COLUMN, 80.0);
            let width = text_width(name, fit);
            assert!(width <= COLUMN, "{name}: {width} {fit:?}");
            assert!(fit.size <= 80.0 && (50.0..=150.0).contains(&fit.width_axis));
        }
    }

    #[test]
    fn title_is_widened_to_the_edge() {
        let fit = fit("experiments", COLUMN, 80.0);
        assert!(COLUMN - text_width("experiments", fit) < 4.0, "{fit:?}");
    }

    #[test]
    fn short_name_gets_a_wider_axis() {
        assert!(fit("Home", COLUMN, 80.0).width_axis > fit("experiments", COLUMN, 80.0).width_axis);
    }

    #[test]
    fn very_long_name_keeps_a_readable_size_and_is_shortened() {
        let name = "a very long folder name that can never fit ".repeat(8);
        let sized = fit(&name, COLUMN, 80.0);
        assert!(sized.size >= 20.0);
        let shown = shorten(&name, COLUMN);
        assert!(shown.ends_with('…') && shown.len() < name.len());
        assert!(text_width(&shown, fit(&shown, COLUMN, 80.0)) <= COLUMN);
        assert_eq!(shorten("Home", COLUMN), "Home");
    }

    #[test]
    fn degenerate_input_stays_in_range() {
        for (text, column) in [("", COLUMN), ("Home", 0.0)] {
            let fit = fit(text, column, 80.0);
            assert!((20.0..=80.0).contains(&fit.size), "{fit:?}");
            assert!((50.0..=150.0).contains(&fit.width_axis), "{fit:?}");
        }
    }

    #[test]
    fn missing_characters_are_reported() {
        assert!(covers("lost+found"));
        assert!(!covers("写真"));
        assert!(!covers("two\nlines"));
    }

    #[test]
    fn every_drawn_glyph_has_an_outline() {
        let sized = fit("a b", COLUMN, 80.0);
        let glyphs = outlines("a b", sized);
        // The space has no contours, so it produces no glyph.
        assert_eq!(glyphs.len(), 2);
        assert!(glyphs.iter().all(|glyph| !glyph.is_empty()));
    }
}
