//! The steps being done: one at a time per target drive, off the UI thread,
//! and what each step is. No GPUI types.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::naming;
use crate::ops::plan::{Mode, plan};
use crate::ops::run::run;
use crate::ops::trash::Trash;
use crate::ops::undo::History;
use crate::ops::{Control, Error, Outcome, Problem, ProblemKind, Progress};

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
}

/// What a step left to be told and shown.
#[derive(Debug, Default, PartialEq)]
pub struct Done {
    pub said: Option<String>,
    /// Files that are no longer where they were.
    pub gone: Vec<PathBuf>,
    /// Sources of a move that are still there.
    pub left: Vec<PathBuf>,
    /// A file to select once it is listed.
    pub made: Option<PathBuf>,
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
    };
    format!("{} {what}", name_of(&problem.path))
}

/// The error and the first of the problems, with how many more there are.
fn said(outcome: &Outcome, first: Option<String>) -> Option<String> {
    let error = outcome.error.as_ref().map(|error| match error {
        Error::Cancelled => "Cancelled; what was done stays".into(),
        error => error.to_string(),
    });
    let problem = outcome
        .problems
        .first()
        .map(|problem| match outcome.problems.len() - 1 {
            0 => trouble(problem),
            more => format!("{}, and {more} more like it", trouble(problem)),
        });
    let all: Vec<String> = [error, first, problem].into_iter().flatten().collect();
    (!all.is_empty()).then(|| all.join(". "))
}

fn still_there(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| there(path)).cloned().collect()
}

fn gone_from(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| !there(path)).cloned().collect()
}

/// Copies or moves `sources` into `folder`. A name that is there stays.
pub fn transfer(
    history: &Mutex<History>,
    sources: &[PathBuf],
    folder: &Path,
    how: How,
    mounts: &[PathBuf],
    trash: &Trash,
    control: &Control,
) -> Done {
    let mode = match how {
        How::Copy => Mode::Copy,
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
    let failed = |error: Error| Done {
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
    };
    let planned = control_first(control).and_then(|()| plan(sources, folder, mode, control));
    let plan = match planned {
        Ok(plan) => plan,
        Err(error) => return failed(error),
    };
    let started = lock(history).start();
    let journal = match started {
        Ok(journal) => journal,
        Err(error) => return failed(error),
    };
    // Every clash is left alone until there is a way to choose.
    let choices = HashMap::new();
    let report = run(&plan, &choices, trash, journal, control);
    lock(history).record(&plan, &choices, &report);
    let clashes = report.clashes.first().map(|clash| {
        let name = name_of(&clash.target);
        match report.clashes.len() - 1 {
            0 => format!("{name} is already there and was left as it is"),
            more => format!("{name} and {more} more are already there and were left as they are"),
        }
    });
    Done {
        said: said(&report.outcome, clashes),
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
    let out = lock(history).rename(from, OsStr::new(name), control);
    if out.changes.is_empty() {
        return Done {
            said: said(&out, None),
            ..Done::default()
        };
    }
    Done {
        said: said(&out, None),
        gone: vec![from.into()],
        made: Some(from.with_file_name(name)),
        ..Done::default()
    }
}

pub fn new_folder(history: &Mutex<History>, folder: &Path, control: &Control) -> Done {
    // Another program may take the name between the look and the making.
    for again in (0..3).rev() {
        let path = naming::new_folder(folder, there);
        let out = lock(history).new_folder(&path, control);
        if again > 0 && matches!(out.error, Some(Error::Exists(_))) {
            continue;
        }
        return Done {
            said: said(&out, None),
            made: (!out.changes.is_empty()).then_some(path),
            ..Done::default()
        };
    }
    Done::default()
}

pub fn trash(
    history: &Mutex<History>,
    paths: &[PathBuf],
    trash: &Trash,
    control: &Control,
) -> Done {
    let out = lock(history).trash(paths, trash, control);
    Done {
        said: said(&out, None),
        gone: gone_from(paths),
        ..Done::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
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

    #[test]
    fn a_move_leaves_a_name_that_is_there_and_says_so() {
        let t = Temp::new();
        let (a, b) = (t.file("from/a", "new a"), t.file("from/b", "new b"));
        t.file("to/b", "old b");
        let done = transfer(
            &t.history(),
            &[a.clone(), b.clone()],
            &t.at("to"),
            How::Move,
            &[],
            &t.trash(),
            &Control::default(),
        );
        assert_eq!(done.gone, [a]);
        assert_eq!(done.left, std::slice::from_ref(&b));
        assert!(done.said.unwrap().contains("already"));
        assert_eq!(fs::read_to_string(t.at("to/a")).unwrap(), "new a");
        assert_eq!(fs::read_to_string(t.at("to/b")).unwrap(), "old b");
        assert_eq!(fs::read_to_string(b).unwrap(), "new b");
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
}
