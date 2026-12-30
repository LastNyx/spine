//! Undo, redo and history, each in a folder of the test's own.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rustix::io::Errno;

use super::fs::{Op, inject};
use super::plan::{Choice, Mode, plan};
use super::tests::{Temp, tree};
use super::trash::Trash;
use super::undo::{History, Undone, Why};
use super::*;

struct World {
    _temp: Temp,
    root: PathBuf,
    trash: Trash,
    history: History,
}

fn world() -> World {
    world_in(Temp::new())
}

/// For the tests with many steps: in memory where there is such a place, so
/// that the syncs do not take minutes.
fn quick_world() -> World {
    let memory = Path::new("/dev/shm");
    world_in(if memory.is_dir() {
        Temp::under(memory)
    } else {
        Temp::new()
    })
}

fn world_in(temp: Temp) -> World {
    let root = fs::canonicalize(temp.at("")).unwrap();
    fs::create_dir_all(root.join("w/src")).unwrap();
    fs::create_dir_all(root.join("w/dst")).unwrap();
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let trash = Trash::new(root.join("data"), vec![root.clone()], uid);
    let history = History::new(root.join("state/journal"));
    World {
        _temp: temp,
        root,
        trash,
        history,
    }
}

fn stamp(path: &Path, seconds: u64) {
    File::open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::new(seconds, 123_456_789))
        .unwrap();
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

/// Makes every move take the way across filesystems.
fn across() -> inject::Guard {
    inject::set(|op, _| (op == Op::Mount).then_some(Errno::XDEV))
}

impl World {
    fn at(&self, name: &str) -> PathBuf {
        self.root.join("w").join(name)
    }

    fn put(&self, name: &str, text: &str) {
        let path = self.at(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        stamp(&path, 1_000_000_000 + text.len() as u64);
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.at(name)).unwrap()
    }

    fn tree(&self) -> BTreeMap<PathBuf, String> {
        tree(&self.root.join("w"))
    }

    fn transfer(
        &mut self,
        sources: &[&str],
        folder: &str,
        mode: Mode,
        choice: Option<Choice>,
        control: &Control,
    ) {
        let sources: Vec<PathBuf> = sources.iter().map(|name| self.at(name)).collect();
        let plan = plan(&sources, &self.at(folder), mode, &Control::default()).unwrap();
        let choices = choice.map_or_else(HashMap::new, |choice| {
            plan.clashes
                .iter()
                .map(|clash| (clash.source.clone(), choice))
                .collect()
        });
        self.history.transfer(&plan, &choices, &self.trash, control);
    }

    fn undo(&mut self) -> Undone {
        self.history
            .undo(&self.trash, &Control::default())
            .expect("a step to undo")
    }

    /// Runs the step again, answering nothing, and tells what was asked.
    fn redo(&mut self) -> usize {
        let control = Control::default();
        let redo = self.history.prepare_redo(&control).unwrap().unwrap();
        let asked = redo.ask.len();
        let report = self.history.redo(redo, &self.trash, &control).unwrap();
        let out = &report.outcome;
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(out.problems.is_empty(), "{:?}", out.problems);
        asked
    }
}

fn complete(undone: &Undone) {
    assert!(
        undone.complete(),
        "{:?} {:?}",
        undone.left,
        undone.outcome.error
    );
}

/// Files, folders, a link, modes and times on both sides, with clashes.
fn both_sides(w: &World) {
    w.put("src/d/clash", "new");
    w.put("src/d/only", "from");
    w.put("src/d/sub/clash", "newer");
    w.put("src/d/ro/f", "locked");
    w.put("src/lone", "lone");
    w.put("dst/d/clash", "old1");
    w.put("dst/d/here", "here");
    w.put("dst/d/sub/clash", "older1");
    symlink("only", w.at("src/d/link")).unwrap();
    mode(&w.at("src/d/only"), 0o640);
    mode(&w.at("src/d/sub"), 0o750);
    stamp(&w.at("src/d/sub"), 900_000_000);
    stamp(&w.at("src/d"), 800_000_000);
}

fn folder_times(w: &World) -> Vec<(i64, i64)> {
    ["src/d", "src/d/sub"]
        .iter()
        .map(|name| {
            let meta = fs::metadata(w.at(name)).unwrap();
            (meta.mtime(), meta.mtime_nsec())
        })
        .collect()
}

