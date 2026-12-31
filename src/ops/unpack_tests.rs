//! "Extract here", with archives made by the tests, in folders of their own.

use std::cell::Cell;
use std::fs::{self, File, Permissions};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::io::Errno;

use super::fs::{self as ops, Op, inject};
use super::journal;
use super::tests::{Temp, tree};
use super::trash::Trash;
use super::undo::{History, Why};
use super::unpack::{Lock, Secret, lock_of, zip_locked};
use super::*;
use crate::history::label;
use crate::jobs::{self, Done};
use crate::log_file::tests::{Temp as LogTemp, child, child_task};
use crate::sandbox::Cancel;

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

const WRONG: &str = "That password does not open it.";
const DAMAGED: &str = "That password does not open it, or the archive is damaged.";
const SEVEN: &str = "Spine can't open locked 7z archives yet.";
/// Both ways a ZIP is locked.
const METHODS: [&str; 2] = ["zipcrypt", "aes256"];

/// `7z a -psesame data.7z a`, `a` being "hi": the names can be read.
const DATA_7Z: &[u8] = &[
    0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0x00, 0x04, 0x40, 0x0d, 0x9b, 0xcd, 0x10, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x5a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xca, 0xa4, 0xaf, 0x14,
    0xd8, 0x0f, 0xbd, 0x6f, 0x31, 0x05, 0x70, 0x1c, 0x17, 0x01, 0x97, 0xcc, 0x99, 0x0c, 0xcf, 0x03,
    0x01, 0x04, 0x06, 0x00, 0x01, 0x09, 0x10, 0x00, 0x07, 0x0b, 0x01, 0x00, 0x02, 0x24, 0x06, 0xf1,
    0x07, 0x01, 0x12, 0x53, 0x0f, 0x69, 0xaa, 0xc0, 0x31, 0x4c, 0xf7, 0xb6, 0x2c, 0x7a, 0x80, 0x6f,
    0xe2, 0x4f, 0x76, 0x25, 0xd1, 0x21, 0x21, 0x01, 0x00, 0x01, 0x00, 0x0c, 0x07, 0x03, 0x00, 0x08,
    0x0a, 0x01, 0x7a, 0x7a, 0x6f, 0xed, 0x00, 0x00, 0x05, 0x01, 0x19, 0x01, 0x00, 0x11, 0x05, 0x00,
    0x61, 0x00, 0x00, 0x00, 0x14, 0x0a, 0x01, 0x00, 0x5e, 0x0d, 0x77, 0x8e, 0x02, 0x99, 0xdd, 0x01,
    0x15, 0x06, 0x01, 0x00, 0x20, 0x80, 0xa4, 0x81, 0x00, 0x00,
];

/// The same with `-mhe=on`: the names are locked too.
const NAMES_7Z: &[u8] = &[
    0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0x00, 0x04, 0x3b, 0x38, 0xf7, 0xb4, 0x70, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x2e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1b, 0xcb, 0xf0, 0x5a,
    0xc0, 0x16, 0x42, 0x82, 0x7f, 0xe3, 0xb0, 0xc2, 0x47, 0x65, 0x6c, 0x39, 0x30, 0xe0, 0x58, 0x56,
    0x97, 0x36, 0x19, 0x30, 0x2e, 0xe9, 0x87, 0xa0, 0xef, 0x08, 0x94, 0x4e, 0xe8, 0xd2, 0xe1, 0x44,
    0x1d, 0x40, 0x7a, 0x45, 0x71, 0x32, 0x28, 0x79, 0x8f, 0xf8, 0x50, 0x94, 0xd1, 0x37, 0x1e, 0x56,
    0x01, 0x68, 0xdf, 0xec, 0x01, 0x25, 0x31, 0x10, 0x21, 0x6a, 0xa1, 0xf8, 0xf3, 0x29, 0xa3, 0x0f,
    0xb7, 0x81, 0xac, 0xe8, 0x21, 0xb4, 0x57, 0xa6, 0x49, 0x3f, 0x65, 0xab, 0x0f, 0x19, 0xeb, 0xee,
    0x44, 0xa0, 0x44, 0xb3, 0x57, 0x3c, 0xee, 0x49, 0x4b, 0x17, 0x2f, 0xc8, 0x09, 0x9b, 0xfd, 0x8e,
    0x91, 0x35, 0x75, 0x75, 0xcc, 0x0a, 0x53, 0xe7, 0x6b, 0xa7, 0x22, 0x54, 0xf8, 0x5e, 0xf2, 0xae,
    0x17, 0x06, 0x10, 0x01, 0x09, 0x60, 0x00, 0x07, 0x0b, 0x01, 0x00, 0x01, 0x24, 0x06, 0xf1, 0x07,
    0x01, 0x12, 0x53, 0x0f, 0x13, 0x36, 0x4b, 0x44, 0x4c, 0x63, 0x8d, 0xc5, 0xaf, 0xa7, 0x4f, 0x0b,
    0x0c, 0x1e, 0xf5, 0x51, 0x0c, 0x5a, 0x0a, 0x01, 0xa8, 0xcd, 0x73, 0x64, 0x00, 0x00,
];

