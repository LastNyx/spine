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
use super::plan::{Choice, Mode, plan};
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

/// Cuts a step that replaces `dst/a` by `src/a` while the new file is written.
fn cut_replacing(mode: Mode, far: bool) -> (World, String) {
    let mut w = world();
    let a = w.put("src/a");
    w.put("dst/a");
    let sources = std::slice::from_ref(&a);
    let plan = plan(sources, &w.at("dst"), mode, &Control::default()).unwrap();
    {
        let _hook = inject::set(move |op, path| {
            assert!(
                op != Op::Sync || !path.to_string_lossy().ends_with(".part"),
                "cut here"
            );
            (far && op == Op::Mount).then_some(Errno::XDEV)
        });
        let choices = HashMap::from([(a.clone(), Choice::Take)]);
        cut(|| {
            w.history
                .transfer(&plan, &choices, &w.trash, &Control::default());
        });
    }
    assert_eq!(fs::read_to_string(w.at("dst/a")).unwrap(), "dst/a");
    let text = told(&w.one());
    (w, text)
}

fn assert_still_old(w: &World, text: &str) {
    let old = format!("it is in its old place, {}", w.at("src/a").display());
    let kept = format!(
        "{} still holds the file that was there before",
        w.at("dst/a").display()
    );
    assert!(text.contains(&old), "{text}");
    assert!(text.contains(&kept), "{text}");
    assert!(!text.contains("both places"), "{text}");
    assert!(!text.contains("new place"), "{text}");
}

#[test]
fn cut_off_replacing_copy_says_the_item_is_in_its_old_place() {
    let (w, text) = cut_replacing(Mode::Copy, false);
    assert!(text.contains("Copy into"), "{text}");
    assert_still_old(&w, &text);
}

#[test]
fn cut_off_replacing_move_to_another_drive_says_the_item_is_in_its_old_place() {
    let (w, text) = cut_replacing(Mode::Move, true);
    assert!(text.contains("Move into"), "{text}");
    assert_still_old(&w, &text);
}

/// A journal of one change of `dst/a`, from `src/a`, without an identity.
fn without_identity(w: &World, when: &str, kind: &str) {
    fs::create_dir_all(w.at("journal")).unwrap();
    let line = format!(
        "spine-journal\t1\n{when}\t{kind}\t{}\t{}\t\t0\t0\t0\t0\t0\t0\n",
        w.at("dst/a").display(),
        w.at("src/a").display()
    );
    fs::write(w.at("journal/1.journal"), line).unwrap();
}

/// No sentence may say where the item is.
fn assert_unproven(text: &str) {
    assert!(text.contains("it is not known"), "{text}");
    for claim in ["both places", "new place", "old place", "in the Trash"] {
        assert!(!text.contains(claim), "{claim}: {text}");
    }
}

#[test]
fn cut_off_line_without_identity_names_both_paths_and_claims_neither() {
    // Each kind of change that is told by its identity.
    for kind in ["moved", "created", "trashed"] {
        for present in [&["src/a"][..], &["dst/a"], &["src/a", "dst/a"]] {
            for when in ["before", "after"] {
                let w = world();
                for name in present {
                    w.put(name);
                }
                without_identity(&w, when, kind);
                let text = told(&w.one());
                assert_unproven(&text);
                for name in ["src/a", "dst/a"] {
                    let path = w.at(name).display().to_string();
                    assert!(text.contains(&path), "{kind} {present:?}: {text}");
                }
            }
        }
    }
}

#[test]
fn cut_off_line_without_identity_and_nothing_there_says_so() {
    let w = world();
    without_identity(&w, "before", "moved");
    let text = told(&w.one());
    assert!(text.contains("it is in neither place"), "{text}");
}

/// Ends the step after a folder is made and before that is written down.
fn cut_after_mkdir() -> inject::Guard {
    cut_at(1, |op, path| {
        op == Op::Write
            && path.extension() == Some(OsStr::new("journal"))
            && fs::read_to_string(path)
                .unwrap()
                .lines()
                .last()
                .is_some_and(|line| line.starts_with("before\tmkdir\t"))
    })
}

/// A `mkdir` line names no other place than the folder.
fn assert_folder_unproven(w: &World, name: &str) {
    assert!(w.at(name).is_dir());
    let text = told(&w.one());
    let unknown = format!(
        "it is not known whether {} is the item",
        w.at(name).display()
    );
    assert!(text.contains(&unknown), "{text}");
    assert_unproven(&text);
}

