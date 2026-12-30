//! The freedesktop Trash specification 1.0.
//!
//! A file goes to the Trash and comes back only by a rename that replaces
//! nothing: it is never copied. Nothing here removes what is below `files/`;
//! only `purge` does, for items the user chose to delete for good.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{CWD, OFlags, RenameFlags};
use rustix::io::Errno;

use super::fs::{Op, discard, errno, failed, gate, lstat, parent, plain, sync_dir};
#[cfg(test)]
use super::journal::Journal;
use super::{Change, Control, Error, Identity, Outcome, Problem, ProblemKind};
use crate::listing::Date;
use crate::places;

const HEADER: &[u8] = b"[Trash Info]";
const EXTENSION: &str = ".trashinfo";
/// The longest name most filesystems take.
pub(super) const NAME_MAX: usize = 255;
/// More than any path needs, percent signs and all.
const INFO_MAX: u64 = 64 << 10;

/// The Trash folders of one user.
pub struct Trash {
    data_home: PathBuf,
    /// Every mount point that is a local disk or memory.
    mounts: Vec<PathBuf>,
    /// Network, FUSE and `autofs` mounts, which may never answer.
    remote: Vec<PathBuf>,
    uid: u32,
}

/// Something in a Trash folder.
#[derive(Clone, Debug)]
pub struct Item {
    /// Where it was.
    pub original: PathBuf,
    /// `DeletionDate` as written, which sorts by time.
    pub deleted: String,
    /// Where it is now.
    pub file: PathBuf,
    pub info: PathBuf,
    pub(super) id: Identity,
    /// The drive it must go back to, unless it is in the home Trash.
    top: Option<PathBuf>,
}

impl Item {
    /// The top folder of the drive whose Trash holds it; `None` for the home
    /// Trash.
    pub fn drive(&self) -> Option<&Path> {
        self.top.as_deref()
    }
}

#[derive(Debug, Default)]
pub struct Listing {
    /// The latest first.
    pub items: Vec<Item>,
    /// Folders and `.trashinfo` files that could not be understood.
    pub unreadable: Vec<PathBuf>,
}

/// One Trash folder, with `files/` and `info/` in it.
pub(super) struct Folder {
    pub(super) path: PathBuf,
    /// `None` for the home Trash, whose paths are absolute.
    pub(super) top: Option<PathBuf>,
}

fn unavailable(path: &Path, reason: impl Into<String>) -> Error {
    Error::TrashUnavailable {
        path: path.into(),
        reason: reason.into(),
    }
}

/// Where `path` leads, with as much of it resolved as exists.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => resolve(folder).join(name),
        _ => path.into(),
    }
}

fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// `$top/.Trash`, which counts only if it is a real folder with the sticky bit.
fn shared(top: &Path) -> Option<PathBuf> {
    let path = top.join(".Trash");
    let meta = fs::symlink_metadata(&path).ok()?;
    (meta.is_dir() && meta.mode() & 0o1000 != 0).then_some(path)
}

/// Makes a folder of the Trash if it is not there.
fn make(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    gate(Op::Mkdir, path)?;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Makes the Trash folder at `path` ready. On a drive every part must be a
/// real folder and ours, or another user could choose where our files go.
fn prepare(path: &Path, uid: Option<u32>) -> io::Result<()> {
    for folder in [path.into(), path.join("files"), path.join("info")] {
        make(&folder)?;
        let Some(uid) = uid else {
            continue;
        };
        let meta = fs::symlink_metadata(&folder)?;
        if !meta.is_dir() || meta.uid() != uid {
            let why = format!("{} is not a folder of ours", folder.display());
            return Err(io::Error::other(why));
        }
    }
    // So that a folder made just now is still there after a crash.
    for folder in [parent(path), path] {
        gate(Op::Sync, folder)?;
        File::open(folder)?.sync_all()?;
    }
    Ok(())
}

/// `stem` and `.extension` with `mark` between them, cut to `room` bytes. A
/// folder has no extension, and neither does `.name`.
pub(super) fn numbered(name: &OsStr, folder: bool, mark: &str, room: usize) -> OsString {
    let name = name.as_bytes();
    let dot = name.iter().rposition(|&b| b == b'.');
    let at = match dot {
        Some(at) if at > 0 && !folder && name.len() - at <= 16 => at,
        _ => name.len(),
    };
    let (stem, extension) = name.split_at(at);
    let mut keep = stem.len().min(room - mark.len() - extension.len());
    // Not in the middle of a character.
    while keep > 0 && keep < stem.len() && stem[keep] & 0xc0 == 0x80 {
        keep -= 1;
    }
    OsString::from_vec([&stem[..keep], mark.as_bytes(), extension].concat())
}

pub(super) fn encode(path: &Path) -> String {
    let mut text = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            text.push(char::from(byte));
        } else {
            text.push_str(&format!("%{byte:02X}"));
        }
    }
    text
}