#[test]
fn undo_takes_back_a_copy_or_a_move_with_each_choice() {
    let choices = [
        None,
        Some(Choice::Keep),
        Some(Choice::Take),
        Some(Choice::Both),
    ];
    for far in [false, true] {
        for way in [Mode::Copy, Mode::Move] {
            for choice in choices {
                let mut w = world();
                both_sides(&w);
                let _far = far.then(across);
                let before = w.tree();
                let times = folder_times(&w);
                w.transfer(
                    &["src/d", "src/lone"],
                    "dst",
                    way,
                    choice,
                    &Control::default(),
                );
                let after = w.tree();
                assert_ne!(before, after);
                // A folder that was removed comes back with its time; one
                // that stayed has the time of its latest change.
                let gone = !w.at("src/d").exists();
                complete(&w.undo());
                assert_eq!(w.tree(), before, "{far} {way:?} {choice:?}");
                if gone {
                    assert_eq!(folder_times(&w), times, "{far} {way:?} {choice:?}");
                }
                // What got no choice the first time is asked about again.
                assert_eq!(w.redo() == 0, choice.is_some());
                assert_eq!(w.tree(), after, "{far} {way:?} {choice:?}");
                complete(&w.undo());
                assert_eq!(w.tree(), before, "{far} {way:?} {choice:?}");
            }
        }
    }
}

#[test]
fn undo_takes_back_rename_new_folder_and_trash() {
    let mut w = world();
    both_sides(&w);
    let control = Control::default();
    let start = w.tree();
    let out = w.history.rename(&w.at("src/d"), OsStr::new("e"), &control);
    assert!(out.error.is_none(), "{:?}", out.error);
    let renamed = w.tree();
    let out = w.history.new_folder(&w.at("src/e/new"), &control);
    assert!(out.error.is_none(), "{:?}", out.error);
    let made = w.tree();
    let paths = [w.at("src/e"), w.at("src/lone")];
    let out = w.history.trash(&paths, &w.trash, &control);
    assert!(out.error.is_none(), "{:?}", out.error);
    let trashed = w.tree();
    assert_eq!(w.history.position(), 3);
    for expected in [&made, &renamed, &start] {
        complete(&w.undo());
        assert_eq!(&w.tree(), expected);
    }
    assert!(w.history.undo(&w.trash, &control).is_none());
    for expected in [&renamed, &made, &trashed] {
        assert_eq!(w.redo(), 0);
        assert_eq!(&w.tree(), expected);
    }
    assert!(w.history.prepare_redo(&control).is_none());
}

#[test]
fn undo_takes_back_a_copy_of_a_read_only_folder() {
    let mut w = world();
    w.put("src/d/ro/f", "locked");
    mode(&w.at("src/d/ro"), 0o500);
    let before = w.tree();
    w.transfer(&["src/d"], "dst", Mode::Copy, None, &Control::default());
    complete(&w.undo());
    assert_eq!(w.tree(), before);
    w.redo();
    w.put("dst/d/mine", "mine");
    // What has to stay keeps the folders around it as they were.
    mode(&w.at("dst/d/ro"), 0o700);
    w.put("dst/d/ro/mine", "mine");
    mode(&w.at("dst/d/ro"), 0o500);
    assert!(!w.undo().complete());
    let bits = fs::metadata(w.at("dst/d/ro")).unwrap().mode() & 0o7777;
    assert_eq!(bits, 0o500);
    assert!(!w.at("dst/d/ro/f").exists());
}

#[test]
fn a_rename_takes_only_a_plain_free_name() {
    let mut w = world();
    w.put("src/a", "a");
    w.put("src/b", "bb");
    let control = Control::default();
    let before = w.tree();
    for name in ["b", "", ".", "..", "x/y"] {
        let out = w.history.rename(&w.at("src/a"), OsStr::new(name), &control);
        assert!(out.error.is_some(), "{name:?}");
    }
    let out = w.history.new_folder(&w.at("src/b"), &control);
    assert!(matches!(out.error, Some(Error::Exists(_))));
    assert_eq!(w.tree(), before);
    assert_eq!(w.history.position(), 0);
}

