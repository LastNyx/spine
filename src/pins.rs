//! The folders pinned to the places column, kept in
//! `$XDG_STATE_HOME/spine/pins`. No GPUI types.
//!
//! Several windows share the file: each change is applied to what the file
//! holds at that moment, under a lock.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use rustix::fs::{FlockOperation, flock};

use crate::kept_tabs::{next_line, number};
use crate::lock::Locked;

/// The most folders that may be pinned.
pub const MOST: usize = 50;
/// The most that is read of the file, and so the most that is written.
const LONGEST: usize = 1 << 20;
/// What the file starts with, and the version it is in.
const HEAD: &str = "spine-pins\t1\t";

/// The pinned folders, in the user's order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pins {
    paths: Vec<PathBuf>,
}

/// One thing the user did to the pins.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Adds a folder at the end; nothing if it is pinned or there are `MOST`.
    Pin(PathBuf),
    Unpin(PathBuf),
    /// Moves a folder one place up or down; nothing at the ends.
    Move {
        path: PathBuf,
        up: bool,
    },
}

impl Pins {
    /// The folders, top to bottom.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Where `path` is in the user's order; `None` if it is not pinned.
    pub fn index_of(&self, path: &Path) -> Option<usize> {
        self.paths.iter().position(|pin| pin == path)
    }

    pub fn has(&self, path: &Path) -> bool {
        self.index_of(path).is_some()
    }

    /// Applies one change, as the file's changes are applied.
    pub fn apply(&mut self, change: &Change) {
        match change {
            Change::Pin(path) => self.pin(path.clone()),
            Change::Unpin(path) => self.paths.retain(|pin| pin != path),
            Change::Move { path, up } => {
                let Some(ix) = self.index_of(path) else {
                    return;
                };
                let to = if *up {
                    ix.checked_sub(1)
                } else {
                    Some(ix + 1).filter(|&to| to < self.paths.len())
                };
                if let Some(to) = to {
                    self.paths.swap(ix, to);
                }
            }
        }
    }

    fn pin(&mut self, path: PathBuf) {
        if !path.is_absolute() || self.has(&path) || self.paths.len() >= MOST {
            return;
        }
        self.paths.push(path);
    }
}

/// `$XDG_STATE_HOME/spine/pins` (`~/.local/state/spine/pins`).
pub fn file() -> Option<PathBuf> {
    Some(crate::log_file::folder()?.parent()?.join("pins"))
}

/// The file of the pins, for one window.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    /// The changes asked for and not yet written, in their order.
    asked: Mutex<Vec<Change>>,
    /// One write at a time, so that an older change cannot land after a newer.
    writing: Mutex<()>,
}

/// What a starting window has: the file, and what it holds. A measuring mode
/// has no file, and so reads and writes nothing.
pub fn take(path: Option<PathBuf>, measuring: bool) -> (Option<Store>, Pins) {
    let store = path.filter(|_| !measuring).map(Store::new);
    let pins = store.as_ref().map_or_else(Pins::default, Store::load);
    (store, pins)
}

impl Store {
    fn new(path: PathBuf) -> Store {
        Store {
            inner: Arc::new(Inner {
                path,
                asked: Mutex::new(Vec::new()),
                writing: Mutex::new(()),
            }),
        }
    }

    /// What the file holds; nothing, with a line in the log, if it cannot be
    /// read.
    fn load(&self) -> Pins {
        read(&self.inner.path).unwrap_or_else(|error| {
            self.failed(&error);
            Pins::default()
        })
    }

    /// Says in the log, once a run, that the file could not be read or written.
    pub fn failed(&self, error: &io::Error) {
        let why = error.to_string();
        if first_time(&self.inner.path, &why) {
            log::warn!("{}: {why}", self.inner.path.display());
        }
    }

    /// Notes a change for the next `sync`.
    pub fn ask(&self, change: Change) {
        let asked = &self.inner.asked;
        asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(change);
    }

