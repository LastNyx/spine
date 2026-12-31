//! The names of every file below one root, packed for fast search. No GPUI
//! types. Sizes and dates are not kept: they are read for the results on show.

pub mod library;
pub mod query;
mod scan;
pub mod store;
pub mod walk;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

const FOLDER: u8 = 1;
const SKIPPED: u8 = 2;
/// The bytes after the name are its lower-case copy.
const LOWER: u8 = 4;
/// No longer there; the next refresh leaves it out.
const DEAD: u8 = 8;
/// The parent of the entries directly in the root.
const ROOT: u32 = u32::MAX;

/// Entries added since the folder table was made are looked at one by one;
/// past this many it is made again.
const LOOSE: usize = 4096;

/// Where the contents of each folder are. A walk adds them in one run.
#[derive(Clone)]
struct Runs {
    /// The folder and first entry of each run of entries in one folder, sorted.
    starts: Vec<(u32, u32)>,
    /// How many entries the runs take in.
    covered: u32,
}

/// Tells whether a folder is still the one that was read, and unchanged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    pub ino: u64,
    /// Nanoseconds since 1970.
    pub mtime: i64,
}

#[derive(Clone, Copy)]
struct Entry {
    parent: u32,
    /// Where the name starts in `Index::names`.
    name: u32,
    /// Bytes in the name as it is on disk.
    len: u16,
    kind: u8,
    /// Folders between the root and the entry, at most 255.
    depth: u8,
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Entries are numbered from 0 and a folder always comes before what is in it.
#[derive(Clone)]
pub struct Index {
    root: PathBuf,
    /// Every name, each followed by its lower-case copy where that differs.
    names: Vec<u8>,
    entries: Vec<Entry>,
    folders: usize,
    skipped: usize,
    /// Entries taken out since the walk.
    dead: usize,
    root_stamp: Option<Stamp>,
    /// Of the folders that have one, by number.
    stamps: Vec<(u32, Stamp)>,
    /// With `entries.len()`, tells a searcher that its last answer is stale.
    id: u64,
    /// Made when a folder is first looked into.
    runs: OnceLock<Runs>,
}

impl Index {
    pub fn new(root: PathBuf) -> Index {
        Index {
            root,
            names: Vec::new(),
            entries: Vec::new(),
            folders: 0,
            skipped: 0,
            dead: 0,
            root_stamp: None,
            stamps: Vec::new(),
            id: next_id(),
            runs: OnceLock::new(),
        }
    }

    /// Adds an entry to the folder `parent`, `None` for the root, and returns
    /// its number.
    pub fn push(&mut self, parent: Option<u32>, name: &[u8], is_dir: bool) -> u32 {
        let id = self.entries.len() as u32;
        let start = self.names.len() as u32;
        self.names.extend_from_slice(name);
        let mut kind = if is_dir { FOLDER } else { 0 };
        let lowered = lower(name);
        if lowered != name {
            self.names.extend_from_slice(&lowered);
            kind |= LOWER;
        }
        self.folders += usize::from(is_dir);
        let depth = parent.map_or(0, |at| self.entries[at as usize].depth.saturating_add(1));
        self.entries.push(Entry {
            parent: parent.unwrap_or(ROOT),
            name: start,
            len: name.len() as u16,
            kind,
            depth,
        });
        let loose = |runs: &Runs| self.entries.len() - runs.covered as usize > LOOSE;
        if self.runs.get().is_some_and(loose) {
            self.runs.take();
        }
        id
    }