fn now() -> Result<String, Error> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let (date, second) = Date::local_to_the_second(seconds)
        .ok_or_else(|| failed("tell the time for", Path::new("Trash"))(Errno::OVERFLOW))?;
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{second:02}",
        date.year, date.month, date.day, date.hour, date.minute
    ))
}

/// The `Path` and `DeletionDate` of a `.trashinfo` file.
fn read_info(path: &Path) -> Option<(PathBuf, String)> {
    // Not following a link, and not waiting for a pipe.
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = Vec::new();
    file.take(INFO_MAX).read_to_end(&mut text).ok()?;
    let mut lines = text.split(|&b| b == b'\n').map(<[u8]>::trim_ascii_end);
    if lines.next()? != HEADER {
        return None;
    }
    let (mut original, mut deleted) = (None, None);
    for line in lines {
        if let Some(value) = line.strip_prefix(b"Path=") {
            original.get_or_insert_with(|| places::decode(value, b"%", 2, 16));
        } else if let Some(value) = line.strip_prefix(b"DeletionDate=") {
            deleted.get_or_insert_with(|| String::from_utf8_lossy(value).into_owned());
        }
    }
    let original = original.filter(|path| !path.is_empty() && !path.contains(&0))?;
    let original = PathBuf::from(OsString::from_vec(original));
    Some((original, deleted.unwrap_or_default()))
}

/// Creates `info` anew and syncs it and its folder. `false` if the name is
/// taken.
fn write_info(info: &Path, text: &str, out: &mut Outcome) -> Result<bool, Error> {
    let created = gate(Op::Create, info).and_then(|()| {
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(info)
    });
    let mut file = match created {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(failed("create", info)(error)),
    };
    let written = gate(Op::Write, info)
        .and_then(|()| file.write_all(text.as_bytes()))
        .and_then(|()| gate(Op::Sync, info))
        .and_then(|()| file.sync_all())
        .map_err(failed("write", info))
        .and_then(|()| sync_dir(parent(info)));
    if let Err(error) = written {
        discard(info, &mut out.problems);
        return Err(error);
    }
    Ok(true)
}

fn rename_to_free(from: &Path, to: &Path) -> io::Result<()> {
    gate(Op::Rename, to)?;
    Ok(rustix::fs::renameat_with(
        CWD,
        from,
        CWD,
        to,
        RenameFlags::NOREPLACE,
    )?)
}

/// Moves what `info` describes from `file` back to exactly `to`, which must be
/// free.
pub(super) fn take_out(
    file: &Path,
    to: &Path,
    info: &Path,
    out: &mut Outcome,
) -> Result<(), Error> {
    let change = Change::Moved {
        from: file.into(),
        path: to.into(),
        id: Identity::at(file),
    };
    out.intend(&change)?;
    rename_to_free(file, to).map_err(|error| match errno(&error) {
        Some(Errno::EXIST) => Error::Exists(to.into()),
        _ => failed("restore", to)(error),
    })?;
    out.done(change)?;
    sync_dir(parent(to))?;
    sync_dir(parent(file))?;
    discard(info, &mut out.problems);
    sync_dir(parent(info))
}

/// Undoes the move to the Trash told at `out.changes[at]`, whose place the new
/// file did not take. On success the step is left without it. Otherwise it
/// stays in the Trash, which is told as a problem.
pub(super) fn take_back(at: usize, out: &mut Outcome) -> io::Result<()> {
    let Some(Change::Trashed {
        from,
        path,
        info,
        id,
    }) = out.changes.get(at).cloned()
    else {
        return Ok(());
    };
    let change = Change::Moved {
        from: path.clone(),
        path: from.clone(),
        id,
    };
    // Unlike other changes this one is made even if it cannot be recorded: the
    // disk may be full, and the user's file must not stay away for that.
    let _ = out.intend(&change);
    if let Err(error) = rename_to_free(&path, &from) {
        let reason = match errno(&error) {
            Some(Errno::EXIST) => "its name was taken meanwhile".into(),
            _ => error.to_string(),
        };
        out.problems.push(Problem {
            path: from,
            kind: ProblemKind::LeftInTrash { file: path, reason },
        });
        return Err(error);
    }
    out.changes.truncate(at);
    // The file is back. What failed before is what the step reports.
    let _ = out.write_down(true, &change);
    let _ = sync_dir(parent(&from));
    let _ = sync_dir(parent(&path));
    discard(&info, &mut out.problems);
    let _ = sync_dir(parent(&info));
    Ok(())
}

