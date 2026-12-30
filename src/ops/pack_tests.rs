//! "Compress…", with files made by the tests, in folders of their own.

use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::fs::{Op, inject};
use super::pack::{Form, Kind, Seen, folder_of, look};
use super::tests::Temp;
use super::trash::Trash;
use super::undo::{History, Why};
use super::*;
use crate::history::label;
use crate::jobs::{self, Done};

const KINDS: [Kind; 2] = [Kind::Zip, Kind::TarZst];
const ODD: [&str; 6] = ["@x", "-x", "*x", "new\nline", "two  spaces ", "é"];

struct World {
    temp: Temp,
    history: Mutex<History>,
    trash: Trash,
}

impl World {
    fn new() -> World {
        let temp = Temp::new();
        fs::create_dir(temp.at("in")).unwrap();
        let root = fs::canonicalize(temp.at("")).unwrap();
        let uid = fs::metadata("/proc/self").unwrap().uid();
        World {
            history: Mutex::new(History::new(temp.at("journal"))),
            trash: Trash::new(root.join("data"), vec![root], uid),
            temp,
        }
    }

    fn folder(&self) -> PathBuf {
        self.temp.at("in")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.folder().join(name)
    }

    fn file(&self, name: &str) -> PathBuf {
        let path = self.at(name);
        fs::write(&path, name).unwrap();
        path
    }

    fn pack(&self, sources: &[PathBuf], name: &str, kind: Kind, control: &Control) -> Done {
        jobs::pack(&self.history, sources, &self.at(name), kind, control)
    }

    fn steps(&self) -> usize {
        self.history.lock().unwrap().steps().len()
    }

    /// The names in the folder of the items, hidden ones too.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.folder())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn undo(&self) -> super::undo::Undone {
        let mut history = self.history.lock().unwrap();
        history.undo(&self.trash, &Control::default()).unwrap()
    }

    /// What `bsdtar` unpacks of the archive `name`, in a folder of its own.
    fn unpacked(&self, name: &str) -> PathBuf {
        let into = self.temp.at(&format!("out-{name}"));
        fs::create_dir(&into).unwrap();
        let status = Command::new("/usr/bin/bsdtar")
            .env("LC_ALL", "C.UTF-8")
            .arg("-xf")
            .arg(self.at(name))
            .arg("-C")
            .arg(&into)
            .status()
            .unwrap();
        assert!(status.success());
        into
    }
}

fn names_in(folder: &Path) -> Vec<OsString> {
    let mut names: Vec<OsString> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    names
}

#[test]
fn pack_both_kinds_list_the_odd_names_back() {
    for kind in KINDS {
        let world = World::new();
        let mut sources: Vec<PathBuf> = ODD.iter().map(|name| world.file(name)).collect();
        let folder = world.at("dir");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("inside"), "in").unwrap();
        sources.push(folder);
        let name = format!("all{}", kind.ending());
        let done = world.pack(&sources, &name, kind, &Control::default());
        assert_eq!(done.said, None, "{kind:?}");
        assert_eq!(done.made, Some(world.at(&name)));
        let into = world.unpacked(&name);
        let mut wanted: Vec<OsString> = ODD.iter().map(OsString::from).collect();
        wanted.push("dir".into());
        wanted.sort();
        assert_eq!(names_in(&into), wanted, "{kind:?}");
        for odd in ODD {
            assert_eq!(fs::read_to_string(into.join(odd)).unwrap(), odd);
        }
        assert_eq!(fs::read_to_string(into.join("dir/inside")).unwrap(), "in");
        assert_eq!(world.steps(), 1);
        let history = world.history.lock().unwrap();
        assert_eq!(label(&history.steps()[0].action), format!("Made {name}"));
    }
}

