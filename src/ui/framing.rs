//! The frame on screen: the pointer over the list, its scrolling and the
//! drawing of the frame and its label.

use std::cell::Cell;
use std::ffi::OsStr;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    BorderStyle, Bounds, Context, DispatchPhase, FontWeight, HitboxBehavior, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Rgba, Window, canvas, div, fill,
    font, outline, point, prelude::*, px, rgb, size,
};

use super::{ROW_TEXT, Shell, TAB_TEXT, line_width};
use crate::frame_select::{self, Geometry, Rect, Select};
use crate::tabs::ROW_HEIGHT;
use crate::{mosaic, theme};

/// Beside the words of the label.
const LABEL_SIDE: f32 = 9.0;
const LABEL_HEIGHT: f32 = 24.0;

/// What the window keeps of the frame.
#[derive(Default)]
pub(super) struct Framing {
    pub(super) select: Select,
    /// The list's area, as last laid out.
    area: Rc<Cell<Bounds<Pixels>>>,
    /// When the list was last scrolled by the frame.
    ticked: Option<Instant>,
    /// Another frame of the screen is wanted, to go on scrolling.
    scrolling: bool,
    /// The frame and its label, from the area's corner.
    drawn: Option<Rect>,
    label: Option<(String, (f32, f32))>,
}

fn pair(at: Point<Pixels>) -> (f32, f32) {
    (f32::from(at.x), f32::from(at.y))
}

impl Shell {
    /// How far down the list is.
    fn scrolled(&self) -> f32 {
        -f32::from(self.scroll.0.borrow().base_handle.offset().y)
    }

    fn geometry(&self) -> Geometry {
        if self.gridded() {
            Geometry::Grid(self.grid.layout)
        } else {
            Geometry::List
        }
    }

    /// A left press over the list, before the row or tile under it has seen it.
    fn frame_press(
        &mut self,
        at: Point<Pixels>,
        keep: bool,
        area: Bounds<Pixels>,
        window: &Window,
    ) {
        self.framing.select = Select::Idle;
        let tab = self.tabs.active();
        let Some(Ok(rows)) = tab.rows() else {
            return;
        };
        let start = pair(at - area.origin);
        let start = (start.0, start.1 + self.scrolled());
        let geometry = self.geometry();
        let name_end = match geometry {
            Geometry::List => rows
                .get((start.1 / ROW_HEIGHT) as usize)
                .filter(|row| self.rename_field(row.file_name()).is_none())
                .map(|row| {
                    let (name, face) = super::row_name(row, window);
                    super::NAME_LEFT + line_width(window, &face, ROW_TEXT, &name)
                }),
            Geometry::Grid(_) => None,
        };
        if geometry.on_ground(start, rows.len(), name_end) {
            self.framing.select.press(pair(at), start, keep, &self.tabs);
        }
    }