impl Trash {
    /// `data_home` is `$XDG_DATA_HOME`; `mounts` are all local mount points.
    pub fn new(data_home: PathBuf, mounts: Vec<PathBuf>, uid: u32) -> Trash {
        Trash {
            data_home,
            mounts,
            remote: Vec::new(),
            uid,
        }
    }

    /// The Trash of this process, with the mounts of now.
    pub fn from_env() -> io::Result<Trash> {
        let absolute = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let data_home = absolute("XDG_DATA_HOME")
            .or_else(|| Some(absolute("HOME")?.join(".local/share")))
            .ok_or_else(|| io::Error::other("no home folder"))?;
        let table = fs::read("/proc/self/mountinfo")?;
        let uid = fs::metadata("/proc/self")?.uid();
        let mut trash = Trash::new(data_home, Vec::new(), uid);
        trash.set_mounts(places::mounts(&table));
        Ok(trash)
    }

    /// Takes the mount points of a table, and whether each is remote. Of two
    /// on one point the later covers the other.
    fn set_mounts(&mut self, table: Vec<(PathBuf, bool)>) {
        let table: BTreeMap<PathBuf, bool> = table.into_iter().collect();
        for (point, remote) in table {
            if remote {
                self.remote.push(point);
            } else {
                self.mounts.push(point);
            }
        }
    }

    fn home(&self) -> PathBuf {
        self.data_home.join("Trash")
    }

    /// The deepest mount point that holds `path`.
    fn mount_of(&self, path: &Path) -> Option<&PathBuf> {
        self.mounts
            .iter()
            .chain(&self.remote)
            .filter(|point| path.starts_with(point))
            .max_by_key(|point| point.components().count())
    }

    /// Refuses what holds `folder` or lies in it.
    fn refuse_trash(&self, path: &Path, folder: &Path) -> Result<(), Error> {
        let folder = resolve(folder);
        if folder.starts_with(path) || path.starts_with(&folder) {
            return Err(Error::IntoItself(path.into()));
        }
        Ok(())
    }

    /// The Trash folder for `path`, made ready: the home Trash for what is on
    /// its mount, else one at the top of the file's own mount.
    fn folder_for(&self, path: &Path) -> Result<Folder, Error> {
        if self
            .mounts
            .iter()
            .chain(&self.remote)
            .any(|point| point.starts_with(path))
        {
            return Err(unavailable(path, "it is or holds a mount point"));
        }
        let home = self.home();
        self.refuse_trash(path, &home)?;
        let top = self
            .mount_of(path)
            .ok_or_else(|| unavailable(path, "its mount point is not known"))?;
        if self.remote.contains(top) {
            return Err(unavailable(
                path,
                "network and FUSE folders have no Trash here",
            ));
        }
        if self.mount_of(&resolve(&home)) == Some(top) {
            fs::create_dir_all(&self.data_home)
                .and_then(|()| prepare(&home, None))
                .map_err(|error| unavailable(path, format!("the home Trash: {error}")))?;
            return Ok(Folder {
                path: home,
                top: None,
            });
        }
        let folder = |path| Folder {
            path,
            top: Some(top.clone()),
        };
        if let Some(shared) = shared(top) {
            let own = shared.join(self.uid.to_string());
            self.refuse_trash(path, &own)?;
            if prepare(&own, Some(self.uid)).is_ok() {
                return Ok(folder(own));
            }
        }
        let own = top.join(format!(".Trash-{}", self.uid));
        self.refuse_trash(path, &own)?;
        prepare(&own, Some(self.uid)).map_err(|error| {
            let reason = format!("no Trash folder at {}: {error}", top.display());
            unavailable(path, reason)
        })?;
        Ok(folder(own))
    }

    /// Moves a file, link or folder to the Trash of its drive. Where that
    /// cannot be done it stays, and the error says why.
    #[cfg(test)]
    pub fn trash(&self, path: &Path, control: &Control) -> Outcome {
        let mut out = Outcome::default();
        out.error = self.trash_into(&plain(path), control, &mut out).err();
        out
    }

