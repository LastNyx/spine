//! "Extract here", with archives made by the tests, in folders of their own.

use std::cell::Cell;
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use rustix::io::Errno;

use super::fs::{self as ops, Op, inject};
use super::journal;
use super::tests::{Temp, tree};
use super::trash::Trash;
use super::undo::{History, Why};
use super::*;
use crate::history::label;
use crate::jobs::{self, Done};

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

    /// Where the archives are and what is unpacked from them goes.
    fn folder(&self) -> PathBuf {
        self.temp.at("in")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.folder().join(name)
    }

    fn unpack(&self, archive: &Path) -> Done {
        jobs::unpack(&self.history, archive, &Control::default())
    }

    fn steps(&self) -> usize {
        self.history.lock().unwrap().steps().len()
    }

    /// The names in the folder of the archives, hidden ones too.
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

    /// An archive made by `bsdtar` of `files`, each with its name as text.
    fn archive(&self, name: &str, files: &[&str]) -> PathBuf {
        let source = self.temp.at(&format!("source-{name}"));
        fs::create_dir(&source).unwrap();
        let mut tops = Vec::new();
        for file in files {
            let path = source.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, file).unwrap();
            let top = file.split('/').next().unwrap();
            if !tops.contains(&top) {
                tops.push(top);
            }
        }
        let archive = self.at(name);
        let mut command = Command::new("/usr/bin/bsdtar");
        match name {
            _ if name.ends_with(".zip") => command.args(["--format", "zip"]),
            _ if name.ends_with(".7z") => command.args(["--format", "7zip"]),
            _ if name.ends_with(".tar.zst") => command.arg("--zstd"),
            _ => command.arg("-z"),
        };
        command.arg("-C").arg(&source).arg("-cf").arg(&archive);
        assert!(command.args(&tops).status().unwrap().success());
        archive
    }

    fn tar(&self, name: &str, entries: &[Entry]) -> PathBuf {
        let path = self.at(name);
        fs::write(&path, tar(entries)).unwrap();
        path
    }
}

/// One header of a tar, so that any name and kind can be made.
struct Entry<'a> {
    name: &'a str,
    kind: u8,
    link: &'a str,
    mode: u32,
    data: &'a str,
    claim: Option<u64>,
}

fn file<'a>(name: &'a str, data: &'a str) -> Entry<'a> {
    Entry {
        name,
        kind: b'0',
        link: "",
        mode: 0o644,
        data,
        claim: None,
    }
}

fn other<'a>(name: &'a str, kind: u8, link: &'a str) -> Entry<'a> {
    Entry {
        kind,
        link,
        ..file(name, "")
    }
}

