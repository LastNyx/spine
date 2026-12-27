//! The window's views.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    Context, ExternalPaths, FocusHandle, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent,
    NavigationDirection, ObjectFit, RenderImage, ScrollStrategy, SharedString, TextRun,
    UniformListScrollHandle, Window, div, font, img, point, prelude::*, px, rgb, uniform_list,
};
use image::Frame;

use crate::bench::{Bench, StageBench, bench_frame, stage_bench_frame};
use crate::listing::Row;
use crate::stage::{Picture, Stage, Target, View};
use crate::tabs::Tabs;
use crate::{Args, dnd, listing, stage, title};

const BACKGROUND: u32 = 0x0a0a0b;
const RAISED: u32 = 0x161618;
const TEXT: u32 = 0xf3f2ef;
const DIM: u32 = 0xadacb1;
const ACCENT: u32 = 0xff5a36;
const ON_ACCENT: u32 = 0x160400;
/// Paths the drop list shows before it only counts.
const DROPPED_SHOWN: usize = 100;
/// Width of the left column.
const COLUMN: f32 = 430.0;
const TAB_PADDING: f32 = 3.0;
const TAB_TEXT: f32 = 13.0;

/// The file a row drags.
struct RowDrag {
    path: PathBuf,
    name: SharedString,
}

/// What follows the pointer while a row is dragged inside the window.
struct DragName(SharedString);

impl Render for DragName {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .py(px(4.))
            .bg(rgb(RAISED))
            .text_color(rgb(TEXT))
            .font_family("Spine Text")
            .text_size(px(14.))
            .child(self.0.clone())
    }
}

/// The big name of a folder; a root has none, so it shows its path.
fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Every parent of `path`, the root first.
fn crumbs(path: &Path) -> Vec<(PathBuf, String)> {
    let mut crumbs: Vec<_> = path
        .ancestors()
        .skip(1)
        .map(|parent| (parent.to_path_buf(), folder_name(parent)))
        .collect();
    crumbs.reverse();
    crumbs
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    Up,
    Down,
    Open,
    Parent,
    Back,
    Forward,
    NewTab,
    CloseTab,
    NextTab,
    PreviousTab,
}

/// What a key press asks for.
fn command(key: &str, control: bool, alt: bool, shift: bool) -> Option<Command> {
    Some(match (control, alt, key) {
        (true, false, "t") if !shift => Command::NewTab,
        (true, false, "w") if !shift => Command::CloseTab,
        (true, false, "tab") if shift => Command::PreviousTab,
        (true, false, "tab") => Command::NextTab,
        (false, true, "left") => Command::Back,
        (false, true, "right") => Command::Forward,
        (false, true, "up") | (false, false, "backspace") => Command::Parent,
        (false, false, "enter") => Command::Open,
        (false, false, "up") => Command::Up,
        (false, false, "down") => Command::Down,
        _ => return None,
    })
}

pub struct Shell {
    pub(crate) tabs: Tabs,
    /// `--rows`: every folder read makes up this many rows instead.
    generated: Option<usize>,
    /// Set until the first read starts the bench.
    bench_scroll: bool,
    title_cache: Rc<RefCell<title::Cache>>,
    /// The handle of the list on screen.
    scroll: UniformListScrollHandle,
    /// The visit whose scroll position `scroll` holds.
    shown: Option<u64>,
    focus: FocusHandle,
    /// `--sample`'s folder: rows may be dragged out of it and nowhere else.
    sample: Option<PathBuf>,
    stage: Stage<Arc<RenderImage>>,
    number_cache: Rc<RefCell<title::Cache>>,
    /// The picture the last frame put on the stage.
    pub(crate) drawn: Option<PathBuf>,
    /// Paths dropped on the window, with the visit and selection they arrived
    /// at; they are shown until either changes.
    dropped: Option<(u64, Option<usize>, Vec<PathBuf>)>,
    /// Set until the first read starts the bench.
    bench_stage: bool,
}

