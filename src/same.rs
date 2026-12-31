//! Finds files with the same content in a folder and below it, says which copy
//! of each to keep, and whether a spare may still go. Only the bytes decide.
//! Nothing is written. It blocks, so call it off the UI thread. No GPUI types.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::index::walk::{left_out, lower_priority};
use crate::ops::Identity;
use crate::places;
use crate::sandbox::Cancel;

/// Bytes looked at at each end of a file before the whole of it is.
const END: u64 = 16 << 10;
/// The most bytes read of a file at once, and the fewest.
const PIECE: u64 = 1 << 20;
const SMALL_PIECE: u64 = 4 << 10;
/// What the pieces held of files compared together may take.
const HELD: u64 = 16 << 20;
/// The time between two tellings of the progress.
const EVERY: Duration = Duration::from_millis(100);

/// One copy: a file, as it was when it was found. Its date is `id.mtime`.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub path: PathBuf,
    pub id: Identity,
}

/// Files with the same content.
#[derive(Debug)]
pub struct Group {
    /// The bytes of each.
    pub size: u64,
    /// Two or more, by path.
    pub copies: Vec<Member>,
}

impl Group {
    /// The bytes that could go.
    fn could_go(&self) -> u64 {
        self.size
            .saturating_mul(self.copies.len().saturating_sub(1) as u64)
    }

    /// The group with the copy at `kept` kept and all others to go.
    pub fn keeping(&self, kept: usize) -> Spares {
        let mut spares = self.copies.clone();
        let kept = (kept < spares.len()).then(|| spares.remove(kept));
        Spares { kept, spares }
    }
}

/// What is asked of one group: the copy that stays and those that go.
#[derive(Clone, Debug)]
pub struct Spares {
    pub kept: Option<Member>,
    pub spares: Vec<Member>,
}

#[derive(Debug, Default)]
pub struct Found {
    /// Those where the most could go first.
    pub groups: Vec<Group>,
    /// Files and folders that could not be read.
    pub unread: usize,
}

/// The copy to keep: the oldest, then the one with the shorter path.
pub fn keep_oldest(copies: &[Member]) -> usize {
    first_by(copies, |copy| (copy.id.mtime, length(&copy.path))).unwrap_or(0)
}

/// The copy to keep: the newest, then the one with the shorter path.
pub fn keep_newest(copies: &[Member]) -> usize {
    first_by(copies, |copy| (Reverse(copy.id.mtime), length(&copy.path))).unwrap_or(0)
}

/// The copy to keep: the oldest of those in `folder` or below it. A group
/// without one there keeps its oldest.
pub fn keep_in(copies: &[Member], folder: &Path) -> usize {
    let below = (0..copies.len())
        .filter(|&at| copies[at].path.starts_with(folder))
        .min_by_key(|&at| {
            let copy = &copies[at];
            (copy.id.mtime, length(&copy.path), &copy.path)
        });
    below.unwrap_or_else(|| keep_oldest(copies))
}

fn length(path: &Path) -> usize {
    path.as_os_str().as_bytes().len()
}

/// Where the copy with the least `key` is; of two the one first by path.
fn first_by<K: Ord>(copies: &[Member], key: impl Fn(&Member) -> K) -> Option<usize> {
    (0..copies.len()).min_by_key(|&at| (key(&copies[at]), &copies[at].path))
}

/// Finds the groups in `folder` and below, telling `progress` how many files
/// have been compared. `None` if cancelled.
pub fn find(
    folder: &Path,
    cancel: &Cancel,
    progress: &mut (dyn FnMut(usize) + Send),
) -> io::Result<Option<Found>> {
    // Without the table a mounted folder could not be told from another.
    let table = fs::read("/proc/self/mountinfo")?;
    let mounts: Vec<PathBuf> = places::mounts(&table)
        .into_iter()
        .map(|(point, _)| point)
        .collect();
    find_with(folder, &mounts, cancel, progress, &|_| {})
}

