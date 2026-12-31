mod archive;
mod bench;
mod clash;
mod clipboard;
mod default_app;
mod dnd;
mod doomed;
mod frame;
mod frame_select;
mod grid;
mod history;
mod index;
mod inside;
mod jobs;
mod kept_tabs;
mod listing;
mod lock;
mod log_file;
mod mosaic;
mod naming;
mod open;
mod ops;
mod pdf;
mod pins;
mod places;
mod preview;
mod preview_cache;
mod props;
mod reader;
mod rename_many;
// The screen that searches comes in its own change.
#[allow(dead_code)]
mod same;
mod sandbox;
mod search;
mod selection;
mod shelf;
mod sizes;
mod stage;
mod tabs;
mod theme;
mod title;
mod ui;
mod update;
mod video;
mod views;
mod watch;

use std::borrow::Cow;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gpui::{App, Bounds, prelude::*, px, size};
use gpui_platform::application;

use crate::index::query::Searcher;
use crate::ui::Shell;

const USAGE: &str = "usage: spine [PATH... | --sample] [--rows N] [--bench-scroll] [--bench-stage [--cold] (with --sample)]\n       spine --bench-open PATH\n       spine --bench-select PATH\n       spine --bench-search \"words\"\n       spine --index-build ROOT\n       spine --index-query ROOT \"words\"\n       spine --index-stats\n       spine --version\n       spine --previous";

/// Runs of the query that `--index-query` takes the median of.
const QUERY_RUNS: usize = 20;

/// A measurement of the name index, which opens no window.
#[derive(Debug, PartialEq)]
struct IndexCommand {
    root: PathBuf,
    /// `None` only builds.
    query: Option<String>,
}

/// `None` if the command line is not one of the index's.
fn parse_index(args: &[OsString]) -> Option<Result<IndexCommand, &'static str>> {
    let flag = args.first()?.to_str()?;
    let command = |root: &OsString, query: Option<&OsString>| {
        Ok(IndexCommand {
            root: root.into(),
            query: query.map(|text| text.to_string_lossy().into_owned()),
        })
    };
    Some(match (flag, &args[1..]) {
        ("--index-build", [root]) => command(root, None),
        ("--index-query", [root, text]) => command(root, Some(text)),
        ("--index-build" | "--index-query", _) => Err(USAGE),
        _ => return None,
    })
}

fn measure_index(command: IndexCommand, out: &mut impl Write) -> std::io::Result<()> {
    let start = Instant::now();
    let index = index::walk::build(&command.root)?;
    let Some(text) = command.query else {
        return writeln!(
            out,
            "index entries={} folders={} skipped={} bytes={} seconds={:.2}",
            index.len(),
            index.folders(),
            index.skipped(),
            index.bytes(),
            start.elapsed().as_secs_f64()
        );
    };
    let mut times = Vec::with_capacity(QUERY_RUNS);
    let mut answer = None;
    for _ in 0..QUERY_RUNS {
        // A new searcher, so that no run starts from the one before.
        let searcher = Searcher::default();
        let start = Instant::now();
        answer = searcher.run(&index, &text, searcher.start());
        times.push(start.elapsed().as_secs_f64() * 1000.);
    }
    let answer = answer.expect("nothing cancels these queries");
    times.sort_by(f64::total_cmp);
    let median = (times[(QUERY_RUNS - 1) / 2] + times[QUERY_RUNS / 2]) / 2.;
    for &id in answer.hits.iter().take(10) {
        out.write_all(index.path(id).as_os_str().as_bytes())?;
        writeln!(out)?;
    }
    write!(out, "query_ms={median:.2} matches={}", answer.total)?;
    if let Some(guess) = answer.guess {
        write!(out, " guess={guess}")?;
    }
    writeln!(out)
}

