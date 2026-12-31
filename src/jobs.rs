//! The steps being done: one at a time per target drive, off the UI thread,
//! and what each step is. No GPUI types.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::clash::{Answer, Answers, Ask, From};
use crate::history::label;
use crate::mosaic::Touched;
use crate::naming;
use crate::ops::journal::{self, Unfinished};
use crate::ops::pack;
use crate::ops::plan::{Choice, Clash, Mode, plan};
use crate::ops::purge::Purged;
use crate::ops::rename_many::{Pair, net};
use crate::ops::run::{Report, run};
use crate::ops::trash::{Item, Trash};
use crate::ops::undo::{History, Left, Undone, Why};
use crate::ops::unpack;
use crate::ops::{Change, Control, Error, Identity, Outcome, Problem, ProblemKind, Progress};
use crate::same::Spares;
use crate::sizes::{self, Rebuilt};

/// Where a running step is, for the line that shows it.
#[derive(Debug)]
pub struct Status {
    pub id: u64,
    pub name: String,
    pub progress: Progress,
    pub paused: bool,
    pub running: Duration,
}

type Work<T> = Box<dyn FnOnce(&Control) -> T + Send>;

struct Queued<T> {
    id: u64,
    name: String,
    control: Arc<Control>,
    work: Work<T>,
}

struct Running {
    id: u64,
    name: String,
    control: Arc<Control>,
    since: Instant,
}

struct State<T> {
    /// A drive has a lane while its thread lives.
    lanes: HashMap<PathBuf, VecDeque<Queued<T>>>,
    running: Vec<Running>,
    done: Vec<T>,
    added: u64,
}

/// Steps in a lane per drive, each lane with a thread of its own while it has
/// any.
pub struct Jobs<T> {
    state: Arc<Mutex<State<T>>>,
}

impl<T> Default for Jobs<T> {
    fn default() -> Self {
        Jobs {
            state: Arc::new(Mutex::new(State {
                lanes: HashMap::new(),
                running: Vec::new(),
                done: Vec::new(),
                added: 0,
            })),
        }
    }
}

/// A step that panicked leaves what it held usable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn drain<T>(state: &Mutex<State<T>>, drive: &Path) {
    loop {
        let next = {
            let mut state = lock(state);
            let Some(next) = state.lanes.get_mut(drive).and_then(VecDeque::pop_front) else {
                state.lanes.remove(drive);
                return;
            };
            state.running.push(Running {
                id: next.id,
                name: next.name,
                control: next.control.clone(),
                since: Instant::now(),
            });
            (next.id, next.control, next.work)
        };
        let (id, control, work) = next;
        let done = catch_unwind(AssertUnwindSafe(|| work(&control)));
        if done.is_err() {
            log::error!("a step on {} failed: it panicked", drive.display());
        }
        let mut state = lock(state);
        state.running.retain(|running| running.id != id);
        state.done.extend(done.ok());
    }
}

impl<T: Send + 'static> Jobs<T> {
    /// Runs `work` once the steps before it on `drive` are over.
    pub fn add(
        &self,
        drive: PathBuf,
        name: String,
        work: impl FnOnce(&Control) -> T + Send + 'static,
    ) -> u64 {
        let mut state = lock(&self.state);
        state.added += 1;
        let id = state.added;
        let idle = !state.lanes.contains_key(&drive);
        state
            .lanes
            .entry(drive.clone())
            .or_default()
            .push_back(Queued {
                id,
                name,
                control: Arc::default(),
                work: Box::new(work),
            });
        if idle {
            let state = self.state.clone();
            std::thread::spawn(move || drain(&state, &drive));
        }
        id
    }

    pub fn running(&self) -> Vec<Status> {
        let state = lock(&self.state);
        state
            .running
            .iter()
            .map(|running| Status {
                id: running.id,
                name: running.name.clone(),
                progress: running.control.progress(),
                paused: running.control.is_paused(),
                running: running.since.elapsed(),
            })
            .collect()
    }

    pub fn waiting(&self) -> usize {
        lock(&self.state).lanes.values().map(VecDeque::len).sum()
    }

    /// Nothing runs, waits or is still to be told.
    pub fn idle(&self) -> bool {
        let state = lock(&self.state);
        state.lanes.is_empty() && state.done.is_empty()
    }

    /// Calls `with` on the control of each step, or of step `id` alone.
    fn controls(&self, id: Option<u64>, with: impl Fn(&Control)) {
        let state = lock(&self.state);
        let running = state.running.iter().map(|job| (job.id, &job.control));
        let waiting = state.lanes.values().flatten();
        running
            .chain(waiting.map(|job| (job.id, &job.control)))
            .filter(|(job, _)| id.is_none_or(|id| *job == id))
            .for_each(|(_, control)| with(control));
    }

    pub fn pause(&self, id: u64) {
        self.controls(Some(id), Control::pause);
    }

    pub fn resume(&self, id: u64) {
        self.controls(Some(id), Control::resume);
    }

    /// A step that waits still runs, to find itself cancelled and say so.
    pub fn cancel(&self, id: u64) {
        self.controls(Some(id), Control::cancel);
    }

    pub fn resume_all(&self) {
        self.controls(None, Control::resume);
    }

    pub fn cancel_all(&self) {
        self.controls(None, Control::cancel);
    }

    pub fn take_done(&self) -> Vec<T> {
        std::mem::take(&mut lock(&self.state).done)
    }
}

/// How a copy or move was asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum How {
    Copy,
    Move,
    /// A drag without keys: a move on the same drive, else a copy.
    Drag,
    /// A paste of copied items: what is in the folder already gets a twin.
    Paste,
}

/// What a step left to be told and shown.
#[derive(Debug, Default)]
pub struct Done {
    /// What did not go as asked, a line each, with the names.
    pub said: Option<String>,
    /// Clashes to be answered; nothing was changed for them.
    pub ask: Option<Box<Ask>>,
    /// Files that are no longer where they were.
    pub gone: Vec<PathBuf>,
    /// Sources of a move that are still there.
    pub left: Vec<PathBuf>,
    /// A file to select once it is listed.
    pub made: Option<PathBuf>,
    /// What a paste where its items are has made, to be selected.
    pub copies: Vec<PathBuf>,
    /// What was changed on disk, also by a step that was cancelled.
    pub touched: Touched,
    /// What a deleting for good did.
    pub purged: Option<Box<Purged>>,
}

impl Done {
    /// Nothing was done, and why.
    pub fn told(why: impl Into<String>) -> Done {
        Done {
            said: Some(why.into()),
            ..Done::default()
        }
    }
}

fn touched(changes: &[Change]) -> Touched {
    Touched::of(changes.iter().flat_map(Change::paths))
}

/// The longest of the `mounts` that holds `path`.
pub fn drive_of(path: &Path, mounts: &[PathBuf]) -> PathBuf {
    mounts
        .iter()
        .filter(|mount| path.starts_with(mount))
        .max_by_key(|mount| mount.as_os_str().len())
        .cloned()
        .unwrap_or_else(|| "/".into())
}

/// Whether anything is at `path`, a broken link too.
fn there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Whether a clash is an item meeting itself, through any links to its folder.
fn itself(clash: &Clash) -> bool {
    let folder = |path: &Path| {
        let meta = std::fs::metadata(path.parent()?).ok()?;
        Some((meta.dev(), meta.ino()))
    };
    clash.source.file_name() == clash.target.file_name()
        && folder(&clash.source).is_some_and(|from| Some(from) == folder(&clash.target))
}

