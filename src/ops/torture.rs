//! The child of `tests/torture.rs`: random steps on a random tree, until the
//! parent kills it. Only in debug builds, and only in a folder the test marked.
//!
//! Before some system calls another program is played: it takes the name that
//! is about to be used, fills the disk, fails the call or cancels the step.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rustix::io::Errno;

use super::fs::{Op, inject};
use super::plan::{Choice, Mode, plan};
use super::rename_many::Pair;
use super::trash::Trash;
use super::undo::History;
use super::{Control, Identity};

/// What the parent puts in a folder that may be tortured.
const MARKER: &str = ".spine-torture";
const BALLAST: &str = ".ballast";
/// More than a child gets through before the kill, mostly.
const STEPS: usize = 200;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as usize % limit
    }

    fn one_in(&mut self, limit: usize) -> bool {
        self.below(limit) == 0
    }
}

/// Takes the name `path` if it is free, as another program might, and notes
/// what it wrote there for the parent to look for.
fn intrude(root: &Path, path: &Path, number: u64) -> io::Result<()> {
    let text = format!("intruder {number}\n");
    let temp = path.with_file_name(".intruder-tmp");
    // Removed also when the disk is too full for it: it is not a user's file.
    let linked = fs::write(&temp, &text).and_then(|()| fs::hard_link(&temp, path));
    fs::remove_file(&temp)?;
    linked?;
    let mut log = File::options()
        .append(true)
        .create(true)
        .open(root.join("state/intruders"))?;
    log.write_all(text.as_bytes())
}

/// Leaves little or nothing free on the filesystem of `folder`.
fn fill(folder: &Path, random: &mut Random) -> io::Result<()> {
    let found = rustix::fs::statvfs(folder)?;
    let free = found.f_bavail * found.f_frsize;
    let spare = random.below(3) as u64 * random.below(64 << 10) as u64;
    fs::write(
        folder.join(BALLAST),
        vec![0; free.saturating_sub(spare) as usize],
    )
}

/// Stops here for the parent to kill us at exactly this call.
fn hold() -> ! {
    println!("hold");
    let _ = io::stdout().flush();
    loop {
        std::thread::park();
    }
}

/// Every entry below `folder` that a user would see, folders apart.
fn look(folder: &Path, entries: &mut Vec<PathBuf>, folders: &mut Vec<PathBuf>) {
    let Ok(found) = fs::read_dir(folder) else {
        return;
    };
    let mut found: Vec<_> = found.flatten().map(|entry| entry.path()).collect();
    found.sort();
    for path in found {
        let hidden = path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."));
        if hidden {
            continue;
        }
        entries.push(path.clone());
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            folders.push(path.clone());
            look(&path, entries, folders);
        }
    }
}

fn some(entries: &[PathBuf], random: &mut Random) -> Vec<PathBuf> {
    let mut chosen: Vec<PathBuf> = Vec::new();
    for _ in 0..=random.below(3) {
        if entries.is_empty() {
            break;
        }
        let path = &entries[random.below(entries.len())];
        // Not one inside another, which no selection can hold.
        if !chosen
            .iter()
            .any(|other| other.starts_with(path) || path.starts_with(other))
        {
            chosen.push(path.clone());
        }
    }
    chosen
}

/// Renames some entries of one folder together: their names go round, or all
/// but one do and the last gets a new name.
fn batch(
    history: &mut History,
    entries: &[PathBuf],
    folders: &[PathBuf],
    random: &mut Random,
    control: &Control,
) {
    let folder = &folders[random.below(folders.len())];
    let mut inside: Vec<&PathBuf> = entries
        .iter()
        .filter(|path| path.parent() == Some(folder))
        .collect();
    for at in (1..inside.len()).rev() {
        inside.swap(at, random.below(at + 1));
    }
    if inside.len() < 2 {
        return;
    }
    let names: Vec<_> = inside.iter().filter_map(|path| path.file_name()).collect();
    // One or two groups, so that a batch may hold two circles.
    let cut = if names.len() >= 4 && random.one_in(2) {
        names.len() / 2
    } else {
        names.len()
    };
    let mut pairs = Vec::new();
    for group in [&names[..cut], &names[cut..]] {
        for (at, &from) in group.iter().enumerate() {
            let Ok(meta) = fs::symlink_metadata(folder.join(from)) else {
                return;
            };
            let chain = at + 1 == group.len() && random.one_in(4);
            let to = if chain {
                format!("new {}", random.below(1000)).into()
            } else {
                group[(at + 1) % group.len()].to_os_string()
            };
            pairs.push(Pair {
                from: from.into(),
                to,
                id: Identity::of(&meta),
            });
        }
    }
    history.rename_many(folder, pairs, control);
}

