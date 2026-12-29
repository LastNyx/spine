//! The indexes of home and the local drives while Spine runs: loaded from
//! disk, refreshed in the background and told what the open tabs see.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::{Index, store, walk};
use crate::lock::Locked;
use crate::places;

/// From the start of Spine to the first refresh.
const FIRST: Duration = Duration::from_secs(5);
/// From one refresh to the next.
const EVERY: Duration = Duration::from_secs(600);
/// How often a first walk hands out what it has.
const PARTIAL: Duration = Duration::from_secs(2);
/// From one batch of watch changes to the next, at least.
const GAP: Duration = Duration::from_millis(500);

/// Reads the mount table.
type Table<'a> = &'a dyn Fn() -> io::Result<Vec<u8>>;

/// A folder and the names that changed in it, `None` for any of them.
type Seen = (PathBuf, Option<HashSet<OsString>>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Home, then the mounted local drives.
fn roots(table: &[u8], home: &Path) -> Vec<PathBuf> {
    let remote: HashSet<PathBuf> = places::mounts(table)
        .into_iter()
        .filter_map(|(point, remote)| remote.then_some(point))
        .collect();
    let drives = places::drives(table, |_| None)
        .into_iter()
        .map(|drive| drive.path)
        .filter(|path| path != home && !remote.contains(path));
    std::iter::once(home.to_path_buf()).chain(drives).collect()
}

/// The roots that a live walk goes through, and the mount points it does not
/// enter.
pub fn live(
    table: Table,
    home: &Path,
    drives: Option<&HashSet<PathBuf>>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // Without the table a network mount could not be told from a folder.
    let Ok(table) = table() else {
        return (Vec::new(), Vec::new());
    };
    // Mount points are compared by name, so home goes by its real one.
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut roots = roots(&table, &home);
    if let Some(drives) = drives {
        roots.retain(|root| *root == home || drives.contains(root));
    }
    (roots, mount_points(&table))
}

/// What has changed, by folder: a folder comes before those in it.
type Batch = BTreeMap<PathBuf, Option<HashSet<OsString>>>;

fn join(batch: &mut Batch, (folder, names): Seen) {
    let all = batch.entry(folder).or_insert_with(|| Some(HashSet::new()));
    match (all.as_mut(), names) {
        (Some(all), Some(names)) => all.extend(names),
        _ => *all = None,
    }
}

/// Hands `apply` what comes from `seen`, joined into one batch every `gap` at
/// most: the first change at once, what follows it together. Ends when the
/// senders are gone.
fn batches(seen: Receiver<Seen>, gap: Duration, mut apply: impl FnMut(Batch)) {
    let mut next = Instant::now();
    while let Ok(first) = seen.recv() {
        let mut batch = Batch::new();
        join(&mut batch, first);
        while let Some(left) = next.checked_duration_since(Instant::now()) {
            match seen.recv_timeout(left) {
                Ok(more) => join(&mut batch, more),
                Err(_) => break,
            }
        }
        // What is here already, but no chasing of a sender that goes on.
        let waiting: Vec<Seen> = seen.try_iter().take(10_000).collect();
        for more in waiting {
            join(&mut batch, more);
        }
        next = Instant::now() + gap;
        apply(batch);
    }
}

/// Loads the indexes of `file` and replaces each by a refresh that reads every
/// folder again, as [`Library`] would at worst. Gives their entries and bytes.
/// The file is only read.
pub fn refresh_all(file: &Path, home: &Path, table: Table) -> io::Result<(usize, usize)> {
    let home = fs::canonicalize(home)?;
    let loaded = store::load(file, &home)
        .ok_or_else(|| io::Error::other(format!("{}: no index to load", file.display())))?;
    let table = table()?;
    let (mounted, mounts) = (roots(&table, &home), mount_points(&table));
    let mut indexes: Vec<Arc<Index>> = loaded.into_iter().map(Arc::new).collect();
    for index in &mut indexes {
        if !mounted.iter().any(|root| root == index.root()) {
            continue;
        }
        let old = Arc::make_mut(index);
        old.spoil_stamps();
        // The folder table, as an index that has heard of a change has it.
        let _ = old.children(None).next();
        if let Some(new) = walk::refresh(old, &mounts)? {
            let _ = new.children(None).next();
            *index = Arc::new(new);
        }
    }
    let entries = indexes.iter().map(|index| index.len()).sum();
    let bytes = indexes.iter().map(|index| index.bytes()).sum();
    Ok((entries, bytes))
}

fn mount_points(table: &[u8]) -> Vec<PathBuf> {
    let mounts = places::mounts(table).into_iter();
    mounts.map(|(point, _)| point).collect()
}

/// What one name of a folder is on disk now.
struct Change {
    name: OsString,
    /// Whether it is a folder, and its inode; `None` if it is gone.
    now: Option<(bool, u64)>,
    /// What is in it, if it is a folder that is new to the index.
    below: Option<Index>,
}

impl Change {
    /// Whether the entry `id` still stands for this.
    fn matches(&self, index: &Index, id: u32) -> bool {
        self.now.is_some_and(|(is_dir, ino)| {
            is_dir == index.is_dir(id) && index.stamp(Some(id)).is_none_or(|stamp| stamp.ino == ino)
        })
    }
}

/// What is in the folder `at`, by name. One pass over the index, so it is made
/// once for all the names that changed.
fn kids(index: &Index, at: Option<u32>) -> HashMap<OsString, u32> {
    let kids = index.children(at);
    kids.map(|id| (index.name(id).to_os_string(), id)).collect()
}

pub struct Library {
    dir: PathBuf,
    home: PathBuf,
    /// The home index first. An index is shared with whoever searches it, and
    /// copied if it has to change meanwhile.
    indexes: Mutex<Vec<Arc<Index>>>,
    /// The mounted drives.
    drives: Mutex<HashSet<PathBuf>>,
    /// While this process is the one that refreshes.
    owner: Mutex<Option<Locked>>,
    /// The file as last read: its inode and time.
    read: Mutex<Option<(u64, i64, i64)>>,
    /// What has been applied while a walk runs, to apply to its result too.
    meanwhile: Mutex<Option<Vec<Seen>>>,
    /// As much of a root as its first walk has found.
    partial: Mutex<Option<Arc<Index>>>,
}

impl Library {
    /// `dir` is the cache folder of Spine.
    pub fn new(dir: PathBuf, home: &Path) -> Library {
        Library {
            dir,
            home: fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf()),
            indexes: Mutex::default(),
            drives: Mutex::default(),
            owner: Mutex::default(),
            read: Mutex::default(),
            meanwhile: Mutex::default(),
            partial: Mutex::default(),
        }
    }

    /// How many entries are in so far, while home is not indexed yet.
    pub fn indexing(&self) -> Option<usize> {
        let partial = lock(&self.partial).clone();
        if lock(&self.indexes)
            .iter()
            .any(|index| index.root() == self.home)
        {
            return None;
        }
        Some(partial.map_or(0, |index| index.len()))
    }

    /// [`live`], through the drives that are shown.
    pub fn live(&self, table: Table) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let drives = lock(&self.drives).clone();
        live(table, &self.home, Some(&drives))
    }

    /// Takes a file that has been found to be gone out of the index.
    pub fn forget(&self, path: &Path, table: Table) {
        if let Some((folder, name)) = path.parent().zip(path.file_name()) {
            let names = HashSet::from([name.to_os_string()]);
            self.apply(folder, Some(&names), table);
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("index")
    }

    /// Takes the indexes of the file, if it is good and new to us.
    pub fn load(&self) {
        let Ok(file) = fs::metadata(self.file()) else {
            return;
        };
        let version = (file.ino(), file.mtime(), file.mtime_nsec());
        if lock(&self.read).replace(version) == Some(version) {
            return;
        }
        if let Some(indexes) = store::load(&self.file(), &self.home) {
            *lock(&self.indexes) = indexes.into_iter().map(Arc::new).collect();
        }
    }

    /// The indexes to search: home and the drives that are mounted.
    pub fn shown(&self) -> Vec<Arc<Index>> {
        // A copy: `set_drives` must not wait for whoever holds the indexes.
        let drives = lock(&self.drives).clone();
        let shown =
            |index: &&Arc<Index>| index.root() == self.home || drives.contains(index.root());
        let partial = lock(&self.partial).clone();
        let indexes = lock(&self.indexes);
        let partial = partial
            .iter()
            .filter(|part| indexes.iter().all(|index| index.root() != part.root()));
        indexes
            .iter()
            .chain(partial)
            .filter(shown)
            .cloned()
            .collect()
    }

    /// The mounted drives; an index of any other is kept but not shown.
    pub fn set_drives(&self, drives: HashSet<PathBuf>) {
        *lock(&self.drives) = drives;
    }

    /// Whether a mounted local drive is still to be walked.
    fn missing(&self, table: Table) -> bool {
        let Ok(table) = table() else {
            return false;
        };
        let indexes = lock(&self.indexes);
        roots(&table, &self.home)
            .iter()
            .any(|root| indexes.iter().all(|index| index.root() != root))
    }

    /// Refreshes and saves, or, if another process does that, loads its file.
    pub fn tick(&self, table: Table) {
        let mut owner = lock(&self.owner);
        if owner.is_none() {
            *owner = store::lock(&self.dir);
            // The one before may have written since we last looked.
            self.load();
        }
        if owner.is_some() {
            self.refresh(table);
        }
    }

    fn save(&self) {
        let indexes = lock(&self.indexes).clone();
        if let Err(error) = store::save(&self.file(), &indexes) {
            log::error!("index not saved: {error}");
        }
    }

    /// Walks every mounted root, only the changed folders of one walked
    /// before.
    fn refresh(&self, table: Table) {
        // Without the table a network mount could not be told from a folder.
        let Ok(mounted) = table() else {
            return;
        };
        for root in roots(&mounted, &self.home) {
            let old = lock(&self.indexes)
                .iter()
                .find(|index| index.root() == root)
                .cloned();
            *lock(&self.meanwhile) = Some(Vec::new());
            let mounts = mount_points(&mounted);
            let new = match &old {
                Some(old) => walk::refresh(old, &mounts),
                // The first walk of a root is searched while it runs.
                None => walk::walk_watched(&root, &mounts, PARTIAL, &|part| {
                    *lock(&self.partial) = Some(Arc::new(part));
                })
                .map(Some),
            };
            // A drive that went during the walk has left an empty folder.
            let stayed = root == self.home
                || table().is_ok_and(|now| roots(&now, &self.home).contains(&root));
            let changed = match new {
                Ok(Some(new)) if stayed => {
                    let mut indexes = lock(&self.indexes);
                    let new = Arc::new(new);
                    match indexes.iter_mut().find(|index| index.root() == new.root()) {
                        Some(index) => *index = new,
                        // Home is kept first.
                        None if root == self.home => indexes.insert(0, new),
                        None => indexes.push(new),
                    }
                    true
                }
                Ok(_) => false,
                Err(error) => {
                    log::error!("{}: not indexed: {error}", root.display());
                    false
                }
            };
            // After the whole index is in, so that there is always one.
            lock(&self.partial).take();
            let meanwhile = lock(&self.meanwhile).take().unwrap_or_default();
            if changed {
                for (folder, names) in meanwhile {
                    self.apply(&folder, names.as_ref(), table);
                }
                // A file without home first would not be taken.
                if lock(&self.indexes)
                    .first()
                    .is_some_and(|index| index.root() == self.home)
                {
                    self.save();
                }
            }
        }
        if !self.file().exists() && !lock(&self.indexes).is_empty() {
            self.save();
        }
    }

    /// Puts what has happened to `names` in `folder`, or to all of them, into
    /// the index at once.
    pub fn apply(&self, folder: &Path, names: Option<&HashSet<OsString>>, table: Table) {
        if let Some(meanwhile) = lock(&self.meanwhile).as_mut() {
            meanwhile.push((folder.to_path_buf(), names.cloned()));
        }
        // A folder that has gone is a change of the one it was in.
        if !folder.is_dir() {
            if let Some((parent, name)) = folder.parent().zip(folder.file_name()) {
                let names = HashSet::from([name.to_os_string()]);
                self.apply(parent, Some(&names), table);
            }
            return;
        }
        let Ok(folder) = fs::canonicalize(folder) else {
            return;
        };
        let Some(index) = self
            .shown()
            .into_iter()
            .filter(|index| folder.starts_with(index.root()))
            .max_by_key(|index| index.root().as_os_str().len())
        else {
            return;
        };
        let Ok(below) = folder.strip_prefix(index.root()) else {
            return;
        };
        // Not there if it is in a skipped folder, or not walked yet.
        let Some(at) = index.folder(below) else {
            return;
        };
        if at.is_some_and(|at| index.is_skipped(at)) {
            return;
        }
        let Ok(mounts) = table().map(|table| mount_points(&table)) else {
            return;
        };
        let old = kids(&index, at);
        let names = match names {
            Some(names) => names.clone(),
            None => {
                let Ok(listing) = fs::read_dir(&folder) else {
                    return;
                };
                let new = listing
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name());
                old.keys().cloned().chain(new).collect()
            }
        };
        let mut changes = Vec::new();
        for name in names {
            let path = folder.join(&name);
            let now = fs::symlink_metadata(&path)
                .ok()
                .map(|entry| (entry.is_dir(), entry.ino()));
            let mut change = Change {
                name,
                now,
                below: None,
            };
            let id = old.get(&change.name).copied();
            let same = match id {
                Some(id) => change.matches(&index, id),
                None => now.is_none(),
            };
            if same {
                continue;
            }
            if now.is_some_and(|(is_dir, _)| is_dir) && !walk::left_out(&path, &mounts) {
                change.below = walk::walk(&path, &mounts).ok();
            }
            changes.push(change);
        }
        if changes.is_empty() {
            return;
        }
        let root = index.root().to_path_buf();
        let below = below.to_path_buf();
        // Ours is let go, so that the index is not copied for our sake.
        drop(index);
        let mut indexes = lock(&self.indexes);
        let Some(index) = indexes.iter_mut().find(|index| index.root() == root) else {
            return;
        };
        let index = Arc::make_mut(index);
        let Some(at) = index.folder(&below) else {
            return;
        };
        // Looked up again: a refresh may have put another index here.
        let old = kids(index, at);
        for change in changes {
            if let Some(&id) = old.get(&change.name) {
                if change.matches(index, id) {
                    continue;
                }
                index.kill(id);
            }
            let Some((is_dir, _)) = change.now else {
                continue;
            };
            let id = index.push(at, change.name.as_bytes(), is_dir);
            match &change.below {
                Some(below) => index.graft(id, below),
                None if is_dir && walk::left_out(&folder.join(&change.name), &mounts) => {
                    index.skip(id);
                }
                None => {}
            }
        }
    }
}