#[test]
fn a_file_edited_after_the_step_is_left_and_named() {
    for far in [false, true] {
        for way in [Mode::Copy, Mode::Move] {
            let mut w = world();
            w.put("src/d/edited", "one");
            w.put("src/d/other", "other");
            w.put("dst/d/edited", "older");
            let _far = far.then(across);
            w.transfer(
                &["src/d"],
                "dst",
                way,
                Some(Choice::Take),
                &Control::default(),
            );
            fs::write(w.at("dst/d/edited"), "my edit").unwrap();
            let undone = w.undo();
            assert!(!undone.complete());
            let named = |path: &Path| undone.left.iter().any(|left| left.path == path);
            assert!(named(&w.at("dst/d/edited")), "{:?}", undone.left);
            assert_eq!(w.read("dst/d/edited"), "my edit");
            // The rest is taken back; the replaced one waits in the Trash.
            assert!(!w.at("dst/d/other").exists());
            assert_eq!(w.read("src/d/other"), "other");
            assert_eq!(
                fs::read_to_string(w.root.join("data/Trash/files/edited")).unwrap(),
                "older"
            );
        }
    }
}

#[test]
fn what_is_missing_or_taken_is_named() {
    let mut w = world();
    w.put("src/a", "a");
    w.put("src/b", "bb");
    let control = Control::default();
    w.history.trash(&[w.at("src/a")], &w.trash, &control);
    w.put("src/a", "someone else");
    let undone = w.undo();
    assert_eq!(undone.left.len(), 1);
    assert_eq!(undone.left[0].path, w.at("src/a"));
    assert_eq!(undone.left[0].why, Why::Taken);
    assert_eq!(w.read("src/a"), "someone else");

    w.history.rename(&w.at("src/b"), OsStr::new("c"), &control);
    fs::remove_file(w.at("src/c")).unwrap();
    let undone = w.undo();
    assert_eq!(undone.left[0].path, w.at("src/c"));
    assert_eq!(undone.left[0].why, Why::Missing);
}

#[test]
fn a_new_folder_that_was_filled_stays() {
    let mut w = world();
    let control = Control::default();
    w.history.new_folder(&w.at("src/n"), &control);
    w.put("src/n/mine", "mine");
    let undone = w.undo();
    assert_eq!(undone.left[0].why, Why::NotEmpty);
    assert_eq!(w.read("src/n/mine"), "mine");
}

/// Deletes for good what the Trash holds of `names`, and tells the history.
fn empty_trash_of(w: &mut World, names: &[&str]) {
    let wanted: Vec<PathBuf> = names.iter().map(|name| w.at(name)).collect();
    let mut items = w.trash.list().items;
    items.retain(|item| wanted.contains(&item.original));
    assert_eq!(items.len(), names.len());
    let purged = w.trash.purge_items(&items, &Control::default());
    assert!(purged.kept.is_empty(), "{:?}", purged.kept);
    w.history.purged(&purged.gone);
}

/// Which steps the strip greys as deleted for good.
fn empty_trash_greyed(w: &World) -> Vec<bool> {
    let strip = crate::history::Strip::of(&w.history);
    strip.entries().map(|entry| entry.gone).collect()
}

/// An undo that touches no file and says that `name` is deleted.
fn empty_trash_step_over(w: &mut World, name: &str) {
    let before = w.tree();
    let undone = w.undo();
    let left: Vec<_> = undone
        .left
        .iter()
        .map(|left| (left.path.clone(), left.why.clone()))
        .collect();
    assert_eq!(left, [(w.at(name), Why::Purged)]);
    assert!(undone.outcome.changes.is_empty());
    assert_eq!(w.tree(), before);
}

#[test]
fn empty_trash_a_step_whose_files_are_gone_is_stepped_over() {
    let mut w = world();
    w.put("src/x", "x");
    w.put("src/a", "a");
    let control = Control::default();
    w.history.rename(&w.at("src/x"), OsStr::new("y"), &control);
    w.history.trash(&[w.at("src/a")], &w.trash, &control);
    empty_trash_of(&mut w, &["src/a"]);
    assert_eq!(empty_trash_greyed(&w), [false, true]);

    empty_trash_step_over(&mut w, "src/a");
    assert_eq!(w.history.position(), 1);
    // The older step is undone after it.
    complete(&w.undo());
    assert_eq!(w.read("src/x"), "x");
    assert_eq!(w.history.position(), 0);
}

