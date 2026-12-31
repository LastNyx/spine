//! The grid: rows of tiles, their faces and the words that switch to it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    Context, DispatchPhase, FontWeight, HitboxBehavior, MouseButton, ObjectFit, RenderImage,
    ScrollEvent, ScrollStrategy, Window, canvas, div, font, img, prelude::*, px, relative, rgb,
    uniform_list,
};
use image::Frame;

use super::files::FAN;
use super::{
    COLUMN, MINI, Mini, Motion, PLACES, ROW_TEXT, Shell, Shown, TAB_TEXT, TILE_LINE, cut_fade,
    line_width,
};
use crate::grid::{self, Layout, Shape, Step};
use crate::listing::{self, Date, Key, Row, Stat};
use crate::mosaic::{self, Content, Previews, Rect, Wanted};
use crate::stage::{self, Quality, Wheel};
use crate::tabs::Pitch;
use crate::{archive, preview, shelf, theme, views};

/// The most things a folder's face shows.
const INSIDE: usize = 6;

/// What a tile's face is drawn from, when it is not text.
pub(super) enum Art {
    Picture(Shown),
    Folder(Inside),
}

/// What a folder's face shows of its content.
pub(super) struct Inside {
    /// `None` if there are too many to count.
    count: Option<usize>,
    /// Each thing's place, as fractions of the face, and its picture.
    things: Vec<(Rect, Option<Shown>)>,
}

/// The view switch and what the grid keeps.
#[derive(Default)]
pub(super) struct Grid {
    /// What the folder on show is shown as.
    pub(super) shape: Shape,
    /// The choices, and the size of the tiles.
    views: views::Views,
    /// Where they are kept; `None` while measuring.
    store: Option<views::Store>,
    /// The visit and folder `shape` was looked up for.
    folder: Option<(u64, PathBuf)>,
    /// How many picks there have been, to drop what was read before one.
    picks: u64,
    pub(super) layout: Layout,
    /// The selected tile is to be brought into view.
    pub(super) bring: bool,
    /// The faces of the tiles in sight.
    faces: Previews<Art>,
    /// Whether the folders among them were looked into with hidden files.
    hidden: bool,
    wheel: Wheel,
}

impl Grid {
    pub(super) fn new(store: Option<views::Store>, views: views::Views) -> Grid {
        Grid {
            store,
            views,
            ..Grid::default()
        }
    }
}

fn drop_art(art: Art, window: &mut Window, cx: &mut Context<Shell>) {
    match art {
        Art::Picture((image, _)) => cx.drop_image(image, Some(window)),
        Art::Folder(inside) => {
            for (image, _) in inside.things.into_iter().filter_map(|(_, picture)| picture) {
                cx.drop_image(image, Some(window));
            }
        }
    }
}

fn shown(pixels: image::RgbaImage) -> Shown {
    (Arc::new(RenderImage::new(vec![Frame::new(pixels)])), false)
}

/// Reads what one face shows. Off the UI thread.
fn load(job: &Wanted, hidden: bool, cache: &Path) -> Content<Art> {
    let path = &job.path;
    let picture = |pixels: Result<image::RgbaImage, String>| match pixels {
        Ok(pixels) => Content::Picture(Art::Picture(shown(pixels))),
        Err(error) => {
            log::warn!("{}: {error}", path.display());
            Content::Number
        }
    };
    if job.picture {
        if stage::is_document(path) || stage::is_video(path) {
            // No program is run, and nothing read, for one far away.
            if mosaic::is_remote(path) {
                return Content::Number;
            }
            return picture(preview::thumb(path, job.size, cache));
        }
        return picture(
            preview::load(path, job.size, Quality::Small, cache).map(|(_, pixels)| pixels),
        );
    }
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        let Some(peek) = mosaic::peek(path, hidden, INSIDE) else {
            return Content::Number;
        };
        let bytes: Vec<u64> = peek.things.iter().map(|thing| thing.1).collect();
        let half = (job.size.0 / 2).max(1);
        let size = (half, (job.size.1 / 2).max(1));
        let things = mosaic::squarify(&bytes, 1.0, 1.0)
            .into_iter()
            .zip(&peek.things)
            .map(|(place, (path, _))| {
                let picture = stage::is_picture(path)
                    .then(|| preview::load(path, size, Quality::Small, cache).ok())
                    .flatten()
                    .map(|(_, pixels)| shown(pixels));
                (place, picture)
            })
            .collect();
        return Content::Picture(Art::Folder(Inside {
            count: peek.count,
            things,
        }));
    }
    // The list reads no text, so none is read of a file far away.
    if mosaic::is_remote(path) {
        return Content::Number;
    }
    preview::read_text(path).map_or(Content::Number, |lines| Content::Text(lines.into()))
}

