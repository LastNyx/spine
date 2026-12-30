//! The record of one step: a line before each change and one after it, synced,
//! so that after a crash the last change is known even if it was cut short.
//!
//! A `before` line without its `after` means the change may or may not have
//! been made; the identity in it tells which.
//!
//! The first line tells the version, the last how the step ended. A journal
//! with the first and without the last was cut off. A running step holds a
//! lock on its journal.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, Read as _, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, OFlags, flock};
use rustix::io::Errno;

use super::fs::{Op, gate, leftovers, parent};
use super::rename_many::net;
use super::trash::encode;
use super::{Change, Identity};
use crate::lock::Locked;
use crate::places;

const EXTENSION: &str = "journal";
const VERSION: &str = "spine-journal\t1\n";
/// A journal that is done with is kept this long.
const KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The journal file of one step.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    file: Locked,
    /// A write failed, which may have left half a line.
    torn: AtomicBool,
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
                    let journal = Journal {
                        path,
                        file: Locked::new(file),
                        torn: AtomicBool::new(false),
                    };
                    // Waits out a start that is looking at it just now. Some
                    // filesystems have no locks, and the record is as good.
                    let _ = flock(&*journal.file, FlockOperation::LockExclusive);
                    journal.write(VERSION)?;
                    journal.file.sync_data()?;
                    return Ok(journal);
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

    /// A line for each change, synced together.
    pub(super) fn append(&self, done: bool, changes: &[Change]) -> io::Result<()> {
        let lines: String = changes.iter().map(|change| line(done, change)).collect();
        gate(Op::Write, &self.path)?;
        self.write(&lines)?;
        gate(Op::Sync, &self.path)?;
        self.file.sync_data()
    }

    /// `append` of one change without the sync.
    pub(super) fn append_unsynced(&self, done: bool, change: &Change) -> io::Result<()> {
        gate(Op::Write, &self.path)?;
        self.write(&line(done, change))
    }

    fn write(&self, line: &str) -> io::Result<()> {
        let start = if self.torn.load(SeqCst) { "\n" } else { "" };
        let written = (&*self.file).write_all(format!("{start}{line}").as_bytes());
        self.torn.store(written.is_err(), SeqCst);
        written
    }

    /// A line that tells of the step and is no change: the step goes on if it
    /// cannot be written, so it only goes to the log.
    fn note(&self, line: &str, sync: bool) {
        let written = self
            .write(line)
            .and_then(|()| if sync { self.file.sync_data() } else { Ok(()) });
        if let Err(error) = written {
            log::warn!("journal {}: {error}", self.path.display());
        }
    }

    /// What the step is and the folder it works in.
    pub(super) fn begin(&self, doing: &str, folder: &Path) {
        self.note(&format!("step\t{doing}\t{}\n", encode(folder)), true);
    }

    /// A file about to be copied, which has no change until the copy is whole.
    /// Not synced: it is for a program that ends, not for a disk that does.
    pub(super) fn copying(&self, from: &Path, to: &Path) {
        let line = format!("copying\t{}\t{}\n", encode(to), encode(from));
        self.note(&line, false);
    }

    /// An item about to wait under a temporary name. It has no identity of its
    /// own: the change after it, which syncs both, tells that.
    pub(super) fn hop(&self, temp: &Path, from: &Path, to: &Path) -> io::Result<()> {
        gate(Op::Write, &self.path)?;
        let (temp, from, to) = (encode(temp), encode(from), encode(to));
        self.write(&format!("hop\t{temp}\t{from}\t{to}\n"))
    }

    /// The closing line: `done`, `cancelled` or `failed`.
    pub(super) fn end(&self, how: &str) {
        self.note(&format!("end\t{how}\n"), true);
    }
}

