mod listing;
mod title;

use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    ScrollStrategy, SharedString, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
    div, point, prelude::*, px, rgb, size, uniform_list,
};
use gpui_platform::application;

use crate::listing::Row;

const BACKGROUND: u32 = 0x0a0a0b;
const RAISED: u32 = 0x161618;
const TEXT: u32 = 0xf3f2ef;
const DIM: u32 = 0xadacb1;
const ACCENT: u32 = 0xff5a36;
const ON_ACCENT: u32 = 0x160400;

const USAGE: &str = "usage: spine [PATH] [--rows N] [--bench-scroll]";
const BENCH_TIME: Duration = Duration::from_secs(5);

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
    title: SharedString,
    title_cache: Rc<RefCell<title::Cache>>,
    /// `None` until the background read is done.
    rows: Option<Result<Rc<Vec<Row>>, SharedString>>,
    selected: Option<usize>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
}

impl Shell {
    fn new(args: Args, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let title = folder_name(&args.path).into();
        let Args {
            path,
            rows,
            bench_scroll,
        } = args;
        let load = cx.background_spawn(async move {
            match rows {
                Some(count) => Ok(listing::generate(count)),
                None => listing::read_rows(&path),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let rows = load.await;
            this.update_in(cx, |this, window, cx| {
                if bench_scroll {
                    if let Err(error) = &rows {
                        eprintln!("{error}");
                        std::process::exit(1);
                    }
                    bench_frame(cx.entity(), Bench::default(), window);
                }
                this.rows = Some(rows.map(Rc::new).map_err(SharedString::from));
                cx.notify();
            })
        })
        .detach();
        Shell {
            title,
            title_cache: Rc::default(),
            rows: None,
            selected: None,
            scroll: UniformListScrollHandle::new(),
            focus,
        }
    }

    fn count(&self) -> usize {
        match &self.rows {
            Some(Ok(rows)) => rows.len(),
            _ => 0,
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.keystroke.key.as_str() {
            "up" => -1,
            "down" => 1,
            _ => return,
        };
        self.selected = listing::step(self.selected, delta, self.count());
        if let Some(ix) = self.selected {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Whether there are rows that no frame has laid out yet.
    fn awaits_layout(&self) -> bool {
        self.count() > 0 && self.scroll.0.borrow().last_item_size.is_none()
    }

    /// Moves the list to `progress` (0 to 1) of the way from top to bottom.
    fn scroll_to_progress(&self, progress: f32) {
        let state = self.scroll.0.borrow();
        if let Some(size) = state.last_item_size {
            let end = (size.contents.height - size.item.height).max(px(0.));
            state.base_handle.set_offset(point(px(0.), -end * progress));
        }
    }

    fn row(&self, ix: usize, row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selected = self.selected == Some(ix);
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
                cx.listener(move |this, _, _, cx| {
                    this.selected = Some(ix);
                    cx.notify();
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
        match &self.rows {
            None => note("Reading…".into()),
            Some(Err(error)) => note(error.clone()),
            Some(Ok(rows)) if rows.is_empty() => note("Empty".into()),
            Some(Ok(rows)) => {
                let rows = rows.clone();
                uniform_list(
                    "rows",
                    rows.len(),
                    cx.processor(
                        move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                            range
                                .map(|ix| this.row(ix, &rows[ix], cx))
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("Spine Text")
            .text_size(px(14.))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .w(px(430.))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .pt(px(20.))
                            .pl(px(14.))
                            .pr(px(18.))
                            .child(title::title(
                                self.title.clone(),
                                self.title_cache.clone(),
                                TEXT,
                            )),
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