fn secret(typed: &str) -> Secret {
    Secret::new(typed.into()).unwrap()
}

impl World {
    /// A ZIP locked with `typed` of `files`, each with its name as text.
    /// `more` are further arguments of `bsdtar`.
    fn locked(
        &self,
        name: &str,
        method: &str,
        typed: &str,
        files: &[&str],
        more: &[&str],
    ) -> PathBuf {
        let source = self.temp.at(&format!("source-{name}"));
        fs::create_dir(&source).unwrap();
        for file in files {
            fs::write(source.join(file), file).unwrap();
        }
        let archive = self.at(name);
        let mut command = Command::new("/usr/bin/bsdtar");
        command.args(["--format", "zip", "--options"]);
        command.arg(format!("zip:encryption={method}"));
        command.args(["--passphrase", typed]).args(more);
        command.arg("-C").arg(&source).arg("-cf").arg(&archive);
        assert!(command.args(files).status().unwrap().success());
        archive
    }

    fn unpack_locked(&self, archive: &Path, typed: &str) -> Done {
        let control = Control::default();
        jobs::unpack_locked(&self.history, archive, &secret(typed), false, &control)
    }
}

#[test]
fn unpack_locked_zip_opens_with_its_password() {
    let odd = [
        "sesame",
        " two  spaces ",
        "Schlüssel-für-Ümläute",
        "\"double\" 'single' $HOME `x`",
        "-rf",
        "--passphrase",
    ];
    for method in METHODS {
        for typed in odd {
            let world = World::new();
            let zip = world.locked("two.zip", method, typed, &["a", "b"], &[]);
            let done = world.unpack_locked(&zip, typed);
            assert_eq!(done.said, None, "{method} {typed}");
            assert_eq!(done.made, Some(world.at("two")), "{method} {typed}");
            assert_eq!(world.names(), ["two", "two.zip"]);
            assert_eq!(read(world.at("two/a")), "a");
            assert_eq!(read(world.at("two/b")), "b");
            let history = world.history.lock().unwrap();
            assert_eq!(label(&history.steps()[0].action), "Extracted two.zip");
        }
    }
}

#[test]
fn unpack_locked_zip_keeps_nothing_after_a_wrong_or_empty_password() {
    for method in METHODS {
        for typed in ["nope", "", "sesame ", "Sesame"] {
            let world = World::new();
            let zip = world.locked("two.zip", method, "sesame", &["a", "b"], &[]);
            let done = world.unpack_locked(&zip, typed);
            // A wrong one passes the first check of both entries of a
            // ZipCrypto archive once in 65536 times.
            let said = done.said.as_deref().unwrap();
            assert!(
                said == WRONG || (method == "zipcrypt" && said == DAMAGED),
                "{said}"
            );
            assert_eq!(world.names(), ["two.zip"], "{method} {typed}");
            assert_eq!(world.steps(), 0);
            assert!(done.made.is_none());
        }
    }
}

/// Whether `typed` passes the first check of a ZipCrypto archive of one entry:
/// `bsdtar` then asks only once and fails on what it read.
fn passes(zip: &Path, typed: &str) -> bool {
    // A session of its own: no terminal for `bsdtar` to ask on.
    let mut child = Command::new("/usr/bin/setsid")
        .args(["-w", "/usr/bin/bsdtar", "-xOf"])
        .arg(zip)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{typed}").unwrap();
    // After a wrong one it asks ten thousand times over, so it is stopped at
    // the second time: hundreds of passwords are tried here.
    let mut errors = child.stderr.take().unwrap();
    let (mut said, mut piece) = (Vec::new(), [0; 256]);
    let asked = |said: &[u8]| {
        String::from_utf8_lossy(said)
            .matches("Enter passphrase:")
            .count()
    };
    while asked(&said) < 2 {
        match errors.read(&mut piece).unwrap() {
            0 => break,
            read => said.extend_from_slice(&piece[..read]),
        }
    }
    if asked(&said) > 1 {
        child.kill().unwrap();
    }
    !child.wait().unwrap().success() && asked(&said) == 1
}

