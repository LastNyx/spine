//! Planning, merging and the journal, each in a folder of the test's own.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::io::Errno;

use super::fs::{Op, inject};
use super::journal::{self, Journal};
use super::plan::{Choice, Mode, Plan, plan};
use super::run::{Report, run};
use super::tests::{Temp, tree};
use super::trash::Trash;
use super::*;

struct World {
    _temp: Temp,
    root: PathBuf,
    trash: Trash,
}

fn uid() -> u32 {
    fs::metadata("/proc/self").unwrap().uid()
}

/// `src/` and `dst/`, with a Trash and a journal folder beside them.
fn world() -> World {
    world_in(Temp::new())
}

fn world_in(temp: Temp) -> World {
    let root = fs::canonicalize(temp.at("")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("dst")).unwrap();
    let trash = Trash::new(root.join("data"), vec![root.clone()], uid());
    World {
        _temp: temp,
        root,
        trash,
    }
}

impl World {
    fn at(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn put(&self, name: &str, text: &str) {
        let path = self.at(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.at(name)).unwrap()
    }

    fn plan(&self, sources: &[&str], mode: Mode) -> Plan {
        let sources: Vec<PathBuf> = sources.iter().map(|name| self.at(name)).collect();
        plan(&sources, &self.at("dst"), mode, &Control::default()).unwrap()
    }

    fn journal(&self) -> Arc<Journal> {
        Arc::new(Journal::create(&self.at("state/journal")).unwrap())
    }

    fn run(&self, plan: &Plan, choice: Choice) -> Report {
        self.run_with(plan, &all(plan, choice), &Control::default())
    }

    fn run_with(
        &self,
        plan: &Plan,
        choices: &HashMap<PathBuf, Choice>,
        control: &Control,
    ) -> Report {
        run(plan, choices, &self.trash, self.journal(), control)
    }

    /// What the files in the Trash hold, sorted.
    fn trashed(&self) -> Vec<String> {
        let mut held: Vec<String> = fs::read_dir(self.at("data/Trash/files"))
            .into_iter()
            .flatten()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        held.sort();
        held
    }

    /// The files below `name`, each with its text.
    fn files(&self, name: &str) -> BTreeMap<String, String> {
        let top = self.at(name);
        tree(&top)
            .keys()
            .filter(|path| top.join(path).is_file())
            .map(|path| {
                let text = fs::read_to_string(top.join(path)).unwrap();
                (path.to_string_lossy().into_owned(), text)
            })
            .collect()
    }
}

fn all(plan: &Plan, choice: Choice) -> HashMap<PathBuf, Choice> {
    plan.clashes
        .iter()
        .map(|clash| (clash.source.clone(), choice))
        .collect()
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(name, text)| (name.into(), text.into()))
        .collect()
}

fn clean(report: &Report) {
    let out = &report.outcome;
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert!(report.clashes.is_empty(), "{:?}", report.clashes);
}

/// A clash and a file of one side only on each of three levels.
fn levels(w: &World) {
    for (folder, level) in [("d", "1"), ("d/e", "2"), ("d/e/f", "3")] {
        w.put(&format!("src/{folder}/clash"), &format!("new{level}"));
        w.put(&format!("dst/{folder}/clash"), &format!("old{level}"));
        w.put(&format!("src/{folder}/from{level}.txt"), "from");
        w.put(&format!("dst/{folder}/here{level}.txt"), "here");
    }
}

/// Makes every move take the way across filesystems.
fn across() -> inject::Guard {
    inject::set(|op, _| (op == Op::Mount).then_some(Errno::XDEV))
}