    /// True if the move is the frame's, and not to start a drag of files.
    fn frame_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(self.framing.select, Select::Idle) {
            return false;
        }
        // The button was let go where it was not heard.
        if event.pressed_button != Some(MouseButton::Left) {
            if self.framing.select.release() {
                cx.notify();
            }
            return false;
        }
        if self
            .framing
            .select
            .moved(pair(event.position), &mut self.tabs)
        {
            self.end_rename(window, cx);
            self.close_settings(cx);
        }
        if self.framing.select.dragging() {
            cx.notify();
        }
        true
    }

    /// Escape, or the window was left.
    pub(super) fn cancel_frame(&mut self, cx: &mut Context<Self>) {
        if self.framing.select.dragging() {
            cx.notify();
        }
        self.framing.select.cancel(&mut self.tabs);
    }

    /// Before a frame of the screen: scrolls at the edges, selects what the
    /// frame touches and places it and its label.
    pub(super) fn sync_frame(&mut self, window: &mut Window) {
        (self.framing.drawn, self.framing.label) = (None, None);
        self.framing.scrolling = false;
        if !self.framing.select.dragging() {
            self.framing.ticked = None;
            return;
        }
        // The list has gone from under the frame.
        let rows = self.tabs.active().rows();
        let listed = matches!(rows, Some(Ok(rows)) if !rows.is_empty());
        if !listed
            || self.wide.on()
            || self.mapped()
            || self.showing_results()
            || self.in_trash()
            || self.choosing()
        {
            self.framing.select.cancel(&mut self.tabs);
            return;
        }
        let Some((pointer, _)) = self.framing.select.ends() else {
            return;
        };
        let area = self.framing.area.get();
        let (left, top) = pair(area.origin);
        let (width, height) = (f32::from(area.size.width), f32::from(area.size.height));
        let speed = frame_select::scroll_speed(pointer.1 - top, height);
        let now = Instant::now();
        let passed = self.framing.ticked.replace(now).map_or(0.0, |before| {
            now.duration_since(before).as_secs_f32().min(0.05)
        });
        if speed != 0.0 {
            let state = self.scroll.0.borrow();
            if let Some(sizes) = state.last_item_size {
                let end = f32::from(sizes.contents.height - sizes.item.height).max(0.0);
                let at = -f32::from(state.base_handle.offset().y);
                let to = (at + speed * passed).clamp(0.0, end);
                state.base_handle.set_offset(point(px(0.), px(-to)));
                self.framing.scrolling = if speed < 0.0 { to > 0.0 } else { to < end };
            }
            drop(state);
            // Used where it is: do not move it later.
            self.shown = self.handle_of;
        }
        let scrolled = self.scrolled();
        let inside = (
            (pointer.0 - left).clamp(0.0, width),
            (pointer.1 - top).clamp(0.0, height),
        );
        let geometry = self.geometry();
        self.framing
            .select
            .follow(&mut self.tabs, geometry, (inside.0, inside.1 + scrolled));
        let Some((_, start)) = self.framing.select.ends() else {
            return;
        };
        let start = (start.0, (start.1 - scrolled).clamp(0.0, height));
        self.framing.drawn = Some(Rect::between(start, inside));
        let tab = self.tabs.active();
        if tab.count() == 0 {
            return;
        }
        let tally = tab.tally();
        // Folders count into the size where the mosaic on show has them.
        let shown = match &self.mosaic {
            Some((base, Some(folder)))
                if tally.folders > 0 && folder.picked && base == tab.path() =>
            {
                Some(folder)
            }
            _ => None,
        };
        let picked = |name: &OsStr| tab.is_picked(name);
        let total = mosaic::selected_size(tally, shown, picked);
        let known = (total.bytes > 0 || !total.over).then_some(total.bytes);
        let text = frame_select::label(tab.count(), known);
        let face = font("Spine Text").bold();
        let wide = line_width(window, &face, TAB_TEXT, &text) + 2.0 * LABEL_SIDE;
        let at = frame_select::label_at(inside, (wide, LABEL_HEIGHT), (width, height));
        self.framing.label = Some((text, at));
    }

    /// `list` with the frame over it.
    pub(super) fn framed(
        &self,
        list: gpui::AnyElement,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = theme::now();
        let label = self.framing.label.clone().map(|(text, at)| {
            div()
                .absolute()
                .left(px(at.0))
                .top(px(at.1))
                .h(px(LABEL_HEIGHT))
                .px(px(LABEL_SIDE))
                .flex()
                .items_center()
                .whitespace_nowrap()
                .bg(rgb(theme.text))
                .text_color(rgb(theme.background))
                .text_size(px(TAB_TEXT))
                .font_weight(FontWeight::BOLD)
                .child(text)
        });
        div()
            .relative()
            .size_full()
            .child(list)
            // After the list, so that its rows hear a release first.
            .child(self.frame_layer(cx))
            .children(label)
            .into_any_element()
    }

    fn frame_layer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let shell = cx.entity();
        let area = self.framing.area.clone();
        let (drawn, scrolling) = (self.framing.drawn, self.framing.scrolling);
        canvas(
            move |bounds, window, _| {
                area.set(bounds);
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, _| {
                window.on_mouse_event({
                    let shell = shell.clone();
                    move |event: &MouseDownEvent, phase, window, cx| {
                        if phase != DispatchPhase::Capture {
                            return;
                        }
                        // Other buttons do nothing while a frame is drawn.
                        if shell.read(cx).framing.select.dragging() {
                            cx.stop_propagation();
                        } else if event.button == MouseButton::Left && hitbox.is_hovered(window) {
                            let keys = event.modifiers;
                            let keep = keys.control || keys.shift;
                            shell.update(cx, |this, _| {
                                this.frame_press(event.position, keep, bounds, window)
                            });
                        }
                    }
                });
                window.on_mouse_event({
                    let shell = shell.clone();
                    move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture
                            && shell.update(cx, |this, cx| this.frame_move(event, window, cx))
                        {
                            cx.stop_propagation();
                        }
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                        return;
                    }
                    // After a frame the release is no click on a row.
                    if shell.update(cx, |this, cx| {
                        // The last move may not have had its frame yet.
                        this.sync_frame(window);
                        let ended = this.framing.select.release();
                        if ended {
                            cx.notify();
                        }
                        ended
                    }) {
                        cx.stop_propagation();
                    }
                });
                if let Some(frame) = drawn {
                    paint_frame(frame, bounds, window);
                }
                if scrolling {
                    window.request_animation_frame();
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

/// One pixel of the accent between two of the background, so that it is seen
/// on any picture, over a light tint.
fn paint_frame(frame: Rect, area: Bounds<Pixels>, window: &mut Window) {
    let theme = theme::now();
    let inset = |by: f32| {
        Bounds::new(
            area.origin + point(px(frame.left + by), px(frame.top + by)),
            size(
                px((frame.right - frame.left - 2.0 * by).max(0.0)),
                px((frame.bottom - frame.top - 2.0 * by).max(0.0)),
            ),
        )
    };
    let tint = Rgba {
        a: 0.12,
        ..rgb(theme.accent)
    };
    window.paint_quad(fill(inset(0.0), tint));
    for (by, colour) in [
        (0.0, theme.background),
        (1.0, theme.accent),
        (2.0, theme.background),
    ] {
        window.paint_quad(outline(inset(by), rgb(colour), BorderStyle::Solid));
    }
}
