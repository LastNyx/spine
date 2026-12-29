//! The index on disk: every root in one file, with a version and a checksum,
//! and the lock that lets one process at a time refresh it.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{FlockOperation, flock};

use super::{DEAD, Entry, FOLDER, Index, ROOT, SKIPPED, Stamp};
use crate::lock::Locked;

const MAGIC: &[u8; 8] = b"spineidx";
/// Of the format below; raise it with any change to it or to the skip rules.
const VERSION: u32 = 1;
/// The bytes of one entry and of one stamp in the file.
const ENTRY: usize = 12;
const STAMP: usize = 20;

/// Over eight bytes at a time in four lanes, to check 100 MB in no time. Every
/// step is one-to-one, so any one changed word changes the sum.
fn checksum(bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x9e37_79b9_7f4a_7c15;
    let mix = |lane: u64, word: u64| (lane ^ word).wrapping_mul(PRIME).rotate_left(29);
    let mut lanes = [1, 2, 3, 4_u64];
    let (blocks, rest) = bytes.as_chunks::<32>();
    let mut take = |block: &[u8; 32]| {
        for (lane, word) in lanes.iter_mut().zip(block.as_chunks::<8>().0) {
            *lane = mix(*lane, u64::from_le_bytes(*word));
        }
    };
    blocks.iter().for_each(&mut take);
    let mut last = [0; 32];
    last[..rest.len()].copy_from_slice(rest);
    take(&last);
    lanes.into_iter().fold(bytes.len() as u64, mix)
}

/// Makes the cache folder, for the user alone.
fn make(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn put_stamp(out: &mut Vec<u8>, id: u32, stamp: Stamp) {
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&stamp.ino.to_le_bytes());
    out.extend_from_slice(&stamp.mtime.to_le_bytes());
}

fn encode(indexes: &[Arc<Index>]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, n: usize| out.extend_from_slice(&(n as u32).to_le_bytes());
    word(&mut out, VERSION as usize);
    word(&mut out, indexes.len());
    for index in indexes {
        let root = index.root.as_os_str().as_encoded_bytes();
        word(&mut out, root.len());
        out.extend_from_slice(root);
        word(&mut out, index.entries.len());
        word(&mut out, index.names.len());
        word(&mut out, index.stamps.len());
        word(&mut out, usize::from(index.root_stamp.is_some()));
        if let Some(stamp) = index.root_stamp {
            put_stamp(&mut out, ROOT, stamp);
        }
        out.reserve(index.entries.len() * ENTRY + index.names.len());
        for entry in &index.entries {
            out.extend_from_slice(&entry.parent.to_le_bytes());
            out.extend_from_slice(&entry.name.to_le_bytes());
            out.extend_from_slice(&entry.len.to_le_bytes());
            out.extend_from_slice(&[entry.kind, entry.depth]);
        }
        out.extend_from_slice(&index.names);
        for &(id, stamp) in &index.stamps {
            put_stamp(&mut out, id, stamp);
        }
    }
    let sum = checksum(&out);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

/// Writes the indexes, the home one first, readable by the user alone. The
/// file is replaced by rename, so a reader never sees half of it. Only the
/// holder of [`lock`] may call this.
pub fn save(file: &Path, indexes: &[Arc<Index>]) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        make(dir)?;
    }
    let new: PathBuf = file.with_extension("new");
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&new)?;
    // One left behind keeps its mode when opened.
    out.set_permissions(fs::Permissions::from_mode(0o600))?;
    out.write_all(&encode(indexes))?;
    out.sync_all()?;
    fs::rename(new, file)
}

