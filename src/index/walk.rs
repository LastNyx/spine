//! Builds an [`Index`] by walking a root, without getting in the PC's way.

use std::collections::HashSet;
use std::ffi::{OsString, c_long};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use super::Index;
use crate::places;

const THREADS: usize = 2;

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
}

struct Shared {
    index: Index,
    queue: Vec<Job>,
    /// Folders being read, which may add to the queue.
    reading: usize,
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

/// Walks `root`, leaving out the contents of skipped folders. Nothing below
/// one of the `mounts` is read, and no link is followed.
pub fn walk(root: &Path, mounts: &[PathBuf]) -> io::Result<Index> {
    let root = fs::canonicalize(root)?;
    // Fails here if the root itself cannot be read.
    fs::read_dir(&root)?;
    let mounts: HashSet<&Path> = mounts.iter().map(PathBuf::as_path).collect();
    let shared = Mutex::new(Shared {
        index: Index::new(root.clone()),
        queue: vec![Job {
            id: None,
            path: root,
        }],
        reading: 0,
    });
    let more = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                lower_priority();
                work(&shared, &more, &mounts);
            });
        }
    });
    let mut index = shared.into_inner().expect("no walker panicked").index;
    index.shrink();
    Ok(index)
}

fn work(shared: &Mutex<Shared>, more: &Condvar, mounts: &HashSet<&Path>) {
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
        let listing = read(&job);
        state = shared.lock().expect("no walker panicked");
        match listing {
            Some(listing) => add(&mut state, &job, listing, mounts),
            None => {
                if let Some(id) = job.id {
                    state.index.skip(id);
                }
            }
        }
        state.reading -= 1;
        more.notify_all();
    }
}

/// The names in a folder and whether each is a folder itself, not through a
/// link. `None` if the folder cannot be read or its contents are not wanted.
fn read(job: &Job) -> Option<Vec<(OsString, bool)>> {
    let listing: Vec<_> = fs::read_dir(&job.path)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            (entry.file_name(), is_dir)
        })
        .collect();
    // The root is walked whatever it is.
    let unwanted = job.id.is_some() && {
        let has = |name: &str| listing.iter().any(|(entry, _)| entry == name);
        let has_dir = |name: &str| listing.iter().any(|(entry, dir)| *dir && entry == name);
        let name = job.path.file_name().unwrap_or_default();
        has("pyvenv.cfg")
            || (name == "target" && has("CACHEDIR.TAG"))
            // A trash folder that is not hidden, known by its two parts.
            || (name == "Trash" && has_dir("files") && has_dir("info"))
    };
    (!unwanted).then_some(listing)
}

fn add(state: &mut Shared, job: &Job, listing: Vec<(OsString, bool)>, mounts: &HashSet<&Path>) {
    for (name, is_dir) in listing {
        let id = state.index.push(job.id, name.as_bytes(), is_dir);
        if !is_dir {
            continue;
        }
        let path = job.path.join(&name);
        if name.as_bytes().starts_with(b".")
            || name == "node_modules"
            || name == "__pycache__"
            || mounts.contains(path.as_path())
        {
            state.index.skip(id);
        } else {
            state.queue.push(Job { id: Some(id), path });
        }
    }
}

/// Gives the calling thread the idle I/O class and nice 19.
fn lower_priority() {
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
