//! Renaming many, in folders of its own.

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::rc::Rc;

use rustix::io::Errno;

use super::fs::{Op, inject, leftovers};
use super::journal;
use super::rename_many::{Pair, rename_all_folding};
use super::tests::Temp;
use super::trash::Trash;
use super::undo::{History, Why};
use super::*;
use crate::history::label;
use crate::jobs;

/// Old and new name of each item of a batch.
type Batch = &'static [(&'static str, &'static str)];

const PLAIN: Batch = &[("a", "x"), ("b", "y")];
const SWAP: Batch = &[("a", "b"), ("b", "a")];
const CIRCLE: Batch = &[("a", "b"), ("b", "c"), ("c", "a")];
const CHAIN: Batch = &[("a", "b"), ("b", "c"), ("c", "d")];
/// A plain one, a chain and two circles in one batch.
const MIXED: Batch = &[
    ("a", "b"),
    ("b", "a"),
    ("c", "d"),
    ("d", "e"),
    ("e", "c"),
    ("f", "g"),
    ("g", "h"),
    ("i", "j"),
];
const ALL: [Batch; 5] = [PLAIN, SWAP, CIRCLE, CHAIN, MIXED];

/// The names in the folder, each with what its file holds.
type Names = Vec<(OsString, String)>;

struct World {
    temp: Temp,
    history: History,
    trash: Trash,
}

impl World {
    fn new() -> World {
        let temp = Temp::new();
        fs::create_dir(temp.at("in")).unwrap();
        let root = fs::canonicalize(temp.at("")).unwrap();
        let uid = fs::metadata("/proc/self").unwrap().uid();
        World {
            history: History::new(temp.at("journal")),
            trash: Trash::new(root.join("data"), vec![root], uid),
            temp,
        }
    }

    /// With a file for each old name of `batch`, holding that name.
    fn with(batch: Batch) -> World {
        let world = World::new();
        for (from, _) in batch {
            world.put(from);
        }
        world
    }

    fn folder(&self) -> PathBuf {
        self.temp.at("in")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.folder().join(name)
    }

    fn put(&self, name: &str) {
        fs::write(self.at(name), name).unwrap();
    }

    fn pair(&self, from: &OsStr, to: &OsStr) -> Pair {
        let meta = fs::symlink_metadata(self.folder().join(from)).unwrap();
        Pair {
            from: from.into(),
            to: to.into(),
            id: Identity::of(&meta),
        }
    }

    fn pairs(&self, batch: Batch) -> Vec<Pair> {
        batch
            .iter()
            .map(|(from, to)| self.pair(from.as_ref(), to.as_ref()))
            .collect()
    }

    fn rename(&mut self, pairs: Vec<Pair>) -> Outcome {
        let folder = self.folder();
        self.history
            .rename_many(&folder, pairs, &Control::default())
    }

    fn run(&mut self, batch: Batch) -> Outcome {
        let pairs = self.pairs(batch);
        self.rename(pairs)
    }

    fn undo(&mut self) -> super::undo::Undone {
        self.history.undo(&self.trash, &Control::default()).unwrap()
    }

    fn redo(&mut self) -> run::Report {
        let control = Control::default();
        let redo = self.history.prepare_redo(&control).unwrap().unwrap();
        self.history.redo(redo, &self.trash, &control).unwrap()
    }

    fn names(&self) -> Names {
        let mut names: Names = fs::read_dir(self.folder())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let text = if entry.file_type().unwrap().is_dir() {
                    fs::read_to_string(entry.path().join("in")).unwrap()
                } else {
                    fs::read_to_string(entry.path()).unwrap()
                };
                (entry.file_name(), text)
            })
            .collect();
        names.sort();
        names
    }

    /// The lines the next start tells.
    fn told(&self) -> String {
        journal::unfinished(&self.temp.at("journal"))
            .unwrap()
            .iter()
            .flat_map(journal::Unfinished::lines)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn journals(&self) -> String {
        fs::read_dir(self.temp.at("journal"))
            .unwrap()
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect()
    }
}

fn names(list: &[(&str, &str)]) -> Names {
    let mut names: Names = list
        .iter()
        .map(|(name, text)| (name.into(), text.to_string()))
        .collect();
    names.sort();
    names
}