/// The small pictures the shelf shows, which no row asks for while the grid is
/// on show. Their length is not known without reading the disk.
fn shelf_wanted(items: &[shelf::Item], size: (u32, u32)) -> Vec<Wanted> {
    items
        .iter()
        .take(FAN)
        .filter_map(|item| {
            let name = item.path.file_name()?.to_os_string();
            Mini::has_miniature(&Row::new(0, name, item.is_dir)).then(|| Wanted {
                path: item.path.clone(),
                len: 0,
                size,
                picture: !item.is_dir,
            })
        })
        .collect()
}

/// Left and right, which move in the grid alone.
pub(super) fn sideways(key: &str, control: bool, alt: bool, shift: bool) -> Option<super::Command> {
    let motion = match (control, alt, key) {
        (false, false, "left") => Motion::Left,
        (false, false, "right") => Motion::Right,
        _ => return None,
    };
    Some(super::Command::Move(motion, shift))
}

/// The dim line below a name: what the files are sorted by.
fn value(key: Key, is_dir: bool, size: u64, count: Option<usize>, date: String) -> String {
    match key {
        Key::Modified => date,
        Key::Name if is_dir => count.map_or_else(String::new, super::item_count),
        _ if is_dir => String::new(),
        _ => listing::format_size(size),
    }
}

impl Shell {
    /// Whether the files are tiles: search results, the Trash and a clash
    /// stay as they are.
    pub(super) fn gridded(&self) -> bool {
        self.grid.shape == Shape::Grid
            && !self.tabs.active().sizes()
            && !self.showing_results()
            && !self.in_trash()
            && !self.choosing()
    }

    /// Whether the grid takes the stage's place too.
    pub(super) fn stage_hidden(&self) -> bool {
        let tab = self.tabs.active();
        let dropped = self.dropped.as_ref().is_some_and(|(visit, selected, _)| {
            *visit == tab.visit() && selected.as_deref() == tab.selected_name()
        });
        (self.gridded() || self.mapped())
            && !self.wide.on()
            && !self.settings_open()
            && !self.properties_open()
            && !self.packing()
            && !self.rebuilding()
            && !self.duplicating()
            && !self.renaming()
            && !dropped
    }

    /// Before a frame: lays the tiles out, and keeps the place and the
    /// selection when the view or the window has changed.
    pub(super) fn sync_grid(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.enter_folder(cx);
        let hidden = self
            .tabs
            .active()
            .rows()
            .is_some_and(|rows| rows.as_ref().is_ok_and(|rows| rows.show_hidden()));
        if self.grid.shape == Shape::List || hidden != self.grid.hidden {
            self.grid.hidden = hidden;
            for art in self.grid.faces.want(Vec::new()).1 {
                drop_art(art, window, cx);
            }
        }
        if self.gridded() || self.mapped() {
            self.shelf_pictures(window, cx);
        }
        // While the list is not on screen, it stays as it was.
        if self.wide.on() || self.showing_results() || self.in_trash() || self.choosing() {
            return;
        }
        let pitch = if self.gridded() {
            let width = if self.stage_hidden() {
                f32::from(window.viewport_size().width) - PLACES
            } else {
                COLUMN
            };
            self.grid.layout = Layout::of(width, self.grid.views.size());
            Pitch {
                columns: self.grid.layout.columns,
                height: self.grid.layout.pitch(),
            }
        } else {
            Pitch::default()
        };
        if self.tabs.pitch() != pitch || self.tabs.stale() {
            self.save_scroll();
            self.tabs.set_pitch(pitch);
            // A fresh handle, put where the tab now says it is.
            self.handle_of = None;
            self.shown = None;
            self.grid.bring = true;
        }
    }

