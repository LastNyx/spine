//! The Sizes view on screen: the line above, the map and what keeps its count.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    ClickEvent, Context, FocusHandle, FontWeight, MouseButton, MouseDownEvent, ObjectFit, Stateful,
    Window, canvas, div, img, prelude::*, px, rgb, transparent_black,
};
use image::Frame;

use super::files::button;
use super::{Motion, ROW_LEFT, ROW_RIGHT, Shell, Shown, TAB_TEXT};
use crate::listing::{self, Key, Row};
use crate::mosaic::{self, Content, Previews, Rect, Touched, Wanted};
use crate::sizes::{self, Count, Map, Tile, Toward, What};
use crate::stage::{self, Quality};
use crate::{preview, theme};

/// How often the map takes what has been counted.
const TICK: Duration = Duration::from_millis(250);
/// The least between a count and the next after a change.
const AGAIN: Duration = Duration::from_secs(2);

/// What the map on screen was laid out from.
struct Laid {
    rows: Arc<Vec<Row>>,
    width: f32,
    height: f32,
    tick: u64,
    map: Arc<Map>,
}

#[derive(Default)]
pub(super) struct Sizes {
    count: Option<Count>,
    /// The count that replaces it after a change; the old one is shown until
    /// this one is done.
    next: Option<Count>,
    stale: bool,
    counted: Option<Instant>,
    /// Goes up when the map is to take what is newly counted.
    tick: u64,
    polling: bool,
    /// Where the map is in the window: x, y, width and height.
    area: [f32; 4],
    /// The visit in which a button of the line above took the keyboard.
    held: Option<u64>,
    laid: Option<Laid>,
    pictures: Previews<Shown>,
    /// What is on its way to the Trash from the map, and its bytes.
    trashing: HashMap<PathBuf, u64>,
}

impl Sizes {
    fn drop_count(&mut self) {
        self.count = None;
        self.next = None;
        self.laid = None;
        self.stale = false;
        self.counted = None;
    }
}

/// Reads one picture of the map, from the cache rows use. Off the UI thread.
fn load(job: &Wanted, cache: &Path) -> Content<Shown> {
    let path = &job.path;
    let pixels = if stage::is_video(path) {
        // No program is run, and nothing read, for one far away.
        if mosaic::is_remote(path) {
            return Content::Number;
        }
        preview::thumb(path, job.size, cache)
    } else {
        preview::load(path, job.size, Quality::Small, cache).map(|(_, pixels)| pixels)
    };
    match pixels {
        Ok(pixels) => Content::Picture((
            Arc::new(gpui::RenderImage::new(vec![Frame::new(pixels)])),
            false,
        )),
        Err(error) => {
            log::warn!("{}: {error}", path.display());
            Content::Number
        }
    }
}

fn shown_name(name: &OsStr) -> String {
    name.to_string_lossy().replace(char::is_control, " ")
}

/// The home folder: shown as Home, and where a dot folder is no cache to list.
pub(super) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

impl Shell {
    /// Whether the files are a map: search results, the Trash and a clash have
    /// no Sizes.
    pub(super) fn mapped(&self) -> bool {
        self.tabs.active().sizes()
            && !self.showing_results()
            && !self.in_trash()
            && !self.choosing()
    }