#[test]
fn cut_off_while_a_copy_makes_a_folder() {
    let mut w = world();
    w.put("src/d/f");
    {
        let _hook = cut_after_mkdir();
        cut(|| w.transfer(&[w.at("src/d")], Mode::Copy, &Control::default()));
    }
    assert_folder_unproven(&w, "dst/d");
}

#[test]
fn cut_off_while_a_new_folder_is_made() {
    let mut w = world();
    {
        let _hook = cut_after_mkdir();
        cut(|| {
            w.history.new_folder(&w.at("new"), &Control::default());
        });
    }
    assert_folder_unproven(&w, "new");
}

#[test]
fn cut_off_while_a_put_back_makes_a_folder() {
    let mut w = world();
    let f = w.put("src/p/f");
    w.history.trash(&[f], &w.trash, &Control::default());
    fs::remove_dir(w.at("src/p")).unwrap();
    let items = w.trash.list().items;
    {
        let _hook = cut_after_mkdir();
        cut(|| {
            w.history.restore(&items, &w.trash, &Control::default());
        });
    }
    assert_folder_unproven(&w, "src/p");
}

#[test]
fn cut_off_while_an_undo_makes_a_folder_again() {
    let mut w = world();
    w.put("src/d/f");
    {
        let _far = inject::set(|op, _| (op == Op::Mount).then_some(Errno::XDEV));
        w.transfer(&[w.at("src/d")], Mode::Move, &Control::default());
    }
    assert!(!w.at("src/d").exists());
    {
        let _hook = cut_after_mkdir();
        cut(|| {
            w.history.undo(&w.trash, &Control::default());
        });
    }
    assert_folder_unproven(&w, "src/d");
}

/// Takes the closing line off the only journal, as a kill just before it.
fn unend(w: &World) {
    let path = w.journals().remove(0);
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("end\tdone\n", "")).unwrap();
}

#[test]
fn cut_off_does_not_take_another_folder_for_the_one_made() {
    let mut w = world();
    w.history.new_folder(&w.at("new"), &Control::default());
    unend(&w);
    fs::rename(w.at("new"), w.at("kept")).unwrap();
    fs::create_dir(w.at("new")).unwrap();
    let text = told(&w.one());
    assert!(text.contains("it is not there"), "{text}");
}

#[test]
fn cut_off_does_not_take_another_file_for_the_one_trashed() {
    let mut w = world();
    let a = w.put("src/a");
    w.history.trash(&[a], &w.trash, &Control::default());
    unend(&w);
    w.put("src/a");
    let text = told(&w.one());
    assert!(text.contains("it is in the Trash, "), "{text}");
    assert!(!text.contains("both places"), "{text}");
}

/// Gives every change another device number, as a restart can on btrfs.
fn reboot(w: &World) {
    let path = w.journals().pop().unwrap();
    let text: String = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut fields: Vec<String> = line.split('\t').map(String::from).collect();
            if fields.len() == 11 {
                fields[5] = (fields[5].parse::<u64>().unwrap() + 1).to_string();
            }
            fields.join("\t") + "\n"
        })
        .collect();
    fs::write(&path, text).unwrap();
}

/// Sets the time of a file or folder to one it did not have.
fn retime(path: &Path) {
    let then = SystemTime::now() - Duration::from_secs(60 * 60);
    File::open(path).unwrap().set_modified(then).unwrap();
}

/// The notice after the last step, cut just before its end, and a restart.
fn rebooted(w: &World) -> String {
    unend(w);
    reboot(w);
    told(&w.one())
}

fn assert_place(text: &str, place: &str, path: &Path) {
    let claim = format!("it is in {place}, {}", path.display());
    assert!(text.contains(&claim), "{claim}: {text}");
}

#[test]
fn cut_off_reboot_file_moved() {
    let mut w = world();
    let a = w.put("src/a");
    w.transfer(&[a], Mode::Move, &Control::default());
    let text = rebooted(&w);
    assert_place(&text, "its new place", &w.at("dst/a"));
}

#[test]
fn cut_off_reboot_file_created() {
    let mut w = world();
    let a = w.put("src/a");
    w.transfer(&[a], Mode::Copy, &Control::default());
    let text = rebooted(&w);
    let both = format!(
        "it is in both places, {} and {}",
        w.at("src/a").display(),
        w.at("dst/a").display()
    );
    assert!(text.contains(&both), "{text}");
}

#[test]
fn cut_off_reboot_file_trashed() {
    let mut w = world();
    let a = w.put("src/a");
    w.history.trash(&[a], &w.trash, &Control::default());
    let text = rebooted(&w);
    assert!(text.contains("it is in the Trash, "), "{text}");
}

