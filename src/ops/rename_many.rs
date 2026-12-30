//! Renames a batch of items of one folder. No rename replaces anything.
//!
//! Each item waits for the one that has its new name, if that one is in the
//! batch. So the names form chains, which are renamed from their free end, and
//! circles, of which one item first hops to a temporary name. A hop name holds
//! the user's data: it is in the journal and does not look like a temporary
//! file of ours that may be deleted.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use super::fs::{put_in_place, sync_dir};
use super::trash::{NAME_MAX, numbered};
use super::undo::{Why, same};
use super::{Change, Control, Error, Identity, Outcome};
use crate::naming;

const HOP: &str = ".spine-hop-";

/// One item of a batch: its name, the name it is to have, and what it was when
/// the names were shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub from: OsString,
    pub to: OsString,
    pub id: Identity,
}

/// Which pairs were not renamed, and why.
pub(super) type NotDone = Vec<(usize, Why)>;

/// Renames the `pairs` of `folder`, telling `out` of every rename. With
/// `strict` nothing is renamed unless every new name can be had; without it
/// those that cannot are left and the rest are renamed.
pub(super) fn rename_all(
    folder: &Path,
    pairs: &[Pair],
    strict: bool,
    control: &Control,
    out: &mut Outcome,
) -> (NotDone, Result<(), Error>) {
    let folding = folds(folder, pairs);
    rename_all_folding(folder, pairs, strict, folding, control, out)
}

/// `rename_all`, told whether names that differ in case are one name there.
pub(super) fn rename_all_folding(
    folder: &Path,
    pairs: &[Pair],
    strict: bool,
    folding: bool,
    control: &Control,
    out: &mut Outcome,
) -> (NotDone, Result<(), Error>) {
    let mut run = Run {
        folder,
        pairs,
        control,
        out,
        left: Vec::new(),
        trouble: None,
    };
    let result = run
        .order(strict, folding)
        .and_then(|waiting| run.all(&waiting));
    // What was renamed stays renamed, though it may not be on the disk yet.
    let result = result.and(run.trouble.map_or(Ok(()), Err));
    (run.left, result)
}

/// Whether `folder` takes names that differ in case for one, as vfat does:
/// seen by looking for one of the items under its name in the other case.
fn folds(folder: &Path, pairs: &[Pair]) -> bool {
    let found = pairs.iter().find_map(|pair| {
        let name = pair.from.to_str()?;
        let other: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect();
        if other == name {
            return None;
        }
        let own = fs::symlink_metadata(folder.join(name)).ok()?;
        Some(
            fs::symlink_metadata(folder.join(other))
                .is_ok_and(|seen| (seen.dev(), seen.ino()) == (own.dev(), own.ino())),
        )
    });
    found == Some(true)
}

fn key(name: &OsStr, folding: bool) -> Vec<u8> {
    match name.to_str() {
        Some(name) if folding => name.to_lowercase().into_bytes(),
        _ => name.as_bytes().to_vec(),
    }
}

/// Whether `name` is one name and not a path.
fn is_name(name: &OsStr) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(part)) if part == name) && parts.next().is_none()
}

/// `naming::check` for any bytes: only their number and the ASCII ones count.
fn check(name: &OsStr) -> Result<(), &'static str> {
    let ascii: String = name
        .as_bytes()
        .iter()
        .map(|&byte| if byte.is_ascii() { byte as char } else { 'x' })
        .collect();
    naming::check(&ascii, |_| false)
}

fn refused(why: String) -> Error {
    Error::Rename(format!("Nothing was renamed: {why}"))
}

fn hop_name(folder: &Path) -> PathBuf {
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    folder.join(format!("{HOP}{random:016x}"))
}

/// Who waits for whom: `waiter[i]` can be renamed once `i` has been.
struct Waiting {
    /// Those whose new name is free.
    free: Vec<usize>,
    /// Those that are to be renamed.
    movers: Vec<usize>,
    waiter: Vec<Option<usize>>,
}

struct Run<'a> {
    folder: &'a Path,
    pairs: &'a [Pair],
    control: &'a Control,
    out: &'a mut Outcome,
    left: NotDone,
    /// The first failure to record or sync a rename that was made.
    trouble: Option<Error>,
}