    pub(super) fn trash_into(
        &self,
        path: &Path,
        control: &Control,
        out: &mut Outcome,
    ) -> Result<(), Error> {
        control.checkpoint()?;
        let meta = lstat(path)?;
        let name = path
            .file_name()
            .ok_or_else(|| unavailable(path, "it has no name"))?;
        // The folder through every link; the entry itself as it is.
        let folder = parent(path);
        let source = fs::canonicalize(folder)
            .map_err(failed("open", folder))?
            .join(name);
        control.expect(1, 0);
        let trash = self.folder_for(&source)?;
        let stored = match &trash.top {
            Some(top) => source
                .strip_prefix(top)
                .map_err(|_| unavailable(path, "it is not below its mount point"))?,
            None => &source,
        };
        let text = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            encode(stored),
            now()?
        );
        for number in 1u32.. {
            let mark = if number == 1 {
                String::new()
            } else {
                format!(".{number}")
            };
            let room = NAME_MAX - EXTENSION.len();
            let free = numbered(name, meta.is_dir(), &mark, room);
            let file = trash.path.join("files").join(&free);
            let mut info = free;
            info.push(EXTENSION);
            let info = trash.path.join("info").join(info);
            // A file without its info is someone's still.
            if fs::symlink_metadata(&file).is_ok() || !write_info(&info, &text, out)? {
                continue;
            }
            let change = Change::Trashed {
                from: path.into(),
                id: Identity::at(path),
                path: file.clone(),
                info: info.clone(),
            };
            if let Err(error) = out.intend(&change) {
                discard(&info, &mut out.problems);
                return Err(error);
            }
            let Err(error) = rename_to_free(path, &file) else {
                control.add_item();
                out.done(change)?;
                sync_dir(parent(&file))?;
                return sync_dir(folder);
            };
            discard(&info, &mut out.problems);
            return match errno(&error) {
                Some(Errno::EXIST) => continue,
                Some(Errno::XDEV) => Err(unavailable(
                    path,
                    "it is on another subvolume or mount than the Trash",
                )),
                Some(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => Err(unavailable(
                    path,
                    "this filesystem cannot move it without risk of replacing a file",
                )),
                _ => Err(failed("move to the Trash", path)(error)),
            };
        }
        unreachable!("a free name is found or an error returned")
    }

    /// Every Trash folder there is: the home one and those of the local
    /// mounts.
    pub(super) fn folders(&self) -> Vec<Folder> {
        let mut folders = vec![Folder {
            path: self.home(),
            top: None,
        }];
        for top in &self.mounts {
            let shared = shared(top).map(|shared| shared.join(self.uid.to_string()));
            let own = top.join(format!(".Trash-{}", self.uid));
            for path in shared.into_iter().chain([own]) {
                let ours =
                    fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && m.uid() == self.uid);
                if ours && is_dir(&path.join("files")) && is_dir(&path.join("info")) {
                    folders.push(Folder {
                        path,
                        top: Some(top.clone()),
                    });
                }
            }
        }
        folders
    }

    /// What is in the Trash folders. Blocks: not for the UI thread.
    pub fn list(&self) -> Listing {
        let mut listing = Listing::default();
        // A drive mounted twice has one Trash.
        let mut seen = HashSet::new();
        for folder in self.folders() {
            let infos = folder.path.join("info");
            let entries = fs::metadata(&infos).and_then(|meta: Metadata| {
                if !seen.insert((meta.dev(), meta.ino())) {
                    return Ok(None);
                }
                fs::read_dir(&infos).map(Some)
            });
            let entries = match entries {
                Ok(Some(entries)) => entries,
                Ok(None) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    listing.unreadable.push(infos);
                    continue;
                }
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    listing.unreadable.push(infos.clone());
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.as_bytes().strip_suffix(EXTENSION.as_bytes()) else {
                    continue;
                };
                let file = folder.path.join("files").join(OsStr::from_bytes(name));
                // An info alone is left of a crash, or of an emptied Trash.
                let Ok(meta) = fs::symlink_metadata(&file) else {
                    continue;
                };
                let item = read_info(&entry.path()).and_then(|(original, deleted)| {
                    Some(Item {
                        original: original_path(&folder, original)?,
                        deleted,
                        file,
                        info: entry.path(),
                        id: Identity::of(&meta),
                        top: folder.top.clone(),
                    })
                });
                match item {
                    Some(item) => listing.items.push(item),
                    None => listing.unreadable.push(entry.path()),
                }
            }
        }
        listing
            .items
            .sort_by(|a, b| (&b.deleted, &a.file).cmp(&(&a.deleted, &b.file)));
        listing
    }

    /// Puts an item back where it was, or beside what took its name. Missing
    /// folders are made again.
    #[cfg(test)]
    pub fn restore(&self, item: &Item, control: &Control) -> Outcome {
        let mut out = Outcome::default();
        out.error = put_back(item, control, &mut out).err();
        out
    }

    /// `restore`, with each change recorded in `journal` before and after.
    #[cfg(test)]
    pub fn restore_journaled(
        &self,
        item: &Item,
        journal: Arc<Journal>,
        control: &Control,
    ) -> Outcome {
        let mut out = Outcome {
            journal: Some(journal),
            ..Outcome::default()
        };
        out.begin("put back", parent(&item.original));
        out.error = put_back(item, control, &mut out).err();
        out.close();
        out
    }
}