/// As the folder is before `batch`, and as it is after.
fn before(batch: Batch) -> Names {
    let list: Vec<_> = batch.iter().map(|&(from, _)| (from, from)).collect();
    names(&list)
}

fn after(batch: Batch) -> Names {
    let list: Vec<_> = batch.iter().map(|&(from, to)| (to, from)).collect();
    names(&list)
}

fn texts(names: &Names) -> Vec<&str> {
    let mut texts: Vec<&str> = names.iter().map(|(_, text)| text.as_str()).collect();
    texts.sort();
    texts
}

fn hidden(names: &Names) -> Vec<&OsString> {
    names
        .iter()
        .map(|(name, _)| name)
        .filter(|name| name.as_bytes().starts_with(b".spine-"))
        .collect()
}

fn fine(out: &Outcome) {
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(out.problems.is_empty(), "{:?}", out.problems);
}

/// How often `run` comes to a gate that `at` picks.
fn calls(at: impl Fn(Op) -> bool + 'static, run: impl FnOnce()) -> usize {
    let count = Rc::new(Cell::new(0));
    let counted = count.clone();
    let _hook = inject::set(move |op, _| {
        counted.set(counted.get() + usize::from(at(op)));
        None
    });
    run();
    count.get()
}

/// Ends the step at the `nth` call, as a kill would.
fn cut_at(nth: usize) -> inject::Guard {
    let mut seen = 0;
    inject::set(move |_, _| {
        seen += 1;
        assert!(seen != nth, "cut here");
        None
    })
}

#[test]
fn rename_many_does_undoes_and_redoes_each_shape() {
    for batch in ALL {
        let mut w = World::with(batch);
        fine(&w.run(batch));
        assert_eq!(w.names(), after(batch), "{batch:?}");
        assert_eq!(w.history.steps().len(), 1);
        for _ in 0..2 {
            let undone = w.undo();
            assert!(undone.complete(), "{:?}", undone.left);
            assert_eq!(w.names(), before(batch), "undo {batch:?}");
            fine(&w.redo().outcome);
            assert_eq!(w.names(), after(batch), "redo {batch:?}");
        }
    }
}

#[test]
fn rename_many_hops_only_in_circles() {
    for (batch, hops) in [(PLAIN, 0), (CHAIN, 0), (SWAP, 1), (CIRCLE, 1), (MIXED, 2)] {
        let mut w = World::with(batch);
        let pairs = w.pairs(batch);
        let renames = calls(|op| op == Op::Rename, || fine(&w.rename(pairs)));
        assert_eq!(renames, batch.len() + hops, "{batch:?}");
        let written = w.journals().matches("\nhop\t").count();
        assert_eq!(written, hops, "{batch:?}");
    }
}

#[test]
fn rename_many_is_told_as_one_step_of_so_many_items() {
    let batch = MIXED;
    let mut w = World::with(batch);
    fine(&w.run(batch));
    assert_eq!(label(&w.history.steps()[0].action), "Renamed 8 items");

    let mut w = World::with(PLAIN);
    w.put("same");
    let mut pairs = w.pairs(&[("a", "x")]);
    pairs.push(w.pair("same".as_ref(), "same".as_ref()));
    fine(&w.rename(pairs));
    assert_eq!(
        label(&w.history.steps()[0].action),
        "Renamed \"a\" to \"x\""
    );
}

#[test]
fn rename_many_renames_nothing_if_a_name_cannot_be_had() {
    for bad in [
        &[("a", "x"), ("b", "other")][..],
        &[("a", "x"), ("b", "x")],
        &[("a", "x"), ("b", "")],
        &[("a", "x"), ("b", "..")],
        &[("a", "x"), ("b", "in/side")],
    ] {
        let mut w = World::new();
        for name in ["a", "b", "other"] {
            w.put(name);
        }
        let pairs: Vec<Pair> = bad
            .iter()
            .map(|(from, to)| w.pair(from.as_ref(), to.as_ref()))
            .collect();
        let out = w.rename(pairs);
        assert!(matches!(out.error, Some(Error::Rename(_))), "{bad:?}");
        assert!(out.changes.is_empty(), "{bad:?}");
        assert_eq!(
            w.names(),
            names(&[("a", "a"), ("b", "b"), ("other", "other")]),
            "{bad:?}"
        );
        assert!(w.history.steps().is_empty());
    }
}