#[test]
fn pack_a_link_stays_a_link() {
    for kind in KINDS {
        let world = World::new();
        let file = world.file("a");
        let link = world.at("link");
        std::os::unix::fs::symlink("./a", &link).unwrap();
        let name = format!("l{}", kind.ending());
        let done = world.pack(&[file, link], &name, kind, &Control::default());
        assert_eq!(done.said, None);
        let into = world.unpacked(&name);
        assert_eq!(fs::read_link(into.join("link")).unwrap(), Path::new("./a"));
    }
}

#[test]
fn pack_replaces_no_taken_name() {
    let world = World::new();
    let source = world.file("a");
    world.file("a.zip");
    let done = world.pack(&[source], "a.zip", Kind::Zip, &Control::default());
    assert!(done.said.unwrap().ends_with("already exists"));
    assert_eq!(fs::read_to_string(world.at("a.zip")).unwrap(), "a.zip");
    assert_eq!(world.names(), ["a", "a.zip"]);
    assert_eq!(world.steps(), 0);
}

#[test]
fn pack_an_unreadable_file_leaves_nothing() {
    for kind in KINDS {
        let world = World::new();
        let sources = [world.file("a"), world.file("shut")];
        fs::set_permissions(&sources[1], Permissions::from_mode(0o000)).unwrap();
        let name = format!("x{}", kind.ending());
        let done = world.pack(&sources, &name, kind, &Control::default());
        assert!(done.said.unwrap().contains("shut"));
        assert_eq!(world.names(), ["a", "shut"]);
        assert_eq!(world.steps(), 0);
    }
}

#[test]
fn pack_refuses_a_pipe() {
    let world = World::new();
    let pipe = world.at("pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let done = world.pack(&[pipe], "p.zip", Kind::Zip, &Control::default());
    assert_eq!(done.said.unwrap(), "pipe is no file and cannot be packed");
    assert_eq!(world.names(), ["pipe"]);
}

#[test]
fn pack_a_file_changed_meanwhile_leaves_nothing() {
    let world = World::new();
    let source = world.file("a");
    let changed = source.clone();
    let big = world.at("big");
    File::create(&big).unwrap().set_len(1 << 29).unwrap();
    let control = Arc::new(Control::default());
    let seen = control.clone();
    // Progress is first told while `bsdtar` runs, after the first look.
    let writer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while seen.progress().bytes_done == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        fs::write(&changed, "changed while packed").unwrap();
    });
    let done = world.pack(&[source, big], "c.tar.zst", Kind::TarZst, &control);
    writer.join().unwrap();
    assert_eq!(
        done.said.unwrap(),
        "the files changed while they were packed"
    );
    assert_eq!(world.names(), ["a", "big"]);
}

#[test]
fn pack_cancelled_leaves_nothing() {
    let world = World::new();
    let source = world.file("a");
    // Before it starts.
    let control = Control::default();
    control.cancel();
    let done = world.pack(std::slice::from_ref(&source), "a.zip", Kind::Zip, &control);
    assert_eq!(done.said.unwrap(), "Cancelled; no archive was made");
    // With the temporary file made.
    let control = Arc::new(Control::default());
    let pull = control.clone();
    let _hook = inject::set(move |op, _| {
        if op == Op::Create {
            pull.cancel();
        }
        None
    });
    let done = world.pack(&[source], "a.zip", Kind::Zip, &control);
    assert_eq!(done.said.unwrap(), "Cancelled; no archive was made");
    assert_eq!(world.names(), ["a"]);
    assert_eq!(world.steps(), 0);
}

#[test]
fn pack_undo_removes_the_archive_and_keeps_the_items() {
    let world = World::new();
    let source = world.file("a");
    world.pack(&[source], "a.zip", Kind::Zip, &Control::default());
    let undone = world.undo();
    assert!(undone.left.is_empty());
    assert_eq!(world.names(), ["a"]);
}

#[test]
fn pack_undo_leaves_an_archive_that_changed() {
    let world = World::new();
    let source = world.file("a");
    world.pack(&[source], "a.zip", Kind::Zip, &Control::default());
    fs::write(world.at("a.zip"), "another").unwrap();
    let undone = world.undo();
    assert_eq!(undone.left.len(), 1);
    assert_eq!(undone.left[0].why, Why::Changed);
    assert_eq!(world.names(), ["a", "a.zip"]);
}

