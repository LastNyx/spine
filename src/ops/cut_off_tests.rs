//! What the next start is told of a step the program ended in, and which old
//! journals it removes. A cut is made by a panic at a chosen call, which drops
//! the journal as a kill would: without its closing line.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, symlink};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::io::Errno;

use super::fs::{Op, inject};
use super::journal::{self, Journal, Unfinished};
use super::plan::{Mode, plan};
use super::tests::Temp;
use super::trash::Trash;
use super::undo::History;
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
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("dst")).unwrap();
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let trash = Trash::new(root.join("data"), vec![root.clone()], uid);
    let history = History::new(root.join("journal"));
    World {
        _temp: temp,
        root,
        trash,
        history,
    }
}

/// Ends the step at the `nth` call that `at` picks, as a kill would.
fn cut_at(nth: usize, at: impl Fn(Op, &Path) -> bool + 'static) -> inject::Guard {
    let mut seen = 0;
    inject::set(move |op, path| {
        seen += usize::from(at(op, path));
        assert!(seen < nth, "cut here");
        None
    })
}

impl World {
    fn at(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn put(&self, name: &str) -> PathBuf {
        let path = self.at(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, name).unwrap();
        path
    }

    fn transfer(&mut self, sources: &[PathBuf], mode: Mode, control: &Control) {
        let plan = plan(sources, &self.at("dst"), mode, &Control::default()).unwrap();
        self.history
            .transfer(&plan, &HashMap::new(), &self.trash, control);
    }

    fn found(&self) -> Vec<Unfinished> {
        journal::unfinished(&self.at("journal")).unwrap()
    }

    fn one(&self) -> Unfinished {
        let mut found = self.found();
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0)
    }

