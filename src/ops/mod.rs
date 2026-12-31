//! Every call that changes a user's file lives in this folder.

#[cfg(test)]
mod cut_off_tests;
pub mod fs;
pub mod journal;
#[cfg(test)]
mod merge_tests;
pub mod pack;
#[cfg(test)]
mod pack_tests;
pub mod plan;
#[cfg(test)]
mod props_tests;
pub mod purge;
#[cfg(test)]
mod purge_tests;
pub mod rename_many;
#[cfg(test)]
mod rename_many_tests;
pub mod run;
#[cfg(test)]
mod tests;
#[cfg(debug_assertions)]
pub mod torture;
pub mod trash;
#[cfg(test)]
mod trash_tests;
pub mod undo;
#[cfg(test)]
mod undo_tests;
pub mod unpack;
#[cfg(test)]
mod unpack_tests;

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// What the thread doing a step shares with the one watching it.
#[derive(Debug, Default)]
pub struct Control {
    cancelled: AtomicBool,
    paused: Mutex<bool>,
    woken: Condvar,
    bytes_done: AtomicU64,
    bytes_total: AtomicU64,
    items_done: AtomicU64,
    items_total: AtomicU64,
}

/// Totals grow as the sources of a step are looked at.
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub bytes_done: u64,
    pub bytes_total: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub items_done: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub items_total: u64,
}

impl Control {
    pub fn pause(&self) {
        *self.paused.lock().unwrap() = true;
    }

    pub fn resume(&self) {
        *self.paused.lock().unwrap() = false;
        self.woken.notify_all();
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, SeqCst);
        self.woken.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.lock().unwrap()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(SeqCst)
    }

    pub fn progress(&self) -> Progress {
        Progress {
            bytes_done: self.bytes_done.load(SeqCst),
            bytes_total: self.bytes_total.load(SeqCst),
            items_done: self.items_done.load(SeqCst),
            items_total: self.items_total.load(SeqCst),
        }
    }

    /// Waits while paused; an error once cancelled.
    fn checkpoint(&self) -> Result<(), Error> {
        let mut paused = self.paused.lock().unwrap();
        loop {
            if self.cancelled.load(SeqCst) {
                return Err(Error::Cancelled);
            }
            if !*paused {
                return Ok(());
            }
            // Timed, because `cancel` does not take the lock.
            let wait = Duration::from_millis(100);
            paused = self.woken.wait_timeout(paused, wait).unwrap().0;
        }
    }

    fn expect(&self, items: u64, bytes: u64) {
        self.items_total.fetch_add(items, SeqCst);
        self.bytes_total.fetch_add(bytes, SeqCst);
    }

    fn add_bytes(&self, bytes: u64) {
        self.bytes_done.fetch_add(bytes, SeqCst);
    }

    fn add_item(&self) {
        self.items_done.fetch_add(1, SeqCst);
    }
}

/// Which file a path held, to notice later that it holds another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Identity {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub mtime: (i64, i64),
}

impl Identity {
    pub(crate) fn of(meta: &std::fs::Metadata) -> Identity {
        Identity {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
        }
    }

    fn at(path: &Path) -> Identity {
        std::fs::symlink_metadata(path)
            .map(|meta| Identity::of(&meta))
            .unwrap_or_default()
    }
}

/// One change on disk, in the order made.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    CreatedDir {
        path: PathBuf,
        id: Identity,
    },
    /// A file or link put in place; `from` is what it is a copy of.
    Created {
        from: Option<PathBuf>,
        path: PathBuf,
        id: Identity,
    },
    Moved {
        from: PathBuf,
        path: PathBuf,
        id: Identity,
    },
    /// The source of a move across filesystems, now only at `copy`.
    RemovedSource {
        path: PathBuf,
        copy: PathBuf,
        id: Identity,
    },
    /// An emptied source folder of such a move; `id` and `mode` are what it
    /// had before anything left it.
    RemovedDir {
        path: PathBuf,
        copy: PathBuf,
        id: Identity,
        mode: u32,
    },
    /// Now at `path` in a Trash folder, described by `info`.
    Trashed {
        from: PathBuf,
        path: PathBuf,
        info: PathBuf,
        id: Identity,
    },
    /// The permission bits of the file at `path`, set-id and sticky too.
    Mode {
        path: PathBuf,
        id: Identity,
        from: u32,
        to: u32,
    },
}

impl Change {
    /// Every path the change was made to or read from.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        let other = match self {
            Change::CreatedDir { .. } | Change::Mode { .. } => None,
            Change::Created { from, .. } => from.as_deref(),
            Change::Moved { from, .. } | Change::Trashed { from, .. } => Some(from.as_path()),
            Change::RemovedSource { copy, .. } | Change::RemovedDir { copy, .. } => {
                Some(copy.as_path())
            }
        };
        std::iter::once(self.path()).chain(other)
    }

    /// Where the change was made.
    pub fn path(&self) -> &Path {
        match self {
            Change::CreatedDir { path, .. }
            | Change::Created { path, .. }
            | Change::Moved { path, .. }
            | Change::RemovedSource { path, .. }
            | Change::RemovedDir { path, .. }
            | Change::Trashed { path, .. }
            | Change::Mode { path, .. } => path,
        }
    }
}

/// Something that did not go as asked, without ending the step.
#[derive(Debug)]
pub struct Problem {
    pub path: PathBuf,
    pub kind: ProblemKind,
}