    /// Writes the changes asked for, if there are any, and returns what the
    /// file holds now. Not for the UI thread.
    pub fn sync(&self) -> io::Result<Pins> {
        let _one = self
            .inner
            .writing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let changes = std::mem::take(
            &mut *self
                .inner
                .asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if changes.is_empty() {
            return read(&self.inner.path);
        }
        update(&self.inner.path, &changes)
    }
}

/// Reads the file at `path`. A missing, broken or unknown one is empty; the
/// last two are said in the log. An error means that it could not be read,
/// and then nothing may be written over it.
fn read(path: &Path) -> io::Result<Pins> {
    match fs::metadata(path) {
        // A pipe would be waited on for ever.
        Ok(found) if !found.is_file() => return Err(io::Error::other("not a file")),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Pins::default()),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(LONGEST as u64 + 1)
        .read_to_end(&mut bytes)?;
    let pins = if bytes.len() > LONGEST {
        Err("too long".into())
    } else {
        parse(&bytes)
    };
    Ok(pins.unwrap_or_else(|why| {
        if first_time(path, &why) {
            log::warn!("{}: {why}", path.display());
        }
        Pins::default()
    }))
}

/// Whether the log has not had this trouble with `path` yet. The file is read
/// when a window starts and comes to the front, and a broken one is said once
/// a run.
fn first_time(path: &Path, why: &str) -> bool {
    static SAID: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    let new = !said.iter().any(|(at, what)| at == path && what == why);
    if new {
        said.push((path.to_path_buf(), why.to_string()));
    }
    new
}

/// Reads the file again under the lock beside it, applies `changes` alone and
/// writes it: folder mode `0o700`, file mode `0o600`, through a new file
/// renamed into place.
fn update(path: &Path, changes: &[Change]) -> io::Result<Pins> {
    if let Some(folder) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    // Never renamed, so that every window locks the same file.
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    flock(&lock, FlockOperation::LockExclusive)?;
    let _lock = Locked::new(lock);
    let mut pins = read(path)?;
    for change in changes {
        pins.apply(change);
    }
    let new = path.with_extension(format!("new-{}", std::process::id()));
    let _ = fs::remove_file(&new);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(&encode(&pins))?;
    drop(file);
    fs::rename(&new, path)?;
    Ok(pins)
}

/// The bytes of the file: how many pins follow, then each as the length of
/// its path and the path's bytes, so that any name survives. The last pins
/// are left out of one that would be too long to read.
fn encode(pins: &Pins) -> Vec<u8> {
    let entries: Vec<Vec<u8>> = pins
        .paths
        .iter()
        .map(|path| {
            let bytes = path.as_os_str().as_bytes();
            let mut one = format!("{}\n", bytes.len()).into_bytes();
            one.extend_from_slice(bytes);
            one.push(b'\n');
            one
        })
        .collect();
    let length = |kept: usize| {
        HEAD.len()
            + kept.to_string().len()
            + 1
            + entries[..kept].iter().map(Vec::len).sum::<usize>()
    };
    let mut kept = entries.len();
    while kept > 0 && length(kept) > LONGEST {
        kept -= 1;
    }
    let mut out = format!("{HEAD}{kept}\n").into_bytes();
    for one in &entries[..kept] {
        out.extend_from_slice(one);
    }
    out
}

/// Reads the bytes of the file. An error says what is wrong with them.
fn parse(bytes: &[u8]) -> Result<Pins, String> {
    let mut at = 0;
    let count = next_line(bytes, &mut at)?
        .strip_prefix(HEAD.as_bytes())
        .ok_or("not the pins")?;
    let count = number(count)?;
    let mut pins = Pins::default();
    let all = 0..count;
    for _ in all {
        let len = number(next_line(bytes, &mut at)?)?;
        let end = at.checked_add(len).ok_or("a path cut short")?;
        let path = bytes.get(at..end).ok_or("a path cut short")?;
        if path.is_empty() || path.contains(&0) {
            return Err("not a path".into());
        }
        if bytes.get(end) != Some(&b'\n') {
            return Err("a path without its end".into());
        }
        at = end + 1;
        pins.pin(PathBuf::from(OsString::from_vec(path.to_vec())));
    }
    if at != bytes.len() {
        return Err("something after the pins".into());
    }
    Ok(pins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;
    use std::os::unix::fs::PermissionsExt;

    fn pin(pins: &mut Pins, path: &str) {
        pins.apply(&Change::Pin(path.into()));
    }

    fn move_pin(pins: &mut Pins, path: &str, up: bool) {
        pins.apply(&Change::Move {
            path: path.into(),
            up,
        });
    }

    fn paths(pins: &Pins) -> Vec<&str> {
        pins.paths()
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect()
    }

    /// Pins one folder and writes it.
    fn save(store: &Store, folder: &str) -> Pins {
        store.ask(Change::Pin(folder.into()));
        store.sync().unwrap()
    }

    #[test]
    fn pins_keep_the_users_order() {
        let mut pins = Pins::default();
        for path in ["/a", "/b", "/c"] {
            pin(&mut pins, path);
        }
        assert_eq!(paths(&pins), ["/a", "/b", "/c"]);
        move_pin(&mut pins, "/c", true);
        assert_eq!(paths(&pins), ["/a", "/c", "/b"]);
        move_pin(&mut pins, "/a", false);
        assert_eq!(paths(&pins), ["/c", "/a", "/b"]);
        pins.apply(&Change::Unpin("/a".into()));
        assert_eq!(paths(&pins), ["/c", "/b"]);
    }

    #[test]
    fn pins_the_same_folder_only_once() {
        let mut pins = Pins::default();
        pin(&mut pins, "/a");
        pin(&mut pins, "/a");
        assert_eq!(paths(&pins), ["/a"]);
        // Not a folder that is not a path.
        pin(&mut pins, "relative");
        assert_eq!(paths(&pins), ["/a"]);
        // A file that lists it twice keeps it once, at its first place.
        let bytes = b"spine-pins\t1\t3\n2\n/a\n2\n/b\n2\n/a\n";
        assert_eq!(paths(&parse(bytes).unwrap()), ["/a", "/b"]);
    }

    #[test]
    fn pins_move_at_the_ends_does_nothing() {
        let mut pins = Pins::default();
        for path in ["/a", "/b"] {
            pin(&mut pins, path);
        }
        move_pin(&mut pins, "/a", true);
        move_pin(&mut pins, "/b", false);
        move_pin(&mut pins, "/elsewhere", true);
        assert_eq!(paths(&pins), ["/a", "/b"]);
    }

    #[test]
    fn pins_fifty_and_no_more() {
        let mut pins = Pins::default();
        let all = 0..=MOST;
        for n in all {
            pin(&mut pins, &format!("/{n}"));
        }
        assert_eq!(pins.paths().len(), MOST);
        assert!(pins.has(Path::new("/0")));
        assert!(!pins.has(Path::new("/50")));
        assert_eq!(parse(&encode(&pins)).unwrap(), pins);
        // A file with one too many keeps the first fifty.
        let mut bytes = format!("spine-pins\t1\t{}\n", MOST + 1).into_bytes();
        let all = 0..=MOST;
        for n in all {
            let path = format!("/{n}");
            bytes.extend_from_slice(format!("{}\n{path}\n", path.len()).as_bytes());
        }
        let read = parse(&bytes).unwrap();
        assert_eq!(read.paths().len(), MOST);
        assert_eq!(read.paths().last().unwrap(), Path::new("/49"));
    }

    #[test]
    fn pins_a_file_is_never_written_longer_than_it_is_read() {
        let mut pins = Pins::default();
        let long = "x".repeat(30_000);
        let all = 0..MOST;
        for n in all {
            pin(&mut pins, &format!("/{n}/{long}"));
        }
        let bytes = encode(&pins);
        assert!(bytes.len() <= LONGEST);
        let read = parse(&bytes).unwrap();
        assert!(!read.paths().is_empty());
        assert_eq!(read.paths().first(), pins.paths().first());
    }

    #[test]
    fn pins_a_broken_file_counts_as_empty() {
        let temp = Temp::new("pins-broken");
        let path = temp.0.join("pins");
        for broken in [
            &b""[..],
            b"junk",
            b"spine-pins\t2\t0\n",
            b"spine-pins\t1\tone\n",
            b"spine-pins\t1\t1\n",
            b"spine-pins\t1\t1\n2\n/a",
            b"spine-pins\t1\t1\n9\n/a\n",
            b"spine-pins\t1\t1\n2\n/a\n\n",
            b"spine-pins\t1\t1\n2\n\0a\n",
            b"spine-pins\t1\t1\n18446744073709551615\n/a\n",
            b"spine-pins\t1\t1\n1\n/a\nmore",
        ] {
            fs::write(&path, broken).unwrap();
            assert_eq!(read(&path).unwrap(), Pins::default(), "{broken:?}");
        }
        fs::write(&path, vec![b'x'; LONGEST + 1]).unwrap();
        assert_eq!(read(&path).unwrap(), Pins::default());
        // The next change writes a good one.
        let store = Store::new(path.clone());
        save(&store, "/a");
        assert_eq!(read(&path).unwrap().paths(), [PathBuf::from("/a")]);
    }

    #[test]
    fn pins_a_broken_file_is_logged_once_a_run() {
        let temp = Temp::new("pins-once");
        let path = temp.0.join("pins");
        fs::write(&path, b"junk").unwrap();
        assert_eq!(read(&path).unwrap(), Pins::default());
        // Reading it has said so; no later read says it again.
        let why = parse(b"junk").unwrap_err();
        assert!(!first_time(&path, &why));
        // Another trouble, or another file, is another matter.
        assert!(first_time(&path, "another trouble"));
        assert!(first_time(&temp.0.join("other"), &why));
        assert!(!first_time(&temp.0.join("other"), &why));
    }

    #[test]
    fn pins_what_is_not_a_file_is_not_written_over() {
        let temp = Temp::new("pins-folder");
        let path = temp.0.join("pins");
        fs::create_dir(&path).unwrap();
        let (store, pins) = take(Some(path.clone()), false);
        assert_eq!(pins, Pins::default());
        let store = store.unwrap();
        store.ask(Change::Pin("/a".into()));
        assert!(store.sync().is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn pins_two_writers_keep_each_others_changes() {
        let temp = Temp::new("pins-two");
        let path = temp.0.join("spine/pins");
        let first = Store::new(path.clone());
        let second = Store::new(path.clone());
        save(&first, "/a");
        let seen = save(&second, "/b");
        assert!(seen.has(Path::new("/a")));
        // With nothing asked, the other window's change is only read.
        assert!(first.sync().unwrap().has(Path::new("/b")));
        std::thread::scope(|threads| {
            for (store, name) in [(&first, "one"), (&second, "two")] {
                threads.spawn(move || {
                    let all = 0..20;
                    for n in all {
                        save(store, &format!("/{name}/{n}"));
                    }
                });
            }
        });
        assert_eq!(read(&path).unwrap().paths().len(), 42);
    }

    #[test]
    fn pins_odd_names_survive() {
        let temp = Temp::new("pins-names");
        let path = temp.0.join("spine/pins");
        let folders = [
            temp.0.join(OsString::from_vec(b"not-\xff-utf8".to_vec())),
            temp.0.join("two\nlines\ta tab"),
        ];
        let store = Store::new(path.clone());
        for folder in &folders {
            store.ask(Change::Pin(folder.clone()));
            store.sync().unwrap();
        }
        let read = read(&path).unwrap();
        assert_eq!(read.paths(), folders);
    }

    #[test]
    fn pins_the_file_is_readable_by_this_user_alone() {
        let temp = Temp::new("pins-mode");
        let path = temp.0.join("spine/pins");
        save(&Store::new(path.clone()), "/a");
        let mode = |at: &Path| fs::metadata(at).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let mut names: Vec<OsString> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|found| found.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, [OsString::from("pins"), OsString::from("pins.lock")]);
    }

    #[test]
    fn pins_a_measuring_mode_has_no_file() {
        let temp = Temp::new("pins-bench");
        let path = temp.0.join("spine/pins");
        save(&Store::new(path.clone()), "/a");
        let (store, pins) = take(Some(path), true);
        assert!(store.is_none());
        assert_eq!(pins, Pins::default());
    }
}