/// Tab-separated, with paths encoded so that they hold neither tab nor newline.
fn line(done: bool, change: &Change) -> String {
    let none = Path::new("");
    // The last field: the mode, or the old and the new one.
    let mode = match change {
        Change::RemovedDir { mode, .. } => format!("{mode:o}"),
        Change::Mode { from, to, .. } => format!("{from:o},{to:o}"),
        Change::CreatedDir { .. }
        | Change::Created { .. }
        | Change::Moved { .. }
        | Change::RemovedSource { .. }
        | Change::Trashed { .. } => "0".into(),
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
        Change::Mode { path, id, .. } => ("mode", path, none, none, *id),
    };
    format!(
        "{}\t{kind}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{mode}\n",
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

fn path_of(field: &[u8]) -> PathBuf {
    let bytes = places::decode(field, b"%", 2, 16);
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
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
        b"mode" => {
            let (from, to) = text(mode)?.split_once(',')?;
            Change::Mode {
                path,
                id,
                from: u32::from_str_radix(from, 8).ok()?,
                to: u32::from_str_radix(to, 8).ok()?,
            }
        }
        _ => return None,
    };
    let done = match when {
        b"before" => false,
        b"after" => true,
        _ => return None,
    };
    Some(Record { done, change })
}

/// What a journal holds.
#[derive(Default)]
struct Read {
    versioned: bool,
    ended: bool,
    told: bool,
    doing: Option<String>,
    folder: Option<PathBuf>,
    records: Vec<Record>,
    /// The new and the old place of each file a copy was started of.
    copies: Vec<(PathBuf, PathBuf)>,
    /// The copy started after the last record.
    copying: Option<(PathBuf, PathBuf)>,
    /// The temporary name, the old and the new one of each item that hopped.
    hops: Vec<(PathBuf, PathBuf, PathBuf)>,
    empty: bool,
}

impl Read {
    fn parse(text: &[u8]) -> Read {
        let mut read = Read {
            versioned: text.starts_with(VERSION.as_bytes()),
            empty: text.is_empty(),
            ..Read::default()
        };
        let lines = text
            .split_inclusive(|&b| b == b'\n')
            .filter_map(|line| line.strip_suffix(b"\n"));
        for line in lines {
            let fields: Vec<&[u8]> = line.split(|&b| b == b'\t').collect();
            match fields[..] {
                [b"step", doing, folder] => {
                    read.doing = Some(String::from_utf8_lossy(doing).into_owned());
                    read.folder = Some(path_of(folder)).filter(|folder| folder.is_absolute());
                }
                [b"copying", to, from] => {
                    let copy = (path_of(to), path_of(from));
                    read.copies.push(copy.clone());
                    read.copying = Some(copy);
                }
                [b"hop", temp, from, to] => {
                    let hop = (path_of(temp), path_of(from), path_of(to));
                    read.hops.push(hop);
                }
                [b"end", _] => read.ended = true,
                [b"told"] => read.told = true,
                _ => {
                    if let Some(record) = parse(line) {
                        read.records.push(record);
                        read.copying = None;
                    }
                }
            }
        }
        read
    }

    fn cut_off(&self) -> bool {
        if self.versioned {
            !self.ended
        } else {
            self.records.last().is_some_and(|record| !record.done)
        }
    }

    /// Whether nothing in it is still to be told. A file that is no journal of
    /// ours is not.
    fn done_with(&self) -> bool {
        let ours = self.versioned || self.empty || !self.records.is_empty();
        ours && (self.told || !self.cut_off())
    }

    fn transfer(&self) -> bool {
        matches!(self.doing.as_deref(), Some("copy" | "move"))
    }

    /// Items, not lines: a source removed after its copy is the same item, and
    /// what made way in a copy or move is none.
    fn done(&self) -> usize {
        // A rename counts by where the items are, as one may have hopped or
        // gone back.
        if self.doing.as_deref() == Some("rename") || !self.hops.is_empty() {
            let made: Vec<Change> = self
                .records
                .iter()
                .filter(|record| record.done)
                .map(|record| record.change.clone())
                .collect();
            if made.iter().all(|c| matches!(c, Change::Moved { .. })) {
                return net(&made)
                    .iter()
                    .filter(|change| self.hop_of(change.path()).is_none())
                    .count();
            }
        }
        let transfer = self.transfer();
        let items: HashSet<&Path> = self
            .records
            .iter()
            .filter(|record| record.done)
            .filter_map(|record| match &record.change {
                Change::RemovedSource { copy, .. } => Some(copy.as_path()),
                Change::RemovedDir { path, copy, .. } if copy.as_os_str().is_empty() => {
                    Some(path.as_path())
                }
                Change::RemovedDir { copy, .. } => Some(copy.as_path()),
                Change::Trashed { .. } if transfer => None,
                change @ (Change::CreatedDir { .. }
                | Change::Created { .. }
                | Change::Moved { .. }
                | Change::Trashed { .. }
                | Change::Mode { .. }) => Some(change.path()),
            })
            .collect();
        items.len()
    }

    /// The hop whose temporary name is `path`.
    fn hop_of(&self, path: &Path) -> Option<&(PathBuf, PathBuf, PathBuf)> {
        self.hops.iter().find(|(temp, ..)| temp == path)
    }
}

/// A line for each item that is still under a temporary name.
fn halfway(read: &Read, mounts: &[(PathBuf, bool)]) -> Vec<String> {
    let name = |path: &Path| {
        let name = path.file_name().unwrap_or(path.as_os_str());
        name.to_string_lossy().into_owned()
    };
    read.hops
        .iter()
        .filter_map(|(temp, from, to)| {
            let start = format!("{}, renamed halfway", name(from));
            if remote(temp, mounts) {
                let temp = temp.display();
                return Some(format!(
                    "{start}: not checked, it is on a network drive: {temp}"
                ));
            }
            seen(temp)?;
            Some(format!(
                "{start}: it is now named {} and was to be named {}",
                temp.display(),
                name(to)
            ))
        })
        .collect()
}

/// The text of a regular file, and the file, still open. A link is not
/// followed and a pipe is not waited for.
fn open(path: &Path, append: bool) -> io::Result<(File, Vec<u8>)> {
    let file = File::options()
        .read(true)
        .append(append)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let mut text = Vec::new();
    (&file).read_to_end(&mut text)?;
    Ok((file, text))
}

/// The journals in `folder` that no running step holds, oldest first, each
/// with its file, which is locked until dropped. One that cannot be read is
/// passed over.
fn journals(folder: &Path) -> io::Result<impl Iterator<Item = (PathBuf, Locked, Read)>> {
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        entries => Some(entries?),
    };
    let mut paths: Vec<PathBuf> = entries
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|end| end == EXTENSION))
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
        .collect();
    paths.sort();
    Ok(paths.into_iter().filter_map(|path| {
        let opened = File::options()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(&path)
            .and_then(|file| {
                // Held by a running step, here or in another window.
                let file = Locked::new(file);
                let lock = flock(&*file, FlockOperation::NonBlockingLockExclusive);
                if lock == Err(Errno::WOULDBLOCK) {
                    return Ok(None);
                }
                let mut text = Vec::new();
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other("not a file"));
                }
                (&*file).read_to_end(&mut text)?;
                Ok(Some((file, Read::parse(&text))))
            });
        match opened {
            Ok(opened) => opened.map(|(file, read)| (path, file, read)),
            Err(error) => {
                log::warn!("journal {}: {error}", path.display());
                None
            }
        }
    }))
}