/// The library at work in threads of its own, for as long as this is held.
pub struct Service {
    library: Arc<Library>,
    /// Wakes the refreshing thread, which ends when this is dropped.
    wake: Sender<()>,
}

pub fn mount_table() -> io::Result<Vec<u8>> {
    fs::read("/proc/self/mountinfo")
}

impl Service {
    /// Loads the index and keeps it fresh.
    pub fn start(dir: PathBuf, home: PathBuf) -> io::Result<Service> {
        let library = Arc::new(Library::new(dir, &home));
        let (wake, woken) = mpsc::channel();
        let kept = library.clone();
        thread::Builder::new().spawn(move || {
            kept.load();
            walk::lower_priority();
            let mut due = Instant::now() + FIRST;
            let mut ticked = false;
            loop {
                match woken.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    // A new drive does not wait for the next round.
                    Ok(()) if ticked && kept.missing(&mount_table) => {}
                    Ok(()) => continue,
                    Err(RecvTimeoutError::Timeout) => due = Instant::now() + EVERY,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                kept.tick(&mount_table);
                ticked = true;
            }
        })?;
        Ok(Service { library, wake })
    }

    /// The indexes themselves, for work off the UI thread.
    pub fn library(&self) -> Arc<Library> {
        self.library.clone()
    }