/// `find` with the mount points. `look` is told each file before a piece of it
/// is read.
fn find_with(
    folder: &Path,
    mounts: &[PathBuf],
    cancel: &Cancel,
    progress: &mut (dyn FnMut(usize) + Send),
    look: &(dyn Fn(&Path) + Sync),
) -> io::Result<Option<Found>> {
    // Where the mount table has it.
    let real = fs::canonicalize(folder)?;
    let device = fs::metadata(folder)?.dev();
    // Fails here if the folder itself cannot be read.
    fs::read_dir(folder)?;
    let search = Search {
        cancel,
        look,
        progress,
        told: Instant::now(),
        compared: 0,
        unread: 0,
    };
    // A thread of its own, as its low priority cannot be taken back.
    thread::scope(|scope| -> io::Result<Option<Found>> {
        let worker = thread::Builder::new().spawn_scoped(scope, move || {
            lower_priority();
            search.run(folder, &real, device, mounts)
        })?;
        worker
            .join()
            .map_err(|_| io::Error::other("the search stopped"))
    })
}

/// Why a file is not compared any further.
enum Dropped {
    /// It is not the file it was, or no longer there.
    Changed,
    Unread,
}

/// A file for reading, with what it is. Should a pipe or a link have taken its
/// place, it is not waited for or followed.
fn open(path: &Path) -> io::Result<(fs::Metadata, fs::File)> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW).bits() as i32)
        .open(path)
        .and_then(|file| Ok((file.metadata()?, file)))
}

/// Whether what `meta` tells of is still the file that was found.
fn is_it(meta: &fs::Metadata, member: &Member) -> bool {
    meta.is_file() && Identity::of(meta) == member.id
}

struct Search<'a> {
    cancel: &'a Cancel,
    look: &'a (dyn Fn(&Path) + Sync),
    progress: &'a mut (dyn FnMut(usize) + Send),
    told: Instant,
    compared: usize,
    unread: usize,
}