    /// "Sizes" and Ctrl+3.
    pub(super) fn show_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.showing_results() || self.in_trash() || self.choosing() {
            return;
        }
        self.end_rename(window, cx);
        self.save_scroll();
        self.tabs.set_sizes(true);
        self.forget_scroll();
        cx.notify();
    }

    /// Back to rows or tiles.
    pub(super) fn leave_sizes(&mut self) {
        if self.tabs.active().sizes() {
            self.tabs.set_sizes(false);
            self.forget_scroll();
        }
    }

    /// The list is put anew where the tab says it is.
    fn forget_scroll(&mut self) {
        self.handle_of = None;
        self.shown = None;
    }

    /// F5: everything is counted anew.
    pub(super) fn count_anew(&mut self) {
        self.sizes.drop_count();
    }

    /// After changes on disk.
    pub(super) fn sizes_touched(&mut self, touched: &Touched) {
        let counts = [&self.sizes.count, &self.sizes.next];
        if counts.into_iter().flatten().any(|c| c.touched(touched)) {
            self.sizes.stale = true;
        }
    }

    pub(super) fn counting_sizes(&self) -> bool {
        self.sizes.count.is_some()
    }

    /// Before a frame: starts, replaces or cancels the count.
    pub(super) fn sync_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mapped = self.mapped();
        let folder = self.tabs.active().path();
        let count = self.sizes.count.as_ref();
        // Left, or changed while nobody looks: it is cancelled and forgotten.
        if count.is_some_and(|count| !count.covers(folder)) || (!mapped && self.sizes.stale) {
            self.sizes.drop_count();
        }
        if !mapped {
            self.sizes.laid = None;
            for (image, _) in self.sizes.pictures.want(Vec::new()).1 {
                cx.drop_image(image, Some(window));
            }
            return;
        }
        if self.sizes.count.is_none() {
            // Made-up rows have no files behind them.
            if self.generated.is_some() {
                return;
            }
            self.sizes.count = Some(Count::start(folder.to_path_buf(), home()));
            self.sizes.tick += 1;
        }
        let sizes = &mut self.sizes;
        if sizes.next.as_ref().is_some_and(Count::done) {
            sizes.count = sizes.next.take();
            sizes.counted = None;
            sizes.tick += 1;
        }
        let Some(count) = &sizes.count else {
            return;
        };
        let done = count.done();
        if done && sizes.counted.is_none() {
            sizes.counted = Some(Instant::now());
            sizes.tick += 1;
        }
        if sizes.stale
            && sizes.next.is_none()
            && sizes.counted.is_some_and(|at| at.elapsed() >= AGAIN)
        {
            sizes.next = Some(Count::start(count.root().to_path_buf(), home()));
            sizes.stale = false;
        }
        if (!done || sizes.stale || sizes.next.is_some()) && !sizes.polling {
            sizes.polling = true;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    let going = this.update(cx, |this, cx| {
                        let sizes = &mut this.sizes;
                        let counting = sizes.count.as_ref().is_some_and(|c| !c.done());
                        // One more for the frame that sees it done.
                        let going = counting || sizes.stale || sizes.next.is_some();
                        if counting {
                            sizes.tick += 1;
                        }
                        sizes.polling = going;
                        cx.notify();
                        going
                    });
                    if !matches!(going, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    /// The map of the folder on show for the room it has, laid out anew only
    /// when something of it has changed.
    fn lay_map(&mut self, rows: &Arc<Vec<Row>>) -> Arc<Map> {
        let [_, _, width, height] = self.sizes.area;
        let tick = self.sizes.tick;
        if let Some(laid) = &self.sizes.laid
            && Arc::ptr_eq(&laid.rows, rows)
            && (laid.width, laid.height, laid.tick) == (width, height, tick)
        {
            return laid.map.clone();
        }
        let names: Vec<&OsStr> = rows.iter().map(Row::file_name).collect();
        let folder = self.tabs.active().path();
        let map = self.sizes.count.as_ref();
        let map = Arc::new(map.map_or_else(Map::default, |count| {
            count.map(folder, &names, width, height)
        }));
        self.sizes.laid = Some(Laid {
            rows: rows.clone(),
            width,
            height,
            tick,
            map: map.clone(),
        });
        map
    }

    /// The folders below the one on show that a build makes again, once they
    /// are counted.
    pub(super) fn rebuilt_here(&self) -> Vec<sizes::Rebuilt> {
        if !self.mapped() {
            return Vec::new();
        }
        let count = self.sizes.count.as_ref().filter(|count| count.done());
        count.map_or_else(Vec::new, |count| count.rebuilds(self.tabs.active().path()))
    }

    /// The line above the map, where the column names are otherwise.
    pub(super) fn sizes_line(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let rows = self.tabs.active().rows();
        let rows = rows.and_then(|rows| rows.as_ref().ok().map(|rows| rows.shown.clone()));
        // Before the room is known, nothing is left out yet.
        let measured = self.sizes.area[2] > 0.0;
        let hidden = rows
            .filter(|_| measured)
            .map_or(0, |rows| self.lay_map(&rows).hidden);
        let folder = self.tabs.active().path();
        let sum = self.sizes.count.as_ref().and_then(|c| c.sum(folder));
        let count = self.sizes.count.as_ref();
        let away = count.map_or_else(Vec::new, |c| c.away(folder));
        let rebuilt: u64 = self.rebuilt_here().iter().map(|item| item.bytes).sum();
        let again = button(
            "rebuilt",
            format!("{} can be rebuilt…", listing::format_size(rebuilt)),
            false,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            // Where a click leaves the keyboard, also when pressed by a key.
            window.focus(&this.focus, cx);
            this.open_rebuilt(window, cx);
        }));
        let again = self.line_button(again, 0, cx);
        let duplicates = button("duplicates-here", "Find duplicates…", false).on_click(
            cx.listener(|this, _: &ClickEvent, window, cx| {
                window.focus(&this.focus, cx);
                let folder = this.tabs.active().path().to_path_buf();
                this.open_duplicates(folder, window, cx);
            }),
        );
        let duplicates = self.line_button(duplicates, 1, cx);
        div()
            .flex_shrink_0()
            .pl(px(ROW_LEFT))
            .pr(px(ROW_RIGHT))
            .pb(px(8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(18.))
            .text_size(px(TAB_TEXT))
            .text_color(rgb(theme::now().dim))
            .child(sizes::line(sum, hidden, &away))
            .when(rebuilt > 0, |d| d.child(again))
            .child(duplicates)
    }

    /// Makes `button` of the line above a stop of Tab.
    fn line_button(
        &self,
        button: Stateful<gpui::Div>,
        ix: usize,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        // The border takes its room from the padding: the line does not move.
        button
            .px(px(8.))
            .py(px(2.))
            .border_2()
            .border_color(transparent_black())
            .track_focus(&self.sizes_focus[ix])
            .focus_visible(|style| style.border_color(rgb(theme::now().text)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    // The button is not to keep the keyboard.
                    window.prevent_default();
                    window.focus(&this.focus, cx);
                }),
            )
    }

    /// The tiles. Those of the folder itself are its rows.
    pub(super) fn size_map(
        &mut self,
        rows: Arc<Vec<Row>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // The sizes of the rows themselves are not on show.
        self.tabs.want(0..0);
        let map = self.lay_map(&rows);
        self.map_pictures(&map, window, cx);
        let visit = self.tabs.active().visit();
        let shell = cx.entity();
        // Tells how much room there is, for the next frame.
        let measure = canvas(
            move |bounds, window, cx| {
                let area = [
                    f32::from(bounds.origin.x),
                    f32::from(bounds.origin.y),
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                ];
                if shell.read(cx).sizes.area != area {
                    let shell = shell.clone();
                    window.on_next_frame(move |_, cx| {
                        shell.update(cx, |this, cx| {
                            this.sizes.area = area;
                            cx.notify();
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let mut all = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(measure);
        let mut tiles = map.tiles.iter().peekable();
        while let Some(tile) = tiles.next() {
            let mut element = self.map_tile(tile, (0.0, 0.0), window);
            // What is inside a folder is drawn on it, and is part of it to the
            // pointer.
            while let Some(inner) = tiles.next_if(|inner| inner.depth > 0) {
                let picked = tile.row.is_some() && self.tabs.active().is_picked(&tile.name);
                // Inside its border.
                let border = if picked { 3.0 } else { 1.0 };
                let origin = (tile.rect.x + border, tile.rect.y + border);
                element = element.child(self.map_tile(inner, origin, window));
            }
            let row = tile.row.and_then(|ix| rows.get(ix));
            all = all.child(match row {
                Some(row) => self.act_as_file(element.id(row.id as usize), row, visit, cx),
                None => element.id("smaller").on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.list_by_size(window, cx);
                    }),
                ),
            });
        }
        div()
            .size_full()
            .pl(px(ROW_LEFT))
            .pr(px(ROW_RIGHT))
            .pb(px(14.))
            .child(all)
            .into_any_element()
    }

    /// "+N smaller": the list, largest first.
    fn list_by_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_shape(crate::grid::Shape::List, cx);
        let order = self.tabs.order();
        if order.key != Key::Size || !order.reverse {
            self.change(window, cx, |tabs| {
                tabs.sort_by(Key::Size);
                if !tabs.order().reverse {
                    tabs.sort_by(Key::Size);
                }
            });
        }
    }

    /// One tile, without what is in it; `origin` is where its parent element
    /// starts.
    fn map_tile(&self, tile: &Tile, origin: (f32, f32), window: &Window) -> gpui::Div {
        let theme = theme::now();
        let Rect { x, y, w, h } = tile.rect;
        let tab = self.tabs.active();
        let own = tile.depth == 0 && tile.row.is_some();
        let picked = own && tab.is_picked(&tile.name);
        // Each level another tone than the one around it.
        let tone = match tile.what {
            What::Folder if tile.depth % 2 == 0 => theme.raised,
            What::Folder => theme.frame,
            What::File | What::More(_) => theme.tile,
        };
        let picture = tile
            .picture
            .as_ref()
            .and_then(|path| match self.sizes.pictures.get(path) {
                Some(Content::Picture((image, _))) => Some(image.clone()),
                _ => None,
            });
        let element = div()
            .absolute()
            .left(px(x - origin.0))
            .top(px(y - origin.1))
            .w(px(w))
            .h(px(h))
            .overflow_hidden()
            .bg(rgb(if picked { theme.selected } else { tone }))
            .border_1()
            .border_color(rgb(theme.background))
            .when(picked, |d| d.border_3().border_color(rgb(theme.accent)))
            .when(tile.depth == 0 && !picked, |d| {
                d.hover(|d| d.border_color(rgb(theme.dim)))
            })
            .children(picture.clone().map(|image| {
                img(image)
                    .absolute()
                    .size_full()
                    .object_fit(ObjectFit::Cover)
            }));
        let field = own.then(|| self.rename_field(&tile.name)).flatten();
        if field.is_none() && (w < 40.0 || h < 22.0) {
            return element;
        }
        let dim = rgb(theme.dim);
        let label = div()
            .absolute()
            .top_0()
            .left_0()
            .max_w_full()
            .px(px(if tile.depth == 0 { 9. } else { 6. }))
            .py(px(if tile.depth == 0 { 5. } else { 3. }))
            .overflow_hidden()
            .whitespace_nowrap()
            .when(tile.depth > 0, |d| d.text_size(px(TAB_TEXT)))
            .when(picture.is_some(), |d| d.bg(rgb(theme.background)));
        if let Some(field) = field {
            return element.child(label.w_full().child(field));
        }
        let size = listing::format_size(tile.bytes);
        let name = match tile.what {
            What::More(count) if w < 100.0 => format!("+{count}"),
            What::More(count) => format!("+{count} smaller"),
            _ => shown_name(&tile.name),
        };
        let huge = tile.depth == 0 && !tile.filled && w > 190.0 && h > 120.0;
        if huge {
            let wide = (w - 24.0) / name.chars().count().max(1) as f32 / 0.56;
            return element.child(
                label
                    .w_full()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .font_weight(FontWeight::EXTRA_BOLD)
                            .text_size(px(wide.clamp(18.0, 64.0)))
                            .child(name),
                    )
                    .child(div().text_size(px(16.)).text_color(dim).child(size)),
            );
        }
        // Whether the size has room behind the name.
        let measure = |text: &str| {
            super::line_width(
                window,
                &gpui::font("Spine Text").bold(),
                TAB_TEXT + 1.0,
                text,
            )
        };
        let fits = !matches!(tile.what, What::More(_) if w < 100.0)
            && measure(&name) + measure(&size) + 26.0 < w;
        element.child(
            label
                .flex()
                .gap(px(6.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::BOLD)
                        .child(name),
                )
                .when(fits, |d| {
                    d.child(div().flex_shrink_0().text_color(dim).child(size))
                }),
        )
    }

    /// Asks for the pictures behind the names and gives back the others.
    fn map_pictures(&mut self, map: &Map, window: &mut Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let wanted = map
            .tiles
            .iter()
            .filter_map(|tile| {
                Some(Wanted {
                    path: tile.picture.clone()?,
                    len: tile.bytes,
                    size: (device(tile.rect.w), device(tile.rect.h)),
                    picture: true,
                })
            })
            .collect();
        let (jobs, free) = self.sizes.pictures.want(wanted);
        for (image, _) in free {
            cx.drop_image(image, Some(window));
        }
        for job in jobs {
            let (asked, cache) = (job.clone(), self.cache_home.clone());
            let read = cx.background_spawn(async move { load(&asked, &cache) });
            cx.spawn_in(window, async move |this, cx| {
                let content = read.await;
                this.update_in(cx, |this, window, cx| {
                    if let Some((image, _)) = this.sizes.pictures.finish(&job, content) {
                        cx.drop_image(image, Some(window));
                    }
                    cx.notify();
                })
            })
            .detach();
        }
    }

    /// Has the pictures of touched paths read again.
    pub(super) fn forget_map_pictures(
        &mut self,
        touched: &Touched,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for (image, _) in self.sizes.pictures.forget(touched) {
            cx.drop_image(image, Some(window));
        }
    }

    /// An arrow, Home or End in the map.
    pub(super) fn travel_in_sizes(&mut self, motion: Motion, extend: bool, cx: &mut Context<Self>) {
        let Some(map) = self.sizes.laid.as_ref().map(|laid| laid.map.clone()) else {
            return;
        };
        let mut own = map.tiles.iter().filter(|tile| tile.depth == 0);
        let cursor = self.tabs.active().cursor();
        let drawn = cursor.filter(|&ix| own.clone().any(|tile| tile.row == Some(ix)));
        let toward = match motion {
            Motion::Left => Some(Toward::Left),
            Motion::Right => Some(Toward::Right),
            Motion::Up => Some(Toward::Up),
            Motion::Down => Some(Toward::Down),
            Motion::Home | Motion::End | Motion::PageUp | Motion::PageDown => None,
        };
        let ix = match (motion, toward, drawn) {
            (Motion::End, ..) => own.filter_map(|tile| tile.row).next_back(),
            (_, Some(toward), Some(from)) => sizes::next(&map.tiles, from, toward),
            // Home, and the first arrow: the largest.
            _ => own.find_map(|tile| tile.row),
        };
        let Some(ix) = ix else {
            return;
        };
        if !extend {
            self.tabs.select(ix);
        } else if !self.tabs.active().is_picked_at(ix) {
            self.tabs.toggle(ix);
        }
        self.stepped(cx);
        cx.notify();
    }

    /// Whether the thing called `name` has a tile of its own, where its
    /// rename field can be.
    pub(super) fn has_tile(&self, name: &OsStr) -> bool {
        self.sizes.laid.as_ref().is_some_and(|laid| {
            let mut tiles = laid.map.tiles.iter();
            tiles.any(|tile| tile.depth == 0 && tile.name == name)
        })
    }

    /// Where the tile of row `ix` is in the window, for its menu.
    pub(super) fn map_point(&self, ix: usize) -> (f32, f32) {
        let [x, y, ..] = self.sizes.area;
        let tile = self.sizes.laid.as_ref().and_then(|laid| {
            let mut tiles = laid.map.tiles.iter();
            tiles.find(|tile| tile.depth == 0 && tile.row == Some(ix))
        });
        tile.map_or((x, y), |tile| {
            (x + tile.rect.x + 9.0, y + tile.rect.y + HEAD_POINT)
        })
    }

    /// Before a move to the Trash from the map: what it will free.
    pub(super) fn note_trashing(&mut self, paths: &[PathBuf]) {
        if !self.mapped() {
            return;
        }
        let Some(count) = &self.sizes.count else {
            return;
        };
        self.sizes.trashing.extend(count.bytes_of(paths));
    }

    /// After a step: says what emptying the Trash will free.
    pub(super) fn say_freed(&mut self, gone: &[PathBuf], cx: &mut Context<Self>) {
        let freed: Vec<u64> = gone
            .iter()
            .filter_map(|path| self.sizes.trashing.remove(path))
            .collect();
        if freed.is_empty() {
            return;
        }
        let what = match freed.len() {
            1 => "Moved to the Trash".to_string(),
            count => format!("{} moved to the Trash", super::item_count(count)),
        };
        self.say(&format!("{what}. {}", sizes::freed(freed.iter().sum())), cx);
    }
}

/// Below the top of a tile, where its menu opens.
const HEAD_POINT: f32 = 22.0;

/// What tells whether the buttons of the line above the map are stops.
#[derive(Clone, Copy)]
struct Above {
    mapped: bool,
    searching: bool,
    /// The line is not there, or a panel or a question has the keys.
    covered: bool,
    /// "… can be rebuilt…" is on the line.
    rebuilt: bool,
}

/// Tab's stops: the buttons of the line above the map, then those of the stage.
fn stops<T: Clone>(above: Above, buttons: &[T; 2], stage: Vec<T>) -> Vec<T> {
    let line = above.mapped && !above.searching && !above.covered;
    let [rebuilt, duplicates] = buttons;
    let rebuilt = (line && above.rebuilt).then_some(rebuilt);
    let buttons = rebuilt.into_iter().chain(line.then_some(duplicates));
    buttons.cloned().chain(stage).collect()
}

impl Shell {
    /// The stops of the line above the map, before those of the stage.
    pub(super) fn with_line_stops(&self, stage: Vec<FocusHandle>) -> Vec<FocusHandle> {
        let rows = self.tabs.active().rows();
        let listed = rows.is_some_and(|rows| rows.as_ref().is_ok_and(|rows| !rows.is_empty()));
        let above = Above {
            mapped: self.mapped(),
            searching: self.searching,
            covered: !listed
                || self.wide.on()
                || self.settings_open()
                || self.packing()
                || self.rebuilding()
                || self.duplicating()
                || self.renaming()
                || self.files.rename.is_some()
                || self.asking_to_close(),
            rebuilt: !self.rebuilt_here().is_empty(),
        };
        stops(above, &self.sizes_focus, stage)
    }

    /// Whether one of the buttons above the map has the keyboard.
    pub(super) fn line_button_focused(&self, window: &Window) -> bool {
        self.sizes_focus.iter().any(|stop| stop.is_focused(window))
    }

    /// Returns the keyboard to the map once the button that has it is gone, or
    /// another folder or tab is on show.
    pub(super) fn sync_line_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = self.sizes_focus.iter().find(|stop| stop.is_focused(window));
        let Some(on) = on.cloned() else {
            self.sizes.held = None;
            return;
        };
        let visit = self.tabs.active().visit();
        let held = *self.sizes.held.get_or_insert(visit);
        if held != visit || !self.with_line_stops(Vec::new()).contains(&on) {
            window.focus(&self.focus, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUTTONS: [&str; 2] = ["rebuilt", "duplicates"];
    const SHOWN: Above = Above {
        mapped: true,
        searching: false,
        covered: false,
        rebuilt: true,
    };

    #[test]
    fn sizes_tab_goes_to_both_buttons_in_order() {
        assert_eq!(stops(SHOWN, &BUTTONS, Vec::new()), BUTTONS);
        let none = Above {
            rebuilt: false,
            ..SHOWN
        };
        assert_eq!(stops(none, &BUTTONS, Vec::new()), ["duplicates"]);
    }

    #[test]
    fn sizes_tab_reaches_the_stage_after_the_buttons() {
        let all = stops(SHOWN, &BUTTONS, vec!["extract"]);
        assert_eq!(all, ["rebuilt", "duplicates", "extract"]);
        // From the map round and back to it, both ways.
        for back in [false, true] {
            let mut on = None;
            let mut seen = Vec::new();
            while let Some(next) = crate::search::next_button(on, all.len(), back) {
                seen.push(all[next]);
                on = Some(next);
            }
            if back {
                seen.reverse();
            }
            assert_eq!(seen, all);
        }
    }

    #[test]
    fn sizes_tab_has_no_button_of_a_line_that_is_not_on_show() {
        for above in [
            Above {
                mapped: false,
                ..SHOWN
            },
            Above {
                searching: true,
                ..SHOWN
            },
            Above {
                covered: true,
                ..SHOWN
            },
        ] {
            assert_eq!(stops(above, &BUTTONS, vec!["extract"]), ["extract"]);
        }
    }
}