/// The bytes still to be decoded; every take fails rather than run past them.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn word(&mut self) -> Option<usize> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize)
    }

    fn stamps(&mut self, count: usize) -> Option<impl Iterator<Item = (u32, Stamp)> + 'a> {
        let bytes = self.take(count.checked_mul(STAMP)?)?;
        Some(bytes.as_chunks::<STAMP>().0.iter().map(|one| {
            let long = |from: usize| one[from..from + 8].try_into().expect("8 bytes");
            let stamp = Stamp {
                ino: u64::from_le_bytes(long(4)),
                mtime: i64::from_le_bytes(long(12)),
            };
            let id = u32::from_le_bytes(one[..4].try_into().expect("4 bytes"));
            (id, stamp)
        }))
    }

    /// One index, checked so that no use of it can go out of bounds.
    fn index(&mut self) -> Option<Index> {
        let length = self.word()?;
        let root = self.take(length)?;
        let root = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(root);
        let mut index = Index::new(root.into());
        let (entries, names, stamps) = (self.word()?, self.word()?, self.word()?);
        let rooted = self.word()?;
        index.root_stamp = self.stamps(rooted.min(1))?.next().map(|(_, stamp)| stamp);
        let table = self.take(entries.checked_mul(ENTRY)?)?;
        index.names = self.take(names)?.to_vec();
        index.entries.reserve_exact(entries);
        // Where the name before ends; its lower-case copy follows it.
        let mut end = 0;
        for one in table.as_chunks::<ENTRY>().0 {
            let four = |from: usize| one[from..from + 4].try_into().expect("4 bytes");
            let entry = Entry {
                parent: u32::from_le_bytes(four(0)),
                name: u32::from_le_bytes(four(4)),
                len: u16::from_le_bytes([one[8], one[9]]),
                kind: one[10],
                depth: one[11],
            };
            let start = entry.name as usize;
            let in_folder = entry.parent == ROOT
                || index
                    .entries
                    .get(entry.parent as usize)
                    .is_some_and(|parent| parent.kind & FOLDER != 0);
            if !in_folder || start < end {
                return None;
            }
            end = start + usize::from(entry.len);
            if end > index.names.len() {
                return None;
            }
            if entry.kind & DEAD != 0 {
                index.dead += 1;
            } else {
                index.folders += usize::from(entry.kind & FOLDER != 0);
                index.skipped += usize::from(entry.kind & SKIPPED != 0);
            }
            index.entries.push(entry);
        }
        index.stamps = self.stamps(stamps)?.collect();
        let ordered = index.stamps.windows(2).all(|two| two[0].0 < two[1].0);
        let known = index
            .stamps
            .last()
            .is_none_or(|last| (last.0 as usize) < entries);
        (ordered && known).then_some(index)
    }
}

fn decode(bytes: &[u8]) -> Option<Vec<Index>> {
    let (body, sum) = bytes.split_last_chunk::<8>()?;
    if checksum(body) != u64::from_le_bytes(*sum) {
        return None;
    }
    let mut body = Bytes(body);
    if body.take(MAGIC.len())? != MAGIC || body.word()? != VERSION as usize {
        return None;
    }
    let count = body.word()?;
    let mut indexes = Vec::new();
    for _ in 0..count {
        indexes.push(body.index()?);
    }
    body.0.is_empty().then_some(indexes)
}

/// The indexes of `file`. `None`, to build afresh, if it is missing, damaged,
/// of another version or of another home.
pub fn load(file: &Path, home: &Path) -> Option<Vec<Index>> {
    let indexes = decode(&fs::read(file).ok()?)?;
    (indexes.first()?.root() == home).then_some(indexes)
}

