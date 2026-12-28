//! Changes of permissions, each in a folder of the test's own.

use std::cell::Cell;
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rustix::io::Errno;

use super::fs::{Op, inject};
use super::tests::Temp;
use super::trash::Trash;
use super::undo::{Action, History, Why};
use super::*;

struct World {
    _temp: Temp,
    root: PathBuf,
    trash: Trash,
    history: History,
}

fn world() -> World {
    let temp = Temp::new();
    let root = fs::canonicalize(temp.at("")).unwrap();
    fs::create_dir_all(root.join("w")).unwrap();
    let uid = fs::metadata("/proc/self").unwrap().uid();
    World {
        trash: Trash::new(root.join("data"), vec![root.clone()], uid),
        history: History::new(root.join("state/journal")),
        root,
        _temp: temp,
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn set(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

impl World {
    fn at(&self, name: &str) -> PathBuf {
        self.root.join("w").join(name)
    }

    fn file(&self, name: &str, bits: u32) -> PathBuf {
        let path = self.at(name);
        fs::write(&path, name).unwrap();
        set(&path, bits);
        path
    }

    fn folder(&self, name: &str, bits: u32) -> PathBuf {
        let path = self.at(name);
        fs::create_dir(&path).unwrap();
        set(&path, bits);
        path
    }

    fn apply(&mut self, items: &[PathBuf], add: u32, remove: u32) -> Outcome {
        let items = looked_at(items);
        self.history
            .permissions(items, add, remove, &Control::default())
    }

    fn journals(&self) -> Vec<PathBuf> {
        let mut all: Vec<PathBuf> = fs::read_dir(self.root.join("state/journal"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        all.sort();
        all
    }
}

fn looked_at(items: &[PathBuf]) -> Vec<(PathBuf, Identity)> {
    items
        .iter()
        .map(|path| (path.clone(), Identity::at(path)))
        .collect()
}

#[test]
fn props_one_file_is_changed_and_taken_back_and_done_again() {
    let mut w = world();
    let a = w.file("a", 0o644);
    let out = w.apply(std::slice::from_ref(&a), 0o100, 0o004);
    assert!(out.error.is_none() && out.problems.is_empty());
    assert_eq!(mode(&a), 0o740);
    assert!(matches!(
        out.changes[..],
        [Change::Mode {
            from: 0o644,
            to: 0o740,
            ..
        }]
    ));
    assert!(matches!(
        w.history.steps()[0].action,
        Action::Permissions { .. }
    ));

    let undone = w.history.undo(&w.trash, &Control::default()).unwrap();
    assert!(undone.complete(), "{:?}", undone.left);
    assert_eq!(mode(&a), 0o644);

    let control = Control::default();
    let redo = w.history.prepare_redo(&control).unwrap().unwrap();
    let report = w.history.redo(redo, &w.trash, &control).unwrap();
    assert!(report.outcome.error.is_none() && report.outcome.problems.is_empty());
    assert_eq!(mode(&a), 0o740);
    assert_eq!(w.history.position(), 1);
}

#[test]
fn props_redo_reaches_what_an_earlier_redo_made_anew() {
    let mut w = world();
    let control = Control::default();
    let (made, copies) = (w.at("made"), w.folder("into", 0o755));
    let source = w.file("a", 0o644);
    let plan = plan::plan(&[source], &copies, plan::Mode::Copy, &control).unwrap();
    w.history
        .transfer(&plan, &Default::default(), &w.trash, &control);
    w.history.new_folder(&made, &control);
    let items = [copies.join("a"), made.clone()];
    w.apply(&items, 0, 0o044);
    let changed = items.each_ref().map(|p| mode(p));
    w.history.back_to(0, &w.trash, &control);
    assert!(!items[0].exists() && !made.exists());

    for _ in 0..3 {
        let redo = w.history.prepare_redo(&control).unwrap().unwrap();
        let report = w.history.redo(redo, &w.trash, &control).unwrap();
        let problems = &report.outcome.problems;
        assert!(problems.is_empty(), "{problems:?}");
    }
    assert_eq!(items.each_ref().map(|p| mode(p)), changed);
}

/// A move may be a rename one time and a copy the next, as between two
/// filesystems: each of the first run, the undo and the redo, either way.
#[test]
fn props_redo_reaches_what_a_move_renamed_or_copied() {
    for ways in 0..8 {
        let copy = |bit: u32| {
            (ways & bit != 0).then(|| inject::set(|op, _| (op == Op::Mount).then_some(Errno::XDEV)))
        };
        let mut w = world();
        let control = Control::default();
        let (from, into) = (w.folder("d", 0o755), w.folder("into", 0o755));
        w.folder("d/sub", 0o755);
        w.file("d/sub/f", 0o600);
        {
            let _across = copy(1);
            let plan = plan::plan(&[from], &into, plan::Mode::Move, &control).unwrap();
            w.history
                .transfer(&plan, &Default::default(), &w.trash, &control);
        }
        let items = [into.join("d/sub/f"), into.join("d/sub")];
        w.apply(&items, 0o040, 0);
        {
            let _across = copy(2);
            let undone = w.history.back_to(0, &w.trash, &control);
            assert!(undone.iter().all(|undone| undone.complete()), "ways {ways}");
        }

        for _ in 0..2 {
            let _across = copy(4);
            let redo = w.history.prepare_redo(&control).unwrap().unwrap();
            let report = w.history.redo(redo, &w.trash, &control).unwrap();
            let problems = &report.outcome.problems;
            assert!(problems.is_empty(), "ways {ways}: {problems:?}");
        }
        assert_eq!(
            items.each_ref().map(|p| mode(p)),
            [0o640, 0o755],
            "ways {ways}"
        );
    }
}

#[test]
fn props_a_folder_is_changed() {
    let mut w = world();
    let d = w.folder("d", 0o755);
    w.apply(std::slice::from_ref(&d), 0, 0o055);
    assert_eq!(mode(&d), 0o700);
}

#[test]
fn props_several_with_mixed_modes_change_only_the_touched_bits() {
    let mut w = world();
    let items = [
        w.file("a", 0o600),
        w.file("b", 0o755),
        w.file("same", 0o640),
    ];
    let out = w.apply(&items, 0o040, 0);
    assert_eq!(items.each_ref().map(|p| mode(p)), [0o640, 0o755, 0o640]);
    // Those that had it already are not a change.
    assert_eq!(out.changes.len(), 1);
    w.history.undo(&w.trash, &Control::default()).unwrap();
    assert_eq!(items.each_ref().map(|p| mode(p)), [0o600, 0o755, 0o640]);
}

#[test]
fn props_special_bits_are_kept_and_never_set() {
    let mut w = world();
    let d = w.folder("sticky", 0o1755);
    let f = w.file("setuid", 0o4755);
    w.apply(&[d.clone(), f.clone()], 0o7020, 0o7001);
    assert_eq!(mode(&d), 0o1774);
    assert_eq!(mode(&f), 0o4774);
    let plain = w.file("plain", 0o644);
    w.apply(std::slice::from_ref(&plain), 0o6000, 0);
    assert_eq!(mode(&plain), 0o644);
}

#[test]
fn props_a_link_is_left_untouched() {
    let mut w = world();
    let target = w.file("target", 0o644);
    let link = w.at("link");
    symlink("target", &link).unwrap();
    let out = w.apply(std::slice::from_ref(&link), 0o111, 0);
    assert!(out.changes.is_empty());
    assert_eq!(out.problems.len(), 1);
    assert_eq!(mode(&target), 0o644);
    assert!(w.history.steps().is_empty());
}

#[test]
fn props_a_file_swapped_for_a_link_before_apply_is_left() {
    let mut w = world();
    let target = w.file("target", 0o644);
    let a = w.file("a", 0o600);
    let looked = looked_at(std::slice::from_ref(&a));
    fs::remove_file(&a).unwrap();
    symlink("target", &a).unwrap();
    let out = w.history.permissions(looked, 0o111, 0, &Control::default());
    assert!(out.changes.is_empty());
    assert!(matches!(out.problems[0].kind, ProblemKind::ModeKept(_)));
    assert_eq!(mode(&target), 0o644);
}

#[test]
fn props_a_file_of_another_user_that_cannot_be_changed_is_told() {
    let mut w = world();
    let a = w.file("a", 0o644);
    let _no = inject::set(|op, _| (op == Op::SetAttr).then_some(Errno::PERM));
    let out = w.apply(std::slice::from_ref(&a), 0o111, 0);
    assert!(out.changes.is_empty());
    assert_eq!(out.problems.len(), 1);
    assert_eq!(mode(&a), 0o644);
}

#[test]
fn props_undo_leaves_what_someone_else_changed() {
    let mut w = world();
    let a = w.file("a", 0o644);
    let b = w.file("b", 0o644);
    w.apply(&[a.clone(), b.clone()], 0o100, 0);
    set(&a, 0o600);
    let undone = w.history.undo(&w.trash, &Control::default()).unwrap();
    assert_eq!(undone.left.len(), 1);
    assert_eq!(undone.left[0].why, Why::Changed);
    assert_eq!((mode(&a), mode(&b)), (0o600, 0o644));
}

#[test]
fn props_undo_leaves_another_file_at_the_name() {
    let mut w = world();
    let a = w.file("a", 0o644);
    w.apply(std::slice::from_ref(&a), 0o100, 0);
    fs::rename(&a, w.at("moved")).unwrap();
    w.file("a", 0o744);
    let undone = w.history.undo(&w.trash, &Control::default()).unwrap();
    assert_eq!(undone.left[0].why, Why::Changed);
    assert_eq!(mode(&a), 0o744);
}

#[test]
fn props_a_cancelled_apply_keeps_what_was_done_to_be_undone() {
    let mut w = world();
    let items = [w.file("a", 0o644), w.file("b", 0o644)];
    let control = Arc::new(Control::default());
    let calls = Rc::new(Cell::new(0));
    let (stop, seen) = (control.clone(), calls.clone());
    let hook = inject::set(move |op, _| {
        if op == Op::SetAttr {
            seen.set(seen.get() + 1);
            stop.cancel();
        }
        None
    });
    let out = w.history.permissions(looked_at(&items), 0o100, 0, &control);
    drop(hook);
    assert!(matches!(out.error, Some(Error::Cancelled)));
    assert_eq!(calls.get(), 1);
    assert_eq!(out.changes.len(), 1);
    w.history.undo(&w.trash, &Control::default()).unwrap();
    assert_eq!(items.each_ref().map(|p| mode(p)), [0o644, 0o644]);
}

#[test]
fn props_a_step_cut_off_in_the_middle_is_told_of() {
    let mut w = world();
    let items = [w.file("a", 0o644), w.file("b", 0o644)];
    w.apply(&items, 0o100, 0);
    // As a crash between the second change and its record leaves it.
    let journal = w.journals().remove(0);
    let text = fs::read_to_string(&journal).unwrap();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let last = lines
        .iter()
        .rposition(|line| line.starts_with("before"))
        .unwrap();
    fs::write(&journal, lines[..=last].concat()).unwrap();
    let found = journal::unfinished_on(&w.root.join("state/journal"), &[]).unwrap();
    let told = found[0].lines();
    assert_eq!(
        told[0],
        format!(
            "Permissions in {} was cut off. 1 item was done.",
            w.at("").components().as_path().display()
        )
    );
    assert_eq!(
        told[1],
        "Stopped at b: its permissions are the new ones (744)"
    );
}

#[test]
fn props_a_mode_line_reads_back_and_an_old_journal_still_reads() {
    let mut w = world();
    let a = w.file("a", 0o644);
    w.apply(std::slice::from_ref(&a), 0o100, 0);
    let records = journal::read(&w.journals()[0]).unwrap();
    assert_eq!(records.len(), 2);
    assert!(!records[0].done && records[1].done);
    assert!(matches!(
        records[1].change,
        Change::Mode {
            from: 0o644,
            to: 0o744,
            ..
        }
    ));

    let old = w.at("old.journal");
    fs::write(
        &old,
        "spine-journal\t1\nafter\trmdir\t/x/d\t/y/d\t\t1\t2\t3\t4\t5\t750\n\
         after\tmoved\t/x/b\t/x/a\t\t1\t2\t3\t4\t5\t0\nend\tdone\n",
    )
    .unwrap();
    let records = journal::read(&old).unwrap();
    assert!(matches!(
        records[0].change,
        Change::RemovedDir { mode: 0o750, .. }
    ));
    assert!(matches!(records[1].change, Change::Moved { .. }));
}