impl Run<'_> {
    fn from(&self, at: usize) -> PathBuf {
        self.folder.join(&self.pairs[at].from)
    }

    fn to(&self, at: usize) -> PathBuf {
        self.folder.join(&self.pairs[at].to)
    }

    /// Looks at every item and name, right before the first rename.
    fn order(&mut self, strict: bool, folding: bool) -> Result<Waiting, Error> {
        let pairs = self.pairs;
        let mut movers = Vec::new();
        for (at, pair) in pairs.iter().enumerate() {
            if pair.from == pair.to {
                continue;
            }
            if !is_name(&pair.from) {
                self.left
                    .push((at, Why::Failed("that is not a name".into())));
            } else if let Err(why) = same(&self.from(at), pair.id) {
                self.left.push((at, why));
            } else {
                movers.push(at);
            }
        }
        let mut names = HashSet::new();
        for pair in pairs.iter().filter(|pair| pair.from != pair.to) {
            let name = pair.to.to_string_lossy();
            if strict && let Err(why) = check(&pair.to) {
                return Err(refused(format!("\"{name}\": {why}")));
            }
            if !names.insert(key(&pair.to, folding)) && strict {
                return Err(refused(format!("two items would be named {name}")));
            }
        }
        let mut occupant: HashMap<Vec<u8>, usize> = HashMap::new();
        for &at in &movers {
            if occupant.insert(key(&pairs[at].from, folding), at).is_some() && strict {
                let name = pairs[at].from.to_string_lossy();
                return Err(refused(format!("{name} is named twice")));
            }
        }
        let mut waiter = vec![None; pairs.len()];
        let mut free = Vec::new();
        // Those that cannot go, and so neither can who waits for them.
        let mut stuck = Vec::new();
        for &at in &movers {
            let before = occupant.get(&key(&pairs[at].to, folding)).copied();
            match before {
                Some(before) if waiter[before].is_none() => waiter[before] = Some(at),
                None if is_name(&pairs[at].to) && fs::symlink_metadata(self.to(at)).is_err() => {
                    free.push(at)
                }
                _ if strict => {
                    let name = pairs[at].to.to_string_lossy();
                    return Err(refused(format!("{name} already exists")));
                }
                _ => stuck.push(at),
            }
        }
        let mut gone = HashSet::new();
        while let Some(at) = stuck.pop() {
            if gone.insert(at) {
                self.left.push((at, Why::Taken));
                stuck.extend(waiter[at]);
            }
        }
        movers.retain(|at| !gone.contains(at));
        free.retain(|at| !gone.contains(at));
        Ok(Waiting {
            free,
            movers,
            waiter,
        })
    }

    fn all(&mut self, waiting: &Waiting) -> Result<(), Error> {
        self.control.expect(waiting.movers.len() as u64, 0);
        let waiter = &waiting.waiter;
        let mut seen = vec![false; self.pairs.len()];
        for &free in &waiting.free {
            let chain: Vec<usize> = std::iter::successors(Some(free), |&at| waiter[at]).collect();
            chain.iter().for_each(|&at| seen[at] = true);
            self.control.checkpoint()?;
            self.chain(&chain)?;
        }
        // What no free name leads to goes round.
        for &first in &waiting.movers {
            if seen[first] {
                continue;
            }
            let mut circle = vec![first];
            let mut next = waiter[first];
            while let Some(at) = next.filter(|&at| at != first) {
                circle.push(at);
                next = waiter[at];
            }
            circle.iter().for_each(|&at| seen[at] = true);
            self.control.checkpoint()?;
            self.circle(&circle);
        }
        Ok(())
    }

    /// Renames a chain from its free end. All the names it is going to use
    /// are written to the journal in one go, and the folder is synced once,
    /// after it. A rename that fails leaves those that wait for it.
    fn chain(&mut self, chain: &[usize]) -> Result<(), Error> {
        let intended: Vec<Change> = chain
            .iter()
            .map(|&at| self.moved(&self.from(at), &self.to(at)))
            .collect();
        if let Err(error) = self.out.intend_all(&intended) {
            self.stop(chain, Why::Failed(error.to_string()));
            return Ok(());
        }
        let mut renamed = false;
        let mut result = Ok(());
        for (done, &at) in chain.iter().enumerate() {
            if let Err(cancelled) = self.control.checkpoint() {
                result = Err(cancelled);
                break;
            }
            let (from, to) = (self.from(at), self.to(at));
            let change = self.moved(&from, &to);
            let made = same(&from, self.pairs[at].id).and_then(|_| self.put(&from, &to));
            if let Err(why) = made {
                self.stop(&chain[done..], why);
                break;
            }
            renamed = true;
            // On the disk with the next sync of the journal.
            if let Err(error) = self.out.done_later(change) {
                self.trouble.get_or_insert(error);
            }
            self.control.add_item();
        }
        if renamed && let Err(error) = sync_dir(self.folder) {
            self.trouble.get_or_insert(error);
        }
        result
    }

    /// The first of `chain` is told why it stays, the others that its name is
    /// taken.
    fn stop(&mut self, chain: &[usize], why: Why) {
        self.left.push((chain[0], why));
        self.left
            .extend(chain[1..].iter().map(|&at| (at, Why::Taken)));
    }

    fn moved(&self, from: &Path, to: &Path) -> Change {
        Change::Moved {
            from: from.into(),
            path: to.into(),
            id: Identity::at(from),
        }
    }

    fn put(&mut self, from: &Path, to: &Path) -> Result<(), Why> {
        put_in_place(from, to, &mut self.out.problems).map_err(|error| match error {
            Error::Exists(_) => Why::Taken,
            error => Why::Failed(error.to_string()),
        })
    }

    /// Renames the item of a pair to its new name, if it is still the item.
    fn forward(&mut self, at: usize) -> Result<(), Why> {
        let (from, to) = (self.from(at), self.to(at));
        same(&from, self.pairs[at].id)?;
        self.shift(&from, &to, true)?;
        self.control.add_item();
        Ok(())
    }

    /// One rename. A `new` one is not made if it cannot be recorded first. One
    /// that gets an item out of a temporary name, or back, is made anyway: the
    /// journal knows all its names by then.
    fn shift(&mut self, from: &Path, to: &Path, new: bool) -> Result<(), Why> {
        let change = self.moved(from, to);
        if let Err(error) = self.out.intend(&change) {
            if new {
                return Err(Why::Failed(error.to_string()));
            }
            log::warn!("{error}");
        }
        self.put(from, to)?;
        let recorded = self.out.done(change);
        if let Err(error) = recorded.and_then(|()| sync_dir(self.folder)) {
            self.trouble.get_or_insert(error);
        }
        Ok(())
    }

    /// The first hops aside, each of the others takes the name before it, and
    /// then the first gets its new one. If one cannot, those done go back.
    fn circle(&mut self, circle: &[usize]) {
        let first = circle[0];
        let (from, to) = (self.from(first), self.to(first));
        let hop = hop_name(self.folder);
        let hopped = same(&from, self.pairs[first].id)
            .map(drop)
            .and_then(|()| {
                self.out
                    .hop(&hop, &from, &to)
                    .map_err(|error| Why::Failed(error.to_string()))
            })
            .and_then(|()| self.shift(&from, &hop, true));
        if let Err(why) = hopped {
            return self.give_up(circle, first, why);
        }
        let mut done = Vec::new();
        let mut failed = None;
        for &at in &circle[1..] {
            match self.forward(at) {
                Ok(()) => done.push(at),
                Err(why) => {
                    failed = Some((at, why));
                    break;
                }
            }
        }
        let (at, why) = match failed {
            Some(failed) => failed,
            None => match self.shift(&hop, &to, false) {
                Ok(()) => return self.control.add_item(),
                Err(why) => (first, why),
            },
        };
        // Back, the last done first, as far as it goes.
        while let Some(&at) = done.last() {
            let (from, to, id) = (self.from(at), self.to(at), self.pairs[at].id);
            let ours = fs::symlink_metadata(&to)
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == (id.device, id.inode));
            if !ours || self.shift(&to, &from, false).is_err() {
                break;
            }
            done.pop();
        }
        // What stays in `done` has its new name; it is the start of the rest.
        let mut left = circle[1 + done.len()..].to_vec();
        let why = if self.shift(&hop, &from, false).is_ok() {
            left.push(first);
            why
        } else if self.shift(&hop, &to, false).is_ok() {
            why
        } else {
            left.push(first);
            self.set_aside(&hop, first)
        };
        // The one that failed is told why, the others that it did.
        for other in left {
            let why = if other == at || other == first {
                why.clone()
            } else {
                Why::Failed("another of its circle could not be renamed".into())
            };
            self.left.push((other, why));
        }
    }

    /// Neither name can be had: any name that is seen, rather than the hop.
    fn set_aside(&mut self, hop: &Path, at: usize) -> Why {
        let name = self.pairs[at].from.clone();
        let folder = fs::symlink_metadata(hop).is_ok_and(|meta| meta.is_dir());
        for number in 2..100 {
            let other = numbered(&name, folder, &format!(" ({number})"), NAME_MAX);
            if self.shift(hop, &self.folder.join(&other), false).is_ok() {
                let other = other.to_string_lossy();
                return Why::Failed(format!("it is now named {other}"));
            }
        }
        let hop = hop.file_name().unwrap_or_default().to_string_lossy();
        Why::Failed(format!("it is still named {hop}"))
    }

    fn give_up(&mut self, circle: &[usize], failed: usize, why: Why) {
        for &at in circle {
            let why = if at == failed {
                why.clone()
            } else {
                Why::Failed("another of its circle could not be renamed".into())
            };
            self.left.push((at, why));
        }
    }
}

/// The renames of `changes` taken together: each item that has another name
/// now than before them, from its first to its last.
pub fn net(changes: &[Change]) -> Vec<Change> {
    let mut now: HashMap<&Path, (&Path, Identity, usize)> = HashMap::new();
    for (order, change) in changes.iter().enumerate() {
        let Change::Moved { from, path, id } = change else {
            continue;
        };
        let (first, order) = now
            .remove(from.as_path())
            .map_or((from.as_path(), order), |(first, _, order)| (first, order));
        now.insert(path, (first, *id, order));
    }
    let mut all: Vec<_> = now
        .into_iter()
        .filter(|(path, (first, ..))| path != first)
        .collect();
    all.sort_by_key(|(_, (_, _, order))| *order);
    all.into_iter()
        .map(|(path, (from, id, _))| Change::Moved {
            from: from.into(),
            path: path.into(),
            id,
        })
        .collect()
}
