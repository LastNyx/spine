//! `--bench-scroll`, `--bench-stage`, `--bench-open`, `--bench-select` and
//! `--bench-search`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Entity, Window};

use crate::preview;
use crate::preview_cache::Store;
use crate::stage::{Quality, Target};
use crate::ui::Shell;

const BENCH_TIME: Duration = Duration::from_secs(5);
/// Times `--bench-stage` selects each picture.
const STAGE_ROUNDS: usize = 5;
/// Frames `--bench-stage` lets the window settle before it starts.
const STAGE_WARMUP: u32 = 30;
const STAGE_TIMEOUT: Duration = Duration::from_secs(30);
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// How often `--bench-search` presses a key.
const KEY_EVERY: Duration = Duration::from_millis(60);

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

/// The line `--bench-select` prints.
fn select_summary(rows: usize, worst_ms: f64, settled_ms: f64) -> String {
    format!("select rows={rows} worst_frame_ms={worst_ms:.2} settled_ms={settled_ms:.2}")
}

#[derive(Default)]
pub struct SelectBench {
    warmup: u32,
    /// The first frame.
    opened: Option<Instant>,
    /// When all was selected.
    start: Option<Instant>,
    last: Option<Instant>,
    worst_ms: f64,
    /// The frame before found the selection settled, and has drawn it since.
    settled: bool,
}

/// Lets the folder settle, selects all of it and times the frames until the
/// stage shows the selection. Then prints the times and quits.
pub fn select_bench_frame(shell: Entity<Shell>, mut bench: SelectBench, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        // Every frame is drawn, so that their times mean something.
        window.refresh();
        let now = Instant::now();
        let last = bench.last.replace(now);
        let settled = shell.read(cx).selection_settled();
        match bench.start {
            None => {
                bench.warmup += 1;
                if now - *bench.opened.get_or_insert(now) > OPEN_TIMEOUT {
                    eprintln!("the folder never settled");
                    std::process::exit(1);
                }
                if bench.warmup > STAGE_WARMUP && settled {
                    // The time it takes to select is part of the next frame.
                    let start = Instant::now();
                    (bench.start, bench.last) = (Some(start), Some(start));
                    shell.update(cx, |shell, cx| {
                        shell.tabs.select_all();
                        cx.notify();
                    });
                }
            }
            Some(start) => {
                if let Some(last) = last {
                    bench.worst_ms = bench.worst_ms.max((now - last).as_secs_f64() * 1000.0);
                }
                if settled && bench.settled {
                    let rows = shell.read(cx).tabs.active().count();
                    let settled_ms = (now - start).as_secs_f64() * 1000.0;
                    println!("{}", select_summary(rows, bench.worst_ms, settled_ms));
                    cx.quit();
                    return;
                }
                bench.settled = settled;
                if now - start > OPEN_TIMEOUT {
                    eprintln!("the selection never settled");
                    std::process::exit(1);
                }
            }
        }
        select_bench_frame(shell, bench, window);
    });
}

/// The line `--bench-stage` prints: median times from selection to the first and
/// the sharp version of a picture not in memory, and to the sharp next one, and
/// the longest frame. With `--cold` there are two, told apart by `case`.
fn stage_summary(
    case: &str,
    mut small_ms: Vec<f64>,
    mut sharp_ms: Vec<f64>,
    mut next_ms: Vec<f64>,
    worst_ms: f64,
) -> String {
    let median = |times: &mut Vec<f64>| {
        times.sort_by(f64::total_cmp);
        // Nearest rank, as in `summary`.
        let rank = times.len().div_ceil(2).max(1);
        times.get(rank - 1).copied().unwrap_or(0.0)
    };
    format!(
        "stage{case} small_ms={:.2} sharp_ms={:.2} next_ms={:.2} worst_frame_ms={worst_ms:.2}",
        median(&mut small_ms),
        median(&mut sharp_ms),
        median(&mut next_ms),
    )
}

/// The line `--bench-search` prints: the times from a key press to the frame
/// that shows its results, the longest frame and the entries searched.
fn search_summary(
    mut answers_ms: Vec<f64>,
    worst_ms: f64,
    entries: usize,
    parts: [Vec<f64>; 3],
) -> String {
    // Nearest rank, as in `summary`.
    let median = |times: &mut Vec<f64>| {
        times.sort_by(f64::total_cmp);
        let at = times.len().div_ceil(2).max(1) - 1;
        times.get(at).copied().unwrap_or(0.0)
    };
    let [engine, queue, draw] = parts.map(|mut times| median(&mut times));
    answers_ms.sort_by(f64::total_cmp);
    let keys = answers_ms.len();
    let middle = median(&mut answers_ms);
    format!(
        "search keys={keys} answer_median_ms={middle:.2} answer_max_ms={:.2} worst_frame_ms={worst_ms:.2} index={entries} engine_ms={engine:.2} queue_ms={queue:.2} draw_ms={draw:.2}",
        answers_ms.last().copied().unwrap_or(0.0),
    )
}

