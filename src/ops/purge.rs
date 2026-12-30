//! Deleting for good: the only code in Spine that destroys a user's files on
//! purpose, and only items that lie in a Trash folder.
//!
//! Everything goes by `unlinkat` in a folder held open, never by a path. No
//! link is followed and no mount point or other device is entered. A tree is
//! walked without recursion, with one folder of it open at a time, so its
//! depth costs neither stack nor open files. The `.trashinfo` goes last, so an
//! item that is not wholly gone stays listed.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File, Metadata, Permissions};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, CWD, Dir, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

use super::fs::{Op, errno, gate, sync_dir};
use super::trash::{Item, Trash};
use super::{Control, Identity};

/// What became of the items asked for. Each is in one of the first three.
#[derive(Debug, Default)]
pub struct Purged {
    /// Deleted for good.
    pub gone: Vec<Item>,
    /// Still there, wholly or in part, and why.
    pub kept: Vec<(Item, String)>,
    /// Not done when the step was cancelled; one of them may be gone in part.
    pub cancelled: Vec<Item>,
    /// The size of the files whose last name was removed.
    pub bytes: u64,
    /// What went wrong beside the items: an info that stayed, a failed sync.
    pub untidy: Vec<(PathBuf, String)>,
}

/// Why an item was left before the walk of it was over.
enum Stop {
    Cancelled,
    Kept(String),
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Stop {
        Stop::Kept(error.to_string())
    }
}

/// An item found in a Trash folder, with the two folders held open.
struct Place {
    folder: PathBuf,
    files: File,
    info: File,
    name: CString,
    info_name: OsString,
}

/// A folder inside an item that is being emptied.
struct Level {
    name: CString,
    device: u64,
    inode: u64,
    /// The names not yet seen to, the next one last.
    rest: Vec<CString>,
}

/// Opens a folder of the Trash itself.
fn open_folder(at: impl AsFd, path: impl rustix::path::Arg, follow: bool) -> io::Result<File> {
    let mut flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if !follow {
        flags |= OFlags::NOFOLLOW;
    }
    Ok(rustix::fs::openat(at, path, flags, Mode::empty())?.into())
}

/// Opens `name` in `dir` without following a link or crossing a mount point.
fn open_in(dir: &File, name: impl rustix::path::Arg, flags: OFlags) -> io::Result<File> {
    let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let resolve = ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS;
    Ok(rustix::fs::openat2(dir, name, flags, Mode::empty(), resolve)?.into())
}

/// The entry `name` of `dir` itself, held, and what it is.
fn look(dir: &File, name: impl rustix::path::Arg) -> io::Result<(File, Metadata)> {
    let file = open_in(dir, name, OFlags::PATH)?;
    let meta = file.metadata()?;
    Ok((file, meta))
}

fn os(name: &CStr) -> &OsStr {
    OsStr::from_bytes(name.to_bytes())
}

/// The walk of one item, to count it or to remove it.
struct Walk<'a> {
    control: &'a Control,
    files: &'a File,
    top: &'a CStr,
    id: Identity,
    /// False to only count.
    remove: bool,
    /// Where the walk is, for failures and their reasons.
    path: PathBuf,
    /// Counted, or freed.
    bytes: u64,
    /// The first thing that did not go.
    why: Option<String>,
}