#[derive(Debug, PartialEq)]
pub enum ProblemKind {
    /// A pipe, socket or device.
    Skipped,
    /// It changed while it was read, so no copy was put in place.
    SourceChanged,
    /// Owner, mode, times or an attribute the copy does not have.
    NotKept(String),
    /// A move copied it but did not remove the source.
    SourceKept(String),
    /// A temporary file of ours that could not be removed.
    Leftover,
    /// It was to make way, but cannot go to the Trash, so it stays.
    NoTrash(String),
    /// It made way, the new one did not arrive and it could not be put back:
    /// it is at `file` in a Trash folder.
    LeftInTrash { file: PathBuf, reason: String },
    /// Its permissions were not changed.
    ModeKept(String),
    /// Of the archive not all was unpacked: how much not, and why.
    LeftOut(String),
    /// It was to get another name in a batch, and why it did not.
    NotRenamed(String),
    /// A spare copy that was to go to the Trash, and why it did not.
    Stays(String),
}

/// Why a step ended early.
#[derive(Debug)]
pub enum Error {
    Cancelled,
    Exists(PathBuf),
    IntoItself(PathBuf),
    /// The filesystem can neither rename without replacing nor link.
    NoAtomicPlace(PathBuf),
    /// The file stays where it is.
    TrashUnavailable {
        path: PathBuf,
        reason: String,
    },
    /// Why nothing of an archive was unpacked.
    Unpack(String),
    /// Why no archive was made.
    Pack(String),
    /// Why nothing of a batch was renamed.
    Rename(String),
    /// Seen before anything was changed.
    NoSpace {
        needed: u64,
        free: u64,
    },
    Io {
        doing: &'static str,
        path: PathBuf,
        error: io::Error,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cancelled => write!(f, "cancelled"),
            Error::Exists(path) => write!(f, "{} already exists", path.display()),
            Error::IntoItself(path) => {
                write!(f, "{} cannot go into itself", path.display())
            }
            Error::NoAtomicPlace(path) => write!(
                f,
                "{}: this filesystem cannot add a file without risk of replacing one",
                path.display()
            ),
            Error::TrashUnavailable { path, reason } => {
                write!(f, "{} cannot go to the Trash: {reason}", path.display())
            }
            Error::Unpack(why) | Error::Pack(why) | Error::Rename(why) => f.write_str(why),
            Error::NoSpace { needed, free } => {
                write!(f, "{needed} bytes are needed and {free} are free")
            }
            Error::Io { doing, path, error } => {
                write!(f, "cannot {doing} {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for Error {}

/// What a call changed, also when it ended early.
#[derive(Debug, Default)]
pub struct Outcome {
    pub changes: Vec<Change>,
    pub problems: Vec<Problem>,
    pub error: Option<Error>,
    /// Where each change is recorded, if anywhere.
    journal: Option<Arc<journal::Journal>>,
}

impl Outcome {
    fn write_down(&self, done: bool, change: &Change) -> Result<(), Error> {
        self.write_all_down(done, std::slice::from_ref(change))
    }

    fn write_all_down(&self, done: bool, changes: &[Change]) -> Result<(), Error> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        journal.append(done, changes).map_err(|error| Error::Io {
            doing: "record the step in",
            path: journal.path().into(),
            error,
        })
    }

    /// Says in the journal what the step is and where it works.
    fn begin(&self, doing: &str, folder: &Path) {
        if let Some(journal) = &self.journal {
            journal.begin(doing, folder);
        }
    }

    /// Says in the journal which file is about to be copied.
    fn copying(&self, from: &Path, to: &Path) {
        if let Some(journal) = &self.journal {
            journal.copying(from, to);
        }
    }

    /// Says in the journal that `from` is about to wait at `temp` for the name
    /// `to`. Synced with the change that follows.
    fn hop(&self, temp: &Path, from: &Path, to: &Path) -> Result<(), Error> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        journal.hop(temp, from, to).map_err(|error| Error::Io {
            doing: "record the step in",
            path: journal.path().into(),
            error,
        })
    }

    /// Writes the closing line: the step has ended, however it went.
    fn close(&self) {
        if let Some(journal) = &self.journal {
            journal.end(match self.error {
                None => "done",
                Some(Error::Cancelled) => "cancelled",
                Some(_) => "failed",
            });
        }
    }

    /// To be called before each change, with what it is going to be. On an
    /// error the change must not be made.
    fn intend(&self, change: &Change) -> Result<(), Error> {
        self.write_down(false, change)
    }

    /// Tells of a change that was made.
    fn done(&mut self, change: Change) -> Result<(), Error> {
        let written = self.write_down(true, &change);
        self.changes.push(change);
        written
    }

    /// `done` without the sync: the line outlives the program at once, and a
    /// disk that stops once the journal is synced again. For a change that
    /// was intended.
    fn done_later(&mut self, change: Change) -> Result<(), Error> {
        let written = match &self.journal {
            Some(journal) => journal
                .append_unsynced(true, &change)
                .map_err(|error| Error::Io {
                    doing: "record the step in",
                    path: journal.path().into(),
                    error,
                }),
            None => Ok(()),
        };
        self.changes.push(change);
        written
    }

    /// `intend` for changes that one call makes together: synced once.
    fn intend_all(&self, changes: &[Change]) -> Result<(), Error> {
        self.write_all_down(false, changes)
    }

    fn done_all(&mut self, changes: Vec<Change>) -> Result<(), Error> {
        let written = self.write_all_down(true, &changes);
        self.changes.extend(changes);
        written
    }
}