/// When the query whose answer is shown ran.
#[derive(Clone, Copy)]
pub struct Answered {
    pub asked: u64,
    pub started: Instant,
    pub finished: Instant,
}

#[derive(Default)]
pub struct SearchBench {
    parts: [Vec<f64>; 3],
    /// Still to be typed.
    letters: VecDeque<char>,
    warmup: u32,
    opened: Option<Instant>,
    /// Entries in the index, once it is loaded and typing has begun.
    entries: Option<usize>,
    /// When the last key was pressed.
    pressed: Option<Instant>,
    /// Queries whose results no frame has shown yet, with their key press.
    waiting: Vec<(u64, Instant)>,
    answers_ms: Vec<f64>,
    last: Option<Instant>,
    worst_ms: f64,
}

impl SearchBench {
    pub fn new(words: &str) -> Self {
        SearchBench {
            letters: words.chars().collect(),
            ..SearchBench::default()
        }
    }

    /// Takes that the frame at `now` has shown the results of query `shown`,
    /// which answers the keys before it too.
    fn see(&mut self, shown: u64, now: Instant, answered: Option<Answered>) {
        let ms = |from: Instant, to: Instant| (to - from).as_secs_f64() * 1000.0;
        let pressed = self.waiting.iter().find(|&&(asked, _)| asked == shown);
        if let Some(&(_, pressed)) = pressed
            && let Some(answered) = answered.filter(|answered| answered.asked == shown)
        {
            let [engine, queue, draw] = &mut self.parts;
            engine.push(ms(answered.started, answered.finished));
            queue.push(ms(pressed, answered.started));
            draw.push(ms(answered.finished, now));
        }
        self.waiting.retain(|&(asked, pressed)| {
            if asked <= shown {
                self.answers_ms.push((now - pressed).as_secs_f64() * 1000.0);
            }
            asked > shown
        });
    }
}

/// Lets the index load, types the words a letter every `KEY_EVERY` and times
/// each until a frame has drawn its results. Then prints the times and quits.
pub fn search_bench_frame(shell: Entity<Shell>, mut bench: SearchBench, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        // Every frame is drawn, so that their times mean something.
        window.refresh();
        let now = Instant::now();
        let opened = *bench.opened.get_or_insert(now);
        let shell_now = shell.read(cx);
        if let Some(shown) = shell_now.answered_drawn {
            bench.see(shown, now, shell_now.answered);
        }
        if let Some(last) = bench.last.replace(now)
            && bench.pressed.is_some()
        {
            bench.worst_ms = bench.worst_ms.max((now - last).as_secs_f64() * 1000.0);
        }
        let Some(entries) = bench.entries else {
            bench.warmup += 1;
            if bench.warmup > STAGE_WARMUP {
                bench.entries = shell.read(cx).index_ready();
            }
            if bench.entries.is_none() && now - opened > OPEN_TIMEOUT {
                eprintln!("the index was never ready");
                std::process::exit(1);
            }
            search_bench_frame(shell, bench, window);
            return;
        };
        let due = bench
            .pressed
            .is_none_or(|pressed| now - pressed >= KEY_EVERY);
        if due && let Some(letter) = bench.letters.pop_front() {
            // The query it asks for is part of the time measured.
            let pressed = Instant::now();
            let asked = shell.update(cx, |shell, cx| {
                shell.bench_type(letter.encode_utf8(&mut [0; 4]), window, cx)
            });
            bench.waiting.extend(asked.map(|asked| (asked, pressed)));
            bench.pressed = Some(pressed);
        } else if bench.letters.is_empty() && bench.waiting.is_empty() {
            let answers = std::mem::take(&mut bench.answers_ms);
            println!(
                "{}",
                search_summary(
                    answers,
                    bench.worst_ms,
                    entries,
                    std::mem::take(&mut bench.parts),
                )
            );
            cx.quit();
            return;
        } else if bench
            .pressed
            .is_some_and(|pressed| now - pressed > OPEN_TIMEOUT)
        {
            eprintln!("the results never showed");
            std::process::exit(1);
        }
        search_bench_frame(shell, bench, window);
    });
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
    /// Pairs of pictures finished so far.
    step: usize,
    waiting: Option<Wait>,
    last: Option<Instant>,
    worst_ms: f64,
    small_ms: Vec<f64>,
    sharp_ms: Vec<f64>,
    next_ms: Vec<f64>,
    /// The pass with an empty preview store is done.
    was_cold: bool,
}

/// What `--bench-stage` is waiting for, since when.
#[derive(Clone, Copy)]
enum Wait {
    /// A picture with nothing in memory, and when its first version showed.
    Cold(Instant, Option<f64>),
    /// The pictures decoded ahead.
    Ahead(Instant),
    /// The next picture, sharp.
    Next(Instant),
}