impl Walk<'_> {
    fn fail(&mut self, reason: impl std::fmt::Display) {
        if self.why.is_none() {
            self.why = Some(format!("{}: {reason}", self.path.display()));
        }
    }

    /// Gives the owner rwx on a folder of ours inside the item, through the
    /// descriptor held. False if that changes nothing.
    fn grant(&self, dir: &File) -> bool {
        if !self.remove {
            return false;
        }
        let Ok(meta) = dir.metadata() else {
            return false;
        };
        let mode = meta.mode() & 0o7777;
        let ours = meta.uid() == rustix::process::geteuid().as_raw();
        if !meta.is_dir() || !ours || mode & 0o700 == 0o700 {
            return false;
        }
        let held = format!("/proc/self/fd/{}", dir.as_raw_fd());
        gate(Op::SetAttr, &self.path)
            .and_then(|()| fs::set_permissions(held, Permissions::from_mode(mode | 0o700)))
            .is_ok()
    }

    /// `act`, and once more if `dir` could be opened up to its owner.
    fn retry<T>(&self, dir: &File, act: impl Fn() -> io::Result<T>) -> io::Result<T> {
        match act() {
            Err(error) if errno(&error) == Some(Errno::ACCESS) && self.grant(dir) => act(),
            done => done,
        }
    }

    /// The names in `dir`, the first last.
    fn names(&mut self, dir: &File) -> Vec<CString> {
        let read = self
            .retry(dir, || {
                open_in(dir, ".", OFlags::RDONLY | OFlags::DIRECTORY)
            })
            .and_then(|open| {
                let mut names = Vec::new();
                for entry in Dir::new(open)? {
                    let name = entry?.file_name().to_owned();
                    if !matches!(name.to_bytes(), b"." | b"..") {
                        names.push(name);
                    }
                }
                Ok(names)
            });
        match read {
            Ok(mut names) => {
                names.sort_by(|a, b| b.cmp(a));
                names
            }
            Err(error) => {
                self.fail(error);
                Vec::new()
            }
        }
    }

    /// Stops the walk if the item is no longer the one in `files/`: another
    /// program may have put it back meanwhile.
    fn still_there(&self) -> Result<(), Stop> {
        let (_, meta) = look(self.files, self.top)?;
        let now = Identity::of(&meta);
        let same = if meta.is_dir() {
            (now.device, now.inode) == (self.id.device, self.id.inode)
        } else {
            now == self.id
        };
        if same {
            Ok(())
        } else {
            Err(Stop::Kept("it changed while it was deleted".into()))
        }
    }

    /// Removes the entry `name` of `dir`, which `meta` describes. True if it
    /// is gone. `inside` says that `dir` is a part of the item.
    fn unlink(
        &mut self,
        dir: &File,
        name: &CStr,
        meta: &Metadata,
        inside: bool,
    ) -> Result<bool, Stop> {
        self.control.checkpoint().map_err(|_| Stop::Cancelled)?;
        let size = if meta.is_dir() { 0 } else { meta.len() };
        if !self.remove {
            self.bytes += size;
            return Ok(true);
        }
        self.still_there()?;
        let flags = if meta.is_dir() {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        let act = || {
            gate(Op::Unlink, &self.path).and_then(|()| Ok(rustix::fs::unlinkat(dir, name, flags)?))
        };
        let removed = if inside { self.retry(dir, act) } else { act() };
        match removed {
            Ok(()) => {
                self.control.add_bytes(size);
                // Another name keeps the data of a hard link.
                if meta.is_dir() || meta.nlink() == 1 {
                    self.bytes += size;
                }
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => {
                self.fail(error);
                Ok(false)
            }
        }
    }

    /// The whole item. True if it is gone.
    fn item(&mut self, held: File, meta: &Metadata) -> Result<bool, Stop> {
        let (files, top) = (self.files, self.top);
        if !meta.is_dir() {
            return self.unlink(files, top, meta, false);
        }
        let mut cur = held;
        let mut here = Level {
            name: top.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            rest: self.names(&cur),
        };
        let mut above: Vec<Level> = Vec::new();
        loop {
            if let Some(name) = here.rest.pop() {
                self.control.checkpoint().map_err(|_| Stop::Cancelled)?;
                self.path.push(os(&name));
                match self.retry(&cur, || look(&cur, name.as_c_str())) {
                    Ok((below, meta)) if meta.is_dir() => {
                        if meta.dev() == self.id.device {
                            let level = Level {
                                device: meta.dev(),
                                inode: meta.ino(),
                                rest: self.names(&below),
                                name,
                            };
                            above.push(std::mem::replace(&mut here, level));
                            cur = below;
                            // The path stays on this folder.
                            continue;
                        }
                        self.fail("it is on another filesystem");
                    }
                    Ok((_, meta)) => {
                        self.unlink(&cur, &name, &meta, true)?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) if errno(&error) == Some(Errno::XDEV) => {
                        self.fail("it is on another filesystem");
                    }
                    Err(error) => self.fail(error),
                }
                self.path.pop();
                continue;
            }
            let Some(parent) = above.pop() else {
                break;
            };
            // Up again, and only to the folder we came down from.
            let (up, up_meta) = self.retry(&cur, || look(&cur, ".."))?;
            if (up_meta.dev(), up_meta.ino()) != (parent.device, parent.inode) {
                return Err(Stop::Kept("a folder was moved while it was deleted".into()));
            }
            let meta = cur.metadata()?;
            cur = up;
            self.unlink(&cur, &here.name, &meta, true)?;
            self.path.pop();
            here = parent;
        }
        let meta = cur.metadata()?;
        self.unlink(files, top, &meta, false)
    }
}

impl Trash {
    /// Where `item` is, going by the Trash folders there are now and not by
    /// what the item says.
    fn place(&self, item: &Item) -> Result<Place, Stop> {
        let outside = || Stop::Kept("it is not in a Trash folder".into());
        let folder = self
            .folders()
            .into_iter()
            .find(|folder| item.file.parent() == Some(folder.path.join("files").as_path()))
            .ok_or_else(outside)?;
        // `None` for `..`, which would lead out.
        let name = item.file.file_name().ok_or_else(outside)?;
        let mut info_name = name.to_os_string();
        info_name.push(".trashinfo");
        if item.info != folder.path.join("info").join(&info_name) {
            return Err(Stop::Kept("its .trashinfo is not the one beside it".into()));
        }
        // On a drive the Trash folder itself must not be a link either.
        let held = open_folder(CWD, &folder.path, folder.top.is_none())?;
        Ok(Place {
            files: open_folder(&held, "files", false)?,
            info: open_folder(&held, "info", false)?,
            folder: folder.path,
            name: CString::new(name.as_bytes()).map_err(|_| outside())?,
            info_name,
        })
    }

    /// Walks `item` if it is still what was listed. True if it is gone.
    fn walk(
        &self,
        item: &Item,
        place: &Place,
        remove: bool,
        control: &Control,
    ) -> (Result<bool, Stop>, u64, Option<String>) {
        let mut walk = Walk {
            control,
            files: &place.files,
            top: &place.name,
            id: item.id,
            remove,
            path: item.file.clone(),
            bytes: 0,
            why: None,
        };
        let done = look(&place.files, place.name.as_c_str())
            .map_err(Stop::from)
            .and_then(|(held, meta)| {
                if Identity::of(&meta) != item.id {
                    return Err(Stop::Kept("it changed since the Trash was read".into()));
                }
                if !look(&place.info, &place.info_name)?.1.is_file() {
                    return Err(Stop::Kept("its .trashinfo is no file".into()));
                }
                walk.item(held, &meta)
            });
        (done, walk.bytes, walk.why)
    }

    /// The size of each item, counted without changing anything. 0 for one
    /// that cannot be counted and, once cancelled, for the rest. Blocks.
    pub fn sizes(&self, items: &[Item], control: &Control) -> Vec<u64> {
        let size = |item: &Item| {
            if control.is_cancelled() {
                return 0;
            }
            self.place(item)
                .map_or(0, |place| self.walk(item, &place, false, control).1)
        };
        items.iter().map(size).collect()
    }

    /// Deletes `items` for good. There is no way back. One that fails does not
    /// stop the others. Blocks: not for the UI thread.
    pub fn purge_items(&self, items: &[Item], control: &Control) -> Purged {
        let mut purged = Purged::default();
        // The totals first, so that progress has an end.
        for item in items {
            if control.checkpoint().is_err() {
                break;
            }
            let bytes = self
                .place(item)
                .map_or(0, |place| self.walk(item, &place, false, control).1);
            control.expect(1, bytes);
        }
        let mut touched = BTreeSet::new();
        for item in items {
            if control.checkpoint().is_err() {
                purged.cancelled.push(item.clone());
                continue;
            }
            let place = match self.place(item) {
                Ok(place) => place,
                Err(Stop::Cancelled) => {
                    purged.cancelled.push(item.clone());
                    continue;
                }
                Err(Stop::Kept(why)) => {
                    purged.kept.push((item.clone(), why));
                    continue;
                }
            };
            touched.insert(place.folder.clone());
            let (done, bytes, why) = self.walk(item, &place, true, control);
            purged.bytes += bytes;
            match done {
                Ok(true) => {
                    // No pause or cancel here: the file is gone, and its info
                    // alone would never be listed again.
                    let removed = gate(Op::Unlink, &item.info).and_then(|()| {
                        let name = place.info_name.as_os_str();
                        Ok(rustix::fs::unlinkat(&place.info, name, AtFlags::empty())?)
                    });
                    if let Err(error) = removed
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        let why = format!("its .trashinfo stayed: {error}");
                        purged.untidy.push((item.info.clone(), why));
                    }
                    control.add_item();
                    purged.gone.push(item.clone());
                }
                Ok(false) => {
                    let why = why.unwrap_or_else(|| "it could not be removed".into());
                    purged.kept.push((item.clone(), why));
                }
                Err(Stop::Cancelled) => purged.cancelled.push(item.clone()),
                Err(Stop::Kept(stopped)) => {
                    purged.kept.push((item.clone(), why.unwrap_or(stopped)));
                }
            }
        }
        for folder in touched {
            for name in ["files", "info"] {
                sync(&folder.join(name), &mut purged);
            }
        }
        purged
    }
}

fn sync(folder: &Path, purged: &mut Purged) {
    if let Err(error) = sync_dir(folder) {
        purged.untidy.push((folder.into(), error.to_string()));
    }
}