#[test]
fn burrow_merge_overwrote_files_inside_folders() {
    for choice in [None, Some(Choice::Keep), Some(Choice::Take)] {
        let w = world();
        w.put("src/d/sub/f", "new");
        w.put("dst/d/sub/f", "old");
        let old = fs::metadata(w.at("dst/d/sub/f")).unwrap().ino();
        let mut held = fs::File::open(w.at("dst/d/sub/f")).unwrap();
        let plan = w.plan(&["src/d"], Mode::Copy);
        let choices = choice.map_or_else(HashMap::new, |choice| all(&plan, choice));
        let report = w.run_with(&plan, &choices, &Control::default());
        assert!(report.outcome.error.is_none());
        // The old file is never written into.
        let mut text = String::new();
        held.read_to_string(&mut text).unwrap();
        assert_eq!(text, "old");
        if choice == Some(Choice::Take) {
            assert_eq!(w.read("dst/d/sub/f"), "new");
            assert_eq!(w.trashed(), ["old"]);
            let kept = fs::metadata(w.at("data/Trash/files/f")).unwrap().ino();
            assert_eq!(kept, old);
        } else {
            assert_eq!(w.read("dst/d/sub/f"), "old");
            assert_eq!(fs::metadata(w.at("dst/d/sub/f")).unwrap().ino(), old);
            assert!(w.trashed().is_empty());
            assert_eq!(report.clashes.len(), usize::from(choice.is_none()));
        }
    }
}

/// Undo can only reverse what the journal names, so a folder that was there
/// before the merge must not be in it.
#[test]
fn burrow_undo_moved_the_whole_merged_folder_to_the_trash() {
    for mode in [Mode::Copy, Mode::Move] {
        let w = world();
        w.put("src/d/sub/added", "a");
        w.put("dst/d/sub/here", "h");
        let plan = w.plan(&["src/d"], mode);
        let journal = w.journal();
        let report = run(
            &plan,
            &HashMap::new(),
            &w.trash,
            journal.clone(),
            &Control::default(),
        );
        clean(&report);
        let into: Vec<PathBuf> = journal::read(journal.path())
            .unwrap()
            .into_iter()
            .map(|record| record.change.path().to_path_buf())
            .filter(|path| path.starts_with(w.at("dst")))
            .collect();
        assert!(!into.is_empty());
        assert!(
            into.iter().all(|path| *path == w.at("dst/d/sub/added")),
            "{into:?}"
        );
    }
}

#[test]
fn planning_lists_every_clash_and_changes_nothing() {
    let w = world();
    levels(&w);
    w.put("src/d/kind", "a file here");
    w.put("dst/d/kind/inside", "x");
    w.put("src/new/a", "12345");
    let before = tree(&w.root);
    let plan = w.plan(&["src/d", "src/new"], Mode::Copy);
    assert_eq!(tree(&w.root), before);
    let mut clashes: Vec<_> = plan
        .clashes
        .iter()
        .map(|clash| clash.target.strip_prefix(w.at("dst")).unwrap())
        .collect();
    clashes.sort();
    let wanted = ["d/clash", "d/e/clash", "d/e/f/clash", "d/kind"].map(Path::new);
    assert_eq!(clashes, wanted);
    let kind = plan
        .clashes
        .iter()
        .find(|clash| clash.target.ends_with("kind"))
        .unwrap();
    assert!(!kind.allows(Choice::Take));
    assert!(kind.allows(Choice::Keep) && kind.allows(Choice::Both));
    // Folders d, e, f and new; three clashes, three lone files, kind and a.
    assert_eq!(plan.items, 12);
    assert_eq!(plan.bytes, 3 * 4 + 3 * 4 + 11 + 5);
    assert!(plan.needed >= plan.bytes && plan.free > 0);
}

#[test]
fn every_choice_three_levels_deep() {
    for mode in [Mode::Copy, Mode::Move] {
        for choice in [Choice::Keep, Choice::Take, Choice::Both] {
            for far in [false, true] {
                let case = format!("{mode:?} {choice:?} {far}");
                let w = world();
                levels(&w);
                let _guard = far.then(across);
                let plan = w.plan(&["src/d"], mode);
                clean(&w.run(&plan, choice));

                let mut dst = BTreeMap::new();
                let mut src = BTreeMap::new();
                let mut trashed = Vec::new();
                for (folder, n) in [("d/", "1"), ("d/e/", "2"), ("d/e/f/", "3")] {
                    let (new, old) = (format!("new{n}"), format!("old{n}"));
                    dst.insert(format!("{folder}from{n}.txt"), "from".to_string());
                    dst.insert(format!("{folder}here{n}.txt"), "here".to_string());
                    let at = format!("{folder}clash");
                    if choice == Choice::Take {
                        dst.insert(at.clone(), new.clone());
                        trashed.push(old);
                    } else {
                        dst.insert(at.clone(), old);
                    }
                    if choice == Choice::Both {
                        dst.insert(format!("{folder}clash (2)"), new.clone());
                    }
                    if mode == Mode::Copy {
                        src.insert(format!("{folder}from{n}.txt"), "from".to_string());
                    }
                    if mode == Mode::Copy || choice == Choice::Keep {
                        src.insert(at, new);
                    }
                }
                assert_eq!(w.files("dst"), dst, "{case}");
                assert_eq!(w.files("src"), src, "{case}");
                assert_eq!(w.trashed(), trashed, "{case}");
                // Emptied source folders go, the others stay.
                let stays = mode == Mode::Copy || choice == Choice::Keep;
                assert_eq!(w.at("src/d/e/f").exists(), stays, "{case}");
                assert_eq!(w.at("src/d").exists(), stays, "{case}");
                assert!(w.at("src").exists(), "{case}");
            }
        }
    }
}

