//! The view each folder is shown in and the size of the tiles, kept in
//! `$XDG_STATE_HOME/spine/views`. No GPUI types.
//!
//! A folder without a choice of its own takes that of the nearest folder above
//! it that has one. Several windows share the file: each change is applied to
//! what the file holds at that moment, under a lock.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use rustix::fs::{FlockOperation, flock};

use crate::grid::{MIDDLE, SIZES, Shape};
use crate::kept_tabs::{next_line, number};
use crate::lock::Locked;

/// The most choices that are kept.
const MOST: usize = 500;
/// The most that is read of the file, and so the most that is written.
const LONGEST: usize = 1 << 20;
/// What the file starts with, and the version it is in.
const HEAD: &str = "spine-views\t1\t";

/// The choices, and the size of the tiles.
#[derive(Clone, Debug, PartialEq)]
pub struct Views {
    /// The oldest first.
    choices: Vec<(PathBuf, Shape)>,
    size: usize,
}

impl Default for Views {
    fn default() -> Self {
        Views {
            choices: Vec::new(),
            size: MIDDLE,
        }
    }
}

/// One thing the user picked.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// The view of a folder and of everything below it.
    Shape(PathBuf, Shape),
    /// The size of the tiles, in every folder.
    Size(usize),
}

impl Views {
    /// What `folder` is shown as.
    pub fn shape_of(&self, folder: &Path) -> Shape {
        // By whole names: `/a/b` is not above `/a/bc`.
        let own = |at: &Path| self.choices.iter().rev().find(|choice| choice.0 == at);
        folder
            .ancestors()
            .find_map(own)
            .map_or(Shape::List, |choice| choice.1)
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn apply(&mut self, change: &Change) {
        match change {
            Change::Shape(folder, shape) => {
                let above = folder
                    .parent()
                    .map_or(Shape::List, |parent| self.shape_of(parent));
                self.choices.retain(|choice| choice.0 != *folder);
                // What it would get anyway is not stored.
                if *shape != above {
                    self.choices.push((folder.clone(), *shape));
                    self.drop_oldest();
                }
            }
            Change::Size(size) => self.size = (*size).min(SIZES.len() - 1),
        }
    }

    fn drop_oldest(&mut self) {
        let over = self.choices.len().saturating_sub(MOST);
        self.choices.drain(..over);
    }
}

/// `$XDG_STATE_HOME/spine/views` (`~/.local/state/spine/views`).
pub fn file() -> Option<PathBuf> {
    Some(crate::log_file::folder()?.parent()?.join("views"))
}

/// The file of the choices, for one window.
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
pub fn take(path: Option<PathBuf>, measuring: bool) -> (Option<Store>, Views) {
    let store = path.filter(|_| !measuring).map(Store::new);
    let views = store.as_ref().map_or_else(Views::default, Store::load);
    (store, views)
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
    fn load(&self) -> Views {
        read(&self.inner.path).unwrap_or_else(|error| {
            self.failed(&error);
            Views::default()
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
    pub fn sync(&self) -> io::Result<Views> {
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
fn read(path: &Path) -> io::Result<Views> {
    match fs::metadata(path) {
        // A pipe would be waited on for ever.
        Ok(found) if !found.is_file() => return Err(io::Error::other("not a file")),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Views::default()),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(LONGEST as u64 + 1)
        .read_to_end(&mut bytes)?;
    let views = if bytes.len() > LONGEST {
        Err("too long".into())
    } else {
        parse(&bytes)
    };
    Ok(views.unwrap_or_else(|why| {
        if first_time(path, &why) {
            log::warn!("{}: {why}", path.display());
        }
        Views::default()
    }))
}

/// Whether the log has not had this trouble with `path` yet. The file is read
/// on every folder entry, and a broken one is said once a run.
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
/// writes it: folder 0700, file 0600, through a new file renamed into place.
fn update(path: &Path, changes: &[Change]) -> io::Result<Views> {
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
    let mut views = read(path)?;
    for change in changes {
        views.apply(change);
    }
    let new = path.with_extension(format!("new-{}", std::process::id()));
    let _ = fs::remove_file(&new);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(&encode(&views))?;
    drop(file);
    fs::rename(&new, path)?;
    Ok(views)
}

/// The bytes of the file: the tile size, then each choice as its view, the
/// length of its folder and the folder's bytes, so that any name survives.
/// The oldest choices are left out of one that would be too long to read.
fn encode(views: &Views) -> Vec<u8> {
    let mut out = format!("{HEAD}{}\n", views.size).into_bytes();
    let choices: Vec<Vec<u8>> = views
        .choices
        .iter()
        .map(|(folder, shape)| {
            let bytes = folder.as_os_str().as_bytes();
            let word = match shape {
                Shape::List => "list",
                Shape::Grid => "grid",
            };
            let mut one = format!("{word}\t{}\n", bytes.len()).into_bytes();
            one.extend_from_slice(bytes);
            one.push(b'\n');
            one
        })
        .collect();
    let mut length = out.len() + choices.iter().map(Vec::len).sum::<usize>();
    let mut first = 0;
    while length > LONGEST {
        length -= choices[first].len();
        first += 1;
    }
    for one in &choices[first..] {
        out.extend_from_slice(one);
    }
    out
}

/// Reads the bytes of the file. An error says what is wrong with them.
fn parse(bytes: &[u8]) -> Result<Views, String> {
    let mut at = 0;
    let size = next_line(bytes, &mut at)?
        .strip_prefix(HEAD.as_bytes())
        .ok_or("not the views")?;
    let size = number(size)?;
    if size >= SIZES.len() {
        return Err("no such tile size".into());
    }
    let mut views = Views {
        choices: Vec::new(),
        size,
    };
    while at < bytes.len() {
        let line = next_line(bytes, &mut at)?;
        let (shape, len) = if let Some(len) = line.strip_prefix(b"list\t") {
            (Shape::List, len)
        } else if let Some(len) = line.strip_prefix(b"grid\t") {
            (Shape::Grid, len)
        } else {
            return Err("no such view".into());
        };
        let end = at.checked_add(number(len)?).ok_or("a path cut short")?;
        let folder = bytes.get(at..end).ok_or("a path cut short")?;
        if folder.is_empty() || folder.contains(&0) {
            return Err("not a path".into());
        }
        if bytes.get(end) != Some(&b'\n') {
            return Err("a path without its end".into());
        }
        at = end + 1;
        let folder = PathBuf::from(OsString::from_vec(folder.to_vec()));
        views.choices.push((folder, shape));
    }
    views.drop_oldest();
    Ok(views)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;
    use std::os::unix::fs::PermissionsExt;

    fn pick(views: &mut Views, folder: &str, shape: Shape) {
        views.apply(&Change::Shape(folder.into(), shape));
    }

    fn shape(views: &Views, folder: &str) -> Shape {
        views.shape_of(Path::new(folder))
    }

    /// Asks for one choice and writes it.
    fn save(store: &Store, folder: impl Into<PathBuf>, shape: Shape) -> Views {
        store.ask(Change::Shape(folder.into(), shape));
        store.sync().unwrap()
    }

    #[test]
    fn views_a_folder_takes_the_choice_of_the_nearest_folder_above() {
        let mut views = Views::default();
        assert_eq!(shape(&views, "/a/b/c"), Shape::List);
        pick(&mut views, "/a", Shape::Grid);
        assert_eq!(shape(&views, "/a"), Shape::Grid);
        assert_eq!(shape(&views, "/a/b/c"), Shape::Grid);
        assert_eq!(shape(&views, "/"), Shape::List);
        pick(&mut views, "/a/b", Shape::List);
        assert_eq!(shape(&views, "/a/b/c"), Shape::List);
        assert_eq!(shape(&views, "/a/x"), Shape::Grid);
    }

    #[test]
    fn views_a_choice_equal_to_the_one_from_above_is_removed() {
        let mut views = Views::default();
        pick(&mut views, "/a", Shape::List);
        assert!(views.choices.is_empty());
        pick(&mut views, "/a", Shape::Grid);
        pick(&mut views, "/a/b", Shape::List);
        pick(&mut views, "/a/b", Shape::Grid);
        assert_eq!(views.choices, [(PathBuf::from("/a"), Shape::Grid)]);
    }

    #[test]
    fn views_the_root_is_a_folder_like_any_other() {
        let mut views = Views::default();
        pick(&mut views, "/", Shape::Grid);
        assert_eq!(shape(&views, "/"), Shape::Grid);
        assert_eq!(shape(&views, "/srv/x"), Shape::Grid);
        pick(&mut views, "/", Shape::List);
        assert!(views.choices.is_empty());
    }

    #[test]
    fn views_a_name_that_only_starts_like_another_is_not_below_it() {
        let mut views = Views::default();
        pick(&mut views, "/a/b", Shape::Grid);
        assert_eq!(shape(&views, "/a/bc"), Shape::List);
        assert_eq!(shape(&views, "/a/b/c"), Shape::Grid);
    }

    #[test]
    fn views_names_that_are_not_utf8_or_hold_a_newline_survive() {
        let temp = Temp::new("views-names");
        let path = temp.0.join("spine/views");
        let folders = [
            temp.0.join(OsString::from_vec(b"not-\xff-utf8".to_vec())),
            temp.0.join("two\nlines\ta tab"),
        ];
        let store = Store::new(path.clone());
        for folder in &folders {
            save(&store, folder, Shape::Grid);
        }
        let read = read(&path).unwrap();
        for folder in &folders {
            assert_eq!(read.shape_of(folder), Shape::Grid);
        }
    }

    #[test]
    fn views_the_501st_choice_drops_the_oldest() {
        let mut views = Views::default();
        for n in 0..=MOST {
            pick(&mut views, &format!("/{n}"), Shape::Grid);
        }
        assert_eq!(views.choices.len(), MOST);
        assert_eq!(shape(&views, "/0"), Shape::List);
        assert_eq!(shape(&views, "/1"), Shape::Grid);
        assert_eq!(shape(&views, "/500"), Shape::Grid);
        assert_eq!(parse(&encode(&views)), Ok(views));
    }

    #[test]
    fn views_a_file_is_never_written_longer_than_it_is_read() {
        let mut views = Views::default();
        let long = "x".repeat(4000);
        for n in 0..MOST {
            pick(&mut views, &format!("/{n}/{long}"), Shape::Grid);
        }
        let bytes = encode(&views);
        assert!(bytes.len() <= LONGEST);
        let read = parse(&bytes).unwrap();
        assert!(!read.choices.is_empty());
        assert_eq!(read.choices.last(), views.choices.last());
    }

    #[test]
    fn views_a_broken_or_unknown_file_counts_as_empty() {
        let temp = Temp::new("views-broken");
        let path = temp.0.join("views");
        for broken in [
            &b""[..],
            b"junk",
            b"spine-views\t2\t1\n",
            b"spine-views\t1\t9\n",
            b"spine-views\t1\t1\nicons\t2\n/a\n",
            b"spine-views\t1\t1\ngrid\t9\n/a\n",
            b"spine-views\t1\t1\ngrid\t18446744073709551615\n/a\n",
        ] {
            fs::write(&path, broken).unwrap();
            assert_eq!(read(&path).unwrap(), Views::default(), "{broken:?}");
        }
        fs::write(&path, vec![b'x'; LONGEST + 1]).unwrap();
        assert_eq!(read(&path).unwrap(), Views::default());
        // The next change writes a good one.
        let store = Store::new(path.clone());
        save(&store, "/a", Shape::Grid);
        assert_eq!(read(&path).unwrap().shape_of(Path::new("/a")), Shape::Grid);
    }

    #[test]
    fn views_a_broken_file_is_logged_once_a_run() {
        let temp = Temp::new("views-once");
        let path = temp.0.join("views");
        fs::write(&path, b"junk").unwrap();
        assert_eq!(read(&path).unwrap(), Views::default());
        // Reading it has said so; no later read says it again.
        let why = parse(b"junk").unwrap_err();
        assert!(!first_time(&path, &why));
        // Another trouble, or another file, is another matter.
        assert!(first_time(&path, "another trouble"));
        assert!(first_time(&temp.0.join("other"), &why));
        assert!(!first_time(&temp.0.join("other"), &why));
    }

    #[test]
    fn views_what_is_not_a_file_is_not_written_over() {
        let temp = Temp::new("views-folder");
        let path = temp.0.join("views");
        fs::create_dir(&path).unwrap();
        let (store, views) = take(Some(path.clone()), false);
        assert_eq!(views, Views::default());
        let store = store.unwrap();
        store.ask(Change::Size(2));
        assert!(store.sync().is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn views_two_writers_keep_each_others_changes() {
        let temp = Temp::new("views-two");
        let path = temp.0.join("spine/views");
        let first = Store::new(path.clone());
        let second = Store::new(path.clone());
        save(&first, "/a", Shape::Grid);
        let seen = save(&second, "/b", Shape::Grid);
        assert_eq!(seen.shape_of(Path::new("/a")), Shape::Grid);
        // With nothing asked, the other window's change is only read.
        assert_eq!(first.sync().unwrap().shape_of(Path::new("/b")), Shape::Grid);
        std::thread::scope(|threads| {
            for (store, name) in [(&first, "one"), (&second, "two")] {
                threads.spawn(move || {
                    for n in 0..20 {
                        save(store, format!("/{name}/{n}"), Shape::Grid);
                    }
                });
            }
        });
        assert_eq!(read(&path).unwrap().choices.len(), 42);
    }

    #[test]
    fn views_the_tile_size_is_remembered() {
        let temp = Temp::new("views-size");
        let path = temp.0.join("spine/views");
        let store = Store::new(path.clone());
        store.ask(Change::Size(2));
        store.ask(Change::Size(0));
        store.sync().unwrap();
        assert_eq!(take(Some(path), false).1.size(), 0);
    }

    #[test]
    fn views_the_file_is_readable_by_this_user_alone() {
        let temp = Temp::new("views-mode");
        let path = temp.0.join("spine/views");
        save(&Store::new(path.clone()), "/a", Shape::Grid);
        let mode = |at: &Path| fs::metadata(at).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let mut names: Vec<OsString> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|found| found.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [OsString::from("views"), OsString::from("views.lock")]
        );
    }

    #[test]
    fn views_a_measuring_mode_has_no_file() {
        let temp = Temp::new("views-bench");
        let path = temp.0.join("spine/views");
        save(&Store::new(path.clone()), "/a", Shape::Grid);
        let (store, views) = take(Some(path), true);
        assert!(store.is_none());
        assert_eq!(views, Views::default());
    }
}