#[test]
fn rename_many_leaves_a_name_that_was_taken_after_the_check() {
    let mut w = World::with(PLAIN);
    let pairs = w.pairs(PLAIN);
    let taken = w.at("x");
    let out = {
        let _hook = inject::set(move |op, path| {
            if op == Op::Rename && path == taken && !taken.exists() {
                fs::write(&taken, "theirs").unwrap();
            }
            None
        });
        w.rename(pairs)
    };
    assert_eq!(w.names(), names(&[("a", "a"), ("x", "theirs"), ("y", "b")]));
    assert_eq!(out.problems.len(), 1, "{:?}", out.problems);
    assert_eq!(out.problems[0].path, w.at("a"));
    assert!(matches!(out.problems[0].kind, ProblemKind::NotRenamed(_)));
    assert_eq!(
        label(&w.history.steps()[0].action),
        "Renamed \"b\" to \"y\""
    );
}

/// A circle whose names are taken while it is under way goes back, and what
/// hopped never stays under its temporary name.
#[test]
fn rename_many_gives_up_a_circle_whose_name_was_taken() {
    for taken in ["a", "b", "c"] {
        let mut w = World::with(CIRCLE);
        let pairs = w.pairs(CIRCLE);
        let path = w.at(taken);
        let out = {
            let mut done = false;
            let _hook = inject::set(move |op, at| {
                // Once the name has been left, before it is filled again.
                if op == Op::Rename && at == path && !path.exists() && !done {
                    fs::write(&path, "theirs").unwrap();
                    done = true;
                }
                None
            });
            w.rename(pairs)
        };
        let now = w.names();
        assert!(hidden(&now).is_empty(), "{taken}: {now:?}");
        assert_eq!(texts(&now), ["a", "b", "c", "theirs"], "{taken}");
        assert!(!out.problems.is_empty(), "{taken}");
    }
}

#[test]
fn rename_many_leaves_an_item_that_is_another_file_now() {
    let mut w = World::with(PLAIN);
    let pairs = w.pairs(PLAIN);
    fs::remove_file(w.at("a")).unwrap();
    fs::write(w.at("a"), "another").unwrap();
    let out = w.rename(pairs);
    assert_eq!(w.names(), names(&[("a", "another"), ("y", "b")]));
    assert_eq!(out.problems.len(), 1);
    assert_eq!(out.problems[0].path, w.at("a"));

    // Its name is then one outside the batch.
    let mut w = World::with(SWAP);
    let pairs = w.pairs(SWAP);
    fs::write(w.at("a"), "written since").unwrap();
    let out = w.rename(pairs);
    assert!(matches!(out.error, Some(Error::Rename(_))));
    assert_eq!(w.names(), names(&[("a", "written since"), ("b", "b")]));
}

#[test]
fn rename_many_leaves_at_undo_what_cannot_come_back() {
    let mut w = World::with(MIXED);
    fine(&w.run(MIXED));
    // `a` of the swap is another file, and the old name of `i` is in use.
    fs::write(w.at("b"), "edited").unwrap();
    w.put("i");
    let undone = w.undo();
    let now = w.names();
    assert!(hidden(&now).is_empty(), "{now:?}");
    assert_eq!(
        now,
        names(&[
            ("a", "b"),
            ("b", "edited"),
            ("c", "c"),
            ("d", "d"),
            ("e", "e"),
            ("f", "f"),
            ("g", "g"),
            ("i", "i"),
            ("j", "i"),
        ])
    );
    let why = |path: PathBuf| {
        let left = undone.left.iter().find(|left| left.path == path);
        left.unwrap_or_else(|| panic!("{path:?}: {:?}", undone.left))
            .why
            .clone()
    };
    assert_eq!(why(w.at("b")), Why::Changed);
    assert_eq!(why(w.at("i")), Why::Taken);
    assert_eq!(w.history.position(), 0);
}

