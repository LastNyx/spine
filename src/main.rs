mod bench;
mod dnd;
mod frame;
mod listing;
mod mosaic;
mod open;
mod places;
mod preview;
mod preview_cache;
mod reader;
mod selection;
mod stage;
mod tabs;
mod title;
mod ui;
mod watch;

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::PathBuf;

use gpui::{App, Bounds, prelude::*, px, size};
use gpui_platform::application;

use crate::ui::Shell;

const USAGE: &str = "usage: spine [PATH | --sample] [--rows N] [--bench-scroll] [--bench-stage [--cold] (with --sample)]\n       spine --bench-open PATH\n       spine --bench-select PATH";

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
}

fn parse_args(
    args: impl IntoIterator<Item = OsString>,
    home: Option<OsString>,
) -> Result<Args, String> {
    let mut args = args.into_iter();
    let (mut path, mut rows, mut bench_scroll) = (None, None, false);
    let (mut sample, mut bench_stage, mut cold) = (false, false, false);
    let (mut bench_open, mut bench_select) = (None, None);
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
            Some(flag) if flag.starts_with("--") => return Err(USAGE.into()),
            _ if path.is_none() => path = Some(PathBuf::from(arg)),
            _ => return Err(USAGE.into()),
        }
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
    })
}

fn main() {
    let mut args = match parse_args(std::env::args_os().skip(1), std::env::var_os("HOME")) {
        Ok(args) => args,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    // Held here until the app has quit: dropping it removes the folder.
    let sample = args.sample.then(|| match dnd::Sample::create() {
        Ok(sample) => sample,
        Err(error) => {
            eprintln!("sample folder: {error}");
            std::process::exit(1);
        }
    });
    if let Some(sample) = &sample {
        args.path = sample.dir().to_path_buf();
    }
    application().run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Regular.ttf").as_slice()),
                Cow::Borrowed(include_bytes!("../assets/fonts/SpineText-Bold.ttf").as_slice()),
            ])
            .expect("bundled fonts load");
        let bounds = Bounds::centered(None, size(px(1440.), px(880.)), cx);
        let mut options = frame::window_options(bounds);
        if args.bench_scroll || args.bench_stage || args.bench_open || args.bench_select {
            // GPUI draws an unfocused window at 30 fps, which would be measured.
            options.inactive_frame_interval = None;
        }
        cx.open_window(options, |window, cx| {
            cx.new(|cx| Shell::new(args, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    drop(sample);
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
                sample: false,
                bench_stage: false,
                cold: false,
                bench_open: false,
                bench_select: false,
            })
        };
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
        assert_eq!(
            parse(&["/srv", "--rows", "100000", "--bench-scroll"]),
            args("/srv", Some(100_000), true)
        );
        for bad in [&["--rows"][..], &["--rows", "x"], &["--nope"], &["a", "b"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
