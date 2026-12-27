//! The names of every file below one root, packed for fast search. No GPUI
//! types. Sizes and dates are not kept: they are read for the results on show.

pub mod query;
mod scan;
pub mod walk;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const FOLDER: u8 = 1;
const SKIPPED: u8 = 2;
/// The bytes after the name are its lower-case copy.
const LOWER: u8 = 4;
/// The parent of the entries directly in the root.
const ROOT: u32 = u32::MAX;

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

/// Entries are numbered from 0 and a folder always comes before what is in it.
pub struct Index {
    root: PathBuf,
    /// Every name, each followed by its lower-case copy where that differs.
    names: Vec<u8>,
    entries: Vec<Entry>,
    folders: usize,
    skipped: usize,
    /// With `entries.len()`, tells a searcher that its last answer is stale.
    id: u64,
}

impl Index {
    pub fn new(root: PathBuf) -> Index {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Index {
            root,
            names: Vec::new(),
            entries: Vec::new(),
            folders: 0,
            skipped: 0,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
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

    /// Gives back the room kept for more entries.
    pub fn shrink(&mut self) {
        self.names.shrink_to_fit();
        self.entries.shrink_to_fit();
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
        self.names.capacity() + self.entries.capacity() * size_of::<Entry>()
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

    #[cfg(test)]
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

/// ASCII and simple (one letter to one letter) Unicode lower case. Bytes that
/// are not UTF-8 stay as they are.
fn lower(name: &[u8]) -> Vec<u8> {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let mut lowered = Vec::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        for letter in chunk.valid().chars() {
            let letter = letter.to_lowercase().next().unwrap_or(letter);
            lowered.extend_from_slice(letter.encode_utf8(&mut [0; 4]).as_bytes());
        }
        lowered.extend_from_slice(chunk.invalid());
    }
    lowered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
