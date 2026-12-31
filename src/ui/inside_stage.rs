//! The stage with a result of "Inside files" picked: the line "Match 2 of 5"
//! and the text around the match or the PDF's page, read off the UI thread.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    Context, FontWeight, HighlightStyle, RenderImage, ScrollStrategy, Stateful, StyledText, Window,
    div, img, prelude::*, px, rgb, uniform_list,
};
use image::Frame;

use super::{ROW_GAP, SHEET_MARGIN, Shell};
use crate::inside::{self, Matches, Piece};
use crate::sandbox::{Cancel, Ticket};
use crate::{listing, pdf, preview, stage, theme};

/// Height of the line at the top.
const HEAD: f32 = 44.0;
/// Width of a character of the text, at 14 px in a monospace font.
const LETTER: f32 = 8.5;
/// Left and right of the text, as in the text preview.
const SIDE: f32 = 32.0;

/// Free between a word and the inner edge of its frame.
const AIR: f32 = 2.0;
const DRAWING: &str = "Drawing the page…";

/// Left, top, width and height of the frame around a word at `rect`, shares of
/// a `sheet` of that size: its `border` lies wholly outside the word.
fn frame_place(rect: [f32; 4], sheet: (f32, f32), border: f32) -> [f32; 4] {
    let [left, top, right, bottom] = rect;
    let out = AIR + border;
    [
        left * sheet.0 - out,
        top * sheet.1 - out,
        (right - left) * sheet.0 + 2.0 * out,
        (bottom - top) * sheet.1 + 2.0 * out,
    ]
}

/// A PDF page with its matches.
struct Page {
    number: u32,
    /// The room it was drawn for, in pixels.
    room: (u32, u32),
    /// Its own size in pixels.
    size: (u32, u32),
    image: Arc<RenderImage>,
    frames: Vec<inside::Frame>,
}

/// A page as drawn, how many pages there are and its size in points.
type Drawn = Result<(Page, u32, (f32, f32)), String>;

pub(super) struct InsideStage {
    /// Tells late answers from wanted ones.
    serial: u64,
    path: PathBuf,
    words: String,
    /// The file is still to be read.
    unread: bool,
    found: Option<Arc<Matches>>,
    /// The file no longer has the words: the plain preview is shown.
    gone: bool,
    /// The current match.
    at: usize,
    /// Dropped with all this, which stops the reading.
    reading: Ticket,
    /// The text around the match, and the match and width it was made for.
    piece: Option<((usize, usize), Rc<Piece>)>,
    /// Stays until the next one is drawn.
    page: Option<Page>,
    /// The page and room asked for last.
    asked: Option<(u32, (u32, u32))>,
    drawing: Ticket,
    pages: Option<u32>,
    /// Why the page asked for cannot be drawn.
    refused: Option<String>,
}

fn draw(path: &Path, number: u32, room: (u32, u32), cancel: &Cancel) -> Drawn {
    let info = pdf::info(path, number, cancel)?;
    let picture = pdf::render(path, number, &info, room, cancel)?;
    let pixels = preview::bgra(picture);
    let size = pixels.dimensions();
    let page = Page {
        number,
        room,
        size,
        image: Arc::new(RenderImage::new(vec![Frame::new(pixels)])),
        frames: Vec::new(),
    };
    Ok((page, info.pages, info.size))
}

/// The places of the words on a page, which take longer than its picture.
fn places(
    path: &Path,
    words: &str,
    number: u32,
    size: (f32, f32),
    cancel: &Cancel,
) -> Vec<inside::Frame> {
    // With no places, the page is shown without marks.
    let found = pdf::words(path, number, cancel).unwrap_or_default();
    inside::frames(&found, words, size)
}