#[test]
fn unpack_locked_zipcrypto_wrong_password_past_the_first_check_keeps_nothing() {
    let world = World::new();
    let zip = world.locked("one.zip", "zipcrypt", "sesame", &["only"], &[]);
    // One in 256 does; the header is random, so which one is looked for.
    let typed = (0..5000)
        .map(|number| format!("wrong{number}"))
        .find(|typed| passes(&zip, typed))
        .expect("no wrong password passed the first check");
    let done = world.unpack_locked(&zip, &typed);
    refused(&world, &done, DAMAGED, &["one.zip"]);
}

#[test]
fn unpack_locked_secret_with_a_line_break_or_nul_is_refused() {
    for typed in ["a\nb", "a\n", "\r", "a\0b"] {
        assert!(Secret::new(typed.into()).is_none(), "{typed:?}");
    }
    // More than `bsdtar` reads of an answer.
    assert!(Secret::new("x".repeat(1024)).is_none());
    assert!(Secret::new("x".repeat(1023)).is_some());
    assert!(Secret::new(String::new()).is_some());
}

#[test]
fn unpack_locked_zip_leaves_out_a_name_pointing_outside() {
    for method in METHODS {
        let world = World::new();
        let rename = ["-s", ",^x$,../x,"];
        let zip = world.locked("out.zip", method, "sesame", &["in", "x"], &rename);
        let done = world.unpack_locked(&zip, "sesame");
        assert_eq!(
            done.said.as_deref(),
            Some(
                "out.zip was extracted without 1 entry whose name points outside the folder: ../x"
            ),
            "{method}"
        );
        assert_eq!(world.names(), ["in", "out.zip"]);
        assert!(!world.temp.at("x").exists());
    }
}

#[test]
fn unpack_locked_redo_is_refused() {
    let world = World::new();
    let zip = world.locked("two.zip", "aes256", "sesame", &["a", "b"], &[]);
    world.unpack_locked(&zip, "sesame");
    assert!(world.undo().complete());
    assert_eq!(world.names(), ["two.zip"]);

    let control = Control::default();
    let mut history = world.history.lock().unwrap();
    let redo = history.prepare_redo(&control).unwrap().unwrap();
    let report = history.redo(redo, &world.trash, &control).unwrap();
    assert_eq!(
        report.outcome.error.map(|error| error.to_string()),
        Some("Extract two.zip again: Spine does not keep the password.".into())
    );
    assert!(report.outcome.changes.is_empty());
    assert_eq!(history.position(), 0);
    assert_eq!(world.names(), ["two.zip"]);
}

/// One password for several archives, of which one is not locked at all.
#[test]
fn unpack_locked_an_archive_that_never_asked_is_redone() {
    let world = World::new();
    let zip = world.archive("open.zip", &["a", "b"]);
    let done = world.unpack_locked(&zip, "sesame");
    assert_eq!(done.said, None);
    assert!(world.undo().complete());

    let control = Control::default();
    let mut history = world.history.lock().unwrap();
    let redo = history.prepare_redo(&control).unwrap().unwrap();
    let report = history.redo(redo, &world.trash, &control).unwrap();
    assert!(report.outcome.error.is_none(), "{:?}", report.outcome);
    assert_eq!(history.position(), 1);
}

#[test]
fn unpack_locked_several_leave_out_and_name_the_one_that_does_not_open() {
    let world = World::new();
    let other = world.locked("other.zip", "aes256", "else", &["c", "d"], &[]);
    let mine = world.locked("mine.zip", "aes256", "sesame", &["a", "b"], &[]);
    let (typed, control) = (secret("sesame"), Control::default());
    let first = jobs::unpack_locked(&world.history, &other, &typed, true, &control);
    assert_eq!(
        first.said,
        Some(format!("other.zip: {WRONG}")),
        "it is named"
    );
    let second = jobs::unpack_locked(&world.history, &mine, &typed, true, &control);
    assert_eq!(second.said, None);
    assert_eq!(world.names(), ["mine", "mine.zip", "other.zip"]);
    assert_eq!(world.steps(), 1);
}

