//! The record of one step: a line before each change and one after it, synced,
//! so that after a crash the last change is known even if it was cut short.
//!
//! A `before` line without its `after` means the change may or may not have
//! been made; the identity in it tells which.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::fs::{Op, gate};
use super::trash::encode;
use super::{Change, Identity};
use crate::places;

const EXTENSION: &str = "journal";

/// The journal file of one step.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    file: File,
}

/// One line of a journal.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// Whether the change is known to have been made.
    pub done: bool,
    pub change: Change,
}

impl Journal {
    /// `$XDG_STATE_HOME/spine/journal`.
    pub fn folder() -> io::Result<PathBuf> {
        let absolute = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let state = absolute("XDG_STATE_HOME")
            .or_else(|| Some(absolute("HOME")?.join(".local/state")))
            .ok_or_else(|| io::Error::other("no home folder"))?;
        Ok(state.join("spine/journal"))
    }

    /// A new, empty journal in `folder`, whose names sort by time.
    pub fn create(folder: &Path) -> io::Result<Journal> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        for number in 0u32.. {
            let path = folder.join(format!(
                "{:012}-{:09}-{}-{number}.{EXTENSION}",
                now.as_secs(),
                now.subsec_nanos(),
                std::process::id()
            ));
            let created = File::options()
                .append(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match created {
                Ok(file) => {
                    // The name must outlive a crash as much as the lines.
                    // And the folders made just now above it.
                    for folder in folder.ancestors().take(3) {
                        File::open(folder)?.sync_all()?;
                    }
                    return Ok(Journal { path, file });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        unreachable!("a free name is found or an error returned")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn append(&self, done: bool, change: &Change) -> io::Result<()> {
        let line = line(done, change);
        gate(Op::Write, &self.path)?;
        (&self.file).write_all(line.as_bytes())?;
        gate(Op::Sync, &self.path)?;
        self.file.sync_data()
    }
}

/// Tab-separated, with paths encoded so that they hold neither tab nor newline.
fn line(done: bool, change: &Change) -> String {
    let none = Path::new("");
    let mode = match change {
        Change::RemovedDir { mode, .. } => *mode,
        _ => 0,
    };
    let (kind, path, other, info, id) = match change {
        Change::CreatedDir { path, id } => ("mkdir", path, none, none, *id),
        Change::Created { from, path, id } => {
            ("created", path, from.as_deref().unwrap_or(none), none, *id)
        }
        Change::Moved { from, path, id } => ("moved", path, from.as_path(), none, *id),
        Change::RemovedSource { path, copy, id } => ("unlinked", path, copy.as_path(), none, *id),
        Change::RemovedDir { path, copy, id, .. } => ("rmdir", path, copy.as_path(), none, *id),
        Change::Trashed {
            from,
            path,
            info,
            id,
        } => ("trashed", path, from.as_path(), info.as_path(), *id),
    };
    format!(
        "{}\t{kind}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{mode:o}\n",
        if done { "after" } else { "before" },
        encode(path),
        encode(other),
        encode(info),
        id.device,
        id.inode,
        id.size,
        id.mtime.0,
        id.mtime.1,
    )
}

fn parse(line: &[u8]) -> Option<Record> {
    let fields: Vec<&[u8]> = line.split(|&b| b == b'\t').collect();
    let [
        when,
        kind,
        path,
        other,
        info,
        device,
        inode,
        size,
        secs,
        nanos,
        mode,
    ] = fields[..]
    else {
        return None;
    };
    let text = |field| std::str::from_utf8(field).ok();
    let path_of = |field: &[u8]| {
        let bytes = places::decode(field, b"%", 2, 16);
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    };
    let id = Identity {
        device: text(device)?.parse().ok()?,
        inode: text(inode)?.parse().ok()?,
        size: text(size)?.parse().ok()?,
        mtime: (text(secs)?.parse().ok()?, text(nanos)?.parse().ok()?),
    };
    let (path, other, info) = (path_of(path), path_of(other), path_of(info));
    let change = match kind {
        b"mkdir" => Change::CreatedDir { path, id },
        b"created" => Change::Created {
            from: Some(other).filter(|from| !from.as_os_str().as_bytes().is_empty()),
            path,
            id,
        },
        b"moved" => Change::Moved {
            from: other,
            path,
            id,
        },
        b"unlinked" => Change::RemovedSource {
            path,
            copy: other,
            id,
        },
        b"rmdir" => Change::RemovedDir {
            path,
            copy: other,
            id,
            mode: u32::from_str_radix(text(mode)?, 8).ok()?,
        },
        b"trashed" => Change::Trashed {
            from: other,
            path,
            info,
            id,
        },
        _ => return None,
    };
    let done = match when {
        b"before" => false,
        b"after" => true,
        _ => return None,
    };
    Some(Record { done, change })
}

/// A path of a cut-off change, and what is there now.
#[derive(Debug)]
pub struct Seen {
    pub path: PathBuf,
    /// `None` if nothing can be seen there.
    pub id: Option<Identity>,
}

/// A step whose last change may or may not have been made.
#[derive(Debug)]
pub struct Unfinished {
    pub journal: PathBuf,
    pub change: Change,
    /// Where the change was made first, then the other paths it names.
    pub on_disk: Vec<Seen>,
}

/// The steps in `folder` that were cut off, oldest first: those whose journal
/// ends with a `before` line. An earlier one without its `after` is of a change
/// that failed, after which the step went on. Changes nothing. To be called at
/// start, as a step still running looks the same.
pub fn unfinished(folder: &Path) -> io::Result<Vec<Unfinished>> {
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut journals = entries
        .map(|entry| Ok(entry?.path()))
        .collect::<io::Result<Vec<_>>>()?;
    journals.retain(|path| path.extension().is_some_and(|end| end == EXTENSION));
    journals.sort();
    let mut found = Vec::new();
    for journal in journals {
        let Some(Record {
            done: false,
            change,
        }) = read(&journal)?.pop()
        else {
            continue;
        };
        let on_disk = named(&change)
            .into_iter()
            .map(|path| Seen {
                path: path.into(),
                id: fs::symlink_metadata(path)
                    .ok()
                    .map(|meta| Identity::of(&meta)),
            })
            .collect();
        found.push(Unfinished {
            journal,
            change,
            on_disk,
        });
    }
    Ok(found)
}

/// The paths of a change, where it was made first.
fn named(change: &Change) -> Vec<&Path> {
    let path = change.path();
    match change {
        Change::CreatedDir { .. } | Change::Created { from: None, .. } => vec![path],
        Change::Created {
            from: Some(from), ..
        }
        | Change::Moved { from, .. } => vec![path, from],
        Change::RemovedSource { copy, .. } | Change::RemovedDir { copy, .. } => vec![path, copy],
        Change::Trashed { from, info, .. } => vec![path, from, info],
    }
}

/// The records of a journal, in order. A line that a crash cut short, or that
/// cannot be understood, is passed over.
pub fn read(path: &Path) -> io::Result<Vec<Record>> {
    let text = fs::read(path)?;
    Ok(text
        .split_inclusive(|&b| b == b'\n')
        .filter_map(|line| parse(line.strip_suffix(b"\n")?))
        .collect())
}