impl Shell {
    /// Points the stage at the picked result of "Inside files". False if there
    /// is none, or its words are gone: the plain preview is wanted then.
    pub(super) fn sync_inside(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Between a letter typed and its search, the old results are on show.
        if self.showing_results()
            && self.search.inside()
            && !self.search.ready()
            && !self.search.hits().is_empty()
            && let Some(shown) = &self.inside_stage
        {
            return !shown.gone;
        }
        let path = (self.showing_results() && self.search.inside())
            .then(|| self.search.selected())
            .flatten()
            .filter(|hit| hit.inside.is_some())
            .map(|hit| hit.path.clone());
        let Some(path) = path else {
            self.drop_inside(window, cx);
            return false;
        };
        let words = self.search.line.text();
        let same = self
            .inside_stage
            .as_ref()
            .is_some_and(|shown| shown.path == path && shown.words == words);
        if !same {
            let words = words.to_string();
            self.drop_inside(window, cx);
            self.inside_serial += 1;
            self.inside_stage = Some(InsideStage {
                serial: self.inside_serial,
                path,
                words,
                unread: true,
                found: None,
                gone: false,
                at: 0,
                reading: Ticket::default(),
                piece: None,
                page: None,
                asked: None,
                drawing: Ticket::default(),
                pages: None,
                refused: None,
            });
        }
        // A held arrow key passes files by; nothing is read for them.
        if !self.stepping {
            self.read_inside(window, cx);
        }
        self.show_match(window, cx);
        self.inside_stage.as_ref().is_some_and(|shown| !shown.gone)
    }

