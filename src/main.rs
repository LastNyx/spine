mod listing;
mod tabs;
mod title;

use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, NavigationDirection, ScrollStrategy, SharedString, TextRun,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions, div, font, point, prelude::*, px,
    rgb, size, uniform_list,
};
use gpui_platform::application;

use crate::listing::Row;
use crate::tabs::Tabs;

const BACKGROUND: u32 = 0x0a0a0b;
const RAISED: u32 = 0x161618;
const TEXT: u32 = 0xf3f2ef;
const DIM: u32 = 0xadacb1;
const ACCENT: u32 = 0xff5a36;
const ON_ACCENT: u32 = 0x160400;

const USAGE: &str = "usage: spine [PATH] [--rows N] [--bench-scroll]";
const BENCH_TIME: Duration = Duration::from_secs(5);
/// Width of the left column.
const COLUMN: f32 = 430.0;
const TAB_PADDING: f32 = 3.0;
const TAB_TEXT: f32 = 13.0;

#[derive(Debug, PartialEq)]
struct Args {
    path: PathBuf,
    rows: Option<usize>,
    bench_scroll: bool,
}

fn parse_args(
    args: impl IntoIterator<Item = OsString>,
    home: Option<OsString>,
) -> Result<Args, String> {
    let mut args = args.into_iter();
    let (mut path, mut rows, mut bench_scroll) = (None, None, false);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--rows") => {
                let count = args.next().and_then(|n| n.to_str()?.parse().ok());
                rows = Some(count.ok_or(USAGE)?);
            }
            Some("--bench-scroll") => bench_scroll = true,
            Some(flag) if flag.starts_with("--") => return Err(USAGE.into()),
            _ if path.is_none() => path = Some(PathBuf::from(arg)),
            _ => return Err(USAGE.into()),
        }
    }
    Ok(Args {
        path: path
            .or_else(|| home.map(PathBuf::from))
            .unwrap_or_else(|| "/".into()),
        rows,
        bench_scroll,
    })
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

/// The line `--bench-scroll` prints, from the time each frame took.
fn summary(mut frames_ms: Vec<f64>) -> String {
    frames_ms.sort_by(f64::total_cmp);
    let count = frames_ms.len();
    // Nearest rank.
    let at = |percent: usize| {
        let rank = (count * percent).div_ceil(100).max(1);
        frames_ms.get(rank - 1).copied().unwrap_or(0.0)
    };
    format!(
        "scroll frames={count} median_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        at(50),
        at(95),
        at(100)
    )
}

#[derive(Default)]
struct Bench {
    started: Option<Instant>,
    last: Option<Instant>,
    frames_ms: Vec<f64>,
}

struct Shell {
    tabs: Tabs,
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
}

impl Shell {
    fn new(args: Args, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
        };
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
                    if this.tabs.finish_read(visit, rows) {
                        cx.notify();
                    }
                })
            })
            .detach();
        }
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
    fn awaits_layout(&self) -> bool {
        let rows = self.tabs.active().rows();
        matches!(rows, Some(Ok(rows)) if !rows.is_empty())
            && self.scroll.0.borrow().last_item_size.is_none()
    }

    /// Moves the list to `progress` (0 to 1) of the way from top to bottom.
    fn scroll_to_progress(&self, progress: f32) {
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
        div()
            .id(ix)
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

/// Scrolls one step per frame for `BENCH_TIME`, then prints the frame times and quits.
fn bench_frame(shell: Entity<Shell>, mut bench: Bench, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        // These calls run before their frame is drawn. Start the clock only
        // once an earlier frame has laid the list out, to time scrolling alone.
        if shell.read(cx).awaits_layout() {
            window.refresh();
            bench_frame(shell, bench, window);
            return;
        }
        let now = Instant::now();
        if let Some(last) = bench.last.replace(now) {
            bench.frames_ms.push((now - last).as_secs_f64() * 1000.0);
        }
        let elapsed = now - *bench.started.get_or_insert(now);
        if elapsed >= BENCH_TIME {
            println!("{}", summary(bench.frames_ms));
            cx.quit();
            return;
        }
        shell.update(cx, |shell, cx| {
            shell.scroll_to_progress(elapsed.as_secs_f32() / BENCH_TIME.as_secs_f32());
            cx.notify();
        });
        bench_frame(shell, bench, window);
    });
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.restore_scroll();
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
            // The stage, empty for now.
            .child(div().flex_1().h_full().bg(rgb(RAISED)))
    }
}

fn main() {
    let args = match parse_args(std::env::args_os().skip(1), std::env::var_os("HOME")) {
        Ok(args) => args,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    application().run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Regular.ttf").as_slice()),
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Bold.ttf").as_slice()),
            ])
            .expect("bundled fonts load");
        let bounds = Bounds::centered(None, size(px(1440.), px(880.)), cx);
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        if args.bench_scroll {
            // GPUI draws an unfocused window at 30 fps, which would be measured.
            options.inactive_frame_interval = None;
        }
        cx.open_window(options, |window, cx| {
            cx.new(|cx| Shell::new(args, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(
            args.iter().map(OsString::from),
            Some("/home/someone".into()),
        )
    }

    #[test]
    fn command_line() {
        let args = |path: &str, rows, bench_scroll| {
            Ok(Args {
                path: path.into(),
                rows,
                bench_scroll,
            })
        };
        assert_eq!(parse(&[]), args("/home/someone", None, false));
        assert_eq!(
            parse(&["/srv", "--rows", "100000", "--bench-scroll"]),
            args("/srv", Some(100_000), true)
        );
        for bad in [&["--rows"][..], &["--rows", "x"], &["--nope"], &["a", "b"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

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

    #[test]
    fn bench_line() {
        assert_eq!(
            summary((1..=20).rev().map(f64::from).collect()),
            "scroll frames=20 median_ms=10.00 p95_ms=19.00 max_ms=20.00"
        );
        assert_eq!(
            summary(Vec::new()),
            "scroll frames=0 median_ms=0.00 p95_ms=0.00 max_ms=0.00"
        );
    }
}