#[test]
fn empty_trash_a_step_partly_gone_takes_back_the_rest() {
    let mut w = world();
    w.put("src/a", "a");
    w.put("src/b", "bb");
    let control = Control::default();
    w.history
        .trash(&[w.at("src/a"), w.at("src/b")], &w.trash, &control);
    empty_trash_of(&mut w, &["src/a"]);
    assert_eq!(empty_trash_greyed(&w), [false]);

    let undone = w.undo();
    assert_eq!(undone.left.len(), 1);
    assert_eq!(undone.left[0].path, w.at("src/a"));
    assert_eq!(undone.left[0].why, Why::Purged);
    assert_eq!(w.read("src/b"), "bb");
    assert!(!w.at("src/a").exists());
    assert_eq!(w.history.position(), 0);
}

#[test]
fn empty_trash_redo_leaves_a_new_file_at_a_gone_path() {
    let mut w = world();
    w.put("src/a", "a");
    w.put("src/b", "bb");
    let control = Control::default();
    w.history
        .trash(&[w.at("src/a"), w.at("src/b")], &w.trash, &control);
    empty_trash_of(&mut w, &["src/a"]);
    w.undo();
    w.put("src/a", "new");

    // Twice: a redo must not forget what is gone.
    for _ in 0..2 {
        w.redo();
        assert_eq!(w.read("src/a"), "new");
        assert!(!w.at("src/b").exists());
        assert_eq!(w.trash.list().items.len(), 1);
        let undone = w.undo();
        assert_eq!(undone.left.len(), 1);
        assert_eq!(undone.left[0].why, Why::Purged);
        assert_eq!(w.read("src/b"), "bb");
    }
}

/// A new file at the gone item's source is not moved, and not asked about.
#[test]
fn empty_trash_redo_of_a_move_leaves_the_gone_source_alone() {
    for far in [false, true] {
        let mut w = world();
        w.put("src/a", "a");
        w.put("src/b", "bb");
        let guard = far.then(across);
        w.transfer(
            &["src/a", "src/b"],
            "dst",
            Mode::Move,
            None,
            &Control::default(),
        );
        w.history
            .trash(&[w.at("dst/a")], &w.trash, &Control::default());
        empty_trash_of(&mut w, &["dst/a"]);
        w.undo();
        w.undo();
        w.put("src/a", "new");

        assert_eq!(w.redo(), 0);
        assert_eq!(w.read("src/a"), "new", "far: {far}");
        assert_eq!(w.read("dst/b"), "bb");
        assert!(!w.at("dst/a").exists());
        drop(guard);
    }
}

/// The gone item is inside a folder the step copied or moved across.
#[test]
fn empty_trash_redo_leaves_out_what_is_gone_from_a_folder() {
    for (mode, far) in [(Mode::Copy, false), (Mode::Move, true)] {
        let mut w = world();
        w.put("src/d/f", "f");
        w.put("src/d/e/g", "g");
        w.put("src/d/h", "h");
        let guard = far.then(across);
        w.transfer(&["src/d"], "dst", mode, None, &Control::default());
        w.history.trash(
            &[w.at("dst/d/f"), w.at("dst/d/e")],
            &w.trash,
            &Control::default(),
        );
        empty_trash_of(&mut w, &["dst/d/f", "dst/d/e"]);
        w.undo();
        w.undo();

        w.redo();
        assert_eq!(w.read("dst/d/h"), "h", "{mode:?}");
        assert!(!w.at("dst/d/f").exists(), "{mode:?}");
        assert!(!w.at("dst/d/e").exists(), "{mode:?}");
        drop(guard);
    }
}

#[test]
fn empty_trash_redo_of_a_put_back_leaves_the_gone_item_alone() {
    let mut w = world();
    w.put("src/a", "a");
    w.put("src/b", "bb");
    let control = Control::default();
    w.history
        .trash(&[w.at("src/a"), w.at("src/b")], &w.trash, &control);
    let items = w.trash.list().items;
    w.history.restore(&items, &w.trash, &control);
    w.history.trash(&[w.at("src/a")], &w.trash, &control);
    empty_trash_of(&mut w, &["src/a"]);
    w.undo();
    w.undo();

    w.redo();
    assert_eq!(w.read("src/b"), "bb");
    assert!(!w.at("src/a").exists());
}