    pub(super) fn drop_inside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.inside_stage.take().and_then(|shown| shown.page) {
            cx.drop_image(page.image, Some(window));
        }
    }

    fn read_inside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.inside_stage.as_mut().filter(|shown| shown.unread) else {
            return;
        };
        shown.unread = false;
        shown.reading = Ticket::default();
        let cancel = shown.reading.watch();
        let (serial, path, words) = (shown.serial, shown.path.clone(), shown.words.clone());
        let read = cx.background_spawn(async move { inside::matches_in(&path, &words, &cancel) });
        cx.spawn_in(window, async move |this, cx| {
            let found = read.await;
            this.update(cx, |this, cx| {
                let shown = this.inside_stage.as_mut();
                let Some(shown) = shown.filter(|shown| shown.serial == serial) else {
                    return;
                };
                shown.gone = found.is_none();
                shown.found = found.map(Arc::new);
                let count = shown.found.as_ref().map_or(0, |found| found.count());
                shown.at = shown.at.min(count.saturating_sub(1));
                shown.piece = None;
                // What is drawn stays until the page is drawn anew.
                shown.asked = None;
                if let Some(page) = &mut shown.page {
                    page.number = 0;
                    page.frames.clear();
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Makes the piece of text, or asks for the page, of the current match.
    fn show_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (width, height) = self.stage_size(window);
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let Some(shown) = self.inside_stage.as_mut() else {
            return;
        };
        let Some(found) = shown.found.clone() else {
            return;
        };
        if !found.pdf {
            let fit = ((width - 2.0 * SIDE) / LETTER).max(1.0) as usize;
            let wanted = (shown.at, fit);
            if shown.piece.as_ref().is_none_or(|(of, _)| *of != wanted) {
                let piece = found.piece(shown.at, fit);
                self.inside_scroll
                    .scroll_to_item(piece.current, ScrollStrategy::Center);
                shown.piece = Some((wanted, Rc::new(piece)));
            }
            return;
        }
        let number = found.page(shown.at);
        let room = (
            device(width - 2.0 * SHEET_MARGIN),
            device(height - HEAD - 2.0 * SHEET_MARGIN),
        );
        let there = shown
            .page
            .as_ref()
            .is_some_and(|page| (page.number, page.room) == (number, room));
        if there || shown.asked == Some((number, room)) {
            return;
        }
        shown.asked = Some((number, room));
        shown.refused = None;
        // The one before is no longer wanted.
        shown.drawing = Ticket::default();
        let cancel = shown.drawing.watch();
        let (serial, path, words) = (shown.serial, shown.path.clone(), shown.words.clone());
        let (file, stop) = (path.clone(), cancel.clone());
        let drawn = cx.background_spawn(async move { draw(&file, number, room, &stop) });
        cx.spawn_in(window, async move |this, cx| {
            let drawn = drawn.await;
            let size = drawn.as_ref().ok().map(|&(_, _, size)| size);
            this.update_in(cx, |this, window, cx| {
                this.take_page(serial, (number, room), drawn, window, cx);
            })?;
            let Some(size) = size else {
                return Ok(());
            };
            let found = cx
                .background_spawn(async move { places(&path, &words, number, size, &cancel) })
                .await;
            this.update(cx, |this, cx| {
                this.take_frames(serial, (number, room), found, cx);
            })
        })
        .detach();
    }

    fn take_frames(
        &mut self,
        serial: u64,
        asked: (u32, (u32, u32)),
        frames: Vec<inside::Frame>,
        cx: &mut Context<Self>,
    ) {
        let shown = self.inside_stage.as_mut();
        let shown = shown.filter(|shown| shown.serial == serial && shown.asked == Some(asked));
        if let Some(page) = shown.and_then(|shown| shown.page.as_mut())
            && (page.number, page.room) == asked
        {
            page.frames = frames;
            cx.notify();
        }
    }

    fn take_page(
        &mut self,
        serial: u64,
        asked: (u32, (u32, u32)),
        drawn: Drawn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.inside_stage.as_mut();
        let Some(shown) =
            shown.filter(|shown| shown.serial == serial && shown.asked == Some(asked))
        else {
            return;
        };
        let old = match drawn {
            Ok((page, pages, _)) => {
                shown.pages = Some(pages);
                shown.page.replace(page)
            }
            Err(why) => {
                log::warn!("{}: {why}", shown.path.display());
                shown.refused = Some(why);
                shown.page.take()
            }
        };
        if let Some(old) = old {
            cx.drop_image(old.image, Some(window));
        }
        cx.notify();
    }

    /// F3, Shift+F3, "Previous" and "Next": goes `by` matches, round at the
    /// ends. False if no result of "Inside files" is on the stage.
    pub(super) fn inside_step(
        &mut self,
        by: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(shown) = self.inside_stage.as_mut().filter(|shown| !shown.gone) else {
            return false;
        };
        let Some(found) = shown.found.clone() else {
            return true;
        };
        shown.at = inside::step(shown.at, by, found.count());
        self.moved = true;
        cx.notify();
        // The step is shown at once; a changed file is then searched again.
        let (serial, path) = (shown.serial, shown.path.clone());
        let check = cx.background_spawn(async move { found.changed(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let changed = check.await;
            this.update(cx, |this, cx| {
                let shown = this.inside_stage.as_mut();
                let Some(shown) = shown.filter(|shown| changed && shown.serial == serial) else {
                    return;
                };
                this.inside_serial += 1;
                shown.serial = this.inside_serial;
                shown.unread = true;
                cx.notify();
            })
        })
        .detach();
        true
    }

    /// F3 in a search, and Space and Escape for the wide stage. Space is a
    /// letter of the search until a result has been picked.
    pub(super) fn inside_key(
        &mut self,
        key: &str,
        held: gpui::Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if held.control || held.alt || held.platform || self.inside_stage.is_none() {
            return false;
        }
        match key {
            "f3" => self.inside_step(if held.shift { -1 } else { 1 }, window, cx),
            "escape" if !held.shift && self.wide.on() => {
                self.leave_wide(cx);
                true
            }
            "space"
                if !held.shift
                    && (self.wide.on() || self.moved)
                    && !self.search_button_focused(window) =>
            {
                if !repeated {
                    self.switch_wide(cx);
                }
                true
            }
            _ => false,
        }
    }

    /// Whether "Previous" and "Next" are on screen.
    pub(super) fn inside_line_shown(&self) -> bool {
        self.inside_stage
            .as_ref()
            .is_some_and(|shown| !shown.gone && shown.found.is_some())
            && !self.stage_hidden()
            && !self.settings_open()
    }

    pub(super) fn inside_gone(&self) -> bool {
        self.inside_stage.as_ref().is_some_and(|shown| shown.gone)
    }

    fn step_button(
        &self,
        id: &'static str,
        label: &'static str,
        which: usize,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let button = div()
            .id(id)
            .flex_shrink_0()
            .px(px(8.))
            .bg(rgb(theme::now().text))
            .text_color(rgb(theme::now().background))
            .hover(|d| {
                d.bg(rgb(theme::now().accent))
                    .text_color(rgb(theme::now().on_accent))
            })
            .child(label);
        // 0 to 2 are the switch and "Search all of Home".
        self.search_button(button, 3 + which, &self.step_focus[which], cx)
    }

    /// What the stage shows in place of the plain preview.
    pub(super) fn inside_body(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let shown = self.inside_stage.as_ref().filter(|shown| !shown.gone)?;
        let mut body = div().size_full().flex().flex_col();
        if let Some(found) = &shown.found {
            let name = shown.path.file_name().unwrap_or_default();
            let name = name.to_string_lossy().replace(char::is_control, " ");
            let count = format!(
                "Match {} of {}",
                listing::group(shown.at + 1),
                listing::group(found.count())
            );
            let page = shown.pages.filter(|_| found.pdf).map(|pages| {
                div()
                    .flex_shrink_0()
                    .child(format!("Page {} of {pages}", found.page(shown.at)))
            });
            body = body.child(
                div()
                    .h(px(HEAD))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(ROW_GAP))
                    .px(px(SIDE))
                    .text_size(px(13.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::BOLD)
                            .child(count),
                    )
                    .child(self.step_button("previous-match", "Previous", 0, cx))
                    .child(self.step_button("next-match", "Next", 1, cx))
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .children(page),
            );
        }
        let content = div().flex_1().min_h_0().overflow_hidden();
        if let Some((_, piece)) = &shown.piece {
            return Some(body.child(content.py(px(40.)).child(self.inside_text(piece, cx))));
        }
        if let Some(page) = &shown.page {
            let scale = window.scale_factor();
            let current = shown
                .found
                .as_ref()
                .filter(|found| found.page(shown.at) == page.number)
                .and_then(|found| {
                    let (key, ordinal) = (found.key(shown.at), found.ordinal(shown.at));
                    inside::current_frame(&page.frames, &key, ordinal)
                });
            let sheet_size = (page.size.0 as f32 / scale, page.size.1 as f32 / scale);
            let mark = |ix: usize, rect: [f32; 4]| {
                let on = current == Some(ix);
                let border = if on { 2.0 } else { 1.0 };
                let [left, top, width, height] = frame_place(rect, sheet_size, border);
                let mark = div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(width))
                    .h(px(height));
                if on {
                    mark.border_2().border_color(rgb(theme::now().accent))
                } else {
                    mark.border_1().border_color(rgb(theme::now().selected))
                }
            };
            // The current one is laid last, over another at the same word.
            let others = page.frames.iter().enumerate();
            let others = others.filter(|&(ix, _)| current != Some(ix));
            let last = current.and_then(|ix| page.frames.get(ix).map(|frame| (ix, frame)));
            let marks = others.chain(last).map(|(ix, frame)| mark(ix, frame.rect));
            let sheet = div()
                .relative()
                .flex_shrink_0()
                .w(px(sheet_size.0))
                .h(px(sheet_size.1))
                .child(img(page.image.clone()).size_full())
                .children(marks);
            return Some(body.child(content.flex().items_center().justify_center().child(sheet)));
        }
        // Also while a PDF is still searched for its matches.
        let drawing = stage::is_pdf(&shown.path).then(|| DRAWING.to_string());
        let said = shown.refused.clone().or(drawing).map(|line| {
            div()
                .flex()
                .justify_center()
                .text_color(rgb(theme::now().dim))
                .child(line)
        });
        Some(body.child(content.flex().flex_col().justify_center().children(said)))
    }

    /// The lines around the match, with the look of the text preview.
    fn inside_text(&self, piece: &Rc<Piece>, cx: &mut Context<Self>) -> gpui::Div {
        let lines = piece.clone();
        let list = uniform_list(
            "inside-lines",
            piece.lines.len(),
            cx.processor(move |_: &mut Self, range: Range<usize>, _, _| {
                let tint = |background: u32, text: u32| HighlightStyle {
                    background_color: Some(rgb(background).into()),
                    color: Some(rgb(text).into()),
                    ..Default::default()
                };
                let theme = theme::now();
                lines.lines[range]
                    .iter()
                    .map(|line| {
                        let marks = line.marks.iter().enumerate().map(|(ix, mark)| {
                            let style = if line.current == Some(ix) {
                                tint(theme.accent, theme.on_accent)
                            } else {
                                tint(theme.selected, theme.text)
                            };
                            (mark.clone(), style)
                        });
                        div()
                            .h(px(22.))
                            .px(px(SIDE))
                            .whitespace_nowrap()
                            .child(StyledText::new(line.text.clone()).with_highlights(marks))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.inside_scroll)
        .size_full();
        div()
            .size_full()
            .font_family(self.mono.clone())
            .text_size(px(14.))
            .child(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_lies_outside_its_word_and_touches_no_letter() {
        // A word from 100 to 150 and from 40 to 60 on the sheet.
        let rect = [0.25, 0.25, 0.375, 0.375];
        for border in [1.0, 2.0] {
            let [left, top, width, height] = frame_place(rect, (400.0, 200.0), border);
            // The inner edge is 2 px away on each side.
            assert_eq!(left + border, 98.0);
            assert_eq!(top + border, 48.0);
            assert_eq!(left + width - border, 152.0);
            assert_eq!(top + height - border, 77.0);
        }
    }
}