#[test]
fn unpack_locked_7z_is_refused_in_plain_words() {
    for bytes in [DATA_7Z, NAMES_7Z] {
        let world = World::new();
        let archive = world.at("locked.7z");
        fs::write(&archive, bytes).unwrap();
        let done = world.unpack(&archive);
        refused(&world, &done, SEVEN, &["locked.7z"]);
        let done = world.unpack_locked(&archive, "sesame");
        refused(&world, &done, SEVEN, &["locked.7z"]);
        assert_eq!(lock_of(&archive, &Cancel::default()), Some(Lock::SevenZip));
    }
    assert_eq!(Lock::SevenZip.refusal(), Some(SEVEN));
    assert_eq!(
        Lock::Rar.refusal(),
        Some("Spine can't open locked RAR archives yet.")
    );
    assert_eq!(Lock::Zip.refusal(), None);
}

#[test]
fn unpack_locked_names_of_a_7z_are_told_by_the_listing_too() {
    let world = World::new();
    let archive = world.at("locked.7z");
    fs::write(&archive, NAMES_7Z).unwrap();
    let listed = crate::archive::list(&archive, &Cancel::default());
    assert_eq!(listed.err().as_deref(), Some(SEVEN));
}

#[test]
fn unpack_locked_is_known_before_pressing() {
    let world = World::new();
    let cancel = Cancel::default();
    for method in METHODS {
        let zip = world.locked(&format!("{method}.zip"), method, "k", &["a"], &[]);
        assert_eq!(lock_of(&zip, &cancel), Some(Lock::Zip), "{method}");
    }
    for name in ["open.zip", "open.7z", "open.tar.gz"] {
        let open = world.archive(name, &["a"]);
        assert_eq!(lock_of(&open, &cancel), None, "{name}");
    }
    assert_eq!(lock_of(&world.folder(), &cancel), None);
    assert_eq!(lock_of(&world.at("gone.zip"), &cancel), None);
}

#[test]
fn unpack_locked_broken_and_cut_off_directories_do_not_panic() {
    let world = World::new();
    let zip = world.locked("two.zip", "zipcrypt", "k", &["a", "b"], &[]);
    let whole = fs::read(&zip).unwrap();
    assert!(zip_locked(&mut Cursor::new(&whole)));
    for length in 0..whole.len() {
        zip_locked(&mut Cursor::new(&whole[..length]));
        zip_locked(&mut Cursor::new(&whole[length..]));
    }
    for at in 0..whole.len() {
        for byte in [0, 1, 0x7f, 0xff] {
            let mut broken = whole.clone();
            broken[at] = byte;
            zip_locked(&mut Cursor::new(&broken));
        }
    }
    assert!(!zip_locked(&mut Cursor::new(b"PK\x05\x06")));
    // Zip64 marks with nothing they point to.
    let mut far = b"PK\x05\x06".to_vec();
    far.resize(22, 0);
    far[8..20].fill(0xff);
    assert!(!zip_locked(&mut Cursor::new(&far)));
}

/// A file of 1 TB: entries that are not locked, one after another, and an end
/// that claims a directory of 3.75 GB.
struct Endless {
    at: u64,
    read: u64,
}

const LENGTH: u64 = 1 << 40;

impl Endless {
    fn byte(at: u64) -> u8 {
        let mut end = [0u8; 22];
        end[..4].copy_from_slice(b"PK\x05\x06");
        end[12..16].copy_from_slice(&0xf000_0000u32.to_le_bytes());
        match at.checked_sub(LENGTH - 22) {
            Some(into) => end[into as usize],
            None => *b"PK\x01\x02".get((at % 46) as usize).unwrap_or(&0),
        }
    }
}

impl Read for Endless {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let count = (into.len() as u64).min(LENGTH.saturating_sub(self.at)) as usize;
        for byte in &mut into[..count] {
            *byte = Endless::byte(self.at);
            self.at += 1;
        }
        self.read += count as u64;
        Ok(count)
    }
}

impl Seek for Endless {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.at = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::End(by) => LENGTH.saturating_add_signed(by),
            SeekFrom::Current(by) => self.at.saturating_add_signed(by),
        };
        Ok(self.at)
    }
}

#[test]
fn unpack_locked_directory_is_read_to_64_mb_at_most() {
    let mut file = Endless { at: 0, read: 0 };
    assert!(!zip_locked(&mut file));
    assert!(file.read > 60 << 20, "{}", file.read);
    assert!(file.read <= 64 << 20, "{}", file.read);
}

const SECRET_CHILD: &str = "locked-secret";
/// Looked for everywhere, so like nothing else.
const UNIQUE: &str = "Zq7-unlike-anything-else-4kV";

/// Whether `bytes` have the password in them.
fn told_of(bytes: &[u8]) -> bool {
    bytes
        .windows(UNIQUE.len())
        .any(|part| part == UNIQUE.as_bytes())
}