#[test]
fn a_file_against_a_folder_keeps_or_keeps_both() {
    let w = world();
    w.put("src/a.txt", "file");
    w.put("dst/a.txt/inside", "x");
    w.put("src/b/inside", "y");
    w.put("dst/b", "file here");
    let plan = w.plan(&["src/a.txt", "src/b"], Mode::Copy);
    let report = w.run(&plan, Choice::Take);
    assert_eq!(report.clashes.len(), 2);
    assert!(report.outcome.changes.is_empty());
    clean(&w.run(&plan, Choice::Both));
    let wanted = map(&[
        ("a (2).txt", "file"),
        ("a.txt/inside", "x"),
        ("b", "file here"),
        ("b (2)/inside", "y"),
    ]);
    assert_eq!(w.files("dst"), wanted);
}

#[test]
fn keeping_both_leaves_the_names_the_other_sources_need() {
    let w = world();
    w.put("src/d/f", "new");
    w.put("src/d/f (2)", "other");
    w.put("dst/d/f", "old");
    let plan = w.plan(&["src/d"], Mode::Copy);
    clean(&w.run(&plan, Choice::Both));
    let wanted = map(&[("d/f", "old"), ("d/f (2)", "other"), ("d/f (3)", "new")]);
    assert_eq!(w.files("dst"), wanted);
}

#[test]
fn pasting_where_it_already_is_never_trashes_the_source() {
    for mode in [Mode::Copy, Mode::Move] {
        let w = world();
        w.put("dst/f", "one");
        w.put("dst/d/g", "two");
        let plan = w.plan(&["dst/f", "dst/d"], mode);
        assert_eq!(plan.clashes.len(), 2);
        assert!(plan.clashes.iter().all(|c| !c.allows(Choice::Take)));
        let report = w.run(&plan, Choice::Take);
        assert!(report.outcome.changes.is_empty());
        let report = w.run(&plan, Choice::Both);
        assert!(report.outcome.error.is_none());
        assert!(w.trashed().is_empty());
        let mut wanted = map(&[("f", "one"), ("d/g", "two")]);
        // Moving a thing to where it is does nothing.
        if mode == Mode::Copy {
            wanted.extend(map(&[("f (2)", "one"), ("d (2)/g", "two")]));
        }
        assert_eq!(w.files("dst"), wanted);
    }
}

#[test]
fn a_folder_that_holds_the_source_is_not_merged_into() {
    let w = world();
    w.put("dst/a/a/f", "x");
    let sources = [w.at("dst/a/a")];
    let planned = plan(&sources, &w.at("dst"), Mode::Move, &Control::default());
    assert!(matches!(planned, Err(Error::IntoItself(_))));
    let sources = [w.at("dst/a")];
    let planned = plan(&sources, &w.at("dst/a/a"), Mode::Copy, &Control::default());
    assert!(matches!(planned, Err(Error::IntoItself(_))));
}