    /// The mounted drives; does not block.
    pub fn set_drives(&self, drives: HashSet<PathBuf>) {
        self.library.set_drives(drives);
        let _ = self.wake.send(());
    }

    /// Takes what the folder watches see. Does not block: the changes are
    /// applied in another thread.
    pub fn listener(&self) -> io::Result<impl Fn(PathBuf, Option<HashSet<OsString>>) + use<>> {
        let (send, seen) = mpsc::channel::<Seen>();
        let library = self.library.clone();
        thread::Builder::new().spawn(move || {
            batches(seen, GAP, |batch| {
                for (folder, names) in batch {
                    library.apply(&folder, names.as_ref(), &mount_table);
                }
            });
        })?;
        Ok(move |folder, names| {
            let _ = send.send((folder, names));
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `home` and `disk` side by side, and a cache folder.
    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("spine-library-{label}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            fs::create_dir(dir.join("home")).unwrap();
            fs::create_dir(dir.join("disk")).unwrap();
            Temp(fs::canonicalize(dir).unwrap())
        }

        fn file(&self, path: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }

        fn library(&self, home: &str) -> Library {
            Library::new(self.0.join("cache"), &self.0.join(home))
        }

        /// A table with `disk` mounted, or nothing.
        fn table(&self, mounted: bool) -> impl Fn() -> io::Result<Vec<u8>> {
            let mut table = Vec::new();
            if mounted {
                table.extend_from_slice(b"40 30 8:17 / ");
                table.extend_from_slice(self.0.join("disk").as_os_str().as_bytes());
                table.extend_from_slice(b" rw - ext4 /dev/sdb1 rw\n");
            }
            move || Ok(table.clone())
        }

        /// Every path that is shown, from the temp folder.
        fn shown(&self, library: &Library) -> Vec<String> {
            let mut paths = Vec::new();
            for index in library.shown() {
                for id in (0..index.len() as u32).filter(|&id| !index.is_dead(id)) {
                    let path = index.path(id);
                    let path = path.strip_prefix(&self.0).unwrap();
                    paths.push(path.to_string_lossy().into_owned());
                }
            }
            paths.sort();
            paths
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn disk(temp: &Temp) -> HashSet<PathBuf> {
        [temp.0.join("disk")].into()
    }

    #[test]
    fn an_unmounted_drive_is_hidden_and_keeps_its_index() {
        let temp = Temp::new("drive");
        temp.file("home/a");
        temp.file("disk/b");
        let library = temp.library("home");
        library.set_drives(disk(&temp));
        library.tick(&temp.table(true));
        assert_eq!(temp.shown(&library), ["disk/b", "home/a"]);

        library.set_drives(HashSet::new());
        assert_eq!(temp.shown(&library), ["home/a"]);
        // As an unmounted drive's folder is: empty.
        fs::remove_file(temp.0.join("disk/b")).unwrap();
        library.tick(&temp.table(false));
        drop(library);

        let again = temp.library("home");
        again.load();
        assert_eq!(temp.shown(&again), ["home/a"]);
        again.set_drives(disk(&temp));
        assert_eq!(temp.shown(&again), ["disk/b", "home/a"]);
    }

    #[test]
    fn a_result_found_gone_leaves_the_index() {
        let temp = Temp::new("forget");
        temp.file("home/a");
        temp.file("home/b");
        let library = temp.library("home");
        assert_eq!(library.indexing(), Some(0));
        library.tick(&temp.table(false));
        assert_eq!(library.indexing(), None);
        fs::remove_file(temp.0.join("home/a")).unwrap();
        library.forget(&temp.0.join("home/a"), &temp.table(false));
        assert_eq!(temp.shown(&library), ["home/b"]);
    }

    #[test]
    fn a_second_process_reads_but_does_not_refresh() {
        let temp = Temp::new("second");
        temp.file("home/a");
        let first = temp.library("home");
        first.tick(&temp.table(false));
        temp.file("home/b");
        let second = temp.library("home");
        second.load();
        second.tick(&temp.table(false));
        assert_eq!(temp.shown(&second), ["home/a"]);
        first.tick(&temp.table(false));
        second.tick(&temp.table(false));
        assert_eq!(temp.shown(&second), ["home/a", "home/b"]);
        // The first one leaves and the second takes over.
        drop(first);
        temp.file("home/c");
        second.tick(&temp.table(false));
        assert_eq!(temp.shown(&second), ["home/a", "home/b", "home/c"]);
    }

    #[test]
    fn another_home_or_a_damaged_file_is_built_again() {
        let temp = Temp::new("rebuild");
        temp.file("home/a");
        temp.file("other/z");
        temp.library("home").tick(&temp.table(false));
        let other = temp.library("other");
        other.tick(&temp.table(false));
        assert_eq!(temp.shown(&other), ["other/z"]);
        drop(other);
        fs::write(temp.0.join("cache/index"), "nonsense").unwrap();
        let again = temp.library("other");
        again.tick(&temp.table(false));
        assert_eq!(temp.shown(&again), ["other/z"]);
    }

    #[test]
    fn a_thousand_new_files_make_a_few_batches() {
        let gap = Duration::from_millis(200);
        let (send, seen) = mpsc::channel::<Seen>();
        let start = Instant::now();
        let sender = thread::spawn(move || {
            for at in 0..1000 {
                let names = HashSet::from([OsString::from(format!("{at}"))]);
                send.send(("/h".into(), Some(names))).unwrap();
                thread::sleep(Duration::from_micros(500));
            }
        });
        let (mut applied, mut names) = (0, HashSet::new());
        batches(seen, gap, |batch| {
            applied += 1;
            names.extend(batch.into_values().flatten().flatten());
        });
        sender.join().unwrap();
        // One at once, one a gap, and what is left at the end.
        let most = start.elapsed().as_millis() / gap.as_millis() + 2;
        assert!(applied as u128 <= most, "{applied} batches, {most} at most");
        assert_eq!(names.len(), 1000);
    }

    #[test]
    fn a_batch_joins_the_changes_of_a_folder() {
        let (send, seen) = mpsc::channel::<Seen>();
        let names = |name: &str| Some(HashSet::from([OsString::from(name)]));
        for (folder, names) in [
            ("/h/in", names("a")),
            ("/h", names("b")),
            ("/h/in", names("c")),
            ("/h", None),
            ("/h", names("d")),
        ] {
            send.send((folder.into(), names)).unwrap();
        }
        drop(send);
        let mut applied = Vec::new();
        batches(seen, Duration::from_millis(1), |batch| applied.push(batch));
        let both = HashSet::from(["a".into(), "c".into()]);
        let expected = Batch::from([("/h".into(), None), ("/h/in".into(), Some(both))]);
        assert_eq!(applied, [expected]);
    }

    #[test]
    fn the_live_walk_enters_no_network_or_fuse_mount() {
        let temp = Temp::new("live");
        for file in [
            "home/here/match",
            "home/nas/match",
            "home/cloud/match",
            "disk/match",
        ] {
            temp.file(file);
        }
        let mut table = temp.table(true)().unwrap();
        for (folder, kind) in [("home/nas", "cifs"), ("home/cloud", "fuse.rclone")] {
            table.extend_from_slice(b"41 30 0:50 / ");
            table.extend_from_slice(temp.0.join(folder).as_os_str().as_bytes());
            table.extend_from_slice(format!(" rw - {kind} server rw\n").as_bytes());
        }
        let table = move || Ok(table.clone());
        // Home by another name, as a symlink to it would give.
        std::os::unix::fs::symlink(temp.0.join("home"), temp.0.join("link")).unwrap();
        let found = |(roots, mounts): (Vec<PathBuf>, Vec<PathBuf>)| {
            let walk = crate::search::Live::new(roots, mounts, "match");
            let mut paths: Vec<String> = walk
                .flatten()
                .map(|(path, _)| path.strip_prefix(&temp.0).unwrap().to_string_lossy().into())
                .collect();
            paths.sort();
            paths
        };
        let expected = ["disk/match", "home/here/match"];
        // Without an index, as with `--sample` or `--rows`.
        assert_eq!(found(live(&table, &temp.0.join("link"), None)), expected);
        let library = temp.library("home");
        library.set_drives(disk(&temp));
        assert_eq!(found(library.live(&table)), expected);
        // Without the table nothing is walked.
        let none = || Err(io::Error::other("no table"));
        assert_eq!(found(live(&none, &temp.0.join("home"), None)), [""; 0]);
    }

    #[test]
    fn a_refresh_of_everything_is_counted() {
        let temp = Temp::new("stats");
        temp.file("home/in/a");
        temp.file("home/b");
        temp.library("home").tick(&temp.table(false));
        let file = temp.0.join("cache/index");
        let before = fs::read(&file).unwrap();
        temp.file("home/c");
        let (entries, bytes) =
            refresh_all(&file, &temp.0.join("home"), &temp.table(false)).unwrap();
        assert_eq!(entries, 4);
        assert!(bytes > 0);
        // The file is only read.
        assert_eq!(fs::read(&file).unwrap(), before);
        assert!(refresh_all(&temp.0.join("none"), &temp.0, &temp.table(false)).is_err());
    }

    #[test]
    fn changes_in_an_open_folder_are_there_at_once() {
        let temp = Temp::new("apply");
        temp.file("home/in/gone");
        temp.file("home/in/old/deep/x");
        temp.file("home/in/turns");
        temp.file("home/stays");
        let library = temp.library("home");
        let table = temp.table(false);
        library.tick(&table);
        let before = library.shown()[0].clone();

        temp.file("home/in/new");
        temp.file("home/in/tree/leaf");
        temp.file("home/in/node_modules/no");
        temp.file("home/in/env/pyvenv.cfg");
        fs::remove_file(temp.0.join("home/in/gone")).unwrap();
        fs::remove_file(temp.0.join("home/in/turns")).unwrap();
        temp.file("home/in/turns/inner");
        fs::rename(temp.0.join("home/in/old"), temp.0.join("home/in/renamed")).unwrap();
        let names = [
            "new",
            "tree",
            "node_modules",
            "env",
            "gone",
            "turns",
            "old",
            "renamed",
        ];
        let names: HashSet<OsString> = names.iter().map(OsString::from).collect();
        let folder = temp.0.join("home/in");
        library.apply(&folder, Some(&names), &table);
        let expected = [
            "home/in",
            "home/in/env",
            "home/in/new",
            "home/in/node_modules",
            "home/in/renamed",
            "home/in/renamed/deep",
            "home/in/renamed/deep/x",
            "home/in/tree",
            "home/in/tree/leaf",
            "home/in/turns",
            "home/in/turns/inner",
            "home/stays",
        ];
        assert_eq!(temp.shown(&library), expected);
        // Who had the index keeps it as it was.
        assert_eq!(before.len(), 7);
        // The same again changes nothing.
        let now = library.shown()[0].clone();
        library.apply(&folder, Some(&names), &table);
        assert!(Arc::ptr_eq(&now, &library.shown()[0]));

        // Read again as a whole, and then the folder itself goes.
        temp.file("home/in/late");
        fs::remove_file(temp.0.join("home/in/new")).unwrap();
        library.apply(&folder, None, &table);
        assert!(temp.shown(&library).contains(&"home/in/late".into()));
        assert!(!temp.shown(&library).contains(&"home/in/new".into()));
        fs::remove_dir_all(&folder).unwrap();
        library.apply(&folder, None, &table);
        assert_eq!(temp.shown(&library), ["home/stays"]);
    }
}