/// The top entries a copy into `folder` has made.
fn made_in(folder: &Path, changes: &[Change]) -> Vec<PathBuf> {
    changes
        .iter()
        .filter_map(|change| match change {
            Change::Created { path, .. } | Change::CreatedDir { path, .. } => Some(path),
            Change::Moved { .. }
            | Change::RemovedSource { .. }
            | Change::RemovedDir { .. }
            | Change::Trashed { .. }
            | Change::Mode { .. } => None,
        })
        .filter(|path| path.parent() == Some(folder))
        .cloned()
        .collect()
}

/// The drive `folder` is on, through any links.
fn real_drive(folder: &Path, mounts: &[PathBuf]) -> PathBuf {
    let real = std::fs::canonicalize(folder);
    drive_of(real.as_deref().unwrap_or(folder), mounts)
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn trouble(problem: &Problem) -> String {
    let what = match &problem.kind {
        ProblemKind::Skipped => "is no file and was skipped".into(),
        ProblemKind::SourceChanged => "changed while it was read and was not copied".into(),
        ProblemKind::NotKept(what) => format!("could not keep {what}"),
        ProblemKind::SourceKept(why) => format!("was copied but not removed: {why}"),
        ProblemKind::Leftover => "is a temporary file that stayed".into(),
        ProblemKind::NoTrash(why) => format!("cannot go to the Trash and stays: {why}"),
        ProblemKind::LeftInTrash { file, reason } => {
            format!("is in the Trash at {}: {reason}", file.display())
        }
        ProblemKind::ModeKept(why) => format!("keeps its permissions: {why}"),
        ProblemKind::LeftOut(what) => what.clone(),
        ProblemKind::NotRenamed(why) => format!("was not renamed: {why}"),
        ProblemKind::Stays(why) => format!("stays: {why}"),
    };
    format!("{} {what}", name_of(&problem.path))
}

/// The error, then `first`, then every problem, a line each.
fn said(outcome: &Outcome, first: Vec<String>) -> Option<String> {
    let mut all = lines(outcome);
    let problems = all.split_off(usize::from(outcome.error.is_some()));
    all.extend(first);
    all.extend(problems);
    (!all.is_empty()).then(|| all.join("\n"))
}

/// The error and the problems of an outcome, a line each.
fn lines(outcome: &Outcome) -> Vec<String> {
    let error = outcome.error.as_ref().map(|error| match error {
        Error::Cancelled => "Cancelled; what was done stays".into(),
        error => error.to_string(),
    });
    error
        .into_iter()
        .chain(outcome.problems.iter().map(trouble))
        .collect()
}

fn left_alone(clashes: &[Clash]) -> Vec<String> {
    clashes
        .iter()
        .map(|clash| {
            let name = name_of(&clash.target);
            format!("{name} is already there and was left as it is")
        })
        .collect()
}

fn ran(report: &Report) -> Vec<String> {
    let mut all = lines(&report.outcome);
    all.extend(left_alone(&report.clashes));
    all
}

fn still_there(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| there(path)).cloned().collect()
}

fn gone_from(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| !there(path)).cloned().collect()
}

/// Where the history keeps its journals, for the log to name them.
static JOURNALS: OnceLock<PathBuf> = OnceLock::new();

pub fn journals_in(folder: PathBuf) {
    let _ = JOURNALS.set(folder);
}

/// The names of the journals this process made in `folder` since `stamp`,
/// which is how `Journal::create` starts a name.
fn journals_since(folder: &Path, stamp: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let process = std::process::id().to_string();
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.as_str() > stamp && name.split('-').nth(2) == Some(&process))
        .collect();
    names.sort();
    names
}

/// What is done with the journals at start: the steps that were cut off are
/// written to the log and returned, and old journals that are done with are
/// removed. Blocks: not for the UI thread.
pub fn at_start(folder: &Path) -> Vec<Unfinished> {
    let found = journal::unfinished(folder).unwrap_or_else(|error| {
        log::warn!("journals in {}: {error}", folder.display());
        Vec::new()
    });
    for step in &found {
        let name = name_of(&step.journal);
        log::warn!("cut off step, journal {name}: {}", step.lines().join(" "));
    }
    journal::prune(folder, SystemTime::now());
    found
}

/// "1 change", "2 changes".
fn counted(count: usize, noun: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{s}")
}

/// What the log is told of one step: a line at its start, one for each problem
/// and error, and one at its end.
struct Logged {
    kind: &'static str,
    since: Instant,
    journals: Vec<String>,
    changes: usize,
    problems: usize,
    result: &'static str,
}

impl Logged {
    fn start(
        kind: &'static str,
        sources: usize,
        into: Option<&Path>,
        journal: Option<&Path>,
    ) -> Logged {
        let journals: Vec<String> = journal.map(name_of).into_iter().collect();
        let into = into.map_or("-".into(), |into| into.display().to_string());
        let named = journals.first().map_or("-", String::as_str);
        let sources = counted(sources, "source");
        log::info!("step {kind}: started, {sources}, into {into}, journal {named}");
        Logged {
            kind,
            since: Instant::now(),
            journals,
            changes: 0,
            problems: 0,
            result: "done",
        }
    }

    /// Runs `act` with the history held, and notes the journals it made.
    fn held<T>(&mut self, history: &Mutex<History>, act: impl FnOnce(&mut History) -> T) -> T {
        let mut history = lock(history);
        self.with(&mut history, act)
    }

    fn with<T>(&mut self, history: &mut History, act: impl FnOnce(&mut History) -> T) -> T {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let stamp = format!("{:012}-{:09}", now.as_secs(), now.subsec_nanos());
        let out = act(history);
        if let Some(folder) = JOURNALS.get() {
            self.journals.extend(journals_since(folder, &stamp));
        }
        out
    }

    fn problem(&mut self, what: &str) {
        self.problems += 1;
        log::warn!("step {}: problem: {what}", self.kind);
    }

    fn error(&mut self, error: &Error) {
        if matches!(error, Error::Cancelled) {
            self.result = "cancelled";
        } else {
            self.result = "failed";
            log::error!("step {}: error: {error}", self.kind);
        }
    }

    fn outcome(&mut self, outcome: &Outcome) {
        self.changes += outcome.changes.len();
        if let Some(error) = &outcome.error {
            self.error(error);
        }
        for problem in &outcome.problems {
            self.problem(&format!("{}: {}", problem.path.display(), trouble(problem)));
        }
    }

    fn end(self) {
        let journals = if self.journals.is_empty() {
            "-".into()
        } else {
            self.journals.join(" ")
        };
        log::info!(
            "step {}: {}, {}, {}, {} ms, journal {journals}",
            self.kind,
            self.result,
            counted(self.changes, "change"),
            counted(self.problems, "problem"),
            self.since.elapsed().as_millis(),
        );
    }
}