#[test]
fn empty_trash_greys_the_copy_of_a_folder_that_is_gone() {
    let mut w = world();
    w.put("src/d/f", "f");
    w.transfer(&["src/d"], "dst", Mode::Copy, None, &Control::default());
    w.history
        .trash(&[w.at("dst/d")], &w.trash, &Control::default());
    empty_trash_of(&mut w, &["dst/d"]);
    assert_eq!(empty_trash_greyed(&w), [true, true]);

    empty_trash_step_over(&mut w, "dst/d");
    empty_trash_step_over(&mut w, "dst/d");
    assert_eq!(w.read("src/d/f"), "f");
}

#[test]
fn empty_trash_greys_a_move_across_filesystems_that_is_gone() {
    let mut w = world();
    w.put("src/a", "a");
    let far = across();
    w.transfer(&["src/a"], "dst", Mode::Move, None, &Control::default());
    drop(far);
    w.history
        .trash(&[w.at("dst/a")], &w.trash, &Control::default());
    empty_trash_of(&mut w, &["dst/a"]);
    assert_eq!(empty_trash_greyed(&w), [true, true]);

    empty_trash_step_over(&mut w, "dst/a");
    empty_trash_step_over(&mut w, "dst/a");
    assert!(!w.at("src/a").exists());
}

#[test]
fn empty_trash_leaves_a_new_folder_of_the_same_name_alone() {
    let mut w = world();
    let control = Control::default();
    w.history.new_folder(&w.at("src/n"), &control);
    w.history.trash(&[w.at("src/n")], &w.trash, &control);
    empty_trash_of(&mut w, &["src/n"]);
    fs::create_dir(w.at("src/n")).unwrap();

    empty_trash_step_over(&mut w, "src/n");
    empty_trash_step_over(&mut w, "src/n");
    assert!(w.at("src/n").is_dir());
}

/// Stops at the `n`th system call, by cancelling or by failing it. `fired`
/// tells whether there was such a call.
fn stop_at(
    n: u32,
    far: bool,
    cancel: bool,
    control: &Arc<Control>,
    fired: &Rc<Cell<bool>>,
) -> inject::Guard {
    let calls = Cell::new(0);
    let (control, fired) = (control.clone(), fired.clone());
    inject::set(move |op, _| {
        if op == Op::Mount {
            return far.then_some(Errno::XDEV);
        }
        calls.set(calls.get() + 1);
        if calls.get() != n {
            return None;
        }
        fired.set(true);
        if cancel {
            control.cancel();
            return None;
        }
        Some(Errno::IO)
    })
}