impl Search<'_> {
    fn run(mut self, folder: &Path, real: &Path, device: u64, mounts: &[PathBuf]) -> Option<Found> {
        let mut sizes: HashMap<u64, Vec<Member>> = HashMap::new();
        for member in self.walk(folder, real, device, mounts)? {
            sizes.entry(member.id.size).or_default().push(member);
        }
        let mut groups = Vec::new();
        for (size, members) in sizes {
            if members.len() < 2 {
                continue;
            }
            for alike in self.by_ends(size, members)? {
                self.by_content(size, alike, &mut groups)?;
            }
        }
        if self.cancel.is_cancelled() {
            return None;
        }
        groups.sort_by(|a, b| {
            (b.could_go(), &a.copies[0].path).cmp(&(a.could_go(), &b.copies[0].path))
        });
        (self.progress)(self.compared);
        Some(Found {
            groups,
            unread: self.unread,
        })
    }

    /// Every file that counts, each once whatever its names.
    fn walk(
        &mut self,
        folder: &Path,
        real: &Path,
        device: u64,
        mounts: &[PathBuf],
    ) -> Option<Vec<Member>> {
        let mut files: HashMap<(u64, u64), Member> = HashMap::new();
        let mut folders = vec![folder.to_path_buf()];
        while let Some(at) = folders.pop() {
            let Ok(entries) = fs::read_dir(&at) else {
                self.unread += 1;
                continue;
            };
            for entry in entries {
                if self.cancel.is_cancelled() {
                    return None;
                }
                let Ok(entry) = entry else {
                    self.unread += 1;
                    continue;
                };
                // Programs keep their own copies in hidden places.
                if entry.file_name().as_bytes().starts_with(b".") {
                    continue;
                }
                let path = entry.path();
                // Of a link this tells of the link, so none is followed.
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    self.unread += 1;
                    continue;
                };
                if meta.dev() != device {
                    continue;
                }
                if meta.is_dir() {
                    let below = path.strip_prefix(folder).unwrap_or(&path);
                    if !left_out(&real.join(below), mounts) {
                        folders.push(path);
                    }
                } else if meta.is_file() && meta.len() > 0 {
                    let id = Identity::of(&meta);
                    let member = Member { path, id };
                    // Of the names of one file the shortest is listed.
                    let kept = files
                        .entry((id.device, id.inode))
                        .or_insert_with(|| member.clone());
                    if (length(&member.path), &member.path) < (length(&kept.path), &kept.path) {
                        *kept = member;
                    }
                }
            }
        }
        Some(files.into_values().collect())
    }

    /// One more file is done with.
    fn done(&mut self) {
        self.compared += 1;
        if self.told.elapsed() >= EVERY {
            (self.progress)(self.compared);
            self.told = Instant::now();
        }
    }

    /// Fills `piece` from `from` on. The file is open only meanwhile.
    fn read(&self, member: &Member, from: u64, piece: &mut [u8]) -> Result<(), Dropped> {
        (self.look)(&member.path);
        let why = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof => Dropped::Changed,
            _ => Dropped::Unread,
        };
        let (meta, file) = open(&member.path).map_err(why)?;
        if !is_it(&meta, member) {
            return Err(Dropped::Changed);
        }
        file.read_exact_at(piece, from).map_err(why)?;
        if !is_it(&file.metadata().map_err(why)?, member) {
            return Err(Dropped::Changed);
        }
        Ok(())
    }

    fn drop_out(&mut self, why: Dropped) {
        if matches!(why, Dropped::Unread) {
            self.unread += 1;
        }
        self.done();
    }

    /// Splits files of one size by their first and last bytes. The hash only
    /// sorts them into heaps: each heap is then compared byte for byte.
    fn by_ends(&mut self, size: u64, members: Vec<Member>) -> Option<Vec<Vec<Member>>> {
        let hasher = RandomState::new();
        let end = size.min(END) as usize;
        let mut piece = vec![0; 2 * end];
        let mut heaps: HashMap<u64, Vec<Member>> = HashMap::new();
        for member in members {
            if self.cancel.is_cancelled() {
                return None;
            }
            let (first, last) = piece.split_at_mut(end);
            let read = self.read(&member, 0, first).and_then(|()| {
                if size > END {
                    self.read(&member, size - end as u64, last)
                } else {
                    Ok(())
                }
            });
            match read {
                Ok(()) => heaps
                    .entry(hasher.hash_one(&piece))
                    .or_default()
                    .push(member),
                Err(why) => self.drop_out(why),
            }
        }
        let mut alike = Vec::new();
        for heap in heaps.into_values() {
            if heap.len() > 1 {
                alike.push(heap);
            } else {
                self.done();
            }
        }
        Some(alike)
    }

    /// Reads files of one size piece by piece side by side, and parts those
    /// that differ. Those still together at the end are a group.
    fn by_content(&mut self, size: u64, members: Vec<Member>, out: &mut Vec<Group>) -> Option<()> {
        let mut work = vec![(members, 0)];
        while let Some((members, from)) = work.pop() {
            if from == size {
                let mut copies = Vec::new();
                for member in members {
                    // One read early may have changed while the rest were.
                    if fs::symlink_metadata(&member.path).is_ok_and(|meta| is_it(&meta, &member)) {
                        copies.push(member);
                    }
                    self.done();
                }
                if copies.len() > 1 {
                    copies.sort_by(|a, b| a.path.cmp(&b.path));
                    out.push(Group { size, copies });
                }
                continue;
            }
            let length = (HELD / members.len() as u64)
                .clamp(SMALL_PIECE, PIECE)
                .min(size - from);
            let mut parts: Vec<(Vec<u8>, Vec<Member>)> = Vec::new();
            let mut piece = vec![0; length as usize];
            for member in members {
                if self.cancel.is_cancelled() {
                    return None;
                }
                if let Err(why) = self.read(&member, from, &mut piece) {
                    self.drop_out(why);
                    continue;
                }
                match parts.iter_mut().find(|(bytes, _)| *bytes == piece) {
                    Some((_, part)) => part.push(member),
                    None => parts.push((piece.clone(), vec![member])),
                }
            }
            for (_, part) in parts {
                if part.len() > 1 {
                    work.push((part, from + length));
                } else {
                    self.done();
                }
            }
        }
        Some(())
    }
}