/// The path an item of `folder` came from. A drive may only name what is on
/// it.
fn original_path(folder: &Folder, stored: PathBuf) -> Option<PathBuf> {
    if stored.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let path = match &folder.top {
        Some(top) => Some(top.join(stored)).filter(|path| path.starts_with(top))?,
        None => Some(stored).filter(|path| path.is_absolute())?,
    };
    path.file_name()?;
    Some(plain(&path))
}

/// Makes the folders above `item` that are gone.
fn make_parents(item: &Item, out: &mut Outcome) -> Result<(), Error> {
    let folder = parent(&item.original);
    let missing: Vec<&Path> = folder
        .ancestors()
        .take_while(|above| {
            fs::symlink_metadata(above).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
        .collect();
    if let Some(top) = &item.top {
        let there = folder.ancestors().nth(missing.len()).unwrap_or(folder);
        let there = fs::canonicalize(there).map_err(failed("open", there))?;
        if !there.starts_with(resolve(top)) {
            let why = io::Error::other("a link leads off its drive");
            return Err(failed("restore to", &item.original)(why));
        }
    }
    for path in missing.into_iter().rev() {
        out.intend(&Change::CreatedDir {
            path: path.into(),
            id: Identity::default(),
        })?;
        let made = gate(Op::Mkdir, path).and_then(|()| fs::create_dir(path));
        match made {
            Ok(()) => out.done(Change::CreatedDir {
                path: path.into(),
                id: Identity::at(path),
            })?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(failed("create", path)(error)),
        }
        sync_dir(parent(path))?;
    }
    Ok(())
}

pub(super) fn put_back(item: &Item, control: &Control, out: &mut Outcome) -> Result<(), Error> {
    control.checkpoint()?;
    control.expect(1, 0);
    let meta = lstat(&item.file)?;
    if Identity::of(&meta) != item.id {
        let why = io::Error::other("it changed since the Trash was read");
        return Err(failed("restore", &item.original)(why));
    }
    make_parents(item, out)?;
    let folder = parent(&item.original);
    let name = item.original.file_name().unwrap_or_default();
    for number in 1u32.. {
        let target = if number == 1 {
            item.original.clone()
        } else {
            let mark = format!(" ({number})");
            folder.join(numbered(name, meta.is_dir(), &mark, NAME_MAX))
        };
        let change = Change::Moved {
            from: item.file.clone(),
            id: item.id,
            path: target.clone(),
        };
        out.intend(&change)?;
        match rename_to_free(&item.file, &target) {
            Ok(()) => {
                control.add_item();
                out.done(change)?;
                sync_dir(folder)?;
                sync_dir(parent(&item.file))?;
                discard(&item.info, &mut out.problems);
                return sync_dir(parent(&item.info));
            }
            Err(error) if errno(&error) == Some(Errno::EXIST) => {}
            Err(error) => return Err(failed("restore", &item.original)(error)),
        }
    }
    unreachable!("a free name is found or an error returned")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_later_mount_on_a_point_counts() {
        let mut trash = Trash::new("/data".into(), Vec::new(), 1);
        trash.set_mounts(vec![
            ("/mnt/auto".into(), true),
            ("/mnt/auto".into(), false),
            ("/mnt/covered".into(), false),
            ("/mnt/covered".into(), true),
        ]);
        assert_eq!(trash.mounts, [Path::new("/mnt/auto")]);
        assert_eq!(trash.remote, [Path::new("/mnt/covered")]);
    }
}