#[test]
fn a_target_that_changed_since_the_plan_is_a_new_clash() {
    for mode in [Mode::Copy, Mode::Move] {
        for far in [false, true] {
            let w = world();
            w.put("src/d/appears", "new1");
            w.put("src/d/changes", "new2");
            w.put("src/d/turns/inside", "new3");
            w.put("src/d/plain", "new4");
            w.put("dst/d/changes", "old");
            w.put("dst/d/turns/keep", "k");
            let _guard = far.then(across);
            let plan = w.plan(&["src/d"], mode);
            w.put("dst/d/appears", "surprise");
            w.put("dst/d/changes", "edited since");
            fs::rename(w.at("dst/d/turns"), w.at("turned")).unwrap();
            w.put("dst/d/turns", "now a file");
            let report = w.run(&plan, Choice::Take);
            assert!(report.outcome.error.is_none());
            let mut clashes: Vec<_> = report
                .clashes
                .iter()
                .map(|clash| clash.target.file_name().unwrap())
                .collect();
            clashes.sort();
            assert_eq!(clashes, ["appears", "changes", "turns"]);
            let wanted = map(&[
                ("d/appears", "surprise"),
                ("d/changes", "edited since"),
                ("d/plain", "new4"),
                ("d/turns", "now a file"),
            ]);
            assert_eq!(w.files("dst"), wanted);
            assert!(w.trashed().is_empty());
            assert_eq!(w.read("src/d/appears"), "new1");
            assert_eq!(w.read("src/d/turns/inside"), "new3");
        }
    }
}

#[test]
fn a_target_that_appears_during_the_run_is_not_replaced() {
    let w = world();
    w.put("src/f", "new");
    let plan = w.plan(&["src/f"], Mode::Copy);
    let target = w.at("dst/f");
    let _guard = inject::set(move |op, path| {
        if op == Op::Rename && path == target {
            fs::write(path, "raced").unwrap();
        }
        None
    });
    let report = w.run(&plan, Choice::Take);
    assert_eq!(report.clashes.len(), 1);
    assert_eq!(w.files("dst"), map(&[("f", "raced")]));
}

#[test]
fn too_little_space_is_reported_before_anything_changes() {
    let w = world();
    levels(&w);
    let _guard = inject::set(|op, _| (op == Op::Space).then_some(Errno::NOSPC));
    let plan = w.plan(&["src/d"], Mode::Copy);
    assert_eq!(plan.free, 0);
    assert!(plan.needed > 0);
    let before = (tree(&w.at("src")), tree(&w.at("dst")));
    let report = w.run(&plan, Choice::Take);
    assert!(
        matches!(report.outcome.error, Some(Error::NoSpace { .. })),
        "{:?}",
        report.outcome.error
    );
    assert!(report.outcome.changes.is_empty());
    assert_eq!((tree(&w.at("src")), tree(&w.at("dst"))), before);
    assert!(!w.at("data").exists());
}

#[test]
fn a_trash_that_refuses_keeps_the_old_file() {
    for mode in [Mode::Copy, Mode::Move] {
        for far in [false, true] {
            let mut w = world();
            // It knows no mount, so it can take nothing.
            w.trash = Trash::new(w.at("data"), Vec::new(), uid());
            w.put("src/d/a", "new");
            w.put("src/d/b", "lone");
            w.put("dst/d/a", "old");
            let _guard = far.then(across);
            let plan = w.plan(&["src/d"], mode);
            let report = w.run(&plan, Choice::Take);
            assert!(report.outcome.error.is_none());
            let problems = &report.outcome.problems;
            assert!(
                matches!(&problems[..], [Problem { path, kind: ProblemKind::NoTrash(_) }]
                    if *path == w.at("dst/d/a")),
                "{problems:?}"
            );
            // No temporary file is left either.
            assert_eq!(w.files("dst"), map(&[("d/a", "old"), ("d/b", "lone")]));
            assert_eq!(w.read("src/d/a"), "new");
        }
    }
}

/// The paths below `root` as the journal says they are now, starting from
/// `tree`.
fn replay(mut model: BTreeMap<PathBuf, String>, journal: &Path) -> BTreeMap<PathBuf, String> {
    let records = journal::read(journal).unwrap();
    let after = records.iter().filter(|record| record.done);
    assert_eq!(after.clone().count() * 2, records.len(), "{records:?}");
    for record in after {
        match &record.change {
            Change::CreatedDir { path, .. } => {
                model.insert(path.clone(), "dir".into());
            }
            Change::Created { from, path, .. } => {
                let held = model[from.as_ref().unwrap()].clone();
                assert!(model.insert(path.clone(), held).is_none());
            }
            Change::Moved { from, path, .. } | Change::Trashed { from, path, .. } => {
                let held = model.remove(from).unwrap();
                assert!(model.insert(path.clone(), held).is_none());
            }
            Change::RemovedSource { path, .. } | Change::RemovedDir { path, .. } => {
                model.remove(path).unwrap();
            }
            Change::Mode { .. } => unreachable!("a copy or move changes no mode"),
        }
    }
    model
}