fn tar(entries: &[Entry]) -> Vec<u8> {
    let mut tar = Vec::new();
    for entry in entries {
        let mut header = [0u8; 512];
        header[..entry.name.len()].copy_from_slice(entry.name.as_bytes());
        header[100..108].copy_from_slice(format!("{:07o}\0", entry.mode).as_bytes());
        match entry.claim {
            // The binary form for what has too many digits.
            Some(size) => {
                header[124] = 0x80;
                header[128..136].copy_from_slice(&size.to_be_bytes());
            }
            None => {
                header[124..136].copy_from_slice(format!("{:011o}\0", entry.data.len()).as_bytes())
            }
        }
        header[156] = entry.kind;
        header[157..157 + entry.link.len()].copy_from_slice(entry.link.as_bytes());
        header[257..265].copy_from_slice(b"ustar\x0000");
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend(header);
        tar.extend(entry.data.as_bytes());
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.extend([0; 1024]);
    tar
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap()
}

/// Nothing was made, no step was added, and what was said is `why`.
fn refused(world: &World, done: &Done, why: &str, there: &[&str]) {
    assert_eq!(done.said.as_deref(), Some(why));
    assert_eq!(world.names(), there);
    assert_eq!(world.steps(), 0);
    assert!(done.made.is_none());
}

#[test]
fn unpack_one_thing_lands_as_it_is() {
    let world = World::new();
    let archive = world.archive("fonts.tar.gz", &["serif/a.ttf", "serif/b/c.ttf"]);
    let before = fs::read(&archive).unwrap();
    let done = world.unpack(&archive);
    assert_eq!(done.said, None);
    assert_eq!(done.made, Some(world.at("serif")));
    assert_eq!(world.names(), ["fonts.tar.gz", "serif"]);
    assert_eq!(read(world.at("serif/b/c.ttf")), "serif/b/c.ttf");
    assert_eq!(fs::read(&archive).unwrap(), before);
    let history = world.history.lock().unwrap();
    assert_eq!(label(&history.steps()[0].action), "Extracted fonts.tar.gz");
}

#[test]
fn unpack_one_hidden_file_goes_into_a_folder_named_after_the_archive() {
    let world = World::new();
    let archive = world.archive("dots.tar.gz", &[".profile"]);
    let done = world.unpack(&archive);
    assert_eq!(done.said, None);
    assert_eq!(done.made, Some(world.at("dots")));
    assert_eq!(world.names(), ["dots", "dots.tar.gz"]);
    assert_eq!(read(world.at("dots/.profile")), ".profile");
}

#[test]
fn unpack_one_hidden_folder_goes_into_a_folder_named_after_the_archive() {
    let world = World::new();
    let archive = world.archive("secret.tar.gz", &[".config/spine"]);
    let done = world.unpack(&archive);
    assert_eq!(done.said, None);
    assert_eq!(done.made, Some(world.at("secret")));
    assert_eq!(world.names(), ["secret", "secret.tar.gz"]);
    assert_eq!(read(world.at("secret/.config/spine")), ".config/spine");
}

#[test]
fn unpack_several_things_of_each_format_go_into_a_folder_named_after_the_archive() {
    for ending in ["zip", "tar.gz", "tar.zst", "7z"] {
        let world = World::new();
        let name = format!("my.fonts.{ending}");
        let archive = world.archive(&name, &["a", "b/c"]);
        let done = world.unpack(&archive);
        assert_eq!(done.said, None, "{ending}");
        assert_eq!(done.made, Some(world.at("my.fonts")), "{ending}");
        assert_eq!(world.names(), ["my.fonts".into(), name], "{ending}");
        assert_eq!(read(world.at("my.fonts/a")), "a");
        assert_eq!(read(world.at("my.fonts/b/c")), "b/c");
        // Not the mode of the staging folder.
        fs::create_dir(world.temp.at("plain")).unwrap();
        assert_eq!(mode(&world.at("my.fonts")), mode(&world.temp.at("plain")));
    }
}

#[test]
fn unpack_takes_a_free_name() {
    let world = World::new();
    fs::write(world.at("note.txt"), "mine").unwrap();
    let one = world.archive("one.zip", &["note.txt"]);
    assert_eq!(world.unpack(&one).made, Some(world.at("note (2).txt")));
    assert_eq!(read(world.at("note.txt")), "mine");

    fs::create_dir(world.at("two")).unwrap();
    fs::write(world.at("two (2)"), "mine").unwrap();
    let two = world.archive("two.zip", &["a", "b"]);
    assert_eq!(world.unpack(&two).made, Some(world.at("two (3)")));
    assert_eq!(fs::read_dir(world.at("two")).unwrap().count(), 0);
    assert_eq!(read(world.at("two (2)")), "mine");
}

#[test]
fn unpack_hostile_entries_touch_nothing_outside() {
    let world = World::new();
    let outside = world.temp.at("outside");
    fs::create_dir(&outside).unwrap();
    // Beside the archive's folder and in it: where `../x` would lead from
    // a folder of staging or from staging itself.
    let marks = [world.temp.at("x"), world.at("x"), outside.join("mark")];
    for mark in &marks {
        fs::write(mark, "keep").unwrap();
    }
    let looked = || marks.each_ref().map(|mark| Identity::at(mark));
    let before = looked();
    let folder = outside.to_str().unwrap();
    let absolute = marks[2].to_str().unwrap();
    let archive = world.tar(
        "bad.tar",
        &[
            file("good", "good"),
            other("out", b'2', folder),
            file("out/mark", "taken"),
            file("../x", "taken"),
            file(absolute, "landed"),
            other("hard", b'1', "../x"),
        ],
    );
    let done = world.unpack(&archive);
    for mark in &marks {
        assert_eq!(read(mark.clone()), "keep");
    }
    assert_eq!(looked(), before);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(world.names(), ["bad", "bad.tar", "x"]);
    assert_eq!(read(world.at("bad/good")), "good");
    // The link is a link still, and the absolute name landed below.
    assert_eq!(fs::read_link(world.at("bad/out")).unwrap(), outside);
    let landed = world.at("bad").join(&absolute[1..]);
    assert_eq!(read(landed), "landed");
    let said = done.said.unwrap();
    assert!(said.contains("without 3 entries: "), "{said}");
    assert!(said.contains("out/mark") && said.contains("../x"), "{said}");
    assert!(said.contains("hard"), "{said}");
}

#[test]
fn unpack_strips_set_id_bits_opens_folders_and_removes_a_pipe() {
    let world = World::new();
    let with = |entry: Entry<'static>, mode| Entry { mode, ..entry };
    let archive = world.tar(
        "odd.tar",
        &[
            // The staging folder itself, which the archive tries to shut.
            with(other("./", b'5', ""), 0),
            with(other("d/", b'5', ""), 0o3055),
            with(file("d/run", "#!"), 0o6755),
            with(other("d/shut/", b'5', ""), 0),
            file("d/shut/in", "in"),
            other("d/pipe", b'6', ""),
        ],
    );
    let done = world.unpack(&archive);
    assert_eq!(
        done.said.as_deref(),
        Some("pipe is no file and was skipped")
    );
    assert_eq!(mode(&world.at("d")) & 0o7700, 0o700);
    assert_eq!(mode(&world.at("d/shut")) & 0o7700, 0o700);
    assert_eq!(mode(&world.at("d/run")) & 0o7000, 0);
    assert_eq!(read(world.at("d/shut/in")), "in");
    assert!(fs::symlink_metadata(world.at("d/pipe")).is_err());
}

#[test]
fn unpack_a_broken_archive_is_not_readable() {
    let world = World::new();
    let archive = world.at("junk.zip");
    fs::write(&archive, "junk that is no archive").unwrap();
    let done = world.unpack(&archive);
    refused(&world, &done, "not a readable archive", &["junk.zip"]);
}

#[test]
fn unpack_an_encrypted_zip_needs_a_password() {
    let world = World::new();
    fs::write(world.temp.at("a"), "secret").unwrap();
    let zip = world.at("locked.zip");
    let mut command = Command::new("/usr/bin/bsdtar");
    command.args(["--format", "zip", "--options", "zip:encryption=aes256"]);
    command.args(["--passphrase", "sesame", "-C"]);
    command.arg(world.temp.at("")).arg("-cf").arg(&zip).arg("a");
    assert!(command.status().unwrap().success());
    let done = world.unpack(&zip);
    refused(
        &world,
        &done,
        "encrypted: it needs a password",
        &["locked.zip"],
    );
}

#[test]
fn unpack_cancelled_leaves_nothing() {
    let world = World::new();
    let archive = world.archive("many.zip", &["a", "b"]);
    let control = Arc::new(Control::default());
    let pull = control.clone();
    // The free space is looked at while the program runs.
    let looks = Cell::new(0);
    let _hook = inject::set(move |op, _| {
        if op == Op::Space {
            looks.set(looks.get() + 1);
            if looks.get() == 2 {
                pull.cancel();
            }
        }
        None
    });
    let done = jobs::unpack(&world.history, &archive, &control);
    refused(
        &world,
        &done,
        "Cancelled; nothing was extracted",
        &["many.zip"],
    );
}

#[test]
fn unpack_with_too_little_space_stops() {
    let world = World::new();
    let archive = world.archive("big.zip", &["a", "b"]);
    // Full before the start, and full once the program runs.
    for from in [1, 2] {
        let looks = Cell::new(0);
        let made = Arc::new(Mutex::new(0));
        let count = made.clone();
        let _hook = inject::set(move |op, _| {
            if op == Op::Mkdir {
                *count.lock().unwrap() += 1;
            }
            if op == Op::Space {
                looks.set(looks.get() + 1);
            }
            (op == Op::Space && looks.get() >= from).then_some(Errno::NOSPC)
        });
        let done = world.unpack(&archive);
        refused(&world, &done, "not enough space", &["big.zip"]);
        assert_eq!(*made.lock().unwrap(), from - 1, "staging folders made");
    }
}

#[test]
fn unpack_a_claim_that_does_not_fit_is_not_started() {
    let world = World::new();
    let claim = Entry {
        claim: Some(1 << 50),
        ..file("huge", "")
    };
    let archive = world.tar("bomb.tar", &[claim]);
    let _hook = inject::set(|op, _| (op == Op::Mkdir).then_some(Errno::IO));
    let done = world.unpack(&archive);
    refused(&world, &done, "not enough space", &["bomb.tar"]);
}

#[test]
fn unpack_undo_takes_away_what_it_made_and_redo_unpacks_again() {
    let world = World::new();
    let archive = world.archive("two.zip", &["a", "b/c"]);
    let single = world.archive("one.zip", &["only"]);
    world.unpack(&archive);
    let made = tree(&world.folder());
    world.unpack(&single);
    for _ in 0..2 {
        let undone = world.undo();
        assert!(undone.complete(), "{:?}", undone.left);
    }
    assert_eq!(world.names(), ["one.zip", "two.zip"]);

    let control = Control::default();
    let mut history = world.history.lock().unwrap();
    let redo = history.prepare_redo(&control).unwrap().unwrap();
    let report = history.redo(redo, &world.trash, &control).unwrap();
    assert!(report.outcome.error.is_none(), "{:?}", report.outcome);
    assert_eq!(history.position(), 1);
    let again = tree(&world.folder());
    let names = |all: &std::collections::BTreeMap<PathBuf, String>| {
        all.keys()
            .filter(|path| path.as_path() != Path::new("only"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&again), names(&made));
    let undone = history.undo(&world.trash, &control).unwrap();
    assert!(undone.complete(), "{:?}", undone.left);
}

#[test]
fn unpack_undo_leaves_what_was_changed_since() {
    let world = World::new();
    let archive = world.archive("two.zip", &["a", "b/c"]);
    world.unpack(&archive);
    fs::write(world.at("two/b/c"), "edited since").unwrap();
    fs::write(world.at("two/new"), "added since").unwrap();
    let undone = world.undo();
    assert_eq!(read(world.at("two/b/c")), "edited since");
    assert_eq!(read(world.at("two/new")), "added since");
    assert!(!world.at("two/a").exists());
    let left: Vec<(PathBuf, Why)> = undone
        .left
        .iter()
        .map(|left| (left.path.clone(), left.why.clone()))
        .collect();
    assert_eq!(
        left,
        [
            (world.at("two/b/c"), Why::Changed),
            (world.at("two/b"), Why::NotEmpty),
            (world.at("two"), Why::NotEmpty),
        ]
    );
}

#[test]
fn unpack_crash_before_the_rename_leaves_the_archive_and_a_listed_folder() {
    let world = World::new();
    let archive = world.archive("two.zip", &["a", "b"]);
    let before = fs::read(&archive).unwrap();
    let folder = world.folder();
    let listed = Arc::new(Mutex::new(None));
    let seen = listed.clone();
    let hook = inject::set(move |op, _| {
        if op == Op::Rename {
            // Held by us, so not listed while we live.
            *seen.lock().unwrap() = Some(ops::leftovers(&folder).unwrap());
            std::panic::resume_unwind(Box::new("crash"));
        }
        None
    });
    let ended = catch_unwind(AssertUnwindSafe(|| world.unpack(&archive)));
    drop(hook);
    assert!(ended.is_err());
    assert_eq!(listed.lock().unwrap().take(), Some(Vec::new()));
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_eq!(world.names().len(), 2);
    let left = ops::leftovers(&world.folder()).unwrap();
    assert_eq!(left.len(), 1, "{:?}", world.names());
    assert_eq!(mode(&left[0]), 0o700);
    let cut = journal::unfinished(&world.temp.at("journal")).unwrap();
    assert_eq!(cut[0].leftovers, left);
    let lines = cut[0].lines();
    assert!(lines[0].starts_with("Extract into "), "{lines:?}");
    fs::set_permissions(&left[0], Permissions::from_mode(0o700)).unwrap();
}