/// A path of a cut-off change, and what is there now.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct Seen {
    pub path: PathBuf,
    /// `None` if nothing can be seen there.
    pub id: Option<Identity>,
}

/// A step that the program ended in.
#[derive(Debug)]
pub struct Unfinished {
    pub journal: PathBuf,
    /// The last change, unless a copy was started after it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub change: Option<Change>,
    /// Where the change was made first, then the other paths it names. Empty
    /// on a network or FUSE mount, which is not looked at.
    #[cfg_attr(not(test), allow(dead_code))]
    pub on_disk: Vec<Seen>,
    /// `None` in a journal of an older Spine.
    pub doing: Option<String>,
    pub folder: Option<PathBuf>,
    /// Items the step was through with.
    pub done: usize,
    /// Temporary files left where the step worked.
    pub leftovers: Vec<PathBuf>,
    /// The item it stopped at and where that is now.
    stopped: Option<String>,
    /// The items left under a temporary name.
    halfway: Vec<String>,
}

impl Unfinished {
    /// What the user is told.
    pub fn lines(&self) -> Vec<String> {
        let what = match self.doing.as_deref() {
            Some("copy") => "Copy into",
            Some("move") => "Move into",
            Some("rename") => "Rename in",
            Some("new folder") => "New folder in",
            Some("trash") => "Move to the Trash from",
            Some("put back") => "Put back into",
            Some("undo") => "Undo in",
            Some("permissions") => "Permissions in",
            Some("unpack") => "Extract into",
            Some("pack") => "Compress in",
            _ => "A step in",
        };
        let folder = match &self.folder {
            Some(folder) => format!("{what} {}", folder.display()),
            None => "A step".into(),
        };
        let done = match self.done {
            1 => "1 item was done.".into(),
            count => format!("{count} items were done."),
        };
        let mut lines = vec![format!("{folder} was cut off. {done}")];
        lines.extend(self.stopped.clone());
        lines.extend(self.halfway.clone());
        lines.extend(
            self.leftovers
                .iter()
                .map(|path| format!("Temporary file left: {}", path.display())),
        );
        lines
    }
}