/// Whether `spare` may still go: it and `kept` are still the files that were
/// found, are two files, and hold the same bytes. Otherwise why it stays. To
/// be asked right before it goes.
pub fn still_spare(
    kept: &Member,
    spare: &Member,
    stop: &dyn Fn() -> bool,
) -> Result<(), &'static str> {
    let spare_now = |meta: &fs::Metadata| {
        if is_it(meta, spare) {
            Ok(())
        } else {
            Err("it changed since it was found")
        }
    };
    let kept_now = |meta: &fs::Metadata| {
        if is_it(meta, kept) {
            Ok(())
        } else {
            Err("the copy to keep changed since it was found")
        }
    };
    let look_at_both = || -> Result<(), &'static str> {
        let meta = fs::symlink_metadata(&spare.path).map_err(|_| "it is not there")?;
        spare_now(&meta)?;
        let keep = fs::symlink_metadata(&kept.path).map_err(|_| "the copy to keep is not there")?;
        kept_now(&keep)?;
        if (keep.dev(), keep.ino()) == (meta.dev(), meta.ino()) {
            return Err("it is the same file as the copy to keep");
        }
        Ok(())
    };
    look_at_both()?;

    let (meta, one) = open(&spare.path).map_err(|_| "it cannot be read")?;
    spare_now(&meta)?;
    let (keep, other) = open(&kept.path).map_err(|_| "the copy to keep cannot be read")?;
    kept_now(&keep)?;
    let differs = "it is not the same as the copy to keep";
    let size = meta.len();
    if keep.len() != size {
        return Err(differs);
    }
    let mut mine = vec![0; size.min(SMALL_PIECE * 16) as usize];
    let mut theirs = mine.clone();
    let mut from = 0;
    while from < size {
        if stop() {
            return Err("cancelled");
        }
        let length = (size - from).min(mine.len() as u64) as usize;
        one.read_exact_at(&mut mine[..length], from)
            .map_err(|_| "it cannot be read")?;
        other
            .read_exact_at(&mut theirs[..length], from)
            .map_err(|_| "the copy to keep cannot be read")?;
        if mine[..length] != theirs[..length] {
            return Err(differs);
        }
        from += length as u64;
    }
    // Comparing takes a while.
    look_at_both()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Strip;
    use crate::jobs::{self, To};
    use crate::ops::Control;
    use crate::ops::trash::Trash;
    use crate::ops::undo::History;
    use crate::sandbox::Ticket;
    use std::collections::BTreeSet;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::time::SystemTime;

    /// A folder of this test's own, removed on drop. What is searched is in
    /// `tree`; the Trash and the journals are beside it.
    struct Temp(PathBuf);

    impl Temp {
        fn under(base: &Path) -> Temp {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("spine-same-{}-{next}", std::process::id()));
            fs::create_dir_all(dir.join("tree")).unwrap();
            Temp(fs::canonicalize(dir).unwrap())
        }

        fn new() -> Temp {
            Temp::under(&std::env::temp_dir())
        }

        fn root(&self) -> PathBuf {
            self.0.join("tree")
        }

        fn at(&self, path: &str) -> PathBuf {
            self.root().join(path)
        }

        fn file(&self, path: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
            let path = self.at(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        }

        fn history(&self) -> Mutex<History> {
            Mutex::new(History::new(self.0.join("journal")))
        }

        fn trash(&self) -> Trash {
            let uid = fs::metadata("/proc/self").unwrap().uid();
            Trash::new(self.0.join("data"), vec![PathBuf::from("/")], uid)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn found(t: &Temp) -> Found {
        let cancel = Cancel::default();
        find_with(&t.root(), &[], &cancel, &mut |_| {}, &|_| {})
            .unwrap()
            .unwrap()
    }

    /// The paths of each group, below the tree.
    fn names(t: &Temp, groups: &[Group]) -> Vec<Vec<String>> {
        groups
            .iter()
            .map(|group| {
                group
                    .copies
                    .iter()
                    .map(|copy| {
                        let path = copy.path.strip_prefix(t.root()).unwrap();
                        path.to_string_lossy().into_owned()
                    })
                    .collect()
            })
            .collect()
    }

    fn member(path: &Path) -> Member {
        Member {
            path: path.into(),
            id: Identity::of(&fs::symlink_metadata(path).unwrap()),
        }
    }

    fn asked(kept: &Path, spares: &[&Path]) -> Spares {
        Spares {
            kept: Some(member(kept)),
            spares: spares.iter().map(|path| member(path)).collect(),
        }
    }

    fn press(t: &Temp, history: &Mutex<History>, groups: &[Spares]) -> jobs::Done {
        jobs::trash_spares(history, groups, &t.trash(), &Control::default())
    }

    fn travel(t: &Temp, history: &Mutex<History>, to: To) {
        let (trash, control) = (t.trash(), Control::default());
        jobs::travel(history, to, &Default::default(), &trash, &control);
    }

    /// Sets the time back, so that only the bytes tell of a change.
    fn rewrite_in_secret(path: &Path, bytes: &[u8]) {
        let was = fs::metadata(path).unwrap().modified().unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all_at(bytes, 0).unwrap();
        file.set_modified(was).unwrap();
    }

    #[test]
    fn same_size_but_one_byte_differs_is_no_group() {
        for at in [0, 50_000, 99_999] {
            let t = Temp::new();
            let mut bytes = vec![7u8; 100_000];
            t.file("a", &bytes);
            t.file("b", &bytes);
            bytes[at] = 8;
            t.file("c", &bytes);
            assert_eq!(names(&t, &found(&t).groups), [["a", "b"]], "byte {at}");
        }
    }

    #[test]
    fn same_groups_are_sorted_by_what_could_go() {
        let t = Temp::new();
        for name in ["small-1", "small-2", "small-3"] {
            t.file(name, [1u8; 100]);
        }
        t.file("big-1", [2u8; 150]);
        t.file("big-2", [2u8; 150]);
        let groups = found(&t).groups;
        assert_eq!(
            names(&t, &groups),
            [
                vec!["small-1", "small-2", "small-3"],
                vec!["big-1", "big-2"]
            ]
        );
    }

    #[test]
    fn same_names_of_one_file_are_one_copy() {
        let t = Temp::new();
        let a = t.file("a", "text");
        fs::hard_link(&a, t.at("a-again")).unwrap();
        assert!(found(&t).groups.is_empty());
        t.file("b", "text");
        assert_eq!(names(&t, &found(&t).groups), [["a", "b"]]);
    }

    #[test]
    fn same_leaves_out_empty_files_links_and_hidden() {
        let t = Temp::new();
        t.file("empty-1", "");
        t.file("empty-2", "");
        let a = t.file("a", "text");
        t.file(".hidden", "text");
        t.file(".config/a", "text");
        t.file("node_modules/a", "text");
        symlink(&a, t.at("link")).unwrap();
        symlink(t.root(), t.at("loop")).unwrap();
        assert!(found(&t).groups.is_empty());
        t.file("deep/er/a", "text");
        assert_eq!(names(&t, &found(&t).groups), [["a", "deep/er/a"]]);
    }

    #[test]
    fn same_thousand_copies_keep_few_files_open() {
        let t = Temp::new();
        for n in 0..1000 {
            t.file(&format!("{n:04}"), [3u8; 40_000]);
        }
        let most = AtomicUsize::new(0);
        let root = t.root();
        let open_now = |_: &Path| {
            let open = fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|fd| fs::read_link(fd.path()).is_ok_and(|to| to.starts_with(&root)))
                .count();
            most.fetch_max(open, Ordering::Relaxed);
        };
        let mut last = 0;
        let found = find_with(&root, &[], &Cancel::default(), &mut |n| last = n, &open_now)
            .unwrap()
            .unwrap();
        assert_eq!(found.groups.len(), 1);
        assert_eq!(found.groups[0].copies.len(), 1000);
        assert_eq!(last, 1000);
        assert!(most.load(Ordering::Relaxed) <= 2);
    }

    #[test]
    fn same_leaves_out_a_file_changed_during_the_search() {
        let t = Temp::new();
        t.file("a", "text");
        let b = t.file("b", "text");
        t.file("c", "text");
        let change = |path: &Path| {
            if path == b {
                fs::write(&b, "longer text").unwrap();
            }
        };
        let found = find_with(&t.root(), &[], &Cancel::default(), &mut |_| {}, &change)
            .unwrap()
            .unwrap();
        assert_eq!(names(&t, &found.groups), [["a", "c"]]);
    }

    #[test]
    fn same_cancel_ends_the_search_at_the_next_piece() {
        let t = Temp::new();
        for n in 0..20 {
            t.file(&n.to_string(), "text");
        }
        let ticket = Ticket::default();
        let cancel = ticket.watch();
        let looks = AtomicUsize::new(0);
        let stop = |_: &Path| {
            looks.fetch_add(1, Ordering::Relaxed);
            ticket.cancel();
        };
        let found = find_with(&t.root(), &[], &cancel, &mut |_| {}, &stop).unwrap();
        assert!(found.is_none());
        assert_eq!(looks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn same_rules_say_which_copy_to_keep() {
        let copy = |path: &str, seconds| Member {
            path: path.into(),
            id: Identity {
                mtime: (seconds, 0),
                ..Identity::default()
            },
        };
        let copies = [
            copy("/h/long/name", 1),
            copy("/h/b", 1),
            copy("/h/Photos/new", 9),
            copy("/h/Photos/deep/old", 5),
        ];
        assert_eq!(keep_oldest(&copies), 1);
        assert_eq!(keep_newest(&copies), 2);
        assert_eq!(keep_in(&copies, Path::new("/h/Photos")), 3);
        assert_eq!(keep_in(&copies, Path::new("/h/Music")), 1);
    }

    #[test]
    fn same_press_is_one_step_and_undo_brings_all_back() {
        let t = Temp::new();
        let kept = t.file("a", "text");
        let b = t.file("b", "text");
        let c = t.file("sub/c", "text");
        let history = t.history();
        let groups = found(&t).groups;
        let done = press(&t, &history, &[groups[0].keeping(0)]);
        assert_eq!(done.said, None);
        assert_eq!(done.gone, [b.clone(), c.clone()]);
        assert!(kept.exists() && !b.exists() && !c.exists());
        let labels = || -> Vec<String> {
            let history = history.lock().unwrap();
            Strip::of(&history).entries().map(|e| e.label).collect()
        };
        assert_eq!(labels(), ["Trashed 2 copies"]);
        travel(&t, &history, To::Undo);
        for path in [&kept, &b, &c] {
            assert_eq!(fs::read_to_string(path).unwrap(), "text");
        }
    }

    #[test]
    fn same_redo_looks_at_the_kept_copy_again() {
        let t = Temp::new();
        let a = t.file("a", "text");
        let b = t.file("b", "text");
        let history = t.history();
        press(&t, &history, &[asked(&a, &[&b])]);
        travel(&t, &history, To::Undo);
        fs::remove_file(&a).unwrap();
        travel(&t, &history, To::Redo);
        assert_eq!(fs::read_to_string(&b).unwrap(), "text");
    }

    /// Presses after `change`, and expects `b` to stay and `why` to be told.
    fn stays(change: impl Fn(&Path, &Path), why: &str) {
        let t = Temp::new();
        let a = t.file("a", "text");
        let b = t.file("b", "text");
        let c = t.file("c", "other");
        let d = t.file("d", "other");
        let history = t.history();
        let groups = [asked(&a, &[&b]), asked(&c, &[&d])];
        change(&a, &b);
        let done = press(&t, &history, &groups);
        assert_eq!(done.said, Some(format!("b stays: {why}")));
        assert!(b.symlink_metadata().is_ok());
        // The others go on.
        assert!(!d.exists());
    }

    #[test]
    fn same_spare_stays_if_the_kept_copy_is_deleted() {
        stays(
            |a, _| fs::remove_file(a).unwrap(),
            "the copy to keep is not there",
        );
    }

    #[test]
    fn same_spare_stays_if_the_kept_copy_changed() {
        stays(
            |a, _| fs::write(a, "new text").unwrap(),
            "the copy to keep changed since it was found",
        );
    }

    #[test]
    fn same_spare_stays_if_the_kept_copy_is_a_link_to_it() {
        stays(
            |a, b| {
                fs::remove_file(a).unwrap();
                symlink(b, a).unwrap();
            },
            "the copy to keep changed since it was found",
        );
    }

    #[test]
    fn same_spare_stays_if_it_changed() {
        stays(
            |_, b| fs::write(b, "new text").unwrap(),
            "it changed since it was found",
        );
    }

    #[test]
    fn same_spare_stays_if_only_the_bytes_tell_of_a_change() {
        stays(
            |a, _| rewrite_in_secret(a, b"next"),
            "it is not the same as the copy to keep",
        );
    }

    #[test]
    fn same_spare_that_is_one_file_with_the_kept_copy_stays() {
        let t = Temp::new();
        let a = t.file("a", "text");
        fs::hard_link(&a, t.at("b")).unwrap();
        let history = t.history();
        let done = press(&t, &history, &[asked(&a, &[&t.at("b")])]);
        assert_eq!(
            done.said.as_deref(),
            Some("b stays: it is the same file as the copy to keep")
        );
        assert!(t.at("b").exists());
        assert!(history.lock().unwrap().steps().is_empty());
    }

    #[test]
    fn same_group_without_a_kept_copy_is_refused() {
        let t = Temp::new();
        let a = t.file("a", "text");
        let b = t.file("b", "text");
        let history = t.history();
        let none = Spares {
            kept: None,
            spares: vec![member(&a), member(&b)],
        };
        let among = asked(&a, &[&b, &a]);
        for group in [none, among] {
            let done = press(&t, &history, &[group]);
            assert!(done.said.is_some());
            assert!(a.exists() && b.exists());
        }
        assert!(history.lock().unwrap().steps().is_empty());
    }

    /// Numbers from a seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// What the files in the tree hold, links not followed.
    fn contents(dir: &Path, out: &mut BTreeSet<Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                contents(&path, out);
            } else if meta.is_file() {
                out.insert(fs::read(&path).unwrap());
            }
        }
    }

    fn all_contents(t: &Temp) -> BTreeSet<Vec<u8>> {
        let mut out = BTreeSet::new();
        contents(&t.root(), &mut out);
        out
    }

    #[test]
    fn same_no_press_takes_the_last_of_any_content() {
        for seed in 1..=200u64 {
            let t = Temp::new();
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let text = |n: usize| ["one", "two", "six", "four"][n];
            let paths: Vec<PathBuf> = (0..10)
                .map(|n| {
                    let folder = ["", "x/", "y/z/"][random.below(3)];
                    t.file(&format!("{folder}f{n}"), text(random.below(4)))
                })
                .collect();
            // Some are other names of one file.
            for n in 0..2 {
                let from = &paths[random.below(paths.len())];
                fs::hard_link(from, t.at(&format!("hard{n}"))).unwrap();
            }
            let members: Vec<Member> = paths.iter().map(|path| member(path)).collect();
            // What a search gives, and what no search would.
            let mut groups: Vec<Spares> = found(&t)
                .groups
                .iter()
                .map(|group| group.keeping(random.below(group.copies.len())))
                .collect();
            for _ in 0..3 {
                let kept = members[random.below(members.len())].clone();
                let spares = (0..random.below(5))
                    .map(|_| members[random.below(members.len())].clone())
                    .collect();
                groups.insert(
                    random.below(groups.len() + 1),
                    Spares {
                        kept: Some(kept),
                        spares,
                    },
                );
            }
            for _ in 0..random.below(4) {
                let path = &paths[random.below(paths.len())];
                let other = &paths[random.below(paths.len())];
                if fs::symlink_metadata(path).is_err() {
                    continue;
                }
                match random.below(4) {
                    0 => fs::remove_file(path).unwrap(),
                    // Through a link made before, which may lead nowhere.
                    1 => {
                        let _ = fs::write(path, "changed");
                    }
                    2 => {
                        fs::remove_file(path).unwrap();
                        symlink(other, path).unwrap();
                    }
                    _ => {
                        fs::remove_file(path).unwrap();
                        // Fails if `other` is gone, and then it stays gone.
                        let _ = fs::hard_link(other, path);
                    }
                }
            }
            let history = t.history();
            let before = all_contents(&t);
            press(&t, &history, &groups);
            assert_eq!(all_contents(&t), before, "seed {seed}");

            travel(&t, &history, To::Undo);
            let path = &paths[random.below(paths.len())];
            let _ = fs::remove_file(path);
            let before = all_contents(&t);
            travel(&t, &history, To::Redo);
            assert_eq!(all_contents(&t), before, "seed {seed}, redo");
        }
    }

    #[test]
    #[ignore = "a measurement: cargo test --release same_measure -- --ignored --nocapture"]
    fn same_measure_2_gb_in_5000_files() {
        let t = Temp::under(&Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
        let mut bytes = vec![0; (2 << 30) / 5000];
        for n in 0..5000u32 {
            // Pairs, which are read to the end.
            let at = bytes.len() / 2;
            bytes[at..at + 4].copy_from_slice(&(n / 2).to_le_bytes());
            t.file(&format!("{:02}/{n}", n % 50), &bytes);
        }
        let start = SystemTime::now();
        let found = found(&t);
        println!(
            "{} groups in {:?}",
            found.groups.len(),
            start.elapsed().unwrap()
        );
        assert_eq!(found.groups.len(), 2500);
    }
}
