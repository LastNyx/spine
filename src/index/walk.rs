//! Builds an [`Index`] by walking a root, without getting in the PC's way.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString, c_long};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Index, Stamp};
use crate::places;

const THREADS: usize = 2;
/// A folder changed this shortly before it is read, in nanoseconds, gets no
/// stamp: a change right after could leave its time as it is (FAT keeps two
/// seconds).
const SETTLED: i64 = 2_000_000_000;

#[cfg(target_arch = "x86_64")]
const SYS_IOPRIO_SET: c_long = 251;
#[cfg(target_arch = "aarch64")]
const SYS_IOPRIO_SET: c_long = 30;
const IOPRIO_WHO_PROCESS: c_long = 1;
const IOPRIO_IDLE: c_long = 3 << 13;

/// A folder still to be read.
struct Job {
    /// `None` for the root.
    id: Option<u32>,
    path: PathBuf,
    /// What it was in the index walked before, `Some(None)` for its root.
    old: Option<Option<u32>>,
}

struct Shared {
    index: Index,
    queue: Vec<Job>,
    /// Folders being read, which may add to the queue.
    reading: usize,
    /// Something differs from the index walked before.
    changed: bool,
    /// When a copy was last handed out.
    seen: Instant,
}

/// The index walked before, with what is in each of its folders.
struct Old<'a> {
    index: &'a Index,
    /// Where each folder's part of `ids` starts; the root is first and folder
    /// `n` is at `n + 1`.
    start: Vec<u32>,
    ids: Vec<u32>,
}

impl<'a> Old<'a> {
    fn new(index: &'a Index) -> Old<'a> {
        let slot = |id: u32| index.parent(id).map_or(0, |parent| parent as usize + 1);
        let live = || (0..index.len() as u32).filter(|&id| !index.is_dead(id));
        let mut start = vec![0; index.len() + 2];
        for id in live() {
            start[slot(id) + 1] += 1;
        }
        for at in 1..start.len() {
            start[at] += start[at - 1];
        }
        let mut next = start.clone();
        let mut ids = vec![0; start[index.len() + 1] as usize];
        for id in live() {
            ids[next[slot(id)] as usize] = id;
            next[slot(id)] += 1;
        }
        Old { index, start, ids }
    }

    fn children(&self, folder: Option<u32>) -> &[u32] {
        let slot = folder.map_or(0, |id| id as usize + 1);
        &self.ids[self.start[slot] as usize..self.start[slot + 1] as usize]
    }
}

/// One name in a folder.
struct Item {
    name: OsString,
    /// A folder itself, not through a link.
    is_dir: bool,
    /// The folder it was in the index walked before.
    old: Option<u32>,
}

struct Read {
    /// `None` if the folder cannot be read or its contents are not wanted.
    listing: Option<Vec<Item>>,
    stamp: Option<Stamp>,
    changed: bool,
}

/// The index of `root` with whatever is mounted now left out.
pub fn build(root: &Path) -> io::Result<Index> {
    // Without the table a network mount could not be told from a folder.
    let table = fs::read("/proc/self/mountinfo")?;
    let mounts: Vec<PathBuf> = places::mounts(&table)
        .into_iter()
        .map(|(point, _)| point)
        .collect();
    walk(root, &mounts)
}

/// Walks the root of `old` again, reading only the folders that have changed.
/// `None` if the index would be the same.
pub fn refresh(old: &Index, mounts: &[PathBuf]) -> io::Result<Option<Index>> {
    let (index, changed) = run(old.root(), mounts, Some(&Old::new(old)), None)?;
    Ok((changed || old.dead > 0).then_some(index))
}

/// Walks `root`, leaving out the contents of skipped folders. Nothing below
/// one of the `mounts` is read, and no link is followed.
pub fn walk(root: &Path, mounts: &[PathBuf]) -> io::Result<Index> {
    run(root, mounts, None, None).map(|(index, _)| index)
}

/// What gets the index as far as it is, every so often.
type Watch<'a> = (Duration, &'a (dyn Fn(Index) + Sync));