/// The processes below `parent`: its children, theirs, and so on.
fn below(parent: u32) -> Vec<u32> {
    let mut all = vec![parent];
    let mut next = 0;
    while let Some(&pid) = all.get(next) {
        next += 1;
        let tasks = fs::read_dir(format!("/proc/{pid}/task"));
        for task in tasks.into_iter().flatten().flatten() {
            let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            all.extend(
                children
                    .split_whitespace()
                    .filter_map(|c| c.parse::<u32>().ok()),
            );
        }
    }
    all.split_off(1)
}

/// The work of `unpack_locked_password_is_nowhere_to_be_seen`, in a process of
/// its own so that the log is this run's alone.
#[test]
fn unpack_locked_child_process() {
    let Some((task, folder)) = child_task() else {
        return;
    };
    if task != SECRET_CHILD {
        return;
    }
    crate::log_file::install();
    crate::log_file::start(Some(folder.join("log")));
    let world = World::new();
    // Large, so that the program is still at it when it is looked for.
    let source = world.temp.at("big");
    fs::create_dir(&source).unwrap();
    let big = File::create(source.join("big")).unwrap();
    big.set_len(128 << 20).unwrap();
    let zip = world.at("big.zip");
    let mut command = Command::new("/usr/bin/bsdtar");
    command.args(["--format", "zip", "--options", "zip:encryption=aes256"]);
    command.args(["--passphrase", UNIQUE, "-C"]).arg(&source);
    command.arg("-cf").arg(&zip).arg("big");
    assert!(command.status().unwrap().success());

    let (seen, told) = (Arc::new(Mutex::new(false)), Arc::new(Mutex::new(false)));
    let (saw, found) = (seen.clone(), told.clone());
    // The free space is looked at while the program runs.
    let hook = inject::set(move |op, _| {
        if op != Op::Space {
            return None;
        }
        let look = |process: &Path| {
            let line = fs::read(process.join("cmdline")).unwrap_or_default();
            let environment = fs::read(process.join("environ")).unwrap_or_default();
            if told_of(&line) || told_of(&environment) {
                *found.lock().unwrap() = true;
            }
            line
        };
        // A look over all of /proc can take longer than the program runs, so
        // its own processes are watched until the unpacker is among them.
        let started = Instant::now();
        while !*saw.lock().unwrap() && started.elapsed() < Duration::from_secs(5) {
            let mut running = false;
            for pid in below(std::process::id()) {
                let process = Path::new("/proc").join(pid.to_string());
                let line = look(&process);
                // Not by its command line, which is empty while it changes
                // programs: by whether it has ended.
                let stat = fs::read_to_string(process.join("stat")).unwrap_or_default();
                running |= stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, state)| !state.starts_with('Z'));
                let program = line.split(|&b| b == 0).next();
                if program.is_some_and(|program| program.ends_with(b"bsdtar"))
                    && line.split(|&b| b == 0).any(|a| a == b"-xf")
                {
                    *saw.lock().unwrap() = true;
                }
            }
            if !running {
                break;
            }
        }
        for process in fs::read_dir("/proc").unwrap().flatten() {
            look(&process.path());
        }
        None
    });
    let done = world.unpack_locked(&zip, UNIQUE);
    drop(hook);
    assert_eq!(done.said, None);
    assert!(*seen.lock().unwrap(), "the unpacker was never seen");
    assert!(!*told.lock().unwrap(), "in an argument or the environment");
    // A step that fails says and logs something.
    let again = world.locked("other.zip", "aes256", "else", &["a"], &[]);
    let failed = world.unpack_locked(&again, UNIQUE);
    assert_eq!(failed.said.as_deref(), Some(WRONG));

    let history = world.history.lock().unwrap();
    for step in history.steps() {
        assert!(!told_of(label(&step.action).as_bytes()));
    }
    crate::log_file::end();
    for place in [world.temp.at("journal"), folder.join("log")] {
        let mut files = 0;
        for entry in fs::read_dir(&place).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                files += 1;
                assert!(!told_of(&fs::read(&path).unwrap()), "{}", path.display());
            }
        }
        assert!(files > 0, "nothing to look in: {}", place.display());
    }
    fs::write(folder.join("done"), "").unwrap();
}

#[test]
fn unpack_locked_password_is_nowhere_to_be_seen() {
    let temp = LogTemp::new("unpack-locked");
    let name = "ops::unpack_tests::unpack_locked_child_process";
    let status = child(name, SECRET_CHILD, &temp.0).status().unwrap();
    assert!(
        status.success(),
        "run the child with --nocapture to see why"
    );
    assert!(temp.0.join("done").exists(), "the child did not run");
}