#[test]
fn rename_many_reports_what_a_failure_at_any_step_left() {
    for batch in ALL {
        for nth in 1.. {
            let mut w = World::with(batch);
            let pairs = w.pairs(batch);
            let (out, failed) = {
                let count = Rc::new(Cell::new(0));
                let seen = count.clone();
                let _hook = inject::set(move |_, _| {
                    seen.set(seen.get() + 1);
                    (seen.get() == nth).then_some(Errno::IO)
                });
                let out = w.rename(pairs);
                (out, count.get() >= nth)
            };
            let now = w.names();
            let what = format!("{batch:?} at {nth}: {now:?}");
            assert!(hidden(&now).is_empty(), "{what}");
            assert_eq!(texts(&now), texts(&before(batch)), "{what}");
            // Every item that does not have its new name is named.
            for (from, to) in batch {
                let renamed = now.contains(&((*to).into(), from.to_string()));
                let told = out.problems.iter().any(|p| p.path == w.at(from));
                assert!(renamed || told || out.error.is_some(), "{what}: {from}");
                if !renamed {
                    assert!(now.contains(&((*from).into(), from.to_string())), "{what}");
                }
            }
            if !w.history.steps().is_empty() {
                let undone = w.undo();
                assert!(undone.complete(), "{what}: {:?}", undone.left);
            }
            assert_eq!(w.names(), before(batch), "{what}");
            if !failed {
                break;
            }
        }
    }
}

#[test]
fn rename_many_survives_a_failure_at_any_step_of_undo_and_redo() {
    for batch in [SWAP, CHAIN, MIXED] {
        for redo in [false, true] {
            for nth in 1.. {
                let mut w = World::with(batch);
                fine(&w.run(batch));
                if redo {
                    assert!(w.undo().complete());
                }
                let count = Rc::new(Cell::new(0));
                {
                    let seen = count.clone();
                    let _hook = inject::set(move |_, _| {
                        seen.set(seen.get() + 1);
                        (seen.get() == nth).then_some(Errno::IO)
                    });
                    if redo {
                        w.redo();
                    } else {
                        w.undo();
                    }
                }
                let now = w.names();
                let what = format!("{batch:?} redo {redo} at {nth}: {now:?}");
                assert!(hidden(&now).is_empty(), "{what}");
                assert_eq!(texts(&now), texts(&before(batch)), "{what}");
                for (from, to) in batch {
                    let at = |name: &str| now.contains(&(name.into(), from.to_string()));
                    assert!(at(from) || at(to), "{what}: {from}");
                }
                if count.get() < nth {
                    break;
                }
            }
        }
    }
}

/// After a crash at any call every item is under its old or its new name, or
/// under a hop name that the journal knows and the next start tells.
fn assert_found(w: &World, batch: Batch, what: &str) {
    let now = w.names();
    assert_eq!(texts(&now), texts(&before(batch)), "{what}: {now:?}");
    let told = w.told();
    let journals = w.journals();
    for (name, text) in &now {
        let (from, to) = batch.iter().find(|(from, _)| from == text).unwrap();
        if name == from || name == to {
            continue;
        }
        let hop = name.to_str().unwrap();
        assert!(hop.starts_with(".spine-hop-"), "{what}: {now:?}");
        assert!(journals.contains(hop), "{what}: {journals}");
        assert!(
            told.contains(", renamed halfway") && told.contains(hop),
            "{what}: {told}"
        );
        assert!(told.contains(from) && told.contains(to), "{what}: {told}");
    }
    assert!(leftovers(&w.folder()).unwrap().is_empty(), "{what}");
    assert!(!told.contains("Temporary file"), "{what}: {told}");
}

#[test]
fn rename_many_loses_nothing_in_a_crash_at_any_step() {
    for batch in ALL {
        for nth in 1.. {
            let mut w = World::with(batch);
            let pairs = w.pairs(batch);
            let cut = {
                let _hook = cut_at(nth);
                catch_unwind(AssertUnwindSafe(|| w.rename(pairs))).is_err()
            };
            if !cut {
                break;
            }
            assert_found(&w, batch, &format!("{batch:?} at {nth}"));
        }
    }
}