/// Selects each picture in turn, `STAGE_ROUNDS` times over, first with nothing
/// in memory and then moving on to the next, timing each until a frame has drawn
/// it. Then prints the times and quits.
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
        if pictures.len() < 2 {
            eprintln!("not enough pictures to bench");
            cx.quit();
            return;
        }
        let pairs = pictures.len() - 1;
        let (from, to) = (bench.step % pairs, bench.step % pairs + 1);
        let since = |start: Instant| (now - start).as_secs_f64() * 1000.0;
        // Whether the last frame drew `ix`, and how sharp.
        let drawn = |ix: usize| {
            let drawn = shell.read(cx).drawn.as_ref();
            drawn
                .filter(|(path, _)| *path == pictures[ix].1)
                .map(|(_, quality)| *quality)
        };
        let mut select = None;
        // The first pass of `--cold`: the preview store is emptied each time.
        let cold = !shell.read(cx).warming;
        match bench.waiting {
            None if bench.step == pairs * STAGE_ROUNDS => {
                let case = match (cold, bench.was_cold) {
                    (true, _) => " cache=cold",
                    (false, true) => " cache=warm",
                    (false, false) => "",
                };
                println!(
                    "{}",
                    stage_summary(
                        case,
                        std::mem::take(&mut bench.small_ms),
                        std::mem::take(&mut bench.sharp_ms),
                        std::mem::take(&mut bench.next_ms),
                        bench.worst_ms
                    )
                );
                if !cold {
                    cx.quit();
                    return;
                }
                // Again, with every small version there.
                let cache = shell.read(cx).cache_home.clone();
                for (_, path) in &pictures {
                    preview::make_small(path, &cache);
                }
                shell.update(cx, |shell, _| shell.warming = true);
                bench.was_cold = true;
                bench.step = 0;
                bench.worst_ms = 0.0;
                bench.last = None;
            }
            // Nothing may still be writing to the store that is emptied.
            None if cold && !shell.read(cx).stage.is_idle() => {}
            None => {
                let mut start = now;
                if cold {
                    Store::under(&shell.read(cx).cache_home).trim(0);
                    // Emptying it is not part of the time measured.
                    start = Instant::now();
                    bench.last = Some(start);
                }
                shell.update(cx, |shell, cx| shell.clear_stage(window, cx));
                select = Some(from);
                bench.waiting = Some(Wait::Cold(start, None));
            }
            Some(Wait::Cold(start, mut small)) => {
                let quality = drawn(from);
                if quality.is_some() {
                    small.get_or_insert(since(start));
                }
                bench.waiting = Some(Wait::Cold(start, small));
                if let (Some(Quality::Sharp), Some(small)) = (quality, small) {
                    bench.small_ms.push(small);
                    bench.sharp_ms.push(since(start));
                    bench.waiting = Some(Wait::Ahead(now));
                }
            }
            Some(Wait::Ahead(_)) => {
                if shell.read(cx).stage.is_idle() {
                    select = Some(to);
                    bench.waiting = Some(Wait::Next(now));
                }
            }
            Some(Wait::Next(start)) => {
                if drawn(to) == Some(Quality::Sharp) {
                    bench.next_ms.push(since(start));
                    bench.step += 1;
                    bench.waiting = None;
                }
            }
        }
        if let Some(Wait::Cold(start, _) | Wait::Ahead(start) | Wait::Next(start)) = bench.waiting
            && now - start > STAGE_TIMEOUT
        {
            eprintln!("{}: never reached the stage", pictures[from].1.display());
            cx.quit();
            return;
        }
        if let Some(ix) = select {
            shell.update(cx, |shell, cx| {
                shell.tabs.select(pictures[ix].0);
                cx.notify();
            });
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
    fn select_bench_line() {
        assert_eq!(
            select_summary(100_000, 16.666, 250.0),
            "select rows=100000 worst_frame_ms=16.67 settled_ms=250.00"
        );
    }

    #[test]
    fn stage_bench_line() {
        assert_eq!(
            stage_summary(
                "",
                vec![30.0, 10.0, 20.0, 40.0],
                vec![17.0, 16.0, 18.0],
                vec![1.5],
                33.456
            ),
            "stage small_ms=20.00 sharp_ms=17.00 next_ms=1.50 worst_frame_ms=33.46"
        );
    }

    #[test]
    fn search_bench_line() {
        let parts = [vec![3.0, 1.0, 2.0], vec![0.5], Vec::new()];
        assert_eq!(
            search_summary(vec![30.0, 10.0, 20.0], 33.456, 6_468_927, parts),
            "search keys=3 answer_median_ms=20.00 answer_max_ms=30.00 worst_frame_ms=33.46 index=6468927 engine_ms=2.00 queue_ms=0.50 draw_ms=0.00"
        );
    }

    #[test]
    fn search_bench_splits_the_answer_time() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut bench = SearchBench::new("ab");
        bench.waiting = vec![(1, at(0)), (2, at(60))];
        let answered = Answered {
            asked: 2,
            started: at(63),
            finished: at(70),
        };
        bench.see(2, at(90), Some(answered));
        assert_eq!(bench.answers_ms, [90.0, 30.0]);
        // Only the query whose answer is shown has parts.
        assert_eq!(bench.parts, [vec![7.0], vec![3.0], vec![20.0]]);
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