/// Whether the mount `path` is on may wait for a server or a program.
fn remote(path: &Path, mounts: &[(PathBuf, bool)]) -> bool {
    mounts
        .iter()
        .filter(|(point, _)| path.starts_with(point))
        .max_by_key(|(point, _)| point.as_os_str().len())
        .is_some_and(|&(_, remote)| remote)
}

/// The identity at `path`, if anything can be seen there.
fn seen(path: &Path) -> Option<Identity> {
    fs::symlink_metadata(path)
        .ok()
        .map(|meta| Identity::of(&meta))
}

/// Whether `now` is the item `was` tells of; `None` where that is not known.
fn same_item(was: Identity, now: Identity) -> Option<bool> {
    if was.inode == 0 {
        return None;
    }
    if was.inode != now.inode {
        return Some(false);
    }
    // A btrfs subvolume can have another device number after a restart.
    (was.device == now.device || (was.size, was.mtime) == (now.size, now.mtime)).then_some(true)
}

/// Says which mode the item of a change of permissions has now.
fn stopped_mode(
    how: &str,
    path: &Path,
    id: Identity,
    (from, to): (u32, u32),
    mounts: &[(PathBuf, bool)],
) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let start = format!("Stopped {how} {}", name.to_string_lossy());
    if remote(path, mounts) {
        let path = path.display();
        return format!("{start}: not checked, it is on a network drive: {path}");
    }
    let now = fs::symlink_metadata(path)
        .ok()
        .filter(|meta| same_item(id, Identity::of(meta)) == Some(true))
        .map(|meta| meta.mode() & 0o7777);
    match now {
        Some(now) if now == to => format!("{start}: its permissions are the new ones ({now:o})"),
        Some(now) if now == from => format!("{start}: its permissions are the old ones ({now:o})"),
        Some(now) => format!("{start}: its permissions are {now:o} now"),
        None => format!(
            "{start}: it is not known whether {} is the item",
            path.display()
        ),
    }
}

