//! `--bench-scroll`, `--bench-stage` and `--bench-open`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Entity, Window};

use crate::stage::Target;
use crate::ui::Shell;

const BENCH_TIME: Duration = Duration::from_secs(5);
/// Times `--bench-stage` selects each picture.
const STAGE_ROUNDS: usize = 5;
/// Frames `--bench-stage` lets the window settle before it starts.
const STAGE_WARMUP: u32 = 30;
const STAGE_TIMEOUT: Duration = Duration::from_secs(30);
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

/// What a frame of `--bench-open` showed.
#[derive(Clone, Copy, Debug)]
pub struct Painted {
    pub rows: usize,
    pub listed: bool,
    pub done: bool,
}

pub struct OpenBench {
    start: Instant,
    first_ms: Option<f64>,
    all_ms: Option<f64>,
}

impl OpenBench {
    pub fn starting_now() -> Self {
        OpenBench {
            start: Instant::now(),
            first_ms: None,
            all_ms: None,
        }
    }

    /// Takes what the last frame showed, `ms` after the start. Returns the
    /// line to print once a frame has shown everything.
    fn see(&mut self, painted: Painted, ms: f64) -> Option<String> {
        if painted.rows > 0 || painted.listed {
            self.first_ms.get_or_insert(ms);
        }
        if painted.listed {
            self.all_ms.get_or_insert(ms);
        }
        let (true, Some(first), Some(all)) = (painted.done, self.first_ms, self.all_ms) else {
            return None;
        };
        Some(format!(
            "open first_rows_ms={first:.2} all_rows_ms={all:.2} sizes_ms={ms:.2} rows={}",
            painted.rows
        ))
    }
}

/// Times the frames that first show rows, all rows and all sizes, then prints
/// the times and quits.
pub fn open_bench_frame(shell: Entity<Shell>, mut bench: OpenBench, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        window.refresh();
        let elapsed = bench.start.elapsed();
        if let Some(error) = shell.read(cx).read_error() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        let painted = shell.read(cx).painted;
        if let Some(line) =
            painted.and_then(|painted| bench.see(painted, elapsed.as_secs_f64() * 1000.0))
        {
            println!("{line}");
            cx.quit();
        } else if elapsed > OPEN_TIMEOUT {
            eprintln!("the folder was never read");
            std::process::exit(1);
        } else {
            open_bench_frame(shell, bench, window);
        }
    });
}

/// The line `--bench-stage` prints: median times from selection to picture, the
/// first time each is seen and after, and the longest frame.
fn stage_summary(mut first_ms: Vec<f64>, mut cached_ms: Vec<f64>, worst_ms: f64) -> String {
    let median = |times: &mut Vec<f64>| {
        times.sort_by(f64::total_cmp);
        // Nearest rank, as in `summary`.
        let rank = times.len().div_ceil(2).max(1);
        times.get(rank - 1).copied().unwrap_or(0.0)
    };
    format!(
        "stage first_ms={:.2} cached_ms={:.2} worst_frame_ms={worst_ms:.2}",
        median(&mut first_ms),
        median(&mut cached_ms),
    )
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
pub struct Bench {
    started: Option<Instant>,
    last: Option<Instant>,
    frames_ms: Vec<f64>,
}

/// Scrolls one step per frame for `BENCH_TIME`, then prints the frame times and quits.
pub fn bench_frame(shell: Entity<Shell>, mut bench: Bench, window: &mut Window) {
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

#[derive(Default)]
pub struct StageBench {
    warmup: u32,
    /// Selections finished so far.
    step: usize,
    /// When the selection being waited for was made.
    selected: Option<Instant>,
    last: Option<Instant>,
    worst_ms: f64,
    first_ms: Vec<f64>,
    cached_ms: Vec<f64>,
}

/// Selects each picture in turn, `STAGE_ROUNDS` times over, timing each until a
/// frame has drawn it. Then prints the times and quits.
pub fn stage_bench_frame(shell: Entity<Shell>, mut bench: StageBench, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        // Every frame is drawn, so that their times mean something.
        window.refresh();
        if bench.warmup < STAGE_WARMUP {
            bench.warmup += 1;
            stage_bench_frame(shell, bench, window);
            return;
        }
        let now = Instant::now();
        if let Some(last) = bench.last.replace(now) {
            bench.worst_ms = bench.worst_ms.max((now - last).as_secs_f64() * 1000.0);
        }
        let pictures: Vec<(usize, PathBuf)> = {
            let tab = shell.read(cx).tabs.active();
            let rows = tab.rows().and_then(|rows| rows.as_ref().ok());
            rows.into_iter()
                .flat_map(|rows| rows.iter().enumerate())
                .filter_map(
                    |(ix, row)| match Target::of(tab.path(), Some(row), (1, 1)) {
                        Target::Picture(picture) => Some((ix, picture.path)),
                        _ => None,
                    },
                )
                .collect()
        };
        if pictures.is_empty() {
            eprintln!("no pictures to bench");
            cx.quit();
            return;
        }
        if let Some(selected) = bench.selected {
            let (_, path) = &pictures[bench.step % pictures.len()];
            if shell.read(cx).drawn.as_ref() == Some(path) {
                let time = (now - selected).as_secs_f64() * 1000.0;
                if bench.step < pictures.len() {
                    bench.first_ms.push(time);
                } else {
                    bench.cached_ms.push(time);
                }
                bench.step += 1;
                bench.selected = None;
            } else if now - selected > STAGE_TIMEOUT {
                eprintln!("{}: never reached the stage", path.display());
                cx.quit();
                return;
            }
        }
        if bench.selected.is_none() {
            if bench.step == pictures.len() * STAGE_ROUNDS {
                println!(
                    "{}",
                    stage_summary(bench.first_ms, bench.cached_ms, bench.worst_ms)
                );
                cx.quit();
                return;
            }
            let (ix, _) = pictures[bench.step % pictures.len()];
            shell.update(cx, |shell, cx| {
                shell.tabs.select(ix);
                cx.notify();
            });
            bench.selected = Some(now);
        }
        stage_bench_frame(shell, bench, window);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_bench_line() {
        let mut bench = OpenBench::starting_now();
        let painted = |rows, listed, done| Painted { rows, listed, done };
        assert_eq!(bench.see(painted(0, false, false), 1.0), None);
        assert_eq!(bench.see(painted(512, false, false), 2.0), None);
        assert_eq!(bench.see(painted(900, true, false), 3.0), None);
        assert_eq!(
            bench.see(painted(900, true, true), 4.5).as_deref(),
            Some("open first_rows_ms=2.00 all_rows_ms=3.00 sizes_ms=4.50 rows=900")
        );
    }

    #[test]
    fn stage_bench_line() {
        assert_eq!(
            stage_summary(vec![30.0, 10.0, 20.0, 40.0], vec![17.0, 16.0, 18.0], 33.456),
            "stage first_ms=20.00 cached_ms=17.00 worst_frame_ms=33.46"
        );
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