#[test]
fn rename_many_loses_nothing_in_a_crash_of_undo_or_redo() {
    for batch in [SWAP, MIXED] {
        for redo in [false, true] {
            for nth in 1.. {
                let mut w = World::with(batch);
                fine(&w.run(batch));
                if redo {
                    assert!(w.undo().complete());
                }
                let cut = {
                    let _hook = cut_at(nth);
                    catch_unwind(AssertUnwindSafe(|| {
                        if redo {
                            w.redo();
                        } else {
                            w.undo();
                        }
                    }))
                    .is_err()
                };
                if !cut {
                    break;
                }
                // An undo goes the other way: from the new name to the old.
                assert_found(&w, batch, &format!("{batch:?} redo {redo} at {nth}"));
            }
        }
    }
}

#[test]
fn rename_many_tells_an_item_halfway_by_its_name() {
    let mut w = World::new();
    w.put("notes.md");
    w.put("todo.md");
    let batch: Batch = &[("notes.md", "todo.md"), ("todo.md", "notes.md")];
    let pairs = w.pairs(batch);
    {
        // The second rename: one has hopped, nothing else has moved.
        let mut renames = 0;
        let _hook = inject::set(move |op, _| {
            renames += usize::from(op == Op::Rename);
            assert!(renames != 2, "cut here");
            None
        });
        assert!(catch_unwind(AssertUnwindSafe(|| w.rename(pairs))).is_err());
    }
    let told = w.told();
    assert!(told.starts_with("Rename in "), "{told}");
    assert!(told.contains("0 items were done."), "{told}");
    assert!(
        told.contains("notes.md, renamed halfway") || told.contains("todo.md, renamed halfway"),
        "{told}"
    );
    let now = w.names();
    assert_eq!(hidden(&now).len(), 1);
    assert!(leftovers(&w.folder()).unwrap().is_empty());
}

#[test]
fn rename_many_counts_the_items_of_a_step_cut_off() {
    let mut w = World::with(SWAP);
    let pairs = w.pairs(SWAP);
    {
        // The sync of the folder after the last rename.
        let mut syncs = 0;
        let folder = w.folder();
        let _hook = inject::set(move |op, path| {
            syncs += usize::from(op == Op::Sync && path == folder);
            assert!(syncs != 3, "cut here");
            None
        });
        assert!(catch_unwind(AssertUnwindSafe(|| w.rename(pairs))).is_err());
    }
    let told = w.told();
    assert!(told.contains("2 items were done."), "{told}");
    assert!(!told.contains(".spine-"), "{told}");
}

/// Fails twice: the item cannot get its new name nor go back.
#[test]
fn rename_many_gives_what_cannot_be_put_back_a_name_to_be_seen() {
    let mut w = World::with(SWAP);
    let pairs = w.pairs(SWAP);
    let (a, b) = (w.at("a"), w.at("b"));
    let out = {
        let _hook = inject::set(move |op, path| {
            (op == Op::Rename && (path == a || path == b) && !path.exists()).then_some(Errno::IO)
        });
        w.rename(pairs)
    };
    let now = w.names();
    assert!(hidden(&now).is_empty(), "{now:?}");
    assert_eq!(texts(&now), ["a", "b"]);
    assert!(!out.problems.is_empty());
}

#[test]
fn rename_many_renames_folders_and_names_that_are_not_utf8() {
    let mut w = World::new();
    let odd = OsStr::from_bytes(b"\xff\xfe.txt");
    let odder = OsStr::from_bytes(b"\x80 two");
    for (folder, text) in [("one", "first"), ("two", "second")] {
        fs::create_dir(w.at(folder)).unwrap();
        fs::write(w.at(folder).join("in"), text).unwrap();
    }
    fs::write(w.folder().join(odd), "odd").unwrap();
    let before = w.names();
    let pairs = vec![
        w.pair("one".as_ref(), "two".as_ref()),
        w.pair("two".as_ref(), odd),
        w.pair(odd, odder),
    ];
    fine(&w.rename(pairs));
    let mut expected = vec![
        (OsString::from("two"), "first".to_string()),
        (odd.into(), "second".to_string()),
        (odder.into(), "odd".to_string()),
    ];
    expected.sort();
    assert_eq!(w.names(), expected);
    assert!(w.undo().complete());
    assert_eq!(w.names(), before);
    fine(&w.redo().outcome);
    assert_eq!(w.names(), expected);
}