/// Says where the item of the change, or of the copy begun, is now.
fn stopped(read: &Read, mounts: &[(PathBuf, bool)]) -> Option<String> {
    let last = read.records.last();
    // The item, its old place, its new place or that in the Trash, and what
    // identity must be there for it to be the item.
    let (how, old, new, trash, id) = match (&read.copying, last) {
        (Some((to, from)), _) => ("while copying", Some(from), Some(to), false, None),
        (None, Some(Record { done, change })) => {
            let how = if *done { "after" } else { "at" };
            match change {
                Change::CreatedDir { path, id } => (how, None, Some(path), false, Some(*id)),
                Change::Created { from, path, id } => {
                    (how, from.as_ref(), Some(path), false, Some(*id))
                }
                Change::Moved { from, path, id } => (how, Some(from), Some(path), false, Some(*id)),
                Change::RemovedSource { path, copy, .. } => {
                    (how, Some(path), Some(copy), false, None)
                }
                Change::RemovedDir { path, copy, .. } => {
                    let copy = Some(copy).filter(|copy| !copy.as_os_str().is_empty());
                    (how, Some(path), copy, false, None)
                }
                Change::Trashed { from, path, id, .. } => {
                    (how, Some(from), Some(path), true, Some(*id))
                }
                // It does not go anywhere: what counts is the mode it has.
                Change::Mode { path, id, from, to } => {
                    return Some(stopped_mode(how, path, *id, (*from, *to), mounts));
                }
            }
        }
        (None, None) => return None,
    };
    let item = old.or(new)?;
    // An item that hopped is told by its own name, and by `halfway` while it
    // is still under the temporary one.
    let hopped = [old, new]
        .into_iter()
        .flatten()
        .find_map(|path| read.hop_of(path));
    if hopped.is_some_and(|(temp, ..)| seen(temp).is_some()) {
        return None;
    }
    let item_named = hopped.map_or(item, |(_, from, _)| from);
    let name = item_named.file_name().unwrap_or(item_named.as_os_str());
    let name = name.to_string_lossy();
    let start = format!("Stopped {how} {name}");
    if [old, new]
        .into_iter()
        .flatten()
        .any(|path| remote(path, mounts))
    {
        let paths: Vec<String> = [old, new]
            .into_iter()
            .flatten()
            .map(|path| path.display().to_string())
            .collect();
        return Some(format!(
            "{start}: not checked, it is on a network drive: {}",
            paths.join(" and ")
        ));
    }
    let judged =
        |path: &&PathBuf| seen(path).map(|now| id.map_or(Some(true), |id| same_item(id, now)));
    let ours = |path: &&PathBuf| judged(path) == Some(Some(true));
    let unsure = |path: &&PathBuf| judged(path) == Some(None);
    // A rename takes the identity along, so it tells the old place too. The old
    // place of a copy or a removed source has no identity to match.
    let renamed = read.copying.is_none()
        && matches!(
            last,
            Some(Record {
                change: Change::Moved { .. } | Change::Trashed { .. },
                ..
            })
        );
    let old_there = old.filter(|path| {
        if renamed {
            ours(path)
        } else {
            seen(path).is_some()
        }
    });
    // Nothing has arrived while the copy is not whole.
    let new_there = new.filter(|path| read.copying.is_none() && ours(path));
    // An empty identity leaves nothing to tell the item by.
    let unknown = id.is_some_and(|id| id.inode == 0)
        && [old, new]
            .into_iter()
            .flatten()
            .any(|path| seen(path).is_some());
    // What could be the item, though that is not known.
    let doubt_old = old.filter(|path| renamed && unsure(path));
    let doubt_new = new.filter(|path| read.copying.is_none() && unsure(path));
    let kind = if trash { "the Trash" } else { "its new place" };
    let place = match (old_there, new_there) {
        _ if unknown => match (old, new) {
            (Some(old), Some(new)) => format!(
                "it is not known which of {} and {} is the item",
                old.display(),
                new.display()
            ),
            _ => format!("it is not known whether {} is the item", item.display()),
        },
        _ if doubt_old.is_some() || doubt_new.is_some() => {
            let could: Vec<String> = [old_there.or(doubt_old), new_there.or(doubt_new)]
                .into_iter()
                .flatten()
                .map(|path| path.display().to_string())
                .collect();
            match &could[..] {
                [one] => format!("it is not known whether {one} is the item"),
                _ => format!(
                    "it is not known which of {} is the item",
                    could.join(" and ")
                ),
            }
        }
        // What made way in a copy or move has the name of what was to come.
        (None, Some(new)) if trash && read.transfer() => {
            // Named by the journal only where the new one is a copy.
            let coming = read
                .copies
                .iter()
                .rev()
                .find(|(to, _)| Some(to) == old)
                .map(|(_, from)| from)
                .filter(|from| !remote(from, mounts) && seen(from).is_some())
                .map(|from| format!(". The new one is in its old place, {}", from.display()))
                .unwrap_or_default();
            format!(
                "the file that was there before is in the Trash, {}{coming}",
                new.display()
            )
        }
        (Some(old), Some(new)) => format!(
            "it is in both places, {} and {}",
            old.display(),
            new.display()
        ),
        (Some(old), None) => format!("it is in its old place, {}", old.display()),
        (None, Some(new)) => format!("it is in {kind}, {}", new.display()),
        (None, None) if new.is_none() => "it has been removed".into(),
        (None, None) if old.is_none() => "it is not there".into(),
        (None, None) => "it is in neither place".into(),
    };
    let kept = read
        .copying
        .as_ref()
        .filter(|(to, _)| seen(to).is_some())
        .map(|(to, _)| {
            format!(
                ". {} still holds the file that was there before",
                to.display()
            )
        })
        .unwrap_or_default();
    Some(format!("{start}: {place}{kept}"))
}

/// The temporary files in the folders the journal names.
fn left_in(read: &Read, mounts: &[(PathBuf, bool)]) -> Vec<PathBuf> {
    let folders: BTreeSet<&Path> = read
        .folder
        .as_deref()
        .into_iter()
        .chain(
            read.records
                .iter()
                .map(|record| parent(record.change.path())),
        )
        .chain(read.copies.iter().map(|(to, _)| parent(to)))
        .filter(|folder| folder.is_absolute() && !remote(folder, mounts))
        .collect();
    folders
        .into_iter()
        .filter_map(|folder| leftovers(folder).ok())
        .flatten()
        .collect()
}

/// The steps in `folder` that were cut off and not yet told of, oldest first.
/// Changes nothing. Blocks: not for the UI thread.
pub fn unfinished(folder: &Path) -> io::Result<Vec<Unfinished>> {
    let table = fs::read("/proc/self/mountinfo").unwrap_or_default();
    unfinished_on(folder, &places::mounts(&table))
}