impl Shell {
    pub fn new(args: Args, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Breadcrumbs need every parent of a relative path.
        let path = std::path::absolute(&args.path).unwrap_or(args.path);
        let mut shell = Shell {
            tabs: Tabs::new(path),
            generated: args.rows,
            bench_scroll: args.bench_scroll,
            title_cache: Rc::default(),
            scroll: UniformListScrollHandle::new(),
            shown: None,
            focus,
            sample: None,
            stage: Stage::default(),
            number_cache: Rc::default(),
            drawn: None,
            dropped: None,
            bench_stage: args.bench_stage,
        };
        if args.sample {
            shell.sample = Some(shell.tabs.active().path().to_path_buf());
        }
        shell.start_reads(window, cx);
        shell
    }

    /// Reads, off the UI thread, every folder the tabs have asked for.
    fn start_reads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (visit, path) in self.tabs.take_reads() {
            let generated = self.generated;
            let load = cx.background_spawn(async move {
                match generated {
                    Some(count) => Ok(listing::generate(count)),
                    None => listing::read_rows(&path),
                }
            });
            cx.spawn_in(window, async move |this, cx| {
                let rows = load.await;
                this.update_in(cx, |this, window, cx| {
                    if std::mem::take(&mut this.bench_scroll) {
                        if let Err(error) = &rows {
                            eprintln!("{error}");
                            std::process::exit(1);
                        }
                        bench_frame(cx.entity(), Bench::default(), window);
                    }
                    if std::mem::take(&mut this.bench_stage) {
                        stage_bench_frame(cx.entity(), StageBench::default(), window);
                    }
                    if this.tabs.finish_read(visit, rows) {
                        cx.notify();
                    }
                })
            })
            .detach();
        }
    }

    /// Points the stage at the selection, at the size it has now.
    fn sync_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs.active();
        // While a folder is read, the stage stays as it is.
        let Some(rows) = tab.rows() else {
            return;
        };
        let row = tab
            .selected()
            .and_then(|ix| rows.as_ref().ok().and_then(|rows| rows.get(ix)));
        let viewport = window.viewport_size();
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let size = (
            device(f32::from(viewport.width) - COLUMN),
            device(f32::from(viewport.height)),
        );
        let target = Target::of(tab.path(), row, size);
        if let Some(picture) = self.stage.want(target) {
            self.decode(picture, window, cx);
        }
    }

    /// Decodes a picture off the UI thread.
    fn decode(&mut self, picture: Picture, window: &mut Window, cx: &mut Context<Self>) {
        let (path, size) = (picture.path.clone(), picture.size);
        let decode = cx.background_spawn(async move {
            stage::decode(&path, size)
                .map(|pixels| Arc::new(RenderImage::new(vec![Frame::new(pixels)])))
        });
        cx.spawn_in(window, async move |this, cx| {
            let decoded = decode.await;
            this.update_in(cx, |this, window, cx| {
                if let Err(error) = &decoded {
                    eprintln!("{error}");
                }
                let (free, next) = this.stage.finish(&picture, decoded.ok());
                if let Some(image) = free {
                    cx.drop_image(image, Some(window));
                }
                if let Some(next) = next {
                    this.decode(next, window, cx);
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// The right-hand side: the picture or size, the drop list and, while files
    /// are dragged over the window, an accent border.
    fn stage_area(&self) -> impl IntoElement + use<> {
        let mut area = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(RAISED));
        area = match self.stage.view() {
            View::Nothing => area,
            View::Picture(picture) => area.child(
                img(picture.clone())
                    .size_full()
                    .object_fit(ObjectFit::Cover),
            ),
            View::Number(bytes) => {
                area.child(div().size_full().flex().items_center().px(px(32.)).child(
                    div().w_full().child(title::title(
                        listing::format_size(*bytes).into(),
                        self.number_cache.clone(),
                        TEXT,
                    )),
                ))
            }
        };
        let here = (self.tabs.active().visit(), self.tabs.active().selected());
        if let Some((visit, selected, paths)) = &self.dropped
            && (*visit, *selected) == here
        {
            let more = paths.len().saturating_sub(DROPPED_SHOWN);
            area = area.child(
                div()
                    .absolute()
                    .inset_0()
                    .p(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .overflow_hidden()
                    .bg(rgb(BACKGROUND))
                    .child(div().font_weight(FontWeight::BOLD).child("Dropped here"))
                    .children(paths.iter().take(DROPPED_SHOWN).map(|path| {
                        let shown = path.to_string_lossy().replace(char::is_control, " ");
                        div().w_full().flex_shrink_0().truncate().child(shown)
                    }))
                    .when(more > 0, |d| d.child(format!("and {more} more"))),
            );
        }
        area.child(
            div()
                // A group of its own, so that it gets a hitbox to be styled by.
                .group("stage-border")
                .absolute()
                .inset_0()
                .border_2()
                .border_color(gpui::transparent_black())
                .group_drag_over::<ExternalPaths>("window", |style| {
                    style.border_color(rgb(ACCENT))
                }),
        )
    }

    /// Keeps the active tab's scroll position, if its list is the one on screen.
    fn save_scroll(&mut self) {
        let state = self.scroll.0.borrow();
        if self.shown == Some(self.tabs.active().visit()) && state.last_item_size.is_some() {
            self.tabs
                .set_scroll(-f32::from(state.base_handle.offset().y));
        }
    }

    /// Once the active tab has rows, puts its list where the tab left it.
    fn restore_scroll(&mut self) {
        let tab = self.tabs.active();
        if self.shown == Some(tab.visit()) || !matches!(tab.rows(), Some(Ok(_))) {
            return;
        }
        // A fresh handle carries nothing over from the last list.
        self.scroll = UniformListScrollHandle::new();
        match (tab.scroll(), tab.selected()) {
            (Some(offset), _) => {
                let state = self.scroll.0.borrow();
                state.base_handle.set_offset(point(px(0.), px(-offset)));
            }
            (None, Some(ix)) => self.scroll.scroll_to_item(ix, ScrollStrategy::Center),
            (None, None) => {}
        }
        self.shown = Some(tab.visit());
    }

    /// Changes which folder or tab is shown.
    fn change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Tabs),
    ) {
        self.save_scroll();
        change(&mut self.tabs);
        self.start_reads(window, cx);
        cx.notify();
    }

    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut last = false;
        self.change(window, cx, |tabs| last = tabs.close(ix));
        if last {
            window.remove_window();
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.step(delta) {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn run(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::Up => self.step(-1, cx),
            Command::Down => self.step(1, cx),
            Command::Open => self.change(window, cx, Tabs::open_selected),
            Command::Parent => self.change(window, cx, Tabs::up),
            Command::Back => self.change(window, cx, |tabs| {
                tabs.back();
            }),
            Command::Forward => self.change(window, cx, |tabs| {
                tabs.forward();
            }),
            Command::NewTab => self.change(window, cx, Tabs::duplicate),
            Command::CloseTab => self.close_tab(self.tabs.active_index(), window, cx),
            Command::NextTab => self.change(window, cx, |tabs| tabs.cycle(1)),
            Command::PreviousTab => self.change(window, cx, |tabs| tabs.cycle(-1)),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let held = event.keystroke.modifiers;
        if let Some(command) = command(key, held.control, held.alt, held.shift) {
            self.run(command, window, cx);
        }
    }

    /// Whether there are rows that no frame has laid out yet.
    pub(crate) fn awaits_layout(&self) -> bool {
        let rows = self.tabs.active().rows();
        matches!(rows, Some(Ok(rows)) if !rows.is_empty())
            && self.scroll.0.borrow().last_item_size.is_none()
    }

    /// Moves the list to `progress` (0 to 1) of the way from top to bottom.
    pub(crate) fn scroll_to_progress(&self, progress: f32) {
        let state = self.scroll.0.borrow();
        if let Some(size) = state.last_item_size {
            let end = (size.contents.height - size.item.height).max(px(0.));
            state.base_handle.set_offset(point(px(0.), -end * progress));
        }
    }

    fn row(
        &self,
        ix: usize,
        row: &Row,
        visit: u64,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let selected = self.tabs.active().selected() == Some(ix);
        let (head, tail) = listing::split_tail(&row.name);
        let size = if row.is_dir {
            String::new()
        } else {
            listing::format_size(row.size)
        };
        let folder = self.tabs.active().path();
        // Compared as text only; `dnd::payload` checks the file itself.
        let drag = self
            .sample
            .clone()
            .filter(|sample| sample == folder && !row.is_dir)
            .map(|sample| {
                let drag = RowDrag {
                    path: folder.join(row.file_name()),
                    name: row.name.clone().into(),
                };
                (sample, drag)
            });
        div()
            .id(ix)
            .when_some(drag, |d, (sample, drag)| {
                d.on_drag(drag, |drag, _, _, cx| {
                    cx.new(|_| DragName(drag.name.clone()))
                })
                .external_drag_payload(move |drag: &RowDrag, _, _| {
                    dnd::payload(Some(&sample), &drag.path)
                })
            })
            .w_full()
            .h(px(32.))
            .pl(px(14.))
            .pr(px(18.))
            .flex()
            .items_center()
            .gap(px(10.))
            .when(selected, |d| d.bg(rgb(ACCENT)).text_color(rgb(ON_ACCENT)))
            .when(!selected, |d| d.hover(|d| d.bg(rgb(RAISED))))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // The list may have changed since this row was drawn.
                    if this.tabs.active().visit() != visit {
                        return;
                    }
                    this.tabs.select(ix);
                    if event.click_count == 2 {
                        this.change(window, cx, Tabs::open_selected);
                    } else {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    if this.tabs.active().visit() == visit {
                        this.change(window, cx, |tabs| tabs.open_in_background(ix));
                    }
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(row.is_dir, |d| d.font_weight(FontWeight::BOLD))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(head.to_string()),
                    )
                    .child(div().flex_shrink_0().child(tail.to_string())),
            )
            .child(
                div()
                    .w(px(68.))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .text_size(px(13.))
                    .when(!selected, |d| d.text_color(rgb(DIM)))
                    .child(size),
            )
    }

    fn list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let note = |text: SharedString| {
            div()
                .px(px(14.))
                .text_color(rgb(DIM))
                .child(text)
                .into_any_element()
        };
        let visit = self.tabs.active().visit();
        match self.tabs.active().rows() {
            None => note("Reading…".into()),
            Some(Err(error)) => note(error.clone().into()),
            Some(Ok(rows)) if rows.is_empty() => note("Empty".into()),
            Some(Ok(rows)) => {
                let rows = rows.clone();
                uniform_list(
                    "rows",
                    rows.len(),
                    cx.processor(
                        move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                            range
                                .map(|ix| this.row(ix, &rows[ix], visit, cx))
                                .collect::<Vec<_>>()
                        },
                    ),
                )
                .track_scroll(&self.scroll)
                .size_full()
                .into_any_element()
            }
        }
    }

    /// One equal share of the column per tab, the names cut in the middle.
    fn tab_strip(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let room = COLUMN / self.tabs.len() as f32 - 2.0 * TAB_PADDING;
        let mut strip = div()
            .w_full()
            .h(px(32.))
            .flex()
            .flex_shrink_0()
            .overflow_hidden()
            .text_size(px(TAB_TEXT));
        for (ix, tab) in self.tabs.tabs().iter().enumerate() {
            let active = ix == self.tabs.active_index();
            let face = if active {
                font("Spine Text").bold()
            } else {
                font("Spine Text")
            };
            let name = folder_name(tab.path()).replace(char::is_control, " ");
            let shown = listing::cut_middle(&name, room, |text| {
                let run = TextRun {
                    len: text.len(),
                    font: face.clone(),
                    ..Default::default()
                };
                let line = window
                    .text_system()
                    .layout_line(text, px(TAB_TEXT), &[run], None);
                f32::from(line.width)
            });
            strip = strip.child(
                div()
                    .id(("tab", ix))
                    .flex_1()
                    .min_w_0()
                    .px(px(TAB_PADDING))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(active, |d| d.bg(rgb(RAISED)).font_weight(FontWeight::BOLD))
                    .when(!active, |d| {
                        d.text_color(rgb(DIM)).hover(|d| d.text_color(rgb(TEXT)))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.change(window, cx, |tabs| tabs.switch(ix));
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| this.close_tab(ix, window, cx)),
                    )
                    .child(shown),
            );
        }
        strip
    }

    /// Every parent folder, wrapping so that each stays clickable.
    fn breadcrumbs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut line = div()
            .min_h(px(20.))
            .flex()
            .flex_wrap()
            .gap_x(px(4.))
            .text_size(px(13.))
            .text_color(rgb(DIM));
        for (ix, (path, name)) in crumbs(self.tabs.active().path()).into_iter().enumerate() {
            // The root is a slash itself.
            if ix > 1 {
                line = line.child("/");
            }
            line = line.child(
                div()
                    .id(("crumb", ix))
                    .max_w_full()
                    .truncate()
                    .hover(|d| d.text_color(rgb(TEXT)).underline())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.change(window, cx, |tabs| tabs.go_up_to(&path));
                        }),
                    )
                    .child(name.replace(char::is_control, " ")),
            );
        }
        line
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.restore_scroll();
        self.sync_stage(window, cx);
        self.drawn = self.stage.showing().map(|picture| picture.path.clone());
        let dropped = cx.listener(|this, paths: &ExternalPaths, _, cx| {
            // Listed only: nothing is copied, moved or opened.
            let tab = this.tabs.active();
            this.dropped = Some((tab.visit(), tab.selected(), paths.paths().to_vec()));
            cx.notify();
        });
        let strip = (self.tabs.len() > 1).then(|| self.tab_strip(window, cx));
        let title = folder_name(self.tabs.active().path()).into();
        let back = cx.listener(|this, _: &MouseDownEvent, window, cx| {
            this.run(Command::Back, window, cx);
        });
        let forward = cx.listener(|this, _: &MouseDownEvent, window, cx| {
            this.run(Command::Forward, window, cx);
        });
        div()
            .size_full()
            .flex()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("Spine Text")
            .text_size(px(14.))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .group("window")
            .on_drop(dropped)
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Back), back)
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Forward), forward)
            .child(
                div()
                    .w(px(COLUMN))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .children(strip)
                    .child(
                        div()
                            .pt(px(20.))
                            .pl(px(14.))
                            .pr(px(18.))
                            .child(self.breadcrumbs(cx))
                            .child(title::title(title, self.title_cache.clone(), TEXT)),
                    )
                    .child(div().flex_1().min_h_0().child(self.list(cx))),
            )
            .child(self.stage_area())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        assert_eq!(
            folder_name(Path::new("/home/someone/Documents/")),
            "Documents"
        );
        assert_eq!(folder_name(Path::new("/")), "/");
    }

    #[test]
    fn keys() {
        let ctrl = |key, shift| command(key, true, false, shift);
        let alt = |key| command(key, false, true, false);
        let plain = |key| command(key, false, false, false);
        assert_eq!(ctrl("t", false), Some(Command::NewTab));
        assert_eq!(ctrl("w", false), Some(Command::CloseTab));
        assert_eq!(ctrl("tab", false), Some(Command::NextTab));
        assert_eq!(ctrl("tab", true), Some(Command::PreviousTab));
        assert_eq!(alt("left"), Some(Command::Back));
        assert_eq!(alt("right"), Some(Command::Forward));
        assert_eq!(alt("up"), Some(Command::Parent));
        assert_eq!(plain("backspace"), Some(Command::Parent));
        assert_eq!(plain("enter"), Some(Command::Open));
        assert_eq!(plain("up"), Some(Command::Up));
        assert_eq!(plain("down"), Some(Command::Down));
        for key in ["t", "w", "tab", "left"] {
            assert_eq!(plain(key), None, "{key}");
        }
    }

    #[test]
    fn breadcrumbs_list_every_parent_from_the_root() {
        let crumbs = crumbs(Path::new("/a/b/c"));
        let shown: Vec<_> = crumbs
            .iter()
            .map(|(path, name)| (path.to_str().unwrap(), name.as_str()))
            .collect();
        assert_eq!(shown, [("/", "/"), ("/a", "a"), ("/a/b", "b")]);
        assert!(super::crumbs(Path::new("/")).is_empty());
    }
}