/// [`walk`], handing `seen` a copy of what there is so far, `every` so often.
pub fn walk_watched(
    root: &Path,
    mounts: &[PathBuf],
    every: Duration,
    seen: &(dyn Fn(Index) + Sync),
) -> io::Result<Index> {
    run(root, mounts, None, Some((every, seen))).map(|(index, _)| index)
}

/// The walk, and whether it differs from `old`.
fn run(
    root: &Path,
    mounts: &[PathBuf],
    old: Option<&Old>,
    watch: Option<Watch>,
) -> io::Result<(Index, bool)> {
    let root = fs::canonicalize(root)?;
    // Fails here if the root itself cannot be read.
    fs::read_dir(&root)?;
    let mounts: HashSet<&Path> = mounts.iter().map(PathBuf::as_path).collect();
    let shared = Mutex::new(Shared {
        index: Index::new(root.clone()),
        queue: vec![Job {
            id: None,
            path: root,
            old: old.map(|_| None),
        }],
        reading: 0,
        changed: false,
        seen: Instant::now(),
    });
    let more = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                lower_priority();
                work(&shared, &more, &mounts, old, watch);
            });
        }
    });
    let shared = shared.into_inner().expect("no walker panicked");
    let mut index = shared.index;
    // The threads finish folders in any order.
    index.stamps.sort_unstable_by_key(|stamp| stamp.0);
    index.shrink();
    Ok((index, shared.changed))
}

fn work(
    shared: &Mutex<Shared>,
    more: &Condvar,
    mounts: &HashSet<&Path>,
    old: Option<&Old>,
    watch: Option<Watch>,
) {
    let mut state = shared.lock().expect("no walker panicked");
    loop {
        let Some(job) = state.queue.pop() else {
            if state.reading == 0 {
                return;
            }
            state = more.wait(state).expect("no walker panicked");
            continue;
        };
        state.reading += 1;
        drop(state);
        let read = read(&job, old);
        state = shared.lock().expect("no walker panicked");
        state.changed |= read.changed;
        if let Some(stamp) = read.stamp {
            match job.id {
                Some(id) => state.index.stamps.push((id, stamp)),
                None => state.index.root_stamp = Some(stamp),
            }
        }
        match read.listing {
            Some(listing) => add(&mut state, &job, listing, mounts, old),
            None => {
                if let Some(id) = job.id {
                    state.index.skip(id);
                }
            }
        }
        state.reading -= 1;
        more.notify_all();
        if let Some((every, seen)) = watch
            && state.seen.elapsed() >= every
        {
            state.seen = Instant::now();
            // Entries come after their folders, so a part of them is an index.
            let mut copy = state.index.clone();
            drop(state);
            copy.stamps.clear();
            seen(copy);
            state = shared.lock().expect("no walker panicked");
        }
    }
}

fn stamp_of(folder: &fs::Metadata) -> Option<Stamp> {
    let mtime = folder.mtime() * 1_000_000_000 + folder.mtime_nsec();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    (now.as_nanos() as i64 - mtime >= SETTLED).then_some(Stamp {
        ino: folder.ino(),
        mtime,
    })
}

/// Whether the contents of the folder at `path` are left out for what is in it.
pub(crate) fn unwanted<'a>(
    path: &Path,
    listing: impl Iterator<Item = (&'a OsStr, bool)> + Clone,
) -> bool {
    let has = |name: &str| listing.clone().any(|(entry, _)| entry == name);
    let has_dir = |name: &str| listing.clone().any(|(entry, dir)| dir && entry == name);
    let name = path.file_name().unwrap_or_default();
    has("pyvenv.cfg")
        || (name == "target" && has("CACHEDIR.TAG"))
        // A trash folder that is not hidden, known by its two parts.
        || (name == "Trash" && has_dir("files") && has_dir("info"))
}

/// The names in the folder at `path`.
fn list(path: &Path) -> io::Result<Vec<Item>> {
    Ok(fs::read_dir(path)?
        .filter_map(Result::ok)
        .map(|entry| Item {
            name: entry.file_name(),
            is_dir: entry.file_type().is_ok_and(|kind| kind.is_dir()),
            old: None,
        })
        .collect())
}