/// Runs random steps in `root`, whose `a`, `b` and, when `full`, small
/// filesystem `t` hold the tree. `hold_at` is the call to stop at; 0 is none.
pub fn child(root: &Path, seed: u64, hold_at: u64, full: bool) -> io::Result<()> {
    if !root.join(MARKER).is_file() {
        return Err(io::Error::other("this folder is not marked for torture"));
    }
    // The marker says whether the steps are to be mostly batches of renames.
    let batches = fs::read(root.join(MARKER))? == b"batch";
    let root = fs::canonicalize(root)?;
    let mut sides = vec![root.join("a"), root.join("b")];
    let mut mounts = vec![root.clone()];
    if full {
        sides.push(root.join("t"));
        mounts.push(root.join("t"));
    }
    let uid = fs::metadata(&root)?.uid();
    let trash = Trash::new(root.join("data"), mounts, uid);
    let mut history = History::new(root.join("state/journal"));

    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let control = Rc::new(RefCell::new(Arc::new(Control::default())));
    // Whether the step in hand is to take the other drive for one.
    let far = Rc::new(Cell::new(false));
    let _hook = {
        let mut random = Random(random.0.rotate_left(17) | 1);
        let (control, far) = (control.clone(), far.clone());
        let root = root.clone();
        let mut calls = 0;
        // What was last said to be on another drive: the copy that follows
        // is on one with it.
        let mut across: Option<PathBuf> = None;
        inject::set(move |op, path| {
            calls += 1;
            if calls == hold_at {
                hold();
            }
            match op {
                Op::Mount => return far.get().then_some(Errno::XDEV),
                // Mostly the long way, so that a kill can land in a copy.
                Op::Reflink => return (!random.one_in(8)).then_some(Errno::OPNOTSUPP),
                Op::RangeCopy if random.one_in(2) => return Some(Errno::XDEV),
                // Asked for the free space: a wrong answer only refuses.
                Op::Space => return None,
                Op::Rename if random.one_in(12) => {
                    let _ = intrude(&root, path, seed * 100_000 + calls);
                }
                // A rename that has to become a copy, as undo and rename
                // meet it on another drive.
                Op::Rename
                    if far.get()
                        && !across.as_ref().is_some_and(|to| path.starts_with(to))
                        && random.one_in(3) =>
                {
                    across = Some(path.into());
                    return Some(Errno::XDEV);
                }
                Op::Create if full && random.one_in(10) => {
                    let _ = fill(&root.join("t"), &mut random);
                }
                _ => {}
            }
            if random.one_in(1500) {
                control.borrow().cancel();
            }
            random.one_in(250).then_some(Errno::IO)
        })
    };

    println!("ready");
    io::stdout().flush()?;
    for _ in 0..STEPS {
        *control.borrow_mut() = Arc::new(Control::default());
        let control = control.borrow().clone();
        far.set(random.one_in(2));
        if full && !random.one_in(3) {
            let _ = fs::remove_file(root.join("t").join(BALLAST));
        }
        let (mut entries, mut folders) = (Vec::new(), sides.clone());
        for side in &sides {
            look(side, &mut entries, &mut folders);
        }
        // Undo brings back a tree that has mostly gone to the Trash.
        let action = if entries.len() < 8 {
            8
        } else if batches && !random.one_in(4) {
            // Not across drives, which a rename of a batch does not do.
            far.set(false);
            12
        } else {
            random.below(12)
        };
        match action {
            0..=4 => {
                let mode = if random.one_in(3) {
                    Mode::Copy
                } else {
                    Mode::Move
                };
                // Often a whole side onto another, which merges and clashes.
                let (sources, folder) = if random.one_in(2) {
                    let from = &sides[random.below(sides.len())];
                    let (mut inside, mut unused) = (Vec::new(), Vec::new());
                    look(from, &mut inside, &mut unused);
                    inside.retain(|path| path.parent() == Some(from));
                    (inside, sides[random.below(sides.len())].clone())
                } else {
                    let folder = folders[random.below(folders.len())].clone();
                    (some(&entries, &mut random), folder)
                };
                let Ok(plan) = plan(&sources, &folder, mode, &control) else {
                    continue;
                };
                let mut choices = HashMap::new();
                for clash in &plan.clashes {
                    let choice = [Choice::Keep, Choice::Take, Choice::Take, Choice::Both];
                    choices.insert(clash.source.clone(), choice[random.below(4)]);
                }
                history.transfer(&plan, &choices, &trash, &control);
            }
            5 => {
                history.trash(&some(&entries, &mut random), &trash, &control);
            }
            6 => {
                if !entries.is_empty() {
                    let from = &entries[random.below(entries.len())];
                    let name = ["one", "two.txt", "dir", "new"][random.below(4)];
                    history.rename(from, OsStr::new(name), &control);
                }
            }
            7 => {
                let folder = &folders[random.below(folders.len())];
                history.new_folder(&folder.join("new"), &control);
            }
            8 | 9 => {
                history.undo(&trash, &control);
            }
            12 => batch(&mut history, &entries, &folders, &mut random, &control),
            10 => {
                if let Some(Ok(mut redo)) = history.prepare_redo(&control) {
                    for clash in &redo.ask {
                        let choice = [Choice::Keep, Choice::Take, Choice::Both];
                        redo.choices
                            .insert(clash.source.clone(), choice[random.below(3)]);
                    }
                    history.redo(redo, &trash, &control);
                }
            }
            _ => {
                let to = random.below(history.position() + 1);
                history.back_to(to, &trash, &control);
            }
        }
    }
    Ok(())
}