/// Every file and folder of the two sides and in the Trash, by full path.
fn disk(w: &World) -> BTreeMap<PathBuf, String> {
    let mut all = BTreeMap::new();
    for top in ["src", "dst", "data/Trash/files"] {
        let top = w.at(top);
        for (name, held) in tree(&top) {
            let held = if held.starts_with("dir") {
                "dir".into()
            } else {
                held
            };
            all.insert(top.join(name), held);
        }
    }
    // The Trash's own folder is not a change to a user's file.
    all.remove(&w.at("data/Trash/files").join(""));
    all
}

#[test]
fn cancel_after_every_item_leaves_a_journal_that_matches_the_disk() {
    for (mode, far) in [(Mode::Copy, false), (Mode::Move, false), (Mode::Move, true)] {
        for stop in 0..=50 {
            // In memory where there is some: thousands of syncs on a disk
            // take minutes.
            let memory = Path::new("/dev/shm");
            let w = if memory.is_dir() {
                world_in(Temp::under(memory))
            } else {
                world()
            };
            // Fifty items: the folder d, its folder e and 48 files.
            for n in 0..48 {
                let folder = if n % 2 == 0 { "d" } else { "d/e" };
                w.put(&format!("src/{folder}/{n:02}"), &format!("new{n}"));
                if n % 3 == 0 {
                    w.put(&format!("dst/{folder}/{n:02}"), &format!("old{n}"));
                }
            }
            let before = disk(&w);
            let control = Arc::new(Control::default());
            let watched = control.clone();
            let _guard = inject::set(move |op, _| {
                if watched.progress().items_done >= stop {
                    watched.cancel();
                }
                (far && op == Op::Mount).then_some(Errno::XDEV)
            });
            if stop == 0 {
                control.cancel();
            }
            let plan = w.plan(&["src/d"], mode);
            assert_eq!(plan.items, 50);
            let journal = w.journal();
            let choices = all(&plan, Choice::Take);
            let report = run(&plan, &choices, &w.trash, journal.clone(), &control);
            let case = format!("{mode:?} {far} {stop}");
            // The two merged folders are counted last and change nothing.
            if stop < 48 {
                assert!(
                    matches!(report.outcome.error, Some(Error::Cancelled)),
                    "{case}: {:?}",
                    report.outcome.error
                );
            }
            assert_eq!(replay(before, journal.path()), disk(&w), "{case}");
            // The identities are those on disk, where nothing moved on since.
            let changes = &report.outcome.changes;
            for (at, change) in changes.iter().enumerate() {
                let (Change::Created { path, id, .. }
                | Change::Moved { path, id, .. }
                | Change::Trashed { path, id, .. }) = change
                else {
                    continue;
                };
                if !changes[at + 1..].iter().any(|later| later.path() == path) {
                    assert_eq!(Identity::at(path), *id, "{case}");
                }
            }
        }
    }
}

#[test]
fn the_journal_is_private_and_reads_back() {
    let w = world();
    let name = OsStr::from_bytes(b"a\tb\n%41 \xff");
    fs::write(w.at("src").join(name), "x").unwrap();
    let sources = [w.at("src").join(name)];
    let plan = plan(&sources, &w.at("dst"), Mode::Copy, &Control::default()).unwrap();
    let journal = w.journal();
    let report = run(
        &plan,
        &HashMap::new(),
        &w.trash,
        journal.clone(),
        &Control::default(),
    );
    clean(&report);
    assert_eq!(fs::metadata(journal.path()).unwrap().mode() & 0o777, 0o600);
    let records = journal::read(journal.path()).unwrap();
    let done: Vec<&Change> = records
        .iter()
        .filter(|record| record.done)
        .map(|record| &record.change)
        .collect();
    assert_eq!(done, report.outcome.changes.iter().collect::<Vec<_>>());
    // A line cut short by a crash is passed over.
    let mut text = fs::read(journal.path()).unwrap();
    text.extend_from_slice(b"after\tcreated\t/half");
    fs::write(journal.path(), text).unwrap();
    assert_eq!(journal::read(journal.path()).unwrap().len(), records.len());
    assert_ne!(w.journal().path(), w.journal().path());
}