#[test]
fn undo_of_a_cancelled_or_half_failed_step_restores_the_tree() {
    for far in [false, true] {
        for way in [Mode::Copy, Mode::Move] {
            for cancel in [true, false] {
                // Every call of the step in turn.
                for n in 1.. {
                    let mut w = quick_world();
                    both_sides(&w);
                    let before = w.tree();
                    let control = Arc::new(Control::default());
                    let fired = Rc::new(Cell::new(false));
                    let hook = stop_at(n, far, cancel, &control, &fired);
                    w.transfer(
                        &["src/d", "src/lone"],
                        "dst",
                        way,
                        Some(Choice::Take),
                        &control,
                    );
                    drop(hook);
                    if w.history.position() == 1 {
                        complete(&w.undo());
                    }
                    assert_eq!(w.tree(), before, "{far} {way:?} {cancel} {n}");
                    if !fired.get() {
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn a_cancelled_undo_can_be_finished() {
    for far in [false, true] {
        for way in [Mode::Copy, Mode::Move] {
            for n in 1.. {
                let mut w = quick_world();
                both_sides(&w);
                let _far = far.then(across);
                let before = w.tree();
                let times = folder_times(&w);
                w.transfer(
                    &["src/d", "src/lone"],
                    "dst",
                    way,
                    Some(Choice::Take),
                    &Control::default(),
                );
                drop(_far);
                let control = Arc::new(Control::default());
                let fired = Rc::new(Cell::new(false));
                let hook = stop_at(n, far, true, &control, &fired);
                let undone = w.history.undo(&w.trash, &control).unwrap();
                drop(hook);
                assert!(undone.left.is_empty(), "{n} {:?}", undone.left);
                if w.history.position() == 1 {
                    let _far = far.then(across);
                    complete(&w.undo());
                }
                assert_eq!(w.tree(), before, "{far} {way:?} {n}");
                assert_eq!(folder_times(&w), times, "{far} {way:?} {n}");
                if !fired.get() {
                    break;
                }
            }
        }
    }
}

#[test]
fn two_names_of_a_file_come_back_as_one_file() {
    let mut w = world();
    w.put("src/d/one", "shared");
    fs::hard_link(w.at("src/d/one"), w.at("src/d/two")).unwrap();
    let _far = across();
    let before = w.tree();
    w.transfer(&["src/d"], "dst", Mode::Move, None, &Control::default());
    complete(&w.undo());
    assert_eq!(w.tree(), before);
    let inode = |name| fs::metadata(w.at(name)).unwrap().ino();
    assert_eq!(inode("src/d/one"), inode("src/d/two"));
}

#[test]
fn the_journal_of_a_step_tells_what_a_folder_had() {
    let mut w = world();
    w.put("src/d/f", "f");
    mode(&w.at("src/d"), 0o750);
    let _far = across();
    w.transfer(&["src/d"], "dst", Mode::Move, None, &Control::default());
    let mut journals: Vec<PathBuf> = fs::read_dir(w.root.join("state/journal"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    journals.sort();
    let records = super::journal::read(&journals[0]).unwrap();
    assert!(records.iter().any(|record| matches!(
        &record.change,
        Change::RemovedDir { mode: 0o750, id, .. } if id.inode != 0
    )));
}

#[test]
fn going_back_stops_at_the_first_step_not_undone_completely() {
    let mut w = world();
    w.put("src/a", "a");
    let control = Control::default();
    for name in ["one", "two", "three"] {
        w.history.new_folder(&w.at(name), &control);
    }
    w.put("two/mine", "mine");
    let undone = w.history.back_to(0, &w.trash, &control);
    assert_eq!(undone.len(), 2);
    complete(&undone[0]);
    assert!(!undone[1].complete());
    assert_eq!(w.history.position(), 1);
    assert!(w.at("one").exists() && w.at("two").exists() && !w.at("three").exists());
}

#[test]
fn a_new_step_drops_the_undone_ones_from_the_list_only() {
    let mut w = world();
    w.put("src/a", "a");
    let control = Control::default();
    w.transfer(&["src/a"], "dst", Mode::Copy, None, &control);
    w.history.new_folder(&w.at("kept"), &control);
    w.history.back_to(0, &w.trash, &control);
    assert_eq!(w.history.steps().len(), 2);
    w.history.new_folder(&w.at("next"), &control);
    assert_eq!(w.history.steps().len(), 1);
    assert_eq!(w.history.position(), 1);
    assert_eq!(
        fs::read_to_string(w.root.join("data/Trash/files/a")).unwrap(),
        "a"
    );
}

#[test]
fn redo_asks_about_a_new_clash() {
    let mut w = world();
    w.put("src/a", "new");
    w.put("src/b", "b");
    w.put("dst/a", "older");
    let control = Control::default();
    w.transfer(
        &["src/a", "src/b"],
        "dst",
        Mode::Copy,
        Some(Choice::Take),
        &control,
    );
    complete(&w.undo());
    w.put("dst/a", "edited meanwhile");
    w.put("dst/b", "appeared");
    let mut redo = w.history.prepare_redo(&control).unwrap().unwrap();
    let asked: Vec<PathBuf> = redo.ask.iter().map(|clash| clash.source.clone()).collect();
    assert_eq!(asked, [w.at("src/a"), w.at("src/b")]);
    redo.choices.insert(w.at("src/a"), Choice::Keep);
    redo.choices.insert(w.at("src/b"), Choice::Both);
    w.history.redo(redo, &w.trash, &control).unwrap();
    assert_eq!(w.read("dst/a"), "edited meanwhile");
    assert_eq!(w.read("dst/b"), "appeared");
    assert_eq!(w.read("dst/b (2)"), "b");
    assert_eq!(w.history.position(), 1);
}

/// An entry of the model: a folder's mode, or a file's mode, time and text.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Folder(u32),
    File(u32, i64, String),
}

/// Paths below `w/`, which the order keeps after their folders.
type Model = BTreeMap<PathBuf, Entry>;

fn disk(root: &Path) -> Model {
    fn walk(root: &Path, folder: &Path, out: &mut Model) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(root).unwrap().to_path_buf();
            let bits = meta.mode() & 0o7777;
            if meta.is_dir() {
                out.insert(name, Entry::Folder(bits));
                walk(root, &path, out);
            } else {
                let text = fs::read_to_string(&path).unwrap();
                out.insert(name, Entry::File(bits, meta.mtime(), text));
            }
        }
    }
    let mut out = Model::new();
    walk(root, root, &mut out);
    out
}

fn is_folder(model: &Model, path: &Path) -> bool {
    path.as_os_str().is_empty() || matches!(model.get(path), Some(Entry::Folder(_)))
}

fn below(model: &Model, path: &Path) -> Vec<PathBuf> {
    model
        .keys()
        .filter(|key| key.starts_with(path))
        .cloned()
        .collect()
}

fn children(model: &Model, path: &Path) -> Vec<PathBuf> {
    model
        .keys()
        .filter(|key| key.parent() == Some(path))
        .cloned()
        .collect()
}

fn graft(model: &mut Model, from: &Path, to: &Path, moving: bool) {
    for key in below(model, from) {
        let entry = model[&key].clone();
        if moving {
            model.remove(&key);
        }
        let rest = key.strip_prefix(from).unwrap();
        let path = if rest.as_os_str().is_empty() {
            to.into()
        } else {
            to.join(rest)
        };
        model.insert(path, entry);
    }
}

/// The names the sources are to arrive under, which "keep both" must not take.
fn claim(model: &Model, source: &Path, target: &Path, claimed: &mut BTreeSet<PathBuf>) {
    claimed.insert(target.into());
    if source != target && is_folder(model, source) && is_folder(model, target) {
        for child in children(model, source) {
            let to = target.join(child.file_name().unwrap());
            claim(model, &child, &to, claimed);
        }
    }
}

fn free(model: &Model, target: &Path, folder: bool, claimed: &BTreeSet<PathBuf>) -> PathBuf {
    let name = target.file_name().unwrap().to_str().unwrap();
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 && !folder => name.split_at(at),
        _ => (name, ""),
    };
    (2..)
        .map(|n| target.with_file_name(format!("{stem} ({n}){extension}")))
        .find(|path| !model.contains_key(path) && !claimed.contains(path))
        .unwrap()
}

/// What a copy or move of `source` to `target` does, one choice for all.
fn merge(
    model: &mut Model,
    source: &Path,
    target: &Path,
    way: Mode,
    choice: Choice,
    claimed: &BTreeSet<PathBuf>,
) {
    let moving = way == Mode::Move;
    let folder = is_folder(model, source);
    if !model.contains_key(target) {
        graft(model, source, target, moving);
    } else if folder && is_folder(model, target) && source != target {
        for child in children(model, source) {
            let to = target.join(child.file_name().unwrap());
            merge(model, &child, &to, way, choice, claimed);
        }
        if moving && children(model, source).is_empty() {
            model.remove(source);
        }
    } else {
        match choice {
            Choice::Take if !folder && !is_folder(model, target) && source != target => {
                graft(model, source, target, moving);
            }
            Choice::Both if !(moving && source == target) => {
                let to = free(model, target, folder, claimed);
                graft(model, source, &to, moving);
            }
            _ => {}
        }
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn of<'a, T>(&mut self, list: &'a [T]) -> &'a T {
        &list[self.below(list.len())]
    }
}

const NAMES: [&str; 4] = ["a", "b", "c", "d.txt"];

fn grow(random: &mut Random, folder: &Path, depth: u32) {
    for name in NAMES {
        let path = folder.join(name);
        match random.below(4) {
            0 if depth < 3 => {
                fs::create_dir(&path).unwrap();
                grow(random, &path, depth + 1);
                mode(&path, *random.of(&[0o755, 0o750, 0o700]));
            }
            1 => {
                fs::write(&path, format!("text {}", random.below(1000))).unwrap();
                mode(&path, *random.of(&[0o644, 0o600]));
                stamp(&path, 1_000_000_000 + random.below(1000) as u64);
            }
            _ => {}
        }
    }
}

#[test]
fn random_steps_agree_with_a_model() {
    let seed = std::env::var("SPINE_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or_else(|| {
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            now.unwrap().as_nanos() as u64
        })
        | 1;
    println!("model test: SPINE_SEED={seed}");
    let mut random = Random(seed);
    let control = Control::default();
    let mut steps = 0;
    while steps < 500 {
        let mut w = quick_world();
        let root = w.root.join("w");
        grow(&mut random, &root, 0);
        let new_mode = fs::metadata(w.at("src")).unwrap().mode() & 0o7777;
        // What the tree is at each position of the history.
        let mut states = vec![disk(&root)];
        for _ in 0..50 {
            steps += 1;
            let _far = (random.below(2) == 0).then(across);
            let at = w.history.position();
            let mut model = states[at].clone();
            let all: Vec<PathBuf> = model.keys().cloned().collect();
            let mut folders: Vec<PathBuf> = all
                .iter()
                .filter(|path| is_folder(&model, path))
                .cloned()
                .collect();
            folders.push(PathBuf::new());
            let action = random.below(10);
            let context = format!("SPINE_SEED={seed} step {steps} action {action}");
            match action {
                0..=2 if !all.is_empty() => {
                    let source = random.of(&all).clone();
                    let folder = random.of(&folders).clone();
                    let way = *random.of(&[Mode::Copy, Mode::Move]);
                    let choice = *random.of(&[Choice::Keep, Choice::Take, Choice::Both]);
                    let target = folder.join(source.file_name().unwrap());
                    let inside = folder.starts_with(&source)
                        || source.parent().unwrap().starts_with(&target);
                    if inside || model.len() > 60 {
                        continue;
                    }
                    let mut claimed = BTreeSet::new();
                    claim(&model, &source, &target, &mut claimed);
                    merge(&mut model, &source, &target, way, choice, &claimed);
                    let plan = plan(&[root.join(&source)], &root.join(&folder), way, &control)
                        .unwrap_or_else(|error| panic!("{context}: {error}"));
                    let choices = plan
                        .clashes
                        .iter()
                        .map(|clash| (clash.source.clone(), choice))
                        .collect();
                    let report = w.history.transfer(&plan, &choices, &w.trash, &control);
                    assert!(report.outcome.error.is_none(), "{context}");
                }
                3 if !all.is_empty() => {
                    let from = random.of(&all).clone();
                    let name = *random.of(&NAMES);
                    let to = from.with_file_name(name);
                    if !model.contains_key(&to) {
                        graft(&mut model, &from, &to, true);
                    }
                    w.history
                        .rename(&root.join(&from), OsStr::new(name), &control);
                }
                4 => {
                    let path = random.of(&folders).join(random.of(&NAMES));
                    model.entry(path.clone()).or_insert(Entry::Folder(new_mode));
                    w.history.new_folder(&root.join(&path), &control);
                }
                5 if !all.is_empty() => {
                    let path = random.of(&all).clone();
                    for key in below(&model, &path) {
                        model.remove(&key);
                    }
                    w.history.trash(&[root.join(&path)], &w.trash, &control);
                }
                6 if at > 0 => {
                    let to = random.below(at);
                    let undone = w.history.back_to(to, &w.trash, &control);
                    undone.iter().for_each(complete);
                    assert_eq!(w.history.position(), to, "{context}");
                    model = states[to].clone();
                }
                6..=8 if at < w.history.steps().len() => {
                    // Every clash got a choice, and the tree is as it was.
                    assert_eq!(w.redo(), 0, "{context}");
                    model = states[at + 1].clone();
                }
                9 if !all.is_empty() => {
                    let paths = [random.of(&all).clone(), random.of(&all).clone()];
                    // What the test itself needs to read stays.
                    let add = *random.of(&[0, 0o040, 0o004, 0o022]);
                    let remove = *random.of(&[0, 0o040, 0o005, 0o077]) & !add;
                    for path in BTreeSet::from(paths.clone()) {
                        match model.get_mut(&path).unwrap() {
                            Entry::Folder(bits) | Entry::File(bits, ..) => {
                                *bits = (*bits & !remove) | add;
                            }
                        }
                    }
                    let items = paths
                        .iter()
                        .map(|path| (root.join(path), Identity::at(&root.join(path))))
                        .collect();
                    let out = w.history.permissions(items, add, remove, &control);
                    assert!(out.problems.is_empty(), "{context} {:?}", out.problems);
                }
                _ => continue,
            }
            assert_eq!(disk(&root), model, "{context}");
            if !(6..=8).contains(&action) && w.history.position() > at {
                states.truncate(at + 1);
                states.push(model);
            }
        }
    }
}