/// Copies or moves `sources` into `folder`. While a clash has no answer that
/// still holds, nothing at all is done and the clashes are asked about.
#[allow(clippy::too_many_arguments)]
pub fn transfer(
    history: &Mutex<History>,
    sources: &[PathBuf],
    folder: &Path,
    how: How,
    mounts: &[PathBuf],
    answers: &Answers,
    trash: &Trash,
    control: &Control,
) -> Done {
    let mode = match how {
        How::Copy | How::Paste => Mode::Copy,
        How::Move => Mode::Move,
        How::Drag => {
            let into = real_drive(folder, mounts);
            let same = sources.iter().all(|source| {
                let above = source.parent().unwrap_or(source);
                real_drive(above, mounts) == into
            });
            if same { Mode::Move } else { Mode::Copy }
        }
    };
    let moving = mode == Mode::Move;
    let kind = if moving { "move" } else { "copy" };
    let failed = |error: Error| {
        let mut step = Logged::start(kind, sources.len(), Some(folder), None);
        step.error(&error);
        step.end();
        Done {
            said: Some(match error {
                Error::Cancelled => "Cancelled".into(),
                error => error.to_string(),
            }),
            left: if moving {
                still_there(sources)
            } else {
                Vec::new()
            },
            ..Done::default()
        }
    };
    let planned = control_first(control).and_then(|()| plan(sources, folder, mode, control));
    let plan = match planned {
        Ok(plan) => plan,
        Err(error) => return failed(error),
    };
    // A paste where an item is keeps both, and is not asked about. The answer
    // is kept, so that it is known again after the other clashes are answered.
    let mut answers = answers.clone();
    let mut twins = false;
    let mut clashes = Vec::new();
    for clash in &plan.clashes {
        let chosen = answers.get(&clash.source).map(|answer| answer.choice);
        let pasted = how == How::Paste || chosen == Some(Choice::Both);
        if mode == Mode::Copy && pasted && itself(clash) {
            twins = true;
            let answer = Answer {
                choice: Choice::Both,
                old: clash.old,
                new: clash.new,
            };
            answers.insert(clash.source.clone(), answer);
        } else {
            clashes.push(clash.clone());
        }
    }
    let answered = |clash: &Clash| {
        answers
            .get(&clash.source)
            .filter(|answer| answer.holds(clash))
    };
    if clashes.iter().any(|clash| answered(clash).is_none()) {
        let from = From::Transfer {
            sources: sources.to_vec(),
            folder: folder.into(),
            mode,
        };
        return Done {
            ask: Some(Box::new(Ask::new(from, clashes, answers.clone()))),
            left: if moving {
                still_there(sources)
            } else {
                Vec::new()
            },
            ..Done::default()
        };
    }
    let choices: HashMap<_, _> = plan
        .clashes
        .iter()
        .filter_map(|clash| Some((clash.source.clone(), answered(clash)?.choice)))
        .collect();
    let started = lock(history).start();
    let journal = match started {
        Ok(journal) => journal,
        Err(error) => return failed(error),
    };
    let mut step = Logged::start(kind, sources.len(), Some(folder), Some(journal.path()));
    let report = run(&plan, &choices, trash, journal, control);
    lock(history).record(&plan, &choices, &report);
    let clashes = left_alone(&report.clashes);
    step.outcome(&report.outcome);
    for clash in &clashes {
        step.problem(clash);
    }
    step.end();
    Done {
        said: said(&report.outcome, clashes),
        touched: touched(&report.outcome.changes),
        gone: if moving {
            gone_from(sources)
        } else {
            Vec::new()
        },
        left: if moving {
            still_there(sources)
        } else {
            Vec::new()
        },
        // Nothing is selected later, under the hands of who went on working.
        made: None,
        copies: if twins {
            made_in(&plan.folder, &report.outcome.changes)
        } else {
            Vec::new()
        },
        ask: None,
        purged: None,
    }
}

/// Where to go in the history.
#[derive(Clone, Copy, Debug)]
pub enum To {
    Undo,
    Redo,
    /// So many steps done.
    At(usize),
}

fn left_behind(undone: &Undone) -> Vec<String> {
    let mut all = lines(&undone.outcome);
    all.extend(left_lines(&undone.left));
    all
}

/// A line for each path an undo or redo left alone.
fn left_lines(left: &[Left]) -> Vec<String> {
    let line = |left: &Left| {
        let name = name_of(&left.path);
        match &left.why {
            Why::Changed => format!("{name} changed since and was left as it is"),
            Why::Missing => format!("{name} is not there any more"),
            Why::Taken => format!("{name} stays: where it was is in use"),
            Why::NotEmpty => format!("{name} stays: it holds something now"),
            Why::Purged => format!("{name} was deleted for good"),
            Why::Failed(why) => format!("{name} stays: {why}"),
        }
    };
    left.iter().map(line).collect()
}

/// Undoes or does again until `to`, and stops at the first step that does not
/// go as asked. A step done again that meets a clash without an answer is
/// asked about first.
pub fn travel(
    history: &Mutex<History>,
    to: To,
    answers: &Answers,
    trash: &Trash,
    control: &Control,
) -> Done {
    let mut history = lock(history);
    let target = match to {
        To::Undo => history.position().saturating_sub(1),
        To::Redo => history.position() + 1,
        To::At(position) => position,
    };
    let target = target.min(history.steps().len());
    let kind = if target < history.position() {
        "undo"
    } else {
        "redo"
    };
    let mut step = Logged::start(kind, history.position().abs_diff(target), None, None);
    let mut told = Vec::new();
    let mut changed = Touched::default();
    while history.position() > target {
        // Taken before: an undo that is cancelled keeps only the rest.
        changed.add(history.steps()[history.position() - 1].paths());
        let Some(undone) = step.with(&mut history, |history| history.undo(trash, control)) else {
            break;
        };
        changed.add(undone.outcome.changes.iter().flat_map(Change::paths));
        step.outcome(&undone.outcome);
        // Of these lines, those after the outcome's own are of what was left.
        for left in left_behind(&undone)
            .iter()
            .skip(lines(&undone.outcome).len())
        {
            step.problem(left);
        }
        told.extend(left_behind(&undone));
        if !undone.complete() || !told.is_empty() {
            break;
        }
    }
    while history.position() < target && told.is_empty() {
        let position = history.position();
        let what = label(&history.steps()[position].action);
        let mut redo = match history.prepare_redo(control) {
            Some(Ok(redo)) => redo,
            Some(Err(error)) => {
                step.error(&error);
                told.push(format!("Not done again: {what}: {error}"));
                break;
            }
            None => break,
        };
        let mut unanswered = false;
        for clash in &redo.ask {
            match answers.get(&clash.source).filter(|a| a.holds(clash)) {
                Some(answer) => {
                    redo.choices.insert(clash.source.clone(), answer.choice);
                }
                // A twin of an item changed since it was pasted.
                None if itself(clash) => {
                    redo.choices.insert(clash.source.clone(), Choice::Both);
                }
                None => unanswered = true,
            }
        }
        if unanswered {
            let from = From::Redo { position, target };
            step.end();
            return Done {
                ask: Some(Box::new(Ask::new(from, redo.ask, answers.clone()))),
                touched: changed,
                ..Done::default()
            };
        }
        // Taken before: once done again, the step is no longer the next.
        let passed = history.steps()[position].gone_for_good();
        let gone = left_lines(&history.passed_over());
        let Some(report) = step.with(&mut history, |history| history.redo(redo, trash, control))
        else {
            break;
        };
        if passed {
            for left in &gone {
                step.problem(left);
            }
            told.extend(gone);
            break;
        }
        changed.add(report.outcome.changes.iter().flat_map(Change::paths));
        step.outcome(&report.outcome);
        for clash in left_alone(&report.clashes) {
            step.problem(&clash);
        }
        told.extend(ran(&report));
        let stayed = history.position() == position;
        if stayed && told.is_empty() {
            told.push(format!("Nothing changed, so not done again: {what}"));
        }
        // Of a step partly gone, what the run left alone, as undo names it.
        for left in &gone {
            step.problem(left);
        }
        told.extend(gone);
        if stayed {
            break;
        }
    }
    step.end();
    Done {
        said: (!told.is_empty()).then(|| told.join("\n")),
        touched: changed,
        ..Done::default()
    }
}

/// Puts items of the Trash back, as one step.
pub fn put_back(
    history: &Mutex<History>,
    items: &[Item],
    trash: &Trash,
    control: &Control,
) -> Done {
    let mut step = Logged::start("put back", items.len(), None, None);
    let out = step.held(history, |history| history.restore(items, trash, control));
    step.outcome(&out);
    step.end();
    // A name that was taken meanwhile gets a number, which is to be told.
    let renamed = out.changes.iter().filter_map(|change| {
        let Change::Moved { from, path, .. } = change else {
            return None;
        };
        let item = items.iter().find(|item| item.file == *from)?;
        (item.original != *path).then(|| {
            let (was, now) = (name_of(&item.original), name_of(path));
            format!("{was} was put back as {now}: the name was taken")
        })
    });
    let renamed = renamed.collect();
    Done {
        said: said(&out, renamed),
        touched: touched(&out.changes),
        ..Done::default()
    }
}