#[test]
fn a_change_that_cannot_be_recorded_is_not_made() {
    for mode in [Mode::Copy, Mode::Move] {
        let w = world();
        w.put("src/d/a", "new");
        w.put("dst/d/a", "old");
        let plan = w.plan(&["src/d"], mode);
        let _guard = inject::set(|op, path| {
            let journal = path.extension() == Some(OsStr::new("journal"));
            (journal && op == Op::Write).then_some(Errno::NOSPC)
        });
        let report = w.run(&plan, Choice::Take);
        assert!(report.outcome.error.is_some());
        assert_eq!(w.files("src"), map(&[("d/a", "new")]));
        assert_eq!(w.files("dst"), map(&[("d/a", "old")]));
    }
}

/// What is on record before a change names it well enough to find it.
#[test]
fn a_change_cut_short_is_on_record_beforehand() {
    let w = world();
    w.put("src/f", "text");
    let id = Identity::at(&w.at("src/f"));
    let plan = w.plan(&["src/f"], Mode::Move);
    let target = w.at("dst/f");
    let _guard =
        inject::set(move |op, path| (op == Op::Rename && path == target).then_some(Errno::IO));
    let journal = w.journal();
    let report = run(
        &plan,
        &HashMap::new(),
        &w.trash,
        journal.clone(),
        &Control::default(),
    );
    assert!(report.outcome.error.is_some());
    let records = journal::read(journal.path()).unwrap();
    assert!(
        matches!(&records[..], [journal::Record { done: false, change: Change::Moved { from, path, id: was } }]
            if *from == w.at("src/f") && *path == w.at("dst/f") && *was == id),
        "{records:?}"
    );
}

#[test]
fn links_are_taken_and_moved_as_links() {
    let w = world();
    symlink("nowhere", w.at("src/l")).unwrap();
    w.put("dst/l", "old");
    let plan = w.plan(&["src/l"], Mode::Move);
    clean(&w.run(&plan, Choice::Take));
    assert_eq!(fs::read_link(w.at("dst/l")).unwrap(), Path::new("nowhere"));
    assert_eq!(w.trashed(), ["old"]);
}

/// Two names of one file are still two entries: only moving an entry to
/// where it already is does nothing.
#[test]
fn a_move_onto_another_name_of_the_same_file_keeps_both() {
    let w = world();
    w.put("src/f", "one");
    fs::hard_link(w.at("src/f"), w.at("dst/f")).unwrap();
    let plan = w.plan(&["src/f"], Mode::Move);
    assert!(!plan.clashes[0].allows(Choice::Take));
    clean(&w.run(&plan, Choice::Both));
    assert_eq!(w.files("dst"), map(&[("f", "one"), ("f (2)", "one")]));
    assert!(w.files("src").is_empty());
}

#[test]
fn progress_reaches_its_total_whatever_was_chosen() {
    for mode in [Mode::Copy, Mode::Move] {
        for choice in [Choice::Keep, Choice::Take, Choice::Both] {
            let w = world();
            levels(&w);
            let plan = w.plan(&["src/d"], mode);
            let control = Control::default();
            clean(&w.run_with(&plan, &all(&plan, choice), &control));
            let at = control.progress();
            let done = (at.items_done, at.bytes_done);
            let total = (at.items_total, at.bytes_total);
            assert_eq!(done, total, "{mode:?} {choice:?}");
        }
    }
}

/// The three ways a new file reaches a name: copied, renamed, or copied by a
/// move across filesystems.
const WAYS: [(Mode, bool); 3] = [(Mode::Copy, false), (Mode::Move, false), (Mode::Move, true)];

/// `src/f` to take the place of `dst/f`.
fn replacing() -> World {
    let w = world();
    w.put("src/f", "new");
    w.put("dst/f", "old");
    w
}

/// Answers `hook` for the first rename to `target`, which puts the new one
/// there; the old one has left by then.
fn at_placing(
    target: PathBuf,
    across: bool,
    mut hook: impl FnMut() -> Option<Errno> + 'static,
) -> inject::Guard {
    let mut first = true;
    inject::set(move |op, path| match op {
        Op::Mount if across => Some(Errno::XDEV),
        Op::Rename if path == target && std::mem::take(&mut first) => hook(),
        _ => None,
    })
}