    /// Asks for the shelf's small pictures, as the rows of the list do.
    fn shelf_pictures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Made-up rows have no files behind them.
        if self.generated.is_some() {
            return;
        }
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let size = (device(MINI.0), device(MINI.1));
        let held = self.files.shelf.held();
        let wanted = held.map_or_else(Vec::new, |held| shelf_wanted(&held.items, size));
        self.want_miniatures(wanted, window, cx);
    }

    /// After the scroll position is restored.
    pub(super) fn bring_selection(&mut self) {
        if !std::mem::take(&mut self.grid.bring) {
            return;
        }
        let tab = self.tabs.active();
        if let Some(ix) = tab.cursor().or(tab.selected()) {
            self.scroll
                .scroll_to_item(self.line_of(ix), ScrollStrategy::Nearest);
        }
    }

    /// The row of the list, or of tiles, that file `ix` is in.
    pub(super) fn line_of(&self, ix: usize) -> usize {
        ix / self.tabs.pitch().columns
    }

    /// When another folder is on show: its view as far as it is known, then
    /// the file again, for what another window has picked since.
    fn enter_folder(&mut self, cx: &mut Context<Self>) {
        let tab = self.tabs.active();
        let there = self.grid.folder.as_ref();
        if there.is_some_and(|(visit, path)| *visit == tab.visit() && path == tab.path()) {
            return;
        }
        self.grid.folder = Some((tab.visit(), tab.path().to_path_buf()));
        self.grid.shape = self.grid.views.shape_of(tab.path());
        self.sync_views(cx);
    }

    /// Writes what has been picked and reads the file, off the UI thread.
    fn sync_views(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.grid.store.clone() else {
            return;
        };
        let picks = self.grid.picks;
        let reader = store.clone();
        let synced = cx.background_spawn(async move { reader.sync() });
        cx.spawn(async move |this, cx| {
            let synced = synced.await;
            this.update(cx, |this, cx| match synced {
                // A later pick brings its own answer.
                Ok(views) if this.grid.picks == picks => {
                    this.grid.views = views;
                    this.grid.shape = this.grid.views.shape_of(this.tabs.active().path());
                    cx.notify();
                }
                Ok(_) => {}
                Err(error) => store.failed(&error),
            })
            .ok();
        })
        .detach();
    }

    /// Writes what is not yet written at once, for a window that is closing.
    pub(super) fn flush_views(&self) {
        if let Some(Err(error)) = self.grid.store.as_ref().map(views::Store::sync) {
            log::error!("views: {error}");
        }
    }

    fn pick(&mut self, change: views::Change, cx: &mut Context<Self>) {
        self.grid.views.apply(&change);
        self.grid.picks += 1;
        if let Some(store) = &self.grid.store {
            store.ask(change);
        }
        self.sync_views(cx);
        cx.notify();
    }

    /// "List" or "Grid", for the folder on show. Search results and the Trash
    /// are no folder to choose for.
    pub(super) fn set_shape(&mut self, shape: Shape, cx: &mut Context<Self>) {
        if self.showing_results() || self.in_trash() || self.choosing() {
            return;
        }
        self.leave_sizes();
        let folder = self.tabs.active().path().to_path_buf();
        self.grid.shape = shape;
        self.pick(views::Change::Shape(folder, shape), cx);
    }

    fn resize_tiles(&mut self, by: isize, cx: &mut Context<Self>) {
        let size = self.grid.views.size();
        let to = grid::resized(size, by);
        if to != size {
            self.pick(views::Change::Size(to), cx);
        }
    }

    /// A key that moves in the grid.
    pub(super) fn travel_in_grid(&mut self, motion: Motion, extend: bool, cx: &mut Context<Self>) {
        let height = self.scroll.0.borrow().base_handle.bounds().size.height;
        let height = self.wide.list_height(f32::from(height));
        let pitch = self.tabs.pitch();
        let tab = self.tabs.active();
        let count = tab
            .rows()
            .and_then(|rows| rows.as_ref().ok())
            .map_or(0, |rows| rows.len());
        let step = match motion {
            Motion::Left => Step::Left,
            Motion::Right => Step::Right,
            Motion::Up => Step::Up,
            Motion::Down => Step::Down,
            Motion::PageUp => Step::PageUp,
            Motion::PageDown => Step::PageDown,
            Motion::Home => Step::Home,
            Motion::End => Step::End,
        };
        let page = grid::page(height, pitch.height);
        let Some(ix) = grid::step(tab.cursor(), count, pitch.columns, page, step) else {
            return;
        };
        if extend {
            self.tabs.extend_to(ix);
        } else {
            self.tabs.select(ix);
        }
        self.stepped(cx);
        self.show_row(ix, cx);
    }

    /// "Smaller", "Larger", "List", "Grid" and "Sizes" at the right of the breadcrumbs.
    pub(super) fn view_switch(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.showing_results() || self.in_trash() || self.choosing() {
            return None;
        }
        let sizes = self.tabs.active().sizes();
        // Neither is on while the folder is a map.
        let shape = (!sizes).then_some(self.grid.shape);
        let word = |name: &'static str, on: bool| {
            div()
                .id(name)
                .when(on, |d| {
                    d.font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::now().text))
                })
                .hover(|d| d.text_color(rgb(theme::now().text)))
                .child(name)
        };
        let choose = |name, to: Shape, cx: &mut Context<Self>| {
            word(name, shape == Some(to)).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.set_shape(to, cx)),
            )
        };
        let resize = |name, by: isize, cx: &mut Context<Self>| {
            word(name, false).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.resize_tiles(by, cx)),
            )
        };
        let mut words = div().flex().flex_shrink_0().gap(px(14.));
        if shape == Some(Shape::Grid) {
            let size = self.grid.views.size();
            words = words
                .child(resize("Smaller", -1, cx).when(size == 0, |d| d.opacity(0.4)))
                .child(
                    resize("Larger", 1, cx)
                        .when(size == grid::SIZES.len() - 1, |d| d.opacity(0.4))
                        .mr(px(10.)),
                );
        }
        Some(
            words
                .child(choose("List", Shape::List, cx))
                .child(choose("Grid", Shape::Grid, cx))
                .child(word("Sizes", sizes).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.show_sizes(window, cx)),
                )),
        )
    }

    /// The rows of tiles. Only those in sight are built and read.
    pub(super) fn tile_list(
        &self,
        rows: Arc<Vec<Row>>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let visit = self.tabs.active().visit();
        let layout = self.grid.layout;
        let lines = grid::lines(rows.len(), layout.columns);
        let list =
            uniform_list(
                "tiles",
                lines,
                cx.processor(
                    move |this: &mut Self, range: std::ops::Range<usize>, window, cx| {
                        let items = grid::items(range.clone(), rows.len(), layout.columns);
                        this.tabs.want(items.clone());
                        // The list also asks for its first row alone, to measure
                        // it: that is not what is on screen.
                        if range != (0..1) || lines == 1 {
                            this.tile_faces(&rows[items], window, cx);
                        }
                        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok();
                        let now = now.and_then(|now| Date::local(now.as_secs() as i64));
                        range
                            .map(|line| {
                                let items = grid::items(line..line + 1, rows.len(), layout.columns);
                                div()
                                    .w_full()
                                    .h(px(layout.pitch()))
                                    .pl(px(grid::LEFT))
                                    .flex()
                                    .items_start()
                                    .gap(px(grid::GAP_X))
                                    .children(items.map(|ix| {
                                        this.tile_of(ix, &rows[ix], visit, now, window, cx)
                                    }))
                            })
                            .collect::<Vec<_>>()
                    },
                ),
            )
            .track_scroll(&self.scroll)
            .size_full();
        div()
            .relative()
            .size_full()
            .child(list)
            .child(ctrl_wheel(cx))
            .into_any_element()
    }

    /// Asks for the faces of the tiles in sight and gives back the others.
    fn tile_faces(&mut self, rows: &[Row], window: &mut Window, cx: &mut Context<Self>) {
        // Made-up rows have no files behind them.
        if self.generated.is_some() {
            return;
        }
        self.warm.open(self.tabs.active().visit());
        self.warm.see(
            rows.iter()
                .filter(|row| stage::is_picture(Path::new(row.file_name())))
                .map(|row| row.file_name().to_os_string())
                .collect(),
        );
        self.warm_up(cx);
        let folder = self.tabs.active().path();
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let size = (
            device(self.grid.layout.tile),
            device(self.grid.layout.face()),
        );
        let wanted = rows
            .iter()
            .filter(|row| row.stat == Stat::Done)
            .filter_map(|row| {
                let name = Path::new(row.file_name());
                let picture = !row.is_dir && stage::has_picture(name);
                if !row.is_dir && !picture && (stage::is_sound(name) || archive::is_archive(name)) {
                    return None;
                }
                Some(Wanted {
                    path: folder.join(row.file_name()),
                    // A folder has no size; its time tells when to look again.
                    len: if row.is_dir {
                        row.modified.unwrap_or(0) as u64
                    } else {
                        row.size
                    },
                    size,
                    picture,
                })
            })
            .collect();
        let (jobs, free) = self.grid.faces.want(wanted);
        for art in free {
            drop_art(art, window, cx);
        }
        for job in jobs {
            let (asked, cache, hidden) = (job.clone(), self.cache_home.clone(), self.grid.hidden);
            let read = cx.background_spawn(async move { load(&asked, hidden, &cache) });
            cx.spawn_in(window, async move |this, cx| {
                let content = read.await;
                this.update_in(cx, |this, window, cx| {
                    if let Some(art) = this.grid.faces.finish(&job, content) {
                        drop_art(art, window, cx);
                    }
                    cx.notify();
                })
            })
            .detach();
        }
    }

    /// Has the faces of touched paths read again.
    pub(super) fn forget_faces(
        &mut self,
        touched: &mosaic::Touched,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for art in self.grid.faces.forget(touched) {
            drop_art(art, window, cx);
        }
    }

    fn tile_of(
        &self,
        ix: usize,
        row: &Row,
        visit: u64,
        now: Option<Date>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let layout = self.grid.layout;
        let tab = self.tabs.active();
        let picked = tab.is_picked(row.file_name());
        let cursor = picked && tab.cursor() == Some(ix);
        let path = tab.path().join(row.file_name());
        let content = self.grid.faces.get(&path);
        let count = match content {
            Some(Content::Picture(Art::Folder(inside))) => inside.count,
            _ => None,
        };
        let (_, face_fade) = cut_fade(self.files.shelf.is_cut(&path), picked);
        let face = self.face(row, content, layout, window);
        let typeface = if row.is_dir {
            font("Spine Text").bold()
        } else {
            font("Spine Text")
        };
        let name = row.name.replace(char::is_control, " ");
        let name = listing::cut_middle(&name, layout.tile - 12.0, |text| {
            line_width(window, &typeface, ROW_TEXT, text)
        });
        let field = self.rename_field(row.file_name());
        let date = row
            .modified
            .and_then(Date::local)
            .zip(now)
            .map_or_else(String::new, |(then, now)| listing::format_date(then, now));
        let size = if row.stat == Stat::Done {
            value(self.tabs.order().key, row.is_dir, row.size, count, date)
        } else {
            String::new()
        };
        let group = gpui::SharedString::from(format!("tile-{}", row.id));
        let theme = theme::now();
        let element = div()
            .id(row.id as usize)
            .group(group.clone())
            .w(px(layout.tile))
            .h(px(layout.height()))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(
                face.opacity(face_fade).child(
                    div()
                        .absolute()
                        .inset_0()
                        .when(picked, |d| d.border_3().border_color(rgb(theme.accent)))
                        .when(!picked, |d| {
                            d.group_hover(group, |d| d.border_2().border_color(rgb(theme.dim)))
                        }),
                ),
            )
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .pt(px(grid::CAPTION_TOP))
                    .pb(px(grid::CAPTION_BOTTOM))
                    .px(px(6.))
                    .flex()
                    .flex_col()
                    .when(cursor, |d| {
                        d.bg(rgb(theme.accent)).text_color(rgb(theme.on_accent))
                    })
                    .when(picked && !cursor, |d| d.bg(rgb(theme.selected)))
                    .child(
                        div()
                            .w_full()
                            .h(px(grid::NAME_LINE))
                            .flex()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .when(row.is_dir, |d| d.font_weight(FontWeight::BOLD))
                            .map(|d| match field {
                                Some(field) => d.child(field),
                                None => d.child(name),
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(grid::VALUE_LINE))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(TAB_TEXT))
                            .when(!cursor, |d| d.text_color(rgb(theme.dim)))
                            .child(size),
                    ),
            );
        self.act_as_file(element, row, visit, cx)
    }

    /// The 4:3 top of a tile.
    fn face(
        &self,
        row: &Row,
        content: Option<&Content<Art>>,
        layout: Layout,
        window: &Window,
    ) -> gpui::Div {
        let theme = theme::now();
        let scale = window.scale_factor();
        let face = div()
            .relative()
            .w_full()
            .h(px(layout.face()))
            .flex_shrink_0()
            .overflow_hidden();
        let note = |text: String| {
            div()
                .absolute()
                .left(px(9.))
                .right(px(9.))
                .bottom(px(9.))
                .truncate()
                .font_weight(FontWeight::BOLD)
                .child(text)
        };
        if row.is_dir {
            let face = face
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .w(relative(0.42))
                        .h(px(10.))
                        .bg(rgb(theme.frame)),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(10.))
                        .bottom_0()
                        .bg(rgb(theme.frame)),
                );
            let Some(Content::Picture(Art::Folder(inside))) = content else {
                return face;
            };
            if inside.things.is_empty() {
                return face.child(note("Empty".into()).text_color(rgb(theme.dim)));
            }
            return face.child(
                div()
                    .absolute()
                    .left(px(6.))
                    .right(px(6.))
                    .top(px(16.))
                    .bottom(px(6.))
                    .children(inside.things.iter().map(|(place, picture)| {
                        div()
                            .absolute()
                            .left(relative(place.x))
                            .top(relative(place.y))
                            .w(relative(place.w))
                            .h(relative(place.h))
                            .overflow_hidden()
                            .bg(rgb(theme.tile))
                            .border_1()
                            .border_color(rgb(theme.frame))
                            .children(picture.as_ref().map(|(image, _)| {
                                img(image.clone()).size_full().object_fit(ObjectFit::Cover)
                            }))
                    })),
            );
        }
        let face = face.bg(rgb(theme.tile));
        let name = Path::new(row.file_name());
        match content {
            Some(Content::Picture(Art::Picture(picture))) => face
                .child(super::picture_view(picture, scale))
                .when(stage::is_video(name), |d| {
                    d.child(
                        div()
                            .absolute()
                            .right_0()
                            .bottom_0()
                            .px(px(7.))
                            .py(px(2.))
                            .bg(rgb(theme.background))
                            .text_size(px(12.))
                            .child("Video"),
                    )
                }),
            Some(Content::Text(lines)) => {
                let room = ((layout.face() - 12.0) / TILE_LINE).max(0.0) as usize;
                face.child(
                    div()
                        .size_full()
                        .p(px(12.))
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .font_family(self.mono.clone())
                        .text_size(px(12.))
                        .text_color(rgb(theme.dim))
                        .children(lines.iter().take(room).map(|line| {
                            div()
                                .h(px(TILE_LINE))
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .child(line.clone())
                        })),
                )
            }
            _ => {
                let extension = name.extension().map_or_else(String::new, |extension| {
                    extension.to_string_lossy().to_uppercase()
                });
                face.child(
                    note(extension.replace(char::is_control, " "))
                        .text_size(px(26.))
                        .font_weight(FontWeight::EXTRA_BOLD),
                )
            }
        }
    }
}