#[test]
fn pack_only_items_of_one_folder() {
    let world = World::new();
    fs::create_dir(world.at("d")).unwrap();
    let sources = [world.file("a"), world.file("d/b")];
    assert_eq!(folder_of(&sources), None);
    assert!(Form::new(sources.to_vec(), false).is_none());
    let done = world.pack(&sources, "a.zip", Kind::Zip, &Control::default());
    assert_eq!(done.said.unwrap(), "the items are not all in one folder");
    assert_eq!(world.names(), ["a", "d"]);
}

#[test]
fn pack_form_is_named_for_the_item_or_the_folder() {
    let one = Form::new(vec!["/h/Docs/report.pdf".into()], false).unwrap();
    assert_eq!(one.line.text(), "report");
    assert_eq!(one.line.selection(), 0..6);
    assert_eq!(one.title(), "Compress report.pdf");
    let folder = Form::new(vec!["/h/v1.2".into()], true).unwrap();
    assert_eq!(folder.line.text(), "v1.2");
    let several = Form::new(vec!["/h/Docs/a".into(), "/h/Docs/b".into()], false).unwrap();
    assert_eq!(several.line.text(), "Docs");
    assert_eq!(several.title(), "Compress 2 items");
}

#[test]
fn pack_form_message_has_its_states() {
    let mut form = Form::new(vec!["/h/Documents".into()], true).unwrap();
    form.seen = Some(Seen {
        sizes: vec![1_900_000_000],
        taken: [OsString::from("Documents.tar.zst")].into(),
    });
    assert_eq!(
        form.message(),
        (
            "Makes Documents.zip here from 1.9 GB. The files stay.".into(),
            true
        )
    );
    form.kind = Kind::TarZst;
    assert_eq!(
        form.message(),
        ("Documents.tar.zst already exists here.".into(), false)
    );
    for bad in ["", "a/b"] {
        form.line.set(bad);
        assert!(!form.message().1, "{bad:?}");
    }
}

#[test]
fn pack_look_weighs_folders_and_reads_the_names() {
    let world = World::new();
    fs::create_dir(world.at("d")).unwrap();
    fs::write(world.at("d/in"), "12345").unwrap();
    let file = world.file("ab");
    let seen = look(&[world.at("d"), file], &AtomicBool::new(false));
    assert_eq!(seen.sizes, [5, 2]);
    assert!(seen.taken.contains(&OsString::from("d")));
}

#[test]
fn pack_tab_reaches_the_name_both_kinds_cancel_and_compress() {
    use super::pack::{Form, Spot};
    let mut form = Form::new(vec![PathBuf::from("/a/b.txt")], false).unwrap();
    let mut seen = vec![form.spot];
    for _ in 0..5 {
        form.tab(1);
        seen.push(form.spot);
    }
    let order = [
        Spot::Name,
        Spot::Zip,
        Spot::TarZst,
        Spot::Cancel,
        Spot::Go,
        Spot::Name,
    ];
    assert_eq!(seen, order);
    form.tab(-1);
    assert_eq!(form.spot, Spot::Go);
}

#[test]
fn pack_space_and_enter_press_what_tab_reached() {
    use super::pack::{Form, Kind, Press};
    let mut form = Form::new(vec![PathBuf::from("/a/b.txt")], false).unwrap();
    // In the name Space is typed and Enter compresses.
    assert_eq!(form.press("space"), None);
    assert_eq!(form.press("enter"), Some(Press::Compress));
    for what in [
        Press::Kind(Kind::Zip),
        Press::Kind(Kind::TarZst),
        Press::Cancel,
        Press::Compress,
    ] {
        form.tab(1);
        assert_eq!(form.press("space"), Some(what));
        assert_eq!(form.press("enter"), Some(what));
        assert_eq!(form.press("a"), None);
    }
}