fn inode(path: PathBuf) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

fn entries(path: PathBuf) -> usize {
    fs::read_dir(path).map_or(0, |entries| entries.count())
}

fn left_in_trash(report: &Report) -> Vec<(&Path, &Path)> {
    report
        .outcome
        .problems
        .iter()
        .filter_map(|problem| match &problem.kind {
            ProblemKind::LeftInTrash { file, .. } => Some((&*problem.path, &**file)),
            _ => None,
        })
        .collect()
}

#[test]
fn failed_replace_puts_the_old_file_back() {
    for (mode, across) in WAYS {
        let w = replacing();
        let old = inode(w.at("dst/f"));
        let plan = w.plan(&["src/f"], mode);
        let journal = w.journal();
        let report = {
            let _hook = at_placing(w.at("dst/f"), across, || Some(Errno::IO));
            let control = Control::default();
            run(
                &plan,
                &all(&plan, Choice::Take),
                &w.trash,
                journal.clone(),
                &control,
            )
        };
        assert!(report.outcome.error.is_some(), "{mode:?} {across}");
        assert!(
            report.outcome.problems.is_empty(),
            "{:?}",
            report.outcome.problems
        );
        assert_eq!(inode(w.at("dst/f")), old);
        assert_eq!(w.read("dst/f"), "old");
        assert_eq!(w.read("src/f"), "new");
        assert_eq!(entries(w.at("dst")), 1);
        assert_eq!(entries(w.at("data/Trash/files")), 0);
        assert_eq!(entries(w.at("data/Trash/info")), 0);
        // Nothing is left for undo to reverse.
        assert_eq!(report.outcome.changes, []);
        // The `before` line of the failed change is not the last one.
        assert!(
            journal::unfinished(&w.at("state/journal"))
                .unwrap()
                .is_empty()
        );
        let records = journal::read(journal.path()).unwrap();
        assert!(records.iter().any(|record| record.done
            && matches!(&record.change, Change::Moved { from, path, .. }
                if from.starts_with(w.at("data/Trash/files")) && *path == w.at("dst/f"))));
    }
}

#[test]
fn failed_replace_with_the_name_taken_keeps_both_and_says_so() {
    for (mode, across) in WAYS {
        let w = replacing();
        let old = inode(w.at("dst/f"));
        let plan = w.plan(&["src/f"], mode);
        let report = {
            let taken = w.at("dst/f");
            let _hook = at_placing(w.at("dst/f"), across, move || {
                fs::write(&taken, "other").unwrap();
                None
            });
            w.run(&plan, Choice::Take)
        };
        assert!(report.outcome.error.is_none(), "{:?}", report.outcome.error);
        assert_eq!(report.clashes.len(), 1);
        let kept = w.at("data/Trash/files/f");
        assert_eq!(left_in_trash(&report), [(&*w.at("dst/f"), &*kept)]);
        assert_eq!(w.read("dst/f"), "other");
        assert_eq!(w.read("src/f"), "new");
        assert_eq!(inode(kept), old);
        assert_eq!(w.trashed(), ["old"]);
        assert_eq!(entries(w.at("data/Trash/info")), 1);
        // Still known, so that undo can bring it back.
        assert!(matches!(
            report.outcome.changes[..],
            [Change::Trashed { .. }]
        ));
    }
}

#[test]
fn failed_replace_after_a_rename_that_would_have_to_replace() {
    let w = replacing();
    let old = inode(w.at("dst/f"));
    let plan = w.plan(&["src/f"], Mode::Move);
    let report = {
        let target = w.at("dst/f");
        let mut first = true;
        // The rename is not supported, and then the copy cannot be made.
        let _hook = inject::set(move |op, path| match op {
            Op::Rename if path == target && std::mem::take(&mut first) => Some(Errno::INVAL),
            Op::Create if path.starts_with(target.parent().unwrap()) => Some(Errno::NOSPC),
            _ => None,
        });
        w.run(&plan, Choice::Take)
    };
    assert!(report.outcome.error.is_some());
    assert_eq!(inode(w.at("dst/f")), old);
    assert_eq!(w.read("src/f"), "new");
    assert_eq!(entries(w.at("data/Trash/files")), 0);
    assert_eq!(entries(w.at("data/Trash/info")), 0);
}