/// Whether a walk would leave out all that is in the folder at `path`, which
/// is not the root.
pub fn left_out(path: &Path, mounts: &[PathBuf]) -> bool {
    skipped_by_name(path, mounts.iter().any(|mount| mount == path))
        || list(path).is_ok_and(|listing| {
            let names = listing.iter();
            unwanted(path, names.map(|item| (item.name.as_os_str(), item.is_dir)))
        })
}

pub(crate) fn skipped_by_name(path: &Path, mounted: bool) -> bool {
    let name = path.file_name().unwrap_or_default();
    name.as_bytes().starts_with(b".") || name == "node_modules" || name == "__pycache__" || mounted
}

/// What is in a folder: from `old` if it has not changed, else from the disk.
fn read(job: &Job, old: Option<&Old>) -> Read {
    let before = old.zip(job.old);
    let was_skipped = before.is_some_and(|(old, at)| at.is_some_and(|at| old.index.is_skipped(at)));
    let unreadable = Read {
        listing: None,
        stamp: None,
        changed: before.is_some() && !was_skipped,
    };
    // The root is walked whatever it is.
    let metadata = match job.id {
        Some(_) => fs::symlink_metadata(&job.path),
        None => fs::metadata(&job.path),
    };
    let Some(metadata) = metadata.ok().filter(fs::Metadata::is_dir) else {
        return unreadable;
    };
    // Taken before the listing, so that a change in between is seen next time.
    let stamp = stamp_of(&metadata);
    if let Some((old, at)) = before
        && stamp.is_some()
        && old.index.stamp(at) == stamp
    {
        let listing = old.children(at).iter().map(|&id| Item {
            name: old.index.name(id).to_os_string(),
            is_dir: old.index.is_dir(id),
            old: old.index.is_dir(id).then_some(id),
        });
        return Read {
            listing: (!was_skipped).then(|| listing.collect()),
            stamp,
            changed: false,
        };
    }
    let Ok(mut listing) = list(&job.path) else {
        return unreadable;
    };
    let names = listing.iter();
    let unwanted = job.id.is_some()
        && unwanted(
            &job.path,
            names.map(|item| (item.name.as_os_str(), item.is_dir)),
        );
    let mut changed = false;
    if let Some((old, at)) = before {
        let kids = old.children(at);
        let by_name: HashMap<&OsStr, u32> =
            kids.iter().map(|&id| (old.index.name(id), id)).collect();
        changed = stamp != old.index.stamp(at) || was_skipped != unwanted;
        let mut same = listing.len() == kids.len();
        for item in &mut listing {
            let found = by_name.get(item.name.as_os_str()).copied();
            same &= found.is_some_and(|id| old.index.is_dir(id) == item.is_dir);
            item.old = found.filter(|&id| item.is_dir && old.index.is_dir(id));
        }
        changed |= !unwanted && !same;
    }
    Read {
        listing: (!unwanted).then_some(listing),
        stamp,
        changed,
    }
}

fn add(
    state: &mut Shared,
    job: &Job,
    listing: Vec<Item>,
    mounts: &HashSet<&Path>,
    old: Option<&Old>,
) {
    for item in listing {
        let id = state.index.push(job.id, item.name.as_bytes(), item.is_dir);
        if !item.is_dir {
            continue;
        }
        let path = job.path.join(&item.name);
        if skipped_by_name(&path, mounts.contains(path.as_path())) {
            state.index.skip(id);
            // Something has been mounted on it since.
            state.changed |= old
                .zip(item.old)
                .is_some_and(|(old, was)| !old.index.is_skipped(was));
        } else {
            state.queue.push(Job {
                id: Some(id),
                path,
                old: item.old.map(Some),
            });
        }
    }
}