    /// Marks a folder whose contents are not indexed.
    pub fn skip(&mut self, id: u32) {
        let entry = &mut self.entries[id as usize];
        if entry.kind & SKIPPED == 0 {
            entry.kind |= SKIPPED;
            self.skipped += 1;
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The stamp of a folder, `None` for the root, if it has one.
    pub fn stamp(&self, id: Option<u32>) -> Option<Stamp> {
        let Some(id) = id else {
            return self.root_stamp;
        };
        let at = self.stamps.binary_search_by_key(&id, |stamp| stamp.0);
        at.ok().map(|at| self.stamps[at].1)
    }

    pub fn set_stamp(&mut self, id: Option<u32>, stamp: Stamp) {
        let Some(id) = id else {
            self.root_stamp = Some(stamp);
            return;
        };
        match self.stamps.binary_search_by_key(&id, |stamp| stamp.0) {
            Ok(at) => self.stamps[at].1 = stamp,
            Err(at) => self.stamps.insert(at, (id, stamp)),
        }
    }

    /// Takes out an entry and, if it is a folder, all that is in it.
    pub fn kill(&mut self, id: u32) {
        let mut doomed = vec![id];
        let mut next = 0;
        while let Some(&at) = doomed.get(next) {
            if self.is_dir(at) {
                doomed.extend(self.children(Some(at)));
            }
            next += 1;
        }
        for at in doomed {
            let entry = self.entries[at as usize];
            if entry.kind & DEAD != 0 {
                continue;
            }
            self.entries[at as usize].kind |= DEAD;
            self.dead += 1;
            self.folders -= usize::from(entry.kind & FOLDER != 0);
            self.skipped -= usize::from(entry.kind & SKIPPED != 0);
        }
        self.id = next_id();
    }

    pub fn is_dead(&self, id: u32) -> bool {
        self.entries[id as usize].kind & DEAD != 0
    }

    /// What is in the folder `parent`, `None` for the root.
    pub fn children(&self, parent: Option<u32>) -> impl Iterator<Item = u32> {
        let parent = parent.unwrap_or(ROOT);
        let runs = self.runs.get_or_init(|| self.make_runs());
        let from = runs.starts.partition_point(|run| run.0 < parent);
        let count = runs.starts[from..].partition_point(|run| run.0 == parent);
        let within = move |id: &u32| self.entries[*id as usize].parent == parent;
        runs.starts[from..from + count]
            .iter()
            .flat_map(move |&(_, start)| (start..runs.covered).take_while(within))
            .chain((runs.covered..self.entries.len() as u32).filter(within))
            .filter(|&id| !self.is_dead(id))
    }

    fn make_runs(&self) -> Runs {
        let mut starts = Vec::new();
        let mut last = None;
        for (id, entry) in self.entries.iter().enumerate() {
            if last.replace(entry.parent) != Some(entry.parent) {
                starts.push((entry.parent, id as u32));
            }
        }
        starts.sort_unstable();
        starts.shrink_to_fit();
        Runs {
            starts,
            covered: self.entries.len() as u32,
        }
    }

    /// Has the next refresh take every folder for a changed one.
    fn spoil_stamps(&mut self) {
        let root = self.root_stamp.iter_mut();
        for stamp in root.chain(self.stamps.iter_mut().map(|(_, stamp)| stamp)) {
            stamp.mtime = i64::MIN;
        }
    }

    /// The folder at `path` below the root, `Some(None)` for the root itself.
    pub fn folder(&self, path: &Path) -> Option<Option<u32>> {
        let mut at = None;
        for name in path.iter() {
            at = Some(
                self.children(at)
                    .find(|&id| self.is_dir(id) && self.name(id) == name)?,
            );
        }
        Some(at)
    }

    /// Puts the entries of `below`, an index of the folder `at`, into it.
    pub fn graft(&mut self, at: u32, below: &Index) {
        let first = self.entries.len() as u32;
        if let Some(stamp) = below.root_stamp {
            self.set_stamp(Some(at), stamp);
        }
        for id in 0..below.len() as u32 {
            let parent = below.parent(id).map_or(at, |parent| first + parent);
            let new = self.push(Some(parent), below.name(id).as_bytes(), below.is_dir(id));
            if below.entries[id as usize].kind & SKIPPED != 0 {
                self.skip(new);
            }
        }
        for &(id, stamp) in &below.stamps {
            self.set_stamp(Some(first + id), stamp);
        }
    }

    /// Gives back the room kept for more entries.
    pub fn shrink(&mut self) {
        self.names.shrink_to_fit();
        self.entries.shrink_to_fit();
        self.stamps.shrink_to_fit();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn folders(&self) -> usize {
        self.folders
    }

    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// The memory the entries and their names take.
    pub fn bytes(&self) -> usize {
        self.names.capacity()
            + self.entries.capacity() * size_of::<Entry>()
            + self.stamps.capacity() * size_of::<(u32, Stamp)>()
            + self
                .runs
                .get()
                .map_or(0, |runs| runs.starts.capacity() * size_of::<(u32, u32)>())
    }

    pub fn name(&self, id: u32) -> &OsStr {
        let entry = self.entries[id as usize];
        let start = entry.name as usize;
        OsStr::from_bytes(&self.names[start..start + usize::from(entry.len)])
    }

    /// The name in lower case, to match against.
    fn folded(&self, id: u32) -> &[u8] {
        let entry = self.entries[id as usize];
        let start = entry.name as usize;
        let end = start + usize::from(entry.len);
        if entry.kind & LOWER == 0 {
            return &self.names[start..end];
        }
        let next = self.entries.get(id as usize + 1);
        &self.names[end..next.map_or(self.names.len(), |next| next.name as usize)]
    }

    /// The entries of `ids`, which is not empty, that have `needle` somewhere
    /// in their name or its lower-case copy, and some where it runs over into
    /// the next: what a search of the folded names need not look past.
    fn holding(&self, ids: std::ops::Range<usize>, needle: &[u8], found: &mut Vec<u32>) {
        let start = self.entries[ids.start].name as usize;
        let after = self.entries.get(ids.end);
        let end = after.map_or(self.names.len(), |after| after.name as usize);
        let mut at = ids.start;
        let mut last = None;
        scan::each_hit(&self.names[start..end], needle, |place| {
            while at + 1 < ids.end && self.entries[at + 1].name as usize <= start + place {
                at += 1;
            }
            if last != Some(at) {
                found.push(at as u32);
                last = Some(at);
            }
        });
    }

    pub fn parent(&self, id: u32) -> Option<u32> {
        let parent = self.entries[id as usize].parent;
        (parent != ROOT).then_some(parent)
    }

    pub fn is_dir(&self, id: u32) -> bool {
        self.entries[id as usize].kind & FOLDER != 0
    }

    pub fn is_skipped(&self, id: u32) -> bool {
        self.entries[id as usize].kind & SKIPPED != 0
    }

    pub fn path(&self, id: u32) -> PathBuf {
        let mut names = vec![self.name(id)];
        let mut at = id;
        while let Some(parent) = self.parent(at) {
            names.push(self.name(parent));
            at = parent;
        }
        let mut path = self.root.clone();
        path.extend(names.iter().rev());
        path
    }
}

/// The one letter that stands for `letter` in lower case.
pub(crate) fn lower_letter(letter: char) -> char {
    letter.to_lowercase().next().unwrap_or(letter)
}

/// ASCII and simple (one letter to one letter) Unicode lower case. Bytes that
/// are not UTF-8 stay as they are.
pub(crate) fn lower(name: &[u8]) -> Vec<u8> {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let mut lowered = Vec::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        for letter in chunk.valid().chars() {
            let letter = lower_letter(letter);
            lowered.extend_from_slice(letter.encode_utf8(&mut [0; 4]).as_bytes());
        }
        lowered.extend_from_slice(chunk.invalid());
    }
    lowered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_rebuilt_through_parents() {
        let mut index = Index::new("/r".into());
        let a = index.push(None, b"A", true);
        let b = index.push(Some(a), b"b", true);
        let c = index.push(Some(b), "Ünï.TXT".as_bytes(), false);
        assert_eq!(index.path(c), Path::new("/r/A/b/Ünï.TXT"));
        assert_eq!(index.folded(a), b"a");
        assert_eq!(index.folded(b), b"b");
        assert_eq!(index.folded(c), "ünï.txt".as_bytes());
        assert_eq!((index.len(), index.folders()), (3, 2));
    }

    #[test]
    fn a_folder_has_its_contents_however_they_came_in() {
        // By looking at every entry.
        fn check(index: &Index) {
            let folders = (0..index.len() as u32).filter(|&id| index.is_dir(id));
            for at in std::iter::once(None).chain(folders.map(Some)) {
                let all = (0..index.len() as u32)
                    .filter(|&id| !index.is_dead(id) && index.parent(id) == at);
                assert_eq!(
                    index.children(at).collect::<Vec<_>>(),
                    all.collect::<Vec<_>>()
                );
            }
        }
        let mut index = Index::new("/r".into());
        let a = index.push(None, b"a", true);
        let b = index.push(None, b"b", true);
        index.push(Some(b), b"1", false);
        let deep = index.push(Some(a), b"deep", true);
        index.push(Some(a), b"2", false);
        check(&index);
        // Later ones, of folders that have some and of folders that had none.
        for i in 0..5000 {
            let folder = [None, Some(a), Some(b), Some(deep)][i % 4];
            index.push(folder, format!("{i}").as_bytes(), false);
            if i % 1000 == 0 {
                check(&index);
            }
        }
        check(&index);
        index.kill(a);
        assert!(index.is_dead(deep));
        check(&index);
    }

    #[test]
    fn a_million_names_take_under_60_bytes_each() {
        let mut index = Index::new("/r".into());
        let mut folder = None;
        // Names as long as those of a real home folder, about 23 bytes, half
        // of them with capitals and so stored twice.
        for i in 0..1_000_000 {
            if i % 10 == 0 {
                folder = Some(index.push(None, format!("project-{i:07}").as_bytes(), true));
                continue;
            }
            let name = if i % 2 == 0 {
                format!("Holiday Photo {i:07}.JPG")
            } else {
                format!("module_helpers_{i:07}.rs")
            };
            index.push(folder, name.as_bytes(), false);
        }
        index.shrink();
        assert_eq!(index.len(), 1_000_000);
        let each = index.bytes() as f64 / index.len() as f64;
        assert!(each < 60., "{each} bytes per entry");
    }
}