    fn journals(&self) -> Vec<PathBuf> {
        let mut all: Vec<PathBuf> = fs::read_dir(self.at("journal"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        all.sort();
        all
    }
}

fn cut(run: impl FnOnce()) {
    assert!(catch_unwind(AssertUnwindSafe(run)).is_err(), "not cut");
}

fn told(step: &Unfinished) -> String {
    step.lines().join("\n")
}

#[test]
fn cut_off_in_the_middle_of_a_change() {
    let mut w = world();
    let a = w.put("src/a");
    {
        // The rename is made, its `after` line is not.
        let _hook = cut_at(1, |op, path| op == Op::Sync && path.ends_with("dst"));
        cut(|| w.transfer(std::slice::from_ref(&a), Mode::Move, &Control::default()));
    }
    let step = w.one();
    let text = told(&step);
    assert_eq!(step.folder.as_deref(), Some(&*w.at("dst")));
    assert!(text.contains("Move into"), "{text}");
    assert!(text.contains("1 item was done"), "{text}");
    assert!(text.contains("new place"), "{text}");
}

#[test]
fn cut_off_between_two_changes() {
    let mut w = world();
    let sources: Vec<PathBuf> = (0..20).map(|n| w.put(&format!("src/{n:02}"))).collect();
    {
        let _hook = cut_at(7, |op, path| {
            op == Op::Write && path.extension() == Some(OsStr::new("journal"))
                // Only the `before` lines.
                && fs::read_to_string(path).unwrap().lines().last().is_none_or(|line| {
                    !line.starts_with("before")
                })
        });
        cut(|| w.transfer(&sources, Mode::Move, &Control::default()));
    }
    let step = w.one();
    let text = told(&step);
    assert_eq!(step.done, 6, "{text}");
    assert!(text.contains("6 items were done"), "{text}");
    assert!(text.contains("05") && text.contains("new place"), "{text}");
}

#[test]
fn cut_off_while_a_file_is_copied_names_it_and_the_temporary_file() {
    let mut w = world();
    let a = w.put("src/a");
    let b = w.put("src/b");
    {
        let _hook = cut_at(2, |op, _| op == Op::Sync);
        cut(|| w.transfer(&[a.clone(), b.clone()], Mode::Copy, &Control::default()));
    }
    let step = w.one();
    let text = told(&step);
    assert!(text.contains("Copy into"), "{text}");
    assert!(text.contains("old place"), "{text}");
    assert_eq!(step.leftovers.len(), 1, "{text}");
    assert!(step.leftovers[0].exists(), "only named, never removed");
    assert!(text.contains(".part"), "{text}");
}

#[test]
fn cut_off_is_not_told_of_a_finished_cancelled_or_failed_step() {
    let mut w = world();
    let a = w.put("src/a");
    let b = w.put("src/b");
    let c = w.put("src/c");
    w.transfer(&[a], Mode::Copy, &Control::default());
    let control = Control::default();
    control.cancel();
    w.transfer(&[b], Mode::Copy, &control);
    {
        let _hook = inject::set(|op, _| (op == Op::Create).then_some(Errno::IO));
        w.transfer(&[c], Mode::Copy, &Control::default());
    }
    w.history.new_folder(&w.at("new"), &Control::default());
    w.history.undo(&w.trash, &Control::default()).unwrap();
    assert!(w.found().is_empty(), "{:?}", w.found());
    let ends: Vec<String> = w
        .journals()
        .iter()
        .map(|path| {
            let text = fs::read_to_string(path).unwrap();
            text.lines().last().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        ends,
        [
            "end\tdone",
            "end\tcancelled",
            "end\tfailed",
            "end\tdone",
            "end\tdone"
        ]
    );
}

/// The lines of a journal of the older Spine, which had only changes.
fn old_journal(w: &World, name: &str, lines: &[&str]) -> PathBuf {
    fs::create_dir_all(w.at("journal")).unwrap();
    let path = w.at("journal").join(name);
    let text: String = lines
        .iter()
        .map(|when| format!("{when}\tmkdir\t/nowhere/x\t\t\t0\t0\t0\t0\t0\t0\n"))
        .collect();
    fs::write(&path, text).unwrap();
    path
}

#[test]
fn cut_off_without_a_version_line_follows_the_old_rule() {
    let w = world();
    old_journal(&w, "1.journal", &["before", "after"]);
    assert!(w.found().is_empty());
    let cut = old_journal(&w, "2.journal", &["before", "after", "before"]);
    assert_eq!(w.one().journal, cut);
}

#[test]
fn cut_off_skips_a_locked_journal() {
    let w = world();
    let running = Journal::create(&w.at("journal")).unwrap();
    assert!(w.found().is_empty());
    drop(running);
    assert_eq!(w.found().len(), 1);
}

#[test]
fn cut_off_that_was_told_is_not_shown_again() {
    let w = world();
    let cut = old_journal(&w, "1.journal", &["before"]);
    // Half a line, as a crash can leave.
    let mut text = fs::read(&cut).unwrap();
    text.extend_from_slice(b"after\tmk");
    fs::write(&cut, text).unwrap();
    journal::told(&w.one().journal).unwrap();
    assert!(w.found().is_empty());
}

#[test]
fn cut_off_undo_while_removing_folders() {
    let mut w = world();
    w.put("src/d/e/f");
    w.transfer(&[w.at("src/d")], Mode::Copy, &Control::default());
    {
        let _hook = cut_at(2, |op, _| op == Op::Rmdir);
        cut(|| {
            w.history.undo(&w.trash, &Control::default());
        });
    }
    let step = w.one();
    let text = told(&step);
    assert!(text.contains("Undo in"), "{text}");
    assert!(w.at("dst/d").is_dir());
    assert!(text.contains("old place"), "{text}");
}

#[test]
fn cut_off_folder_stays_if_its_journal_line_cannot_be_written() {
    let mut w = world();
    w.history.new_folder(&w.at("new"), &Control::default());
    let undone = {
        let _hook = inject::set(|op, _| (op == Op::Write).then_some(Errno::NOSPC));
        w.history.undo(&w.trash, &Control::default()).unwrap()
    };
    assert!(!undone.complete());
    assert!(w.at("new").is_dir());
}

#[test]
fn cut_off_on_a_network_mount_is_not_looked_at() {
    let mut w = world();
    let a = w.put("src/a");
    {
        let _hook = cut_at(1, |op, path| op == Op::Sync && path.ends_with("dst"));
        cut(|| w.transfer(std::slice::from_ref(&a), Mode::Move, &Control::default()));
    }
    let mounts = [(PathBuf::from("/"), false), (w.root.clone(), true)];
    let found = journal::unfinished_on(&w.at("journal"), &mounts).unwrap();
    let text = told(&found[0]);
    assert!(text.contains("network"), "{text}");
    assert!(found[0].on_disk.is_empty());
}

#[test]
fn cut_off_survives_a_broken_journal_and_an_unreadable_folder() {
    let w = world();
    let cut = old_journal(&w, "2.journal", &["before"]);
    fs::write(w.at("journal/1.journal"), [0xff, 0, b'\t', b'\n']).unwrap();
    fs::create_dir(w.at("journal/3.journal")).unwrap();
    symlink(&cut, w.at("journal/4.journal")).unwrap();
    assert_eq!(w.one().journal, cut);
    let file = w.put("file");
    assert!(journal::unfinished(&file).is_err());
}

fn aged(path: &Path, days: u64) {
    let then = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
    File::options()
        .append(true)
        .open(path)
        .unwrap()
        .set_modified(then)
        .unwrap();
}

#[test]
fn cut_off_removal_takes_only_old_journals_that_are_done_with() {
    let mut w = world();
    w.history.new_folder(&w.at("one"), &Control::default());
    w.history.new_folder(&w.at("two"), &Control::default());
    let [finished, young] = &w.journals()[..] else {
        panic!("two journals");
    };
    let (finished, young) = (finished.clone(), young.clone());
    let old = old_journal(&w, "old.journal", &["before", "after"]);
    let untold = old_journal(&w, "untold.journal", &["before"]);
    let dismissed = old_journal(&w, "dismissed.journal", &["before"]);
    journal::told(&dismissed).unwrap();
    let foreign = w.at("journal/notes.txt");
    fs::write(&foreign, "mine").unwrap();
    let strange = w.at("journal/strange.journal");
    fs::write(&strange, "mine").unwrap();
    let outside = old_journal(&w, "outside", &["after"]);
    let link = w.at("journal/link.journal");
    symlink(&outside, &link).unwrap();
    let running = Journal::create(&w.at("journal")).unwrap();
    for path in [
        &finished, &old, &untold, &dismissed, &foreign, &strange, &outside,
    ] {
        aged(path, 31);
    }
    aged(running.path(), 31);
    aged(&young, 29);

    journal::prune(&w.at("journal"), SystemTime::now());

    for gone in [&finished, &old, &dismissed] {
        assert!(!gone.exists(), "{gone:?}");
    }
    for stays in [
        &young,
        &untold,
        &foreign,
        &strange,
        &outside,
        &link,
        &running.path().to_path_buf(),
    ] {
        assert!(fs::symlink_metadata(stays).is_ok(), "{stays:?}");
    }
}