/// A full disk takes the journal with it; the old file must come back anyway.
#[test]
fn failed_replace_when_the_journal_can_no_longer_be_written() {
    // From the line after the Trash step, and from the one before the new file.
    for (mode, from) in [
        (Mode::Copy, 2),
        (Mode::Copy, 3),
        (Mode::Move, 2),
        (Mode::Move, 3),
    ] {
        let w = replacing();
        let old = inode(w.at("dst/f"));
        let plan = w.plan(&["src/f"], mode);
        let report = {
            let mut lines = 0;
            let _hook = inject::set(move |op, path| {
                let line = op == Op::Write && path.extension() == Some(OsStr::new("journal"));
                lines += u32::from(line);
                (line && lines >= from).then_some(Errno::NOSPC)
            });
            w.run(&plan, Choice::Take)
        };
        assert!(report.outcome.error.is_some());
        assert_eq!(inode(w.at("dst/f")), old, "{mode:?} {from}");
        assert_eq!(w.read("src/f"), "new");
        assert_eq!(entries(w.at("data/Trash/files")), 0);
        assert_eq!(entries(w.at("data/Trash/info")), 0);
    }
}

#[test]
fn unfinished_finds_the_step_cut_after_any_line_of_a_merge() {
    let w = world();
    for n in 0..10 {
        w.put(&format!("src/d/{n}"), "new");
        if n % 2 == 0 {
            w.put(&format!("dst/d/{n}"), "old");
        }
    }
    let plan = w.plan(&["src/d"], Mode::Move);
    let journal = w.journal();
    {
        let _hook = across();
        let control = Control::default();
        clean(&run(
            &plan,
            &all(&plan, Choice::Take),
            &w.trash,
            journal.clone(),
            &control,
        ));
    }
    let text = fs::read_to_string(journal.path()).unwrap();
    // The change lines alone, as an older Spine wrote them.
    let lines: Vec<&str> = text
        .split_inclusive('\n')
        .filter(|line| line.starts_with("before\t") || line.starts_with("after\t"))
        .collect();
    let records = journal::read(journal.path()).unwrap();
    assert_eq!(records.len(), lines.len());
    let cut = w.at("cut");
    fs::create_dir(&cut).unwrap();
    let file = cut.join("1.journal");
    for count in 0..=lines.len() {
        // Whole lines, and then with half of the next one.
        for half in [0, lines.get(count).map_or(0, |line| line.len() / 2)] {
            let next = lines.get(count).map_or("", |line| &line[..half]);
            let held = lines[..count].concat() + next;
            fs::write(&file, &held).unwrap();
            let before = tree(&w.root);
            let found = journal::unfinished(&cut).unwrap();
            assert_eq!(tree(&w.root), before);
            match records[..count].last().filter(|record| !record.done) {
                None => assert!(found.is_empty(), "{count}: {found:?}"),
                Some(record) => {
                    let [step] = &found[..] else {
                        panic!("{count}: {found:?}");
                    };
                    assert_eq!(step.journal, file);
                    assert_eq!(step.change.as_ref(), Some(&record.change));
                    assert_eq!(step.on_disk[0].path, record.change.path());
                    for seen in &step.on_disk {
                        let now = fs::symlink_metadata(&seen.path).ok();
                        assert_eq!(seen.id.map(|id| id.inode), now.map(|meta| meta.ino()));
                    }
                }
            }
        }
    }
}

#[test]
fn unfinished_is_empty_without_a_journal_folder() {
    let w = world();
    assert!(journal::unfinished(&w.at("none")).unwrap().is_empty());
}

#[test]
fn restore_can_be_given_a_journal() {
    let w = world();
    w.put("src/f", "text");
    let out = w.trash.trash(&w.at("src/f"), &Control::default());
    assert!(out.error.is_none(), "{:?}", out.error);
    let item = w.trash.list().items.remove(0);
    let journal = w.journal();
    let out = w
        .trash
        .restore_journaled(&item, journal.clone(), &Control::default());
    assert!(out.error.is_none(), "{:?}", out.error);
    let records = journal::read(journal.path()).unwrap();
    assert_eq!(records.len(), 2);
    assert!(matches!(&records[1].change, Change::Moved { path, .. } if *path == w.at("src/f")));
}