/// A step cancelled while it waited does not even look.
fn control_first(control: &Control) -> Result<(), Error> {
    if control.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

pub fn rename(history: &Mutex<History>, from: &Path, name: &str, control: &Control) -> Done {
    let mut step = Logged::start("rename", 1, from.parent(), None);
    let out = step.held(history, |history| {
        history.rename(from, OsStr::new(name), control)
    });
    step.outcome(&out);
    step.end();
    if out.changes.is_empty() {
        return Done {
            said: said(&out, Vec::new()),
            ..Done::default()
        };
    }
    Done {
        said: said(&out, Vec::new()),
        touched: touched(&out.changes),
        gone: vec![from.into()],
        made: Some(from.with_file_name(name)),
        ..Done::default()
    }
}

/// Renames items of `folder` together. What has its new name is to be picked.
pub fn rename_many(
    history: &Mutex<History>,
    folder: &Path,
    pairs: Vec<Pair>,
    control: &Control,
) -> Done {
    let mut step = Logged::start("rename", pairs.len(), Some(folder), None);
    let out = step.held(history, |history| {
        history.rename_many(folder, pairs, control)
    });
    step.outcome(&out);
    step.end();
    let (mut from, mut to) = (Vec::new(), Vec::new());
    for change in net(&out.changes) {
        if let Change::Moved {
            from: old, path, ..
        } = change
        {
            from.push(old);
            to.push(path);
        }
    }
    Done {
        said: said(&out, Vec::new()),
        touched: touched(&out.changes),
        gone: gone_from(&from),
        copies: to,
        ..Done::default()
    }
}

pub fn new_folder(history: &Mutex<History>, folder: &Path, control: &Control) -> Done {
    // Another program may take the name between the look and the making.
    let mut step = Logged::start("new folder", 0, Some(folder), None);
    for again in (0..3).rev() {
        let path = naming::new_folder(folder, there);
        let out = step.held(history, |history| history.new_folder(&path, control));
        if again > 0 && matches!(out.error, Some(Error::Exists(_))) {
            continue;
        }
        step.outcome(&out);
        step.end();
        return Done {
            said: said(&out, Vec::new()),
            touched: touched(&out.changes),
            made: (!out.changes.is_empty()).then_some(path),
            ..Done::default()
        };
    }
    Done::default()
}

/// Unpacks `archive` beside itself, as one step. The history is not held
/// while it runs, which may be long.
pub fn unpack(history: &Mutex<History>, archive: &Path, control: &Control) -> Done {
    extracted(history, archive, None, control)
}

/// `unpack` of an archive that may be locked, with the password typed. Of
/// `several` archives with one password each is a step of its own, and one
/// that is refused is named.
#[cfg_attr(not(test), allow(dead_code))]
pub fn unpack_locked(
    history: &Mutex<History>,
    archive: &Path,
    secret: &unpack::Secret,
    several: bool,
    control: &Control,
) -> Done {
    let mut done = extracted(history, archive, Some(secret), control);
    // What was made says of itself which it is from.
    if several && done.made.is_none() {
        let name = name_of(archive);
        done.said = done.said.map(|why| format!("{name}: {why}"));
    }
    done
}

fn extracted(
    history: &Mutex<History>,
    archive: &Path,
    secret: Option<&unpack::Secret>,
    control: &Control,
) -> Done {
    let mut step = Logged::start("extract", 1, archive.parent(), None);
    let journal = match step.held(history, |history| history.start()) {
        Ok(journal) => journal,
        Err(error) => {
            step.error(&error);
            step.end();
            return Done::told(error.to_string());
        }
    };
    let (out, asked) = unpack::unpack(archive, secret, journal, control);
    step.held(history, |history| {
        history.record_unpack(archive, asked, &out.changes)
    });
    step.outcome(&out);
    step.end();
    Done {
        said: match out.error {
            // Nothing of it stays, unlike what other steps had done.
            Some(Error::Cancelled) => Some("Cancelled; nothing was extracted".into()),
            _ => said(&out, Vec::new()),
        },
        touched: touched(&out.changes),
        made: out.changes.first().map(|change| change.path().into()),
        ..Done::default()
    }
}

/// Packs `sources`, all in one folder, into `archive` beside them, as one
/// step. The history is not held while it runs, which may be long.
pub fn pack(
    history: &Mutex<History>,
    sources: &[PathBuf],
    archive: &Path,
    kind: pack::Kind,
    control: &Control,
) -> Done {
    let mut step = Logged::start("compress", sources.len(), archive.parent(), None);
    let journal = match step.held(history, |history| history.start()) {
        Ok(journal) => journal,
        Err(error) => {
            step.error(&error);
            step.end();
            return Done::told(error.to_string());
        }
    };
    let out = pack::pack(sources, archive, kind, journal, control);
    step.held(history, |history| {
        history.record_pack(sources, archive, kind, &out.changes)
    });
    step.outcome(&out);
    step.end();
    Done {
        said: match out.error {
            // Nothing of it stays, unlike what other steps had done.
            Some(Error::Cancelled) => Some("Cancelled; no archive was made".into()),
            _ => said(&out, Vec::new()),
        },
        touched: touched(&out.changes),
        made: out.changes.first().map(|change| change.path().into()),
        ..Done::default()
    }
}

/// Switches permission bits on and off, as one step.
pub fn permissions(
    history: &Mutex<History>,
    items: Vec<(PathBuf, Identity)>,
    add: u32,
    remove: u32,
    control: &Control,
) -> Done {
    let mut step = Logged::start("permissions", items.len(), None, None);
    let out = step.held(history, |history| {
        history.permissions(items, add, remove, control)
    });
    step.outcome(&out);
    step.end();
    Done {
        said: said(&out, Vec::new()),
        touched: touched(&out.changes),
        ..Done::default()
    }
}

pub fn trash(
    history: &Mutex<History>,
    paths: &[PathBuf],
    trash: &Trash,
    control: &Control,
) -> Done {
    let mut step = Logged::start("trash", paths.len(), None, None);
    let out = step.held(history, |history| history.trash(paths, trash, control));
    step.outcome(&out);
    step.end();
    Done {
        said: said(&out, Vec::new()),
        touched: touched(&out.changes),
        gone: gone_from(paths),
        ..Done::default()
    }
}

/// Moves the spare copies of `groups` to the Trash, as one step. Each is
/// looked at and compared with the kept copy right before it goes; one that
/// may not go stays, and is said.
pub fn trash_spares(
    history: &Mutex<History>,
    groups: &[Spares],
    trash: &Trash,
    control: &Control,
) -> Done {
    let paths: Vec<PathBuf> = groups
        .iter()
        .flat_map(|group| &group.spares)
        .map(|spare| spare.path.clone())
        .collect();
    let mut step = Logged::start("trash", paths.len(), None, None);
    let out = step.held(history, |history| {
        history.trash_spares(groups.to_vec(), trash, control)
    });
    step.outcome(&out);
    step.end();
    Done {
        said: said(&out, Vec::new()),
        touched: touched(&out.changes),
        gone: gone_from(&paths),
        ..Done::default()
    }
}

/// Moves the folders a build makes again to the Trash, as one step. Each is
/// looked at once more first: one that is not there, is no longer the same
/// folder, or is not rebuildable now stays, and is said.
pub fn trash_rebuilt(
    history: &Mutex<History>,
    items: &[Rebuilt],
    home: Option<&Path>,
    trash: &Trash,
    control: &Control,
) -> Done {
    let mut step = Logged::start("trash", items.len(), None, None);
    let mut paths = Vec::new();
    let mut left = Vec::new();
    for item in items {
        match sizes::still_rebuildable(item, home) {
            Ok(()) => paths.push(item.path.clone()),
            Err(why) => {
                let line = format!("{} {why}", name_of(&item.path));
                step.problem(&line);
                left.push(line);
            }
        }
    }
    if paths.is_empty() {
        step.end();
        return Done {
            said: (!left.is_empty()).then(|| left.join("\n")),
            ..Done::default()
        };
    }
    let out = step.held(history, |history| history.trash(&paths, trash, control));
    step.outcome(&out);
    step.end();
    Done {
        said: said(&out, left),
        touched: touched(&out.changes),
        gone: gone_from(&paths),
        ..Done::default()
    }
}

/// Deletes items of the Trash for good. The history is held, so that no undo
/// runs meanwhile, but this is not a step of it and cannot be undone.
pub fn purge(history: &Mutex<History>, items: &[Item], trash: &Trash, control: &Control) -> Done {
    let mut step = Logged::start("delete for good", items.len(), None, None);
    let purged = step.held(history, |history| {
        let purged = trash.purge_items(items, control);
        history.purged(&purged.gone);
        purged
    });
    step.changes = purged.gone.len();
    let mut said = Vec::new();
    if !purged.cancelled.is_empty() {
        step.error(&Error::Cancelled);
        said.push("Cancelled; what was done stays".into());
    }
    let kept = purged.kept.iter().map(|(item, why)| {
        let name = name_of(&item.original);
        (&item.file, format!("{name} was not deleted: {why}"))
    });
    let untidy = purged
        .untidy
        .iter()
        .map(|(path, why)| (path, format!("{}: {why}", name_of(path))));
    for (path, line) in kept.chain(untidy) {
        step.problem(&format!("{}: {line}", path.display()));
        said.push(line);
    }
    step.end();
    // An item that was not deleted may have lost a part.
    let changed = purged
        .gone
        .iter()
        .chain(purged.kept.iter().map(|(item, _)| item))
        .chain(&purged.cancelled)
        .flat_map(|item| [item.file.as_path(), item.info.as_path()]);
    Done {
        said: (!said.is_empty()).then(|| said.join("\n")),
        touched: Touched::of(changed),
        gone: purged.gone.iter().map(|item| item.file.clone()).collect(),
        purged: Some(Box::new(purged)),
        ..Done::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clash::Duel;
    use std::fs;
    use std::sync::mpsc;

    fn wait<T: Send + 'static>(jobs: &Jobs<T>, count: usize) -> Vec<T> {
        let mut all = Vec::new();
        for _ in 0..1000 {
            all.extend(jobs.take_done());
            if all.len() >= count {
                return all;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{} of {count} steps done", all.len());
    }

    #[test]
    fn log_steps_child_process() {
        use crate::log_file::tests::child_task;
        let Some((task, root)) = child_task() else {
            return;
        };
        if task != "steps" {
            return;
        }
        crate::log_file::install();
        crate::log_file::start(Some(root.join("log")));
        journals_in(root.join("journal"));
        let history = Mutex::new(History::new(root.join("journal")));
        let control = Control::default();
        let trash = Trash::new(root.join("data"), vec![PathBuf::from("/")], 0);
        let copy = |control: &Control| {
            transfer(
                &history,
                &[root.join("from/a")],
                &root.join("to"),
                How::Copy,
                &[],
                &Answers::new(),
                &trash,
                control,
            )
        };
        copy(&control);
        travel(&history, To::Undo, &Answers::new(), &trash, &control);
        rename(&history, &root.join("from/a"), "new\nline", &control);
        rename(&history, &root.join("from/none"), "b", &control);
        let cancelled = Control::default();
        cancelled.cancel();
        copy(&cancelled);
        crate::log_file::end();
    }

    #[test]
    fn log_steps_are_written_with_their_end_and_journal() {
        use crate::log_file::tests::{child, texts};
        let t = Temp::new();
        t.file("from/a", "a");
        fs::create_dir(t.at("to")).unwrap();
        let test = "jobs::tests::log_steps_child_process";
        assert!(child(test, "steps", &t.0).status().unwrap().success());
        let text = &texts(&t.at("log"))[0];
        let steps: Vec<&str> = text
            .lines()
            .filter_map(|line| Some(line.split_once("] step ")?.1))
            .collect();
        let to = t.at("to").display().to_string();
        let started = format!("copy: started, 1 source, into {to}, journal 0");
        assert!(steps[0].starts_with(&started), "{text}");
        let ends: Vec<&str> = steps
            .iter()
            .filter(|step| step.contains(" change"))
            .copied()
            .collect();
        let expected = [
            "copy: done, 1 change, 0 problems, ",
            "undo: done, ",
            "rename: done, 1 change, 0 problems, ",
            "rename: failed, 0 changes, 0 problems, ",
            "copy: cancelled, 0 changes, 0 problems, ",
        ];
        assert_eq!(ends.len(), expected.len(), "{text}");
        for (end, start) in ends.iter().zip(expected) {
            assert!(end.starts_with(start), "{end}");
        }
        // The first three made a journal each, and are named by it.
        for end in &ends[..3] {
            let name = end.rsplit_once("journal ").unwrap().1;
            assert!(t.at("journal").join(name).is_file(), "{end}");
        }
        assert!(text.lines().all(|line| line.starts_with("20")), "{text}");
        let errors = |line: &&str| line.contains(" ERROR ") && line.contains("rename: error: ");
        assert_eq!(text.lines().filter(errors).count(), 1, "{text}");
    }

    #[test]
    fn purge_is_no_step_of_the_history() {
        let t = Temp::new();
        let marker = t.file("data/marker", "keep me");
        let a = t.file("a", "a");
        let history = t.history();
        let (control, trashed) = (Control::default(), t.trash());
        trash(&history, std::slice::from_ref(&a), &trashed, &control);
        let items = trashed.list().items;
        let done = purge(&history, &items, &trashed, &control);
        assert_eq!(done.said, None);
        assert_eq!(done.gone, [items[0].file.clone()]);
        assert_eq!(done.purged.unwrap().bytes, 1);
        // Only the move to the Trash is in the history.
        assert_eq!(history.lock().unwrap().steps().len(), 1);
        assert!(trashed.list().items.is_empty());
        assert_eq!(fs::read_to_string(marker).unwrap(), "keep me");
    }

    #[test]
    fn empty_trash_redo_passes_over_a_step_deleted_for_good() {
        let t = Temp::new();
        let a = t.file("a", "old");
        let history = t.history();
        let (control, trashed) = (Control::default(), t.trash());
        trash(&history, std::slice::from_ref(&a), &trashed, &control);
        purge(&history, &trashed.list().items, &trashed, &control);
        let go = |to| travel(&history, to, &Answers::new(), &trashed, &control);
        let said = Some("a was deleted for good".to_string());
        assert_eq!(go(To::Undo).said, said);
        assert_eq!(history.lock().unwrap().position(), 0);
        // Something else has the path now: the step is not run on it.
        fs::write(&a, "new").unwrap();
        assert_eq!(go(To::Redo).said, said);
        assert_eq!(history.lock().unwrap().position(), 1);
        assert_eq!(fs::read_to_string(&a).unwrap(), "new");
        assert!(trashed.list().items.is_empty());
        // And back again, as often as wanted.
        assert_eq!(go(To::Undo).said, said);
        assert_eq!(history.lock().unwrap().position(), 0);
        assert_eq!(fs::read_to_string(&a).unwrap(), "new");
    }

    #[test]
    fn empty_trash_redo_names_what_is_gone_from_a_step_partly_done_again() {
        let t = Temp::new();
        let a = t.file("a", "a");
        let b = t.file("b", "b");
        let history = t.history();
        let (control, trashed) = (Control::default(), t.trash());
        trash(&history, &[a.clone(), b.clone()], &trashed, &control);
        let mut items = trashed.list().items;
        items.retain(|item| item.original == a);
        purge(&history, &items, &trashed, &control);
        let go = |to| travel(&history, to, &Answers::new(), &trashed, &control);
        let said = Some("a was deleted for good".to_string());
        assert_eq!(go(To::Undo).said, said);
        assert_eq!(go(To::Redo).said, said);
        assert_eq!(history.lock().unwrap().position(), 1);
        assert!(!b.exists());
    }

    #[test]
    fn log_counts_of_one_are_singular() {
        assert_eq!(counted(0, "source"), "0 sources");
        assert_eq!(counted(1, "source"), "1 source");
        assert_eq!(counted(2, "change"), "2 changes");
    }

    #[test]
    fn cut_off_child_process() {
        use crate::log_file::tests::child_task;
        let Some((task, root)) = child_task() else {
            return;
        };
        if task != "cut off" {
            return;
        }
        crate::log_file::install();
        crate::log_file::start(Some(root.join("log")));
        assert_eq!(at_start(&root.join("journal")).len(), 1);
        crate::log_file::end();
    }

    #[test]
    fn cut_off_step_is_written_to_the_log_with_its_journal() {
        use crate::log_file::tests::{child, texts};
        let t = Temp::new();
        // Created and dropped without its closing line.
        let journal = crate::ops::journal::Journal::create(&t.at("journal")).unwrap();
        let name = name_of(journal.path());
        drop(journal);
        let test = "jobs::tests::cut_off_child_process";
        assert!(child(test, "cut off", &t.0).status().unwrap().success());
        let text = &texts(&t.at("log"))[0];
        assert!(
            text.contains(&format!("cut off step, journal {name}: ")),
            "{text}"
        );
    }

    #[test]
    fn one_step_runs_per_drive_and_others_wait() {
        let jobs = Jobs::default();
        assert!(jobs.idle());
        let (started, starts) = mpsc::channel();
        let add = |drive: &str, name: &'static str| {
            let (go, gate) = mpsc::channel::<()>();
            let started = started.clone();
            let id = jobs.add(drive.into(), name.into(), move |_| {
                started.send(name).unwrap();
                gate.recv().unwrap();
                name
            });
            (id, go)
        };
        let (_, a) = add("/one", "a");
        let (_, b) = add("/one", "b");
        let (_, c) = add("/two", "c");
        let mut first = [starts.recv().unwrap(), starts.recv().unwrap()];
        first.sort();
        assert_eq!(first, ["a", "c"]);
        assert_eq!((jobs.running().len(), jobs.waiting()), (2, 1));
        assert!(starts.try_recv().is_err());
        a.send(()).unwrap();
        assert_eq!(starts.recv().unwrap(), "b");
        b.send(()).unwrap();
        c.send(()).unwrap();
        let mut done = wait(&jobs, 3);
        done.sort();
        assert_eq!(done, ["a", "b", "c"]);
        assert!(jobs.idle());
    }

    #[test]
    fn a_step_is_paused_resumed_and_cancelled_also_while_it_waits() {
        let jobs = Jobs::default();
        let (go, gate) = mpsc::channel::<()>();
        let (started, starts) = mpsc::channel();
        let first = jobs.add("/".into(), "first".into(), move |_| {
            started.send(()).unwrap();
            gate.recv().unwrap();
            false
        });
        let second = jobs.add("/".into(), "second".into(), |control| {
            // Cancelled before it started.
            control.is_cancelled()
        });
        starts.recv().unwrap();
        jobs.pause(first);
        assert!(jobs.running()[0].paused);
        jobs.resume(first);
        assert!(!jobs.running()[0].paused);
        jobs.cancel(second);
        go.send(()).unwrap();
        assert_eq!(wait(&jobs, 2), [false, true]);
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Temp {
            static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = MADE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let name = format!("spine-jobs-{}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir(&dir).unwrap();
            Temp(fs::canonicalize(dir).unwrap())
        }

        fn at(&self, path: &str) -> PathBuf {
            self.0.join(path)
        }

        fn history(&self) -> Mutex<History> {
            Mutex::new(History::new(self.at("journal")))
        }

        fn trash(&self) -> Trash {
            let uid = fs::metadata("/proc/self").unwrap().uid();
            Trash::new(self.at("data"), vec![PathBuf::from("/")], uid)
        }

        fn file(&self, path: &str, text: &str) -> PathBuf {
            let path = self.at(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    /// Every entry below `path` with what it holds.
    fn tree(path: &Path) -> Vec<(PathBuf, String)> {
        let mut all = Vec::new();
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                all.push((path.clone(), String::new()));
                all.extend(tree(&path));
            } else {
                all.push((path.clone(), fs::read_to_string(&path).unwrap()));
            }
        }
        all.sort();
        all
    }

    fn move_with(t: &Temp, history: &Mutex<History>, answers: &Answers) -> Done {
        transfer(
            history,
            &[t.at("from/a"), t.at("from/b")],
            &t.at("to"),
            How::Move,
            &[],
            answers,
            &t.trash(),
            &Control::default(),
        )
    }

    #[test]
    fn a_clash_is_asked_about_and_until_then_nothing_changes() {
        let t = Temp::new();
        t.file("from/a", "new a");
        t.file("from/b", "new b");
        t.file("to/b", "old b");
        let before = tree(&t.0);
        let history = t.history();
        let done = move_with(&t, &history, &Answers::new());
        let duel = Duel::new(*done.ask.unwrap());
        assert_eq!(duel.left(), 1);
        assert_eq!(done.left.len(), 2);
        // Escape: the question is dropped, with or without choices made.
        drop(duel);
        assert_eq!(tree(&t.0), before);
        assert!(history.lock().unwrap().steps().is_empty());
    }

    #[test]
    fn answered_clashes_run_and_a_version_that_changed_is_asked_again() {
        let t = Temp::new();
        t.file("from/a", "new a");
        t.file("from/b", "new b");
        t.file("to/b", "old b");
        let history = t.history();
        let mut duel = Duel::new(*move_with(&t, &history, &Answers::new()).ask.unwrap());
        assert!(duel.choose(Choice::Take));
        let answers = duel.answers().unwrap();
        t.file("to/b", "written meanwhile");
        let again = move_with(&t, &history, &answers);
        assert_eq!(Duel::new(*again.ask.unwrap()).left(), 1);
        assert!(t.at("from/a").exists());

        let mut duel = Duel::new(*move_with(&t, &history, &answers).ask.unwrap());
        duel.choose(Choice::Take);
        let done = move_with(&t, &history, &duel.answers().unwrap());
        assert_eq!((done.said, done.left), (None, Vec::new()));
        assert_eq!(fs::read_to_string(t.at("to/b")).unwrap(), "new b");
        assert_eq!(history.lock().unwrap().steps().len(), 1);
    }

    #[test]
    fn travel_goes_to_a_position_and_back_and_asks_for_new_clashes() {
        let t = Temp::new();
        let a = t.file("from/a", "new a");
        fs::create_dir(t.at("to")).unwrap();
        let history = t.history();
        let control = Control::default();
        let trash = t.trash();
        new_folder(&history, &t.0, &control);
        transfer(
            &history,
            std::slice::from_ref(&a),
            &t.at("to"),
            How::Copy,
            &[],
            &Answers::new(),
            &trash,
            &control,
        );
        let go = |to, answers: &Answers| travel(&history, to, answers, &trash, &control);
        assert_eq!(go(To::At(0), &Answers::new()).said, None);
        assert!(!t.at("to/a").exists() && !t.at("New folder").exists());
        t.file("to/a", "in the way");
        let done = go(To::At(2), &Answers::new());
        assert_eq!(history.lock().unwrap().position(), 1);
        let ask = *done.ask.unwrap();
        assert!(matches!(
            ask.from,
            From::Redo {
                position: 1,
                target: 2
            }
        ));
        let mut duel = Duel::new(ask);
        duel.choose(Choice::Both);
        let done = go(To::At(2), &duel.answers().unwrap());
        assert_eq!((done.said, done.ask.is_none()), (None, true));
        assert_eq!(fs::read_to_string(t.at("to/a (2)")).unwrap(), "new a");
        assert_eq!(history.lock().unwrap().position(), 2);
    }

    #[test]
    fn an_undo_names_every_file_it_leaves() {
        let t = Temp::new();
        let names = ["a", "b", "c"];
        let sources: Vec<_> = names.iter().map(|n| t.file(n, n)).collect();
        fs::create_dir(t.at("to")).unwrap();
        let history = t.history();
        let (control, trash) = (Control::default(), t.trash());
        transfer(
            &history,
            &sources,
            &t.at("to"),
            How::Copy,
            &[],
            &Answers::new(),
            &trash,
            &control,
        );
        for name in names {
            t.file(&format!("to/{name}"), "edited since");
        }
        let done = travel(&history, To::Undo, &Answers::new(), &trash, &control);
        let said = done.said.unwrap();
        assert_eq!(said.lines().count(), 3);
        for name in names {
            assert!(said.contains(&format!("{name} changed since")), "{said}");
        }
    }

    #[test]
    fn a_put_back_is_a_step_that_undoes_to_a_listed_trash_item() {
        let t = Temp::new();
        let a = t.file("in/a", "a");
        let history = t.history();
        let (control, trashed) = (Control::default(), t.trash());
        trash(&history, std::slice::from_ref(&a), &trashed, &control);
        let items = trashed.list().items;
        assert_eq!(put_back(&history, &items, &trashed, &control).said, None);
        assert_eq!(fs::read_to_string(&a).unwrap(), "a");
        let go = |to| travel(&history, to, &Answers::new(), &trashed, &control);
        // A cancelled undo leaves the step done, to be undone later.
        let cancelled = Control::default();
        cancelled.cancel();
        travel(&history, To::Undo, &Answers::new(), &trashed, &cancelled);
        assert!(a.exists());
        assert_eq!(history.lock().unwrap().position(), 2);
        for _ in 0..2 {
            assert_eq!(go(To::Undo).said, None);
            assert!(!a.exists());
            // In the Trash again, where it can be seen.
            let listed = trashed.list().items;
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].original, a);
            assert_eq!(go(To::Redo).said, None);
            assert!(a.exists() && trashed.list().items.is_empty());
        }
        // Back past the put back and the step that trashed it.
        assert_eq!(go(To::At(0)).said, None);
        assert_eq!(fs::read_to_string(&a).unwrap(), "a");
        assert!(trashed.list().items.is_empty());
    }

    #[test]
    fn a_put_back_beside_a_taken_name_says_which() {
        let t = Temp::new();
        let a = t.file("a", "a");
        let history = t.history();
        let (control, trashed) = (Control::default(), t.trash());
        trash(&history, std::slice::from_ref(&a), &trashed, &control);
        t.file("a", "another");
        let done = put_back(&history, &trashed.list().items, &trashed, &control);
        assert!(done.said.unwrap().contains("put back as a (2)"));
        assert_eq!(fs::read_to_string(&a).unwrap(), "another");
    }

    fn paste(t: &Temp, history: &Mutex<History>, sources: &[&str], answers: &Answers) -> Done {
        let sources: Vec<_> = sources.iter().map(|path| t.at(path)).collect();
        transfer(
            history,
            &sources,
            &t.at("in"),
            How::Paste,
            &[],
            answers,
            &t.trash(),
            &Control::default(),
        )
    }

    /// What was pasted, without a question or a complaint.
    fn pasted(done: Done) -> Vec<PathBuf> {
        assert_eq!((done.said, done.ask.is_none()), (None, true));
        let mut copies = done.copies;
        copies.sort();
        copies
    }

    #[test]
    fn paste_here_makes_a_twin_of_a_file_and_of_a_name_without_extension() {
        let t = Temp::new();
        t.file("in/a.txt", "a");
        t.file("in/notes", "n");
        let history = t.history();
        let done = paste(&t, &history, &["in/a.txt", "in/notes"], &Answers::new());
        assert_eq!(pasted(done), [t.at("in/a (2).txt"), t.at("in/notes (2)")]);
        assert_eq!(fs::read_to_string(t.at("in/a (2).txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(t.at("in/notes (2)")).unwrap(), "n");
        assert_eq!(fs::read_to_string(t.at("in/a.txt")).unwrap(), "a");
        assert_eq!(history.lock().unwrap().steps().len(), 1);
    }

    #[test]
    fn paste_here_copies_a_folder_with_its_files() {
        let t = Temp::new();
        t.file("in/d/x", "x");
        t.file("in/d/deep/y", "y");
        let done = paste(&t, &t.history(), &["in/d"], &Answers::new());
        assert_eq!(pasted(done), [t.at("in/d (2)")]);
        assert_eq!(fs::read_to_string(t.at("in/d (2)/x")).unwrap(), "x");
        assert_eq!(fs::read_to_string(t.at("in/d (2)/deep/y")).unwrap(), "y");
        assert_eq!(tree(&t.at("in/d")).len(), 3);
    }

    #[test]
    fn paste_here_twice_in_a_row_counts_on() {
        let t = Temp::new();
        t.file("in/a.txt", "a");
        let history = t.history();
        for name in ["in/a (2).txt", "in/a (3).txt"] {
            let done = paste(&t, &history, &["in/a.txt"], &Answers::new());
            assert_eq!(pasted(done), [t.at(name)]);
        }
        assert_eq!(history.lock().unwrap().steps().len(), 2);
    }

    #[test]
    fn paste_here_through_a_link_to_the_folder_asks_nothing() {
        let t = Temp::new();
        t.file("real/a", "a");
        std::os::unix::fs::symlink(t.at("real"), t.at("in")).unwrap();
        let done = paste(&t, &t.history(), &["real/a"], &Answers::new());
        assert_eq!(pasted(done), [t.at("in/a (2)")]);
    }

    #[test]
    fn paste_here_mixed_asks_only_about_the_item_from_elsewhere() {
        let t = Temp::new();
        t.file("in/a", "a");
        t.file("in/b", "old b");
        t.file("out/b", "new b");
        let before = tree(&t.0);
        let history = t.history();
        let done = paste(&t, &history, &["in/a", "out/b"], &Answers::new());
        assert!(done.copies.is_empty());
        let ask = *done.ask.unwrap();
        let asked: Vec<_> = ask.clashes.iter().map(|clash| &clash.source).collect();
        assert_eq!(asked, [&t.at("out/b")]);
        assert_eq!(tree(&t.0), before);
        let mut duel = Duel::new(ask);
        assert_eq!(duel.left(), 1);
        duel.choose(Choice::Both);
        // The screen comes back with a plain copy.
        let done = transfer(
            &history,
            &[t.at("in/a"), t.at("out/b")],
            &t.at("in"),
            How::Copy,
            &[],
            &duel.answers().unwrap(),
            &t.trash(),
            &Control::default(),
        );
        assert_eq!(pasted(done), [t.at("in/a (2)"), t.at("in/b (2)")]);
        assert_eq!(fs::read_to_string(t.at("in/b")).unwrap(), "old b");
        assert_eq!(history.lock().unwrap().steps().len(), 1);
    }

    #[test]
    fn paste_here_is_one_step_that_one_undo_takes_back() {
        let t = Temp::new();
        t.file("in/a", "a");
        t.file("in/d/x", "x");
        let before = tree(&t.at("in"));
        let history = t.history();
        paste(&t, &history, &["in/a", "in/d"], &Answers::new());
        let (trash, control) = (t.trash(), Control::default());
        let go = |to| travel(&history, to, &Answers::new(), &trash, &control);
        assert_eq!(go(To::Undo).said, None);
        assert_eq!(tree(&t.at("in")), before);
        assert_eq!(history.lock().unwrap().position(), 0);
        // Done again it asks nothing, also after the original changed.
        t.file("in/a", "changed since");
        let done = go(To::Redo);
        assert_eq!((done.said, done.ask.is_none()), (None, true));
        assert_eq!(
            fs::read_to_string(t.at("in/a (2)")).unwrap(),
            "changed since"
        );
        assert!(t.at("in/d (2)/x").exists());
    }

    #[test]
    fn a_drag_moves_on_one_drive_and_copies_to_another() {
        let t = Temp::new();
        let a = t.file("from/a", "a");
        fs::create_dir(t.at("to")).unwrap();
        let history = t.history();
        // `to` is made to be a drive of its own.
        let mounts = [PathBuf::from("/"), t.at("to")];
        let run = |mounts: &[PathBuf]| {
            transfer(
                &history,
                std::slice::from_ref(&a),
                &t.at("to"),
                How::Drag,
                mounts,
                &Answers::new(),
                &t.trash(),
                &Control::default(),
            )
        };
        assert_eq!(run(&mounts).gone, Vec::<PathBuf>::new());
        assert!(a.exists() && t.at("to/a").exists());
        fs::remove_file(t.at("to/a")).unwrap();
        assert_eq!(run(&[]).gone, std::slice::from_ref(&a));
        assert!(!a.exists() && t.at("to/a").exists());
        assert_eq!(history.lock().unwrap().steps().len(), 2);
    }

    #[test]
    fn a_cancelled_move_changes_nothing() {
        let t = Temp::new();
        let a = t.file("from/a", "a");
        fs::create_dir(t.at("to")).unwrap();
        let control = Control::default();
        control.cancel();
        let done = transfer(
            &t.history(),
            std::slice::from_ref(&a),
            &t.at("to"),
            How::Move,
            &[],
            &Answers::new(),
            &t.trash(),
            &control,
        );
        assert_eq!(done.left, std::slice::from_ref(&a));
        assert!(a.exists() && !t.at("to/a").exists());
    }

    #[test]
    fn a_rename_keeps_a_name_that_exists() {
        let t = Temp::new();
        let (a, b) = (t.file("a", "a"), t.file("b", "b"));
        let history = t.history();
        let refused = rename(&history, &a, "b", &Control::default());
        assert!(refused.said.unwrap().contains("exists"));
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        assert!(a.exists());
        let done = rename(&history, &a, "c", &Control::default());
        assert_eq!((done.made, done.said), (Some(t.at("c")), None));
        assert_eq!(done.gone, [a]);
    }

    #[test]
    fn new_folders_take_free_names_and_trash_tells_what_left() {
        let t = Temp::new();
        let history = t.history();
        let control = Control::default();
        assert_eq!(
            new_folder(&history, &t.0, &control).made,
            Some(t.at("New folder"))
        );
        assert_eq!(
            new_folder(&history, &t.0, &control).made,
            Some(t.at("New folder (2)"))
        );
        let a = t.file("a", "a");
        let done = trash(&history, std::slice::from_ref(&a), &t.trash(), &control);
        assert_eq!(done.gone, std::slice::from_ref(&a));
        assert!(!a.exists());
        assert_eq!(history.lock().unwrap().steps().len(), 3);
    }

    /// The folders a build makes again in `t`, as a fresh count finds them.
    fn rebuilt(t: &Temp) -> Vec<Rebuilt> {
        let count = crate::sizes::Count::start(t.0.clone(), None);
        let start = Instant::now();
        while !count.done() {
            assert!(start.elapsed() < Duration::from_secs(60), "never counted");
            std::thread::sleep(Duration::from_millis(1));
        }
        count.rebuilds(&t.0)
    }

    #[test]
    fn rebuild_trash_is_one_step_and_undo_brings_all_back() {
        let t = Temp::new();
        t.file("app/package.json", "{}");
        t.file("app/yarn.lock", "");
        t.file("app/node_modules/a.js", "a");
        t.file(
            "menu/target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        t.file("menu/target/debug/object", "object");
        let history = t.history();
        let (trash, control) = (t.trash(), Control::default());
        let items = rebuilt(&t);
        assert_eq!(items.len(), 2);
        let done = trash_rebuilt(&history, &items, None, &trash, &control);
        assert_eq!(done.said, None);
        assert_eq!(done.gone.len(), 2);
        assert!(!t.at("app/node_modules").exists());
        assert!(!t.at("menu/target").exists());
        assert!(t.at("app/package.json").exists());
        // One step, and one undo brings both back with what was in them.
        assert_eq!(history.lock().unwrap().steps().len(), 1);
        travel(&history, To::Undo, &Answers::new(), &trash, &control);
        assert_eq!(
            fs::read_to_string(t.at("app/node_modules/a.js")).unwrap(),
            "a"
        );
        assert_eq!(
            fs::read_to_string(t.at("menu/target/debug/object")).unwrap(),
            "object"
        );
    }

    #[test]
    fn rebuild_trash_leaves_one_that_changed_and_says_it() {
        let t = Temp::new();
        t.file("app/package.json", "{}");
        t.file("app/yarn.lock", "");
        t.file("app/node_modules/a.js", "a");
        t.file(
            "menu/target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        let history = t.history();
        let (trash, control) = (t.trash(), Control::default());
        let items = rebuilt(&t);
        // A new file in target since it was listed.
        std::thread::sleep(Duration::from_millis(10));
        t.file("menu/target/new", "new");
        let done = trash_rebuilt(&history, &items, None, &trash, &control);
        assert_eq!(
            done.said.as_deref(),
            Some("target changed since it was listed")
        );
        assert!(t.at("menu/target/new").exists());
        assert!(!t.at("app/node_modules").exists());
    }

    #[test]
    fn stale_a_step_its_undo_and_redo_tell_what_they_touched() {
        let t = Temp::new();
        t.file("from/a/in/new", "new");
        fs::create_dir(t.at("to")).unwrap();
        let history = t.history();
        let (trash, control) = (t.trash(), Control::default());
        let done = transfer(
            &history,
            &[t.at("from/a")],
            &t.at("to"),
            How::Move,
            &[],
            &Answers::new(),
            &trash,
            &control,
        );
        let both = |done: &Done| {
            let near = |path: &str| done.touched.near(&t.at(path));
            near("from/a") && near("to/a") && !near("elsewhere")
        };
        assert!(both(&done), "{:?}", done.touched);
        for to in [To::Undo, To::Redo] {
            let done = travel(&history, to, &Answers::new(), &trash, &control);
            assert!(both(&done), "{to:?}: {:?}", done.touched);
        }
        let made = new_folder(&history, &t.0, &control);
        assert!(made.touched.near(&t.at("New folder")));
        let undone = travel(&history, To::Undo, &Answers::new(), &trash, &control);
        assert!(undone.touched.near(&t.at("New folder")));
    }
}