/// The lock of the cache folder `dir`, held until the guard is dropped. `None`
/// if someone else has it.
pub fn lock(dir: &Path) -> Option<Locked> {
    make(dir).ok()?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("lock"))
        .ok()?;
    flock(&file, FlockOperation::NonBlockingLockExclusive).ok()?;
    Some(Locked::new(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Stamp;
    use crate::index::query::Searcher;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("spine-store-{label}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn lock_ends_of_the_index_with_its_guard() {
        let temp = Temp::new("lock-ends");
        let held = lock(&temp.0).unwrap();
        let copy = held.try_clone().unwrap();
        assert!(lock(&temp.0).is_none());
        drop(held);
        assert!(lock(&temp.0).is_some());
        drop(copy);
    }

    fn indexes() -> Vec<Arc<Index>> {
        let mut home = Index::new("/home/x".into());
        home.set_stamp(None, Stamp { ino: 1, mtime: 2 });
        let docs = home.push(None, b"Docs", true);
        home.set_stamp(Some(docs), Stamp { ino: 3, mtime: -4 });
        home.push(Some(docs), "Ünï Report.PDF".as_bytes(), false);
        home.push(Some(docs), b"caf\xe9.txt", false);
        let hidden = home.push(None, b".git", true);
        home.skip(hidden);
        let gone = home.push(None, b"gone report", false);
        home.kill(gone);
        let mut drive = Index::new("/mnt/data".into());
        drive.push(None, b"report.odt", false);
        vec![Arc::new(home), Arc::new(drive)]
    }

    fn answers(index: &Index) -> Vec<(Vec<PathBuf>, usize)> {
        ["report", "ext:pdf", "in:docs", "type:folder", "caf"]
            .iter()
            .map(|text| {
                let searcher = Searcher::default();
                let answer = searcher.run(index, text, searcher.start()).unwrap();
                let paths = answer.hits.iter().map(|&id| index.path(id)).collect();
                (paths, answer.total)
            })
            .collect()
    }

    #[test]
    fn save_and_load_gives_the_same_answers() {
        let temp = Temp::new("same");
        let file = temp.0.join("index");
        let saved = indexes();
        save(&file, &saved).unwrap();
        let loaded = load(&file, Path::new("/home/x")).unwrap();
        assert_eq!(loaded.len(), 2);
        for (old, new) in saved.iter().zip(&loaded) {
            assert_eq!(new.root(), old.root());
            assert_eq!(answers(new), answers(old));
            assert_eq!(
                (new.len(), new.folders(), new.skipped()),
                (old.len(), old.folders(), old.skipped())
            );
            assert_eq!(new.stamp(None), old.stamp(None));
            for id in 0..old.len() as u32 {
                assert_eq!(new.stamp(Some(id)), old.stamp(Some(id)));
            }
        }
    }

    #[test]
    fn a_truncated_or_altered_file_is_not_loaded() {
        let temp = Temp::new("damaged");
        let file = temp.0.join("index");
        let home = Path::new("/home/x");
        assert!(load(&file, home).is_none());
        save(&file, &indexes()).unwrap();
        let good = fs::read(&file).unwrap();
        assert!(load(&file, home).is_some());
        for length in 0..good.len() {
            fs::write(&file, &good[..length]).unwrap();
            assert!(load(&file, home).is_none(), "cut to {length}");
        }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 0x40;
            fs::write(&file, bad).unwrap();
            assert!(load(&file, home).is_none(), "byte {at} altered");
        }
        // A good checksum over another version, or over nonsense.
        let sealed = |mut bytes: Vec<u8>| {
            bytes.truncate(bytes.len() - 8);
            let sum = checksum(&bytes);
            bytes.extend_from_slice(&sum.to_le_bytes());
            bytes
        };
        let mut other = good.clone();
        other[8] += 1;
        fs::write(&file, sealed(other)).unwrap();
        assert!(load(&file, home).is_none());
        for at in 8..good.len() - 8 {
            let mut odd = good.clone();
            odd[at] = 0xff;
            fs::write(&file, sealed(odd)).unwrap();
            // It may load or not, but what loads must be safe to search.
            for index in load(&file, home).into_iter().flatten() {
                answers(&index);
            }
        }
        fs::write(&file, &good).unwrap();
        assert!(load(&file, Path::new("/home/y")).is_none());
    }

    #[test]
    fn the_file_is_for_the_user_alone() {
        let temp = Temp::new("mode");
        let file = temp.0.join("spine/index");
        // Left open to all by someone, and replaced all the same.
        fs::create_dir(temp.0.join("spine")).unwrap();
        fs::write(temp.0.join("spine/index.new"), "").unwrap();
        fs::set_permissions(
            temp.0.join("spine/index.new"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        save(&file, &indexes()).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn only_one_holds_the_lock() {
        let temp = Temp::new("lock");
        let dir = temp.0.join("spine");
        let first = lock(&dir);
        assert!(first.is_some());
        assert!(lock(&dir).is_none());
        drop(first);
        assert!(lock(&dir).is_some());
    }
}