/// Over the grid, Ctrl and the wheel change the size of the tiles; the list
/// below does not scroll then.
fn ctrl_wheel(cx: &mut Context<Shell>) -> impl IntoElement + use<> {
    let shell = cx.entity();
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                // Ctrl held for a frame adds to the selection: it scrolls.
                if phase != DispatchPhase::Capture
                    || shell.read(cx).framing.select.dragging()
                    || !event.modifiers.control
                    || !hitbox.should_handle_scroll(window)
                {
                    return;
                }
                cx.stop_propagation();
                let down = -f32::from(event.delta.pixel_delta(px(40.)).y);
                shell.update(cx, |this, cx| {
                    let steps = this.grid.wheel.pages(down);
                    if steps != 0 {
                        this.resize_tiles(-steps.signum() as isize, cx);
                    }
                });
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Command;

    #[test]
    fn grid_the_shelf_asks_for_its_pictures_while_the_grid_is_on_show() {
        let item = |path: &str, is_dir| crate::shelf::Item {
            path: path.into(),
            is_dir,
        };
        let items = [
            item("/a/x.png", false),
            item("/b/notes.txt", false),
            item("/b/folder", true),
            item("/b/paper.pdf", false),
            item("/b/y.jpg", false),
            item("/b/past_the_fan.png", false),
        ];
        let wanted: Vec<_> = shelf_wanted(&items, (28, 20))
            .into_iter()
            .map(|wanted| (wanted.path, wanted.picture, wanted.size))
            .collect();
        let want = |path: &str, picture| (PathBuf::from(path), picture, (28, 20));
        assert_eq!(
            wanted,
            [
                want("/a/x.png", true),
                want("/b/folder", false),
                want("/b/paper.pdf", true),
                want("/b/y.jpg", true),
            ]
        );
    }

    #[test]
    fn grid_left_and_right_move_by_one_with_and_without_shift() {
        for (key, motion) in [("left", Motion::Left), ("right", Motion::Right)] {
            for shift in [false, true] {
                let moved = Some(Command::Move(motion, shift));
                assert_eq!(sideways(key, false, false, shift), moved);
            }
            // Alt goes back and forward.
            assert_eq!(sideways(key, false, true, false), None);
        }
        assert_eq!(sideways("up", false, false, false), None);
    }

    #[test]
    fn grid_line_below_a_name_tells_what_is_sorted_by() {
        let date = || "Yesterday".to_string();
        assert_eq!(value(Key::Modified, true, 0, Some(5), date()), "Yesterday");
        assert_eq!(value(Key::Name, true, 0, Some(5), date()), "5 items");
        assert_eq!(value(Key::Name, true, 0, None, date()), "");
        assert_eq!(value(Key::Size, true, 0, Some(5), date()), "");
        let size = listing::format_size(2048);
        assert_eq!(value(Key::Size, false, 2048, None, date()), size);
        assert_eq!(value(Key::Name, false, 2048, None, date()), size);
    }
}