/// `unfinished` with the mounts given.
pub(super) fn unfinished_on(
    folder: &Path,
    mounts: &[(PathBuf, bool)],
) -> io::Result<Vec<Unfinished>> {
    let found = journals(folder)?
        .filter(|(_, _, read)| read.cut_off() && !read.told)
        .map(|(journal, _lock, read)| {
            let change = read
                .records
                .last()
                .filter(|_| read.copying.is_none())
                .map(|record| record.change.clone());
            let paths: Vec<&Path> = match (&read.copying, &change) {
                (Some((to, from)), _) => vec![to, from],
                (None, Some(change)) => named(change),
                (None, None) => Vec::new(),
            };
            let on_disk = if paths.iter().any(|path| remote(path, mounts)) {
                Vec::new()
            } else {
                paths
                    .into_iter()
                    .map(|path| Seen {
                        path: path.into(),
                        id: seen(path),
                    })
                    .collect()
            };
            let last = read.records.last().map(|record| record.change.path());
            Unfinished {
                journal,
                change,
                on_disk,
                stopped: stopped(&read, mounts),
                halfway: halfway(&read, mounts),
                leftovers: left_in(&read, mounts),
                done: read.done(),
                folder: read
                    .folder
                    .clone()
                    .or_else(|| last.map(|path| parent(path).into())),
                doing: read.doing,
            }
        })
        .collect();
    Ok(found)
}

/// Marks a journal as told, so that it is not shown again.
pub fn told(journal: &Path) -> io::Result<()> {
    let (file, text) = open(journal, true)?;
    let mut last = *b"\n";
    if let Some(at) = (text.len() as u64).checked_sub(1) {
        file.read_exact_at(&mut last, at)?;
    }
    let start = if last == *b"\n" { "" } else { "\n" };
    (&file).write_all(format!("{start}told\n").as_bytes())?;
    file.sync_data()
}

/// Removes the journals that are done with and older than 30 days: regular
/// files directly in `folder`, never one a step holds or one still to be told.
pub fn prune(folder: &Path, now: SystemTime) {
    let journals = match journals(folder) {
        Ok(journals) => journals,
        Err(error) => return log::warn!("journals in {}: {error}", folder.display()),
    };
    for (path, file, read) in journals {
        let old = file
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|then| now.duration_since(then).is_ok_and(|age| age > KEPT));
        if old
            && read.done_with()
            && let Err(error) = fs::remove_file(&path)
        {
            log::warn!("journal {}: {error}", path.display());
        }
    }
}

/// The paths of a change, where it was made first.
fn named(change: &Change) -> Vec<&Path> {
    let path = change.path();
    match change {
        Change::CreatedDir { .. } | Change::Created { from: None, .. } | Change::Mode { .. } => {
            vec![path]
        }
        Change::Created {
            from: Some(from), ..
        }
        | Change::Moved { from, .. } => vec![path, from],
        Change::RemovedDir { copy, .. } if copy.as_os_str().is_empty() => vec![path],
        Change::RemovedSource { copy, .. } | Change::RemovedDir { copy, .. } => vec![path, copy],
        Change::Trashed { from, info, .. } => vec![path, from, info],
    }
}

/// The records of a journal, in order. A line that a crash cut short, or that
/// cannot be understood, is passed over.
#[cfg(test)]
pub fn read(path: &Path) -> io::Result<Vec<Record>> {
    let text = fs::read(path)?;
    Ok(text
        .split_inclusive(|&b| b == b'\n')
        .filter_map(|line| parse(line.strip_suffix(b"\n")?))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;

    /// Whether a look at start gets a journal of `folder`.
    fn free(folder: &Path) -> bool {
        journals(folder).unwrap().next().is_some()
    }

    #[test]
    fn lock_ends_of_a_journal_with_its_step() {
        let temp = Temp::new("lock-step");
        let journal = Journal::create(&temp.0).unwrap();
        let copy = journal.file.try_clone().unwrap();
        assert!(!free(&temp.0));
        drop(journal);
        assert!(free(&temp.0));
        drop(copy);
    }

    #[test]
    fn lock_ends_of_a_journal_after_the_look_at_start() {
        let temp = Temp::new("lock-look");
        drop(Journal::create(&temp.0).unwrap());
        let (_, held, _) = journals(&temp.0).unwrap().next().unwrap();
        let copy = held.try_clone().unwrap();
        assert!(!free(&temp.0));
        drop(held);
        assert!(free(&temp.0));
        drop(copy);
    }
}