#[test]
fn cut_off_reboot_folder_made() {
    let mut w = world();
    w.history.new_folder(&w.at("new"), &Control::default());
    let text = rebooted(&w);
    assert_place(&text, "its new place", &w.at("new"));
}

#[test]
fn cut_off_reboot_folder_changed_since() {
    let mut w = world();
    w.history.new_folder(&w.at("new"), &Control::default());
    w.put("new/f");
    retime(&w.at("new"));
    unend(&w);
    // On the same device it is the folder, however it has changed.
    assert_place(&told(&w.one()), "its new place", &w.at("new"));
    reboot(&w);
    assert_folder_unproven(&w, "new");
}

#[test]
fn cut_off_reboot_file_written_to_or_touched_since() {
    for write in [true, false] {
        let mut w = world();
        let a = w.put("src/a");
        w.transfer(&[a], Mode::Move, &Control::default());
        if write {
            fs::write(w.at("dst/a"), "a longer text than before").unwrap();
        } else {
            retime(&w.at("dst/a"));
        }
        let text = rebooted(&w);
        let unknown = format!(
            "it is not known whether {} is the item",
            w.at("dst/a").display()
        );
        assert!(text.contains(&unknown), "{text}");
        assert_unproven(&text);
        assert!(!text.contains("neither"), "{text}");
    }
}

#[test]
fn cut_off_reboot_copy_written_to_since_names_both() {
    let mut w = world();
    let a = w.put("src/a");
    w.transfer(&[a], Mode::Copy, &Control::default());
    fs::write(w.at("dst/a"), "a longer text than before").unwrap();
    let text = rebooted(&w);
    let unknown = format!(
        "it is not known which of {} and {} is the item",
        w.at("src/a").display(),
        w.at("dst/a").display()
    );
    assert!(text.contains(&unknown), "{text}");
    assert_unproven(&text);
}

#[test]
fn cut_off_reboot_other_inode_is_not_the_item() {
    let mut w = world();
    w.history.new_folder(&w.at("new"), &Control::default());
    fs::rename(w.at("new"), w.at("kept")).unwrap();
    fs::create_dir(w.at("new")).unwrap();
    let text = rebooted(&w);
    assert!(text.contains("it is not there"), "{text}");
}

/// Cuts a step that replaces `dst/a` by `src/a` at the journal write that
/// follows a line starting with `after`.
fn cut_between(mode: Mode, far: bool, after: &'static str) -> (World, String) {
    let mut w = world();
    let a = w.put("src/a");
    w.put("dst/a");
    let sources = std::slice::from_ref(&a);
    let plan = plan(sources, &w.at("dst"), mode, &Control::default()).unwrap();
    {
        let _hook = inject::set(move |op, path| {
            assert!(
                op != Op::Write
                    || path.extension() != Some(OsStr::new("journal"))
                    || !fs::read_to_string(path)
                        .unwrap()
                        .lines()
                        .last()
                        .is_some_and(|line| line.starts_with(after)),
                "cut here"
            );
            (far && op == Op::Mount).then_some(Errno::XDEV)
        });
        let choices = HashMap::from([(a.clone(), Choice::Take)]);
        cut(|| {
            w.history
                .transfer(&plan, &choices, &w.trash, &Control::default());
        });
    }
    assert!(!w.at("dst/a").exists());
    let text = told(&w.one());
    (w, text)
}

/// The old file is named as such, with its place in the Trash.
fn assert_old_in_trash(w: &World, text: &str) {
    let claim = format!(
        "the file that was there before is in the Trash, {}",
        w.at("data").display()
    );
    assert!(text.contains(&claim), "{claim}: {text}");
    assert!(!text.contains("it is in"), "{text}");
}

#[test]
fn cut_off_between_trashing_and_placing_a_copy_tells_the_two_apart() {
    for (mode, far) in [(Mode::Copy, false), (Mode::Move, true)] {
        // With the rename to the Trash made, before and after it is noted.
        for after in ["before\ttrashed\t", "after\ttrashed\t"] {
            let (w, text) = cut_between(mode, far, after);
            assert_old_in_trash(&w, &text);
            let new = format!(
                "The new one is in its old place, {}",
                w.at("src/a").display()
            );
            assert!(text.contains(&new), "{text}");
        }
    }
}

#[test]
fn cut_off_between_trashing_and_renaming_says_nothing_of_the_new_one() {
    let (w, text) = cut_between(Mode::Move, false, "after\ttrashed\t");
    assert_old_in_trash(&w, &text);
    assert!(!text.contains("new one"), "{text}");
    assert!(!text.contains("src"), "{text}");
}