/// Gives the calling thread the idle I/O class and nice 19.
pub fn lower_priority() {
    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
        fn setpriority(which: i32, who: u32, priority: i32) -> i32;
    }
    // SAFETY: both take numbers only, and 0 is the calling thread. A failure
    // leaves the priority as it was, which is no reason not to walk.
    unsafe {
        syscall(SYS_IOPRIO_SET, IOPRIO_WHO_PROCESS, 0 as c_long, IOPRIO_IDLE);
        setpriority(0, 0, 19);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, SystemTime};

    /// A folder of this test's own, removed on drop.
    struct Tree(PathBuf);

    impl Tree {
        fn new() -> Tree {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("spine-walk-{}-{next}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Tree(fs::canonicalize(dir).unwrap())
        }

        fn file(&self, path: impl AsRef<Path>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }

        /// Every indexed path below the root, sorted.
        fn paths(&self, mounts: &[PathBuf]) -> (Vec<String>, Index) {
            let index = walk(&self.0, mounts).unwrap();
            let mut paths: Vec<String> = (0..index.len() as u32)
                .map(|id| {
                    let path = index.path(id);
                    let path = path.strip_prefix(&self.0).unwrap();
                    path.to_string_lossy().into_owned()
                })
                .collect();
            paths.sort();
            (paths, index)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn skipped_folders_are_listed_but_not_their_contents() {
        let tree = Tree::new();
        for path in [
            "node_modules/a.js",
            ".git/config",
            ".cache/x",
            "py/__pycache__/m.pyc",
            "venv/pyvenv.cfg",
            "venv/lib/os.py",
            "built/target/CACHEDIR.TAG",
            "built/target/debug",
            "plain/target/kept",
            "old/Trash/files/gone",
            "old/Trash/info/gone.trashinfo",
            "mine/Trash/kept",
            "disk/far",
            ".hidden-file",
        ] {
            tree.file(path);
        }
        let (paths, index) = tree.paths(&[tree.0.join("disk")]);
        assert_eq!(
            paths,
            [
                ".cache",
                ".git",
                ".hidden-file",
                "built",
                "built/target",
                "disk",
                "mine",
                "mine/Trash",
                "mine/Trash/kept",
                "node_modules",
                "old",
                "old/Trash",
                "plain",
                "plain/target",
                "plain/target/kept",
                "py",
                "py/__pycache__",
                "venv",
            ]
        );
        assert_eq!(index.skipped(), 8);
    }

    #[test]
    fn the_root_is_walked_whatever_its_name() {
        let tree = Tree::new();
        tree.file("node_modules/a.js");
        let index = walk(&tree.0.join("node_modules"), &[]).unwrap();
        assert_eq!(index.len(), 1);
        assert!(walk(&tree.0.join("missing"), &[]).is_err());
    }

    #[test]
    fn odd_names_links_and_unreadable_folders() {
        let tree = Tree::new();
        let odd = OsStr::from_bytes(b"caf\xe9.TXT");
        tree.file(odd);
        tree.file("locked/secret");
        symlink(&tree.0, tree.0.join("loop")).unwrap();
        let locked = tree.0.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o0)).unwrap();
        // Root reads it all the same.
        let readable = fs::read_dir(&locked).is_ok();
        let index = walk(&tree.0, &[]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        let index = index.unwrap();
        let ids = 0..index.len() as u32;
        let find = |name: &OsStr| ids.clone().find(|&id| index.name(id) == name);
        assert!(find(odd).is_some());
        assert!(!index.is_dir(find("loop".as_ref()).unwrap()));
        let locked = find("locked".as_ref()).unwrap();
        if !readable {
            assert_eq!((index.len(), index.skipped()), (3, 1));
            assert!(index.is_skipped(locked));
        }
    }

    /// Every path below the root with what it is.
    fn listed(index: &Index) -> Vec<(PathBuf, bool, bool)> {
        let mut listed: Vec<_> = (0..index.len() as u32)
            .filter(|&id| !index.is_dead(id))
            .map(|id| (index.path(id), index.is_dir(id), index.is_skipped(id)))
            .collect();
        listed.sort();
        listed
    }

    /// Sets the time of every folder back, so that the next walk trusts it.
    fn age(folder: &Path) {
        for entry in fs::read_dir(folder).unwrap().map(Result::unwrap) {
            if entry.file_type().unwrap().is_dir() {
                age(&entry.path());
            }
        }
        let past = SystemTime::now() - Duration::from_secs(1000);
        fs::File::open(folder).unwrap().set_modified(past).unwrap();
    }

    #[test]
    fn a_refresh_gives_what_a_fresh_walk_gives() {
        let tree = Tree::new();
        for path in [
            "keep/same/a",
            "gone/deep/b",
            "old-name/c",
            "from/moved/d/e",
            "to/x",
            "swap/one/1",
            "swap/two/2",
            "env/lib/os.py",
            "was-env/pyvenv.cfg",
            "was-env/lib/os.py",
            "disk/far",
        ] {
            tree.file(path);
        }
        age(&tree.0);
        let at = |path: &str| tree.0.join(path);
        let old = walk(&tree.0, &[at("disk")]).unwrap();
        assert!(refresh(&old, &[at("disk")]).unwrap().is_none());

        fs::remove_dir_all(at("gone")).unwrap();
        fs::rename(at("old-name"), at("new-name")).unwrap();
        fs::rename(at("from/moved"), at("to/moved")).unwrap();
        fs::rename(at("swap/one"), at("swap/spare")).unwrap();
        fs::rename(at("swap/two"), at("swap/one")).unwrap();
        fs::rename(at("swap/spare"), at("swap/two")).unwrap();
        tree.file("made/new/deeper/f");
        tree.file("env/pyvenv.cfg");
        fs::remove_file(at("was-env/pyvenv.cfg")).unwrap();
        // The drive is no longer mounted here.
        let new = refresh(&old, &[]).unwrap().unwrap();
        assert_eq!(listed(&new), listed(&walk(&tree.0, &[]).unwrap()));

        // And mounted again, with nothing else changed.
        age(&tree.0);
        let new = refresh(&new, &[]).unwrap().unwrap();
        let mounted = refresh(&new, &[at("disk")]).unwrap().unwrap();
        assert_eq!(
            listed(&mounted),
            listed(&walk(&tree.0, &[at("disk")]).unwrap())
        );
    }

    #[test]
    fn a_folder_with_the_same_time_is_not_read_again() {
        let tree = Tree::new();
        tree.file("in/a");
        age(&tree.0);
        let old = walk(&tree.0, &[]).unwrap();
        let folder = fs::File::open(tree.0.join("in")).unwrap();
        let time = folder.metadata().unwrap().modified().unwrap();
        tree.file("in/unseen");
        folder.set_modified(time).unwrap();
        assert!(refresh(&old, &[]).unwrap().is_none());
        // A folder changed just now is read whatever its time says.
        let now = walk(&tree.0, &[]).unwrap();
        folder.set_modified(SystemTime::now()).unwrap();
        tree.file("in/more");
        let new = refresh(&now, &[]).unwrap().unwrap();
        assert_eq!(listed(&new), listed(&walk(&tree.0, &[]).unwrap()));
    }

    #[test]
    fn a_first_walk_hands_out_what_it_has() {
        let tree = Tree::new();
        tree.file("a/b/c");
        tree.file("d/e");
        let parts = Mutex::new(Vec::new());
        let index = walk_watched(&tree.0, &[], Duration::ZERO, &|part| {
            let paths: Vec<_> = (0..part.len() as u32).map(|id| part.path(id)).collect();
            parts.lock().unwrap().push(paths);
        })
        .unwrap();
        let parts = parts.into_inner().unwrap();
        assert!(!parts.is_empty());
        let all: Vec<_> = (0..index.len() as u32).map(|id| index.path(id)).collect();
        for part in parts {
            assert_eq!(part, all[..part.len()]);
        }
    }

    #[test]
    fn the_walking_threads_give_way() {
        unsafe extern "C" {
            fn getpriority(which: i32, who: u32) -> i32;
        }
        /// The I/O priority class of the calling thread.
        fn io_class() -> c_long {
            unsafe extern "C" {
                fn syscall(number: c_long, ...) -> c_long;
            }
            // `ioprio_get` follows `ioprio_set` on both architectures.
            // SAFETY: takes numbers only.
            unsafe { syscall(SYS_IOPRIO_SET + 1, IOPRIO_WHO_PROCESS, 0 as c_long) >> 13 }
        }
        std::thread::spawn(|| {
            lower_priority();
            // SAFETY: takes numbers only; 0 is the calling thread.
            assert_eq!(unsafe { getpriority(0, 0) }, 19);
            assert_eq!(io_class(), 3);
        })
        .join()
        .unwrap();
    }
}