/// The most memory this process has had in RAM, in bytes, from the text of
/// `/proc/self/status`.
fn peak_memory(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

/// Loads the index of the home folder and refreshes all of it, without
/// writing it, and says what that takes.
fn index_stats(out: &mut impl Write) -> std::io::Result<()> {
    let home = std::env::var_os("HOME").ok_or_else(|| std::io::Error::other("HOME is not set"))?;
    let file = preview::cache_home().join("spine").join("index");
    index::walk::lower_priority();
    let (entries, bytes) =
        index::library::refresh_all(&file, Path::new(&home), &index::library::mount_table)?;
    let peak = peak_memory(&std::fs::read_to_string("/proc/self/status")?)
        .ok_or_else(|| std::io::Error::other("no VmHWM in /proc/self/status"))?;
    writeln!(
        out,
        "index-stats entries={entries} bytes={bytes} peak_bytes={peak}"
    )
}

/// `--previous`, which opens no window.
fn go_back() {
    let done = match std::env::current_exe() {
        Ok(running) => update::go_back(&running).map_err(|failure| failure.logged()),
        Err(error) => {
            log::warn!("update: {error}");
            Err("this program cannot be found")
        }
    };
    match done {
        Ok(()) => {
            let said = "The Spine before is back. Start Spine again to use it.";
            // A closed stdout is no reason to panic.
            let _ = writeln!(std::io::stdout(), "{said}");
        }
        Err(plain) => {
            eprintln!("spine: {plain}");
            std::process::exit(1);
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Args {
    pub path: PathBuf,
    pub rows: Option<usize>,
    pub bench_scroll: bool,
    pub sample: bool,
    pub bench_stage: bool,
    /// `--bench-stage` with an empty preview store, then a filled one.
    pub cold: bool,
    pub bench_open: bool,
    pub bench_select: bool,
    /// The words `--bench-search` types.
    pub bench_search: Option<String>,
    /// The paths and addresses as given.
    pub given: Vec<OsString>,
    /// What they come to, once `main` has looked at them.
    pub start: default_app::Start,
}

fn parse_args(
    args: impl IntoIterator<Item = OsString>,
    home: Option<OsString>,
) -> Result<Args, String> {
    let mut args = args.into_iter();
    let (mut given, mut rows, mut bench_scroll) = (Vec::new(), None, false);
    let (mut sample, mut bench_stage, mut cold) = (false, false, false);
    let (mut bench_open, mut bench_select) = (None, None);
    let mut bench_search = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--rows") => {
                let count = args.next().and_then(|n| n.to_str()?.parse().ok());
                rows = Some(count.ok_or(USAGE)?);
            }
            Some("--bench-scroll") => bench_scroll = true,
            Some("--sample") => sample = true,
            Some("--bench-stage") => bench_stage = true,
            Some("--cold") => cold = true,
            Some("--bench-open") => bench_open = Some(args.next().ok_or(USAGE)?),
            Some("--bench-select") => bench_select = Some(args.next().ok_or(USAGE)?),
            Some("--bench-search") => {
                let words = args.next().and_then(|words| words.into_string().ok());
                bench_search = Some(words.ok_or(USAGE)?);
            }
            Some(flag) if flag.starts_with("--") => return Err(USAGE.into()),
            _ => given.push(arg),
        }
    }
    let mut path = given.first().map(PathBuf::from);
    // Several are a tab each, which nothing is measured with.
    if given.len() > 1 && (rows.is_some() || bench_scroll) {
        return Err(USAGE.into());
    }
    // The sample folder is the path; the stage bench needs its pictures.
    if (sample && (path.is_some() || rows.is_some()))
        || (bench_stage && (!sample || bench_scroll))
        || (cold && !bench_stage)
    {
        return Err(USAGE.into());
    }
    // Each measures one real folder and nothing else.
    let (opens, selects) = (bench_open.is_some(), bench_select.is_some());
    if (opens && selects)
        || ((opens || selects)
            && (path.is_some() || rows.is_some() || sample || bench_scroll || bench_stage))
    {
        return Err(USAGE.into());
    }
    // It searches the real index from the home folder.
    if bench_search.is_some()
        && (path.is_some()
            || rows.is_some()
            || sample
            || bench_scroll
            || bench_stage
            || opens
            || selects)
    {
        return Err(USAGE.into());
    }
    path = path.or_else(|| bench_open.or(bench_select).map(PathBuf::from));
    Ok(Args {
        path: path
            .or_else(|| home.map(PathBuf::from))
            .unwrap_or_else(|| "/".into()),
        rows,
        bench_scroll,
        sample,
        bench_stage,
        cold,
        bench_open: opens,
        bench_select: selects,
        bench_search,
        given,
        start: default_app::Start::default(),
    })
}

impl Args {
    /// Whether this is a plain start: no path or address was given, and
    /// nothing is measured. Only a plain start opens and keeps the tabs of the
    /// last time.
    pub fn plain_start(&self) -> bool {
        self.given.is_empty()
            && self.rows.is_none()
            && !self.sample
            && !self.bench_scroll
            && !self.bench_stage
            && !self.cold
            && !self.bench_open
            && !self.bench_select
            && self.bench_search.is_none()
    }

    /// Whether this is one of the `--bench*` modes.
    pub fn measuring(&self) -> bool {
        self.bench_scroll
            || self.bench_stage
            || self.bench_open
            || self.bench_select
            || self.bench_search.is_some()
    }
}

fn main() {
    log_file::install();
    let line: Vec<OsString> = std::env::args_os().skip(1).collect();
    // What an update asks of a new program before it takes the old one's place.
    if line == ["--version"] {
        let version = env!("CARGO_PKG_VERSION");
        if writeln!(std::io::stdout(), "spine {version}").is_err() {
            std::process::exit(1);
        }
        return;
    }
    if line == ["--previous"] {
        go_back();
        return;
    }
    // The child of `tests/torture.rs`.
    #[cfg(debug_assertions)]
    if let [flag, root, rest @ ..] = &line[..]
        && flag == "--torture"
    {
        let rest: Vec<&str> = rest.iter().filter_map(|arg| arg.to_str()).collect();
        let done = match rest[..] {
            [seed, hold, full] => match (seed.parse(), hold.parse(), full.parse()) {
                (Ok(seed), Ok(hold), Ok(full)) => {
                    ops::torture::child(root.as_ref(), seed, hold, full)
                }
                _ => Err(std::io::Error::other("bad numbers")),
            },
            _ => Err(std::io::Error::other("ROOT SEED HOLD FULL")),
        };
        if let Err(error) = done {
            eprintln!("torture: {error}");
            std::process::exit(1);
        }
        return;
    }
    if line == ["--index-stats"] {
        if let Err(error) = index_stats(&mut std::io::stdout().lock()) {
            eprintln!("index: {error}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(command) = parse_index(&line) {
        let command = command.unwrap_or_else(|usage| {
            eprintln!("{usage}");
            std::process::exit(2);
        });
        if let Err(error) = measure_index(command, &mut std::io::stdout().lock()) {
            eprintln!("index: {error}");
            std::process::exit(1);
        }
        return;
    }
    let mut args = match parse_args(std::env::args_os().skip(1), std::env::var_os("HOME")) {
        Ok(args) => args,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    log_file::start(log_file::folder());
    default_app::default_app_remember();
    let home = std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from);
    args.start = default_app::default_app_start(&args.given, &home);
    // Only a plain start opens and keeps the tabs of the last time.
    let kept = kept_tabs::take(kept_tabs::file(), args.plain_start());
    let views = views::take(views::file(), args.measuring());
    let pins = pins::take(pins::file(), args.measuring());
    if let Ok(folder) = ops::journal::Journal::folder() {
        jobs::journals_in(folder);
    }
    // Held here until the app has quit: dropping it removes the folder.
    let sample = args.sample.then(|| match dnd::Sample::create() {
        Ok(sample) => sample,
        Err(error) => {
            log::error!("sample folder: {error}");
            log_file::end();
            std::process::exit(1);
        }
    });
    if let Some(sample) = &sample {
        args.path = sample.dir().to_path_buf();
    }
    theme::load();
    ui::settings::load();
    application().run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Regular.ttf").as_slice()),
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Bold.ttf").as_slice()),
            ])
            .expect("bundled fonts load");
        let bounds = Bounds::centered(None, size(px(1440.), px(880.)), cx);
        let mut options = frame::window_options(bounds);
        if args.measuring() {
            // GPUI draws an unfocused window at 30 fps, which would be measured.
            options.inactive_frame_interval = None;
        }
        cx.open_window(options, |window, cx| {
            match window.gpu_specs() {
                Some(gpu) => log::info!(
                    "GPU {}, driver {} {}{}",
                    gpu.device_name,
                    gpu.driver_name,
                    gpu.driver_info,
                    if gpu.is_software_emulated {
                        ", in software"
                    } else {
                        ""
                    },
                ),
                None => log::info!("GPU not told"),
            }
            cx.new(|cx| Shell::new(args, kept, views, pins, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    drop(sample);
    log_file::end();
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
    fn the_peak_memory_is_read_from_the_process_status() {
        let status = "Name:\tspine\nVmPeak:\t  9000 kB\nVmHWM:\t    2048 kB\nVmRSS:\t 12 kB\n";
        assert_eq!(peak_memory(status), Some(2048 * 1024));
        assert_eq!(peak_memory("Name:\tspine\n"), None);
    }

    #[test]
    fn index_command_line() {
        let line = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            parse_index(&args)
        };
        let command = |query: Option<&str>| {
            Some(Ok(IndexCommand {
                root: "/srv".into(),
                query: query.map(String::from),
            }))
        };
        assert_eq!(line(&["--index-build", "/srv"]), command(None));
        assert_eq!(
            line(&["--index-query", "/srv", "a b"]),
            command(Some("a b"))
        );
        assert_eq!(line(&["--index-build"]), Some(Err(USAGE)));
        assert_eq!(line(&["--index-query", "/srv"]), Some(Err(USAGE)));
        assert_eq!(line(&["/srv"]), None);
        assert_eq!(line(&[]), None);
    }

    #[test]
    fn kept_tabs_a_plain_start_only_without_a_path_or_a_measure() {
        assert!(parse(&[]).unwrap().plain_start());
        for not_plain in [
            &["/srv"][..],
            &["file:///srv"],
            &["trash:"],
            &["--rows", "1"],
            &["--bench-scroll"],
            &["--sample", "--bench-stage"],
            &["--bench-open", "/srv"],
            &["--bench-select", "/srv"],
            &["--bench-search", "words"],
        ] {
            assert!(!parse(not_plain).unwrap().plain_start(), "{not_plain:?}");
        }
    }

    #[test]
    fn command_line() {
        let args = |path: &str, rows, bench_scroll| {
            Ok(Args {
                path: path.into(),
                rows,
                bench_scroll,
                sample: false,
                bench_stage: false,
                cold: false,
                bench_open: false,
                bench_select: false,
                bench_search: None,
                given: Vec::new(),
                start: default_app::Start::default(),
            })
        };
        let search = parse(&["--bench-search", "main rs"]).unwrap();
        assert_eq!(search.bench_search.as_deref(), Some("main rs"));
        for bad in [
            &["--bench-search"][..],
            &["--bench-search", "a", "/srv"],
            &["--bench-search", "a", "--sample"],
            &["--bench-search", "a", "--bench-open", "/srv"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let select = parse(&["--bench-select", "/srv"]).unwrap();
        assert!(select.bench_select && select.path.as_os_str() == "/srv");
        for bad in [
            &["--bench-select"][..],
            &["--bench-select", "/srv", "/tmp"],
            &["--bench-select", "/srv", "--bench-open", "/srv"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let sample = parse(&["--sample", "--bench-stage"]).unwrap();
        assert!(sample.sample && sample.bench_stage && !sample.cold);
        let cold = parse(&["--sample", "--bench-stage", "--cold"]).unwrap();
        assert!(cold.bench_stage && cold.cold);
        assert!(parse(&["--sample", "--cold"]).is_err());
        for bad in [
            &["--sample", "/srv"][..],
            &["--sample", "--rows", "1"],
            &["--bench-stage"],
            &["--sample", "--bench-stage", "--bench-scroll"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let open = parse(&["--bench-open", "/srv"]).unwrap();
        assert!(open.bench_open && open.path.as_os_str() == "/srv");
        for bad in [
            &["--bench-open"][..],
            &["--bench-open", "/srv", "/tmp"],
            &["--bench-open", "/srv", "--rows", "1"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse(&[]), args("/home/someone", None, false));
        let with = |mut args: Result<Args, String>, given: &[&str]| {
            args.as_mut().unwrap().given = given.iter().map(OsString::from).collect();
            args
        };
        assert_eq!(
            parse(&["/srv", "--rows", "100000", "--bench-scroll"]),
            with(args("/srv", Some(100_000), true), &["/srv"])
        );
        assert_eq!(
            parse(&["a", "file:///b"]),
            with(args("a", None, false), &["a", "file:///b"])
        );
        for bad in [
            &["--rows"][..],
            &["--rows", "x"],
            &["--nope"],
            &["a", "b", "--rows", "1"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