/// As on vfat or ntfs, where `a` and `A` are one name: the item is not in its
/// own way, and one that wants the name of another waits for it.
#[test]
fn rename_many_takes_the_item_itself_as_free_where_case_does_not_count() {
    let w = World::with(&[("a", ""), ("b", "")]);
    let pairs = [
        w.pair("a".as_ref(), "A".as_ref()),
        w.pair("b".as_ref(), "c".as_ref()),
    ];
    let mut out = Outcome::default();
    let (left, result) = rename_all_folding(
        &w.folder(),
        &pairs,
        true,
        true,
        &Control::default(),
        &mut out,
    );
    result.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(w.names(), names(&[("A", "a"), ("c", "b")]));
    // Through a temporary name, as such a filesystem needs.
    assert_eq!(out.changes.len(), 3);
}

#[test]
fn rename_many_that_was_cancelled_keeps_the_rest_to_undo() {
    let mut w = World::with(PLAIN);
    fine(&w.run(PLAIN));
    let control = Control::default();
    control.cancel();
    let undone = w.history.undo(&w.trash, &control).unwrap();
    assert!(matches!(undone.outcome.error, Some(Error::Cancelled)));
    assert_eq!(w.history.position(), 1);
    assert_eq!(w.names(), after(PLAIN));
    assert!(w.undo().complete());
    assert_eq!(w.names(), before(PLAIN));
}

#[test]
fn rename_many_does_not_rename_what_it_cannot_record() {
    // The first call writes the journal line of the first rename.
    let mut w = World::with(PLAIN);
    let pairs = w.pairs(PLAIN);
    let out = {
        let _hook = inject::set({
            let mut failed = false;
            move |op, _| {
                (op == Op::Write && !std::mem::replace(&mut failed, true)).then_some(Errno::IO)
            }
        });
        w.rename(pairs)
    };
    assert_eq!(out.problems.len(), 1, "{:?}", out.problems);
    assert_eq!(w.names(), names(&[("a", "a"), ("y", "b")]));
}

#[test]
fn rename_many_says_what_was_not_renamed_and_what_to_pick() {
    let w = World::with(PLAIN);
    let pairs = w.pairs(PLAIN);
    fs::write(w.at("b"), "written since").unwrap();
    let (folder, a, x) = (w.folder(), w.at("a"), w.at("x"));
    let history = std::sync::Mutex::new(w.history);
    let done = jobs::rename_many(&history, &folder, pairs, &Control::default());
    let said = done.said.unwrap();
    assert!(said.starts_with("b was not renamed: "), "{said}");
    assert_eq!(done.gone, [a]);
    assert_eq!(done.copies, [x]);
}

#[test]
fn rename_many_writes_and_syncs_a_chain_once() {
    let mut w = World::with(CHAIN);
    let pairs = w.pairs(CHAIN);
    let folder = w.folder();
    let (folders, journals) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    {
        let (folders, journals) = (folders.clone(), journals.clone());
        let _hook = inject::set(move |op, path| {
            if op == Op::Sync && path == folder {
                folders.set(folders.get() + 1);
            } else if op == Op::Sync && path.extension().is_some() {
                journals.set(journals.get() + 1);
            }
            None
        });
        fine(&w.rename(pairs));
    }
    assert_eq!((folders.get(), journals.get()), (1, 1));
}

#[test]
fn rename_many_counts_the_items_of_a_chain_cut_off() {
    let mut w = World::with(CHAIN);
    let pairs = w.pairs(CHAIN);
    {
        let mut renames = 0;
        let _hook = inject::set(move |op, _| {
            renames += usize::from(op == Op::Rename);
            assert!(renames != 3, "cut here");
            None
        });
        assert!(catch_unwind(AssertUnwindSafe(|| w.rename(pairs))).is_err());
    }
    let told = w.told();
    assert!(told.contains("2 items were done."), "{told}");
}
