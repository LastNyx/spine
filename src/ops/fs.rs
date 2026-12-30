//! Copy and move that never replace a file and never leave half of one.
//!
//! A new file is written under a temporary name in the target folder, synced,
//! and renamed with `RENAME_NOREPLACE`. A folder is made in place, which fails
//! if the name is taken, and filled file by file.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{
    AtFlags, CWD, FlockOperation, OFlags, RenameFlags, SeekFrom, Timespec, Timestamps, XattrFlags,
};
use rustix::io::Errno;

use super::trash::{Trash, take_back};
use super::undo::Why;
use super::{Change, Control, Error, Identity, Outcome, Problem, ProblemKind};
use crate::lock::Locked;

/// Bytes between two looks at pause and cancel.
const CHUNK: u64 = 4 << 20;

const PREFIX: &str = ".spine-";
const SUFFIX: &str = ".part";

/// A system call that tests make fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Create,
    Reflink,
    RangeCopy,
    Read,
    Write,
    SetAttr,
    Sync,
    Rename,
    Link,
    Unlink,
    Mkdir,
    Rmdir,
    Symlink,
    /// Asking whether two paths are on one mount.
    Mount,
    /// Asking how much space is free.
    Space,
}

/// Stands before each such call; does nothing outside tests and torture.
pub(super) fn gate(_op: Op, _path: &Path) -> io::Result<()> {
    #[cfg(any(test, debug_assertions))]
    inject::check(_op, _path)?;
    Ok(())
}

pub(super) fn failed<E: Into<io::Error>>(
    doing: &'static str,
    path: &Path,
) -> impl FnOnce(E) -> Error {
    let path = path.to_path_buf();
    move |error| Error::Io {
        doing,
        path,
        error: error.into(),
    }
}

pub(super) fn errno(error: &io::Error) -> Option<Errno> {
    Errno::from_io_error(error)
}

pub(super) fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Without a trailing slash, which would follow a link.
pub(super) fn plain(path: &Path) -> PathBuf {
    path.components().collect()
}

pub(super) fn lstat(path: &Path) -> Result<Metadata, Error> {
    fs::symlink_metadata(path).map_err(failed("look at", path))
}

fn refuse_taken(target: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(target) {
        Ok(_) => Err(Error::Exists(target.into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed("look at", target)(error)),
    }
}

pub(super) fn sync_dir(dir: &Path) -> Result<(), Error> {
    gate(Op::Sync, dir)
        .and_then(|()| File::open(dir)?.sync_all())
        .map_err(failed("sync", dir))
}

/// Refuses a target whose folder is `source` or lies below it, however the
/// path gets there.
pub(super) fn refuse_into_itself(
    source: &Path,
    meta: &Metadata,
    target: &Path,
) -> Result<(), Error> {
    if !meta.is_dir() {
        return Ok(());
    }
    let folder = parent(target);
    let real = fs::canonicalize(folder).map_err(failed("open", folder))?;
    for above in real.ancestors() {
        let above = fs::metadata(above).map_err(failed("look at", above))?;
        if (above.dev(), above.ino()) == (meta.dev(), meta.ino()) {
            return Err(Error::IntoItself(source.into()));
        }
    }
    Ok(())
}

/// Removes a temporary file of ours.
pub(super) fn discard(temp: &Path, problems: &mut Vec<Problem>) {
    let removed = gate(Op::Unlink, temp).and_then(|()| fs::remove_file(temp));
    if removed.is_err_and(|error| error.kind() != io::ErrorKind::NotFound) {
        problems.push(Problem {
            path: temp.into(),
            kind: ProblemKind::Leftover,
        });
    }
}

pub(super) fn temporary_name(folder: &Path) -> PathBuf {
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    folder.join(format!("{PREFIX}{random:016x}{SUFFIX}"))
}

/// Gives `temp` the name `target`, which must be free.
pub(super) fn put_in_place(
    temp: &Path,
    target: &Path,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    let renamed = gate(Op::Rename, target).and_then(|()| {
        Ok(rustix::fs::renameat_with(
            CWD,
            temp,
            CWD,
            target,
            RenameFlags::NOREPLACE,
        )?)
    });
    let Err(error) = renamed else {
        return Ok(());
    };
    match errno(&error) {
        Some(Errno::EXIST) => Err(Error::Exists(target.into())),
        // FUSE, vfat and the like: a link does not replace either.
        Some(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            let linked = gate(Op::Link, target).and_then(|()| fs::hard_link(temp, target));
            match linked.as_ref().map_err(errno) {
                Ok(()) => {
                    discard(temp, problems);
                    Ok(())
                }
                Err(Some(Errno::EXIST)) => Err(Error::Exists(target.into())),
                Err(Some(Errno::PERM | Errno::NOSYS | Errno::OPNOTSUPP)) => {
                    Err(Error::NoAtomicPlace(target.into()))
                }
                Err(_) => linked.map_err(failed("link", target)),
            }
        }
        _ => Err(failed("rename to", target)(error)),
    }
}

/// What stands at a target and goes to the Trash once the new one is whole.
pub(super) struct Replace<'a> {
    pub trash: &'a Trash,
    /// What it was when the choice was made.
    pub old: Identity,
}

impl Replace<'_> {
    /// Moves the old one to the Trash and calls `put`, which must record the
    /// new one once it is at `target`. If nothing was recorded, the new one
    /// did not arrive, and the old one is put back.
    pub(super) fn replacing<T>(
        &self,
        target: &Path,
        out: &mut Outcome,
        put: impl FnOnce(&mut Outcome) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let before = out.changes.len();
        let made = self.make_way(target, out);
        // Also after an error, if the old one had left by then.
        let trashed = out.changes.len() > before;
        let mark = out.changes.len();
        let done = made.and_then(|()| put(out));
        if trashed
            && out.changes.len() == mark
            && let Err(error) = take_back(before, out)
        {
            // Told as a problem too; an earlier error stays the reason.
            return done.and(Err(match errno(&error) {
                Some(Errno::EXIST) => Error::Exists(target.into()),
                _ => failed("restore", target)(error),
            }));
        }
        done
    }

    /// Moves it to the Trash, unless it is no longer what it was.
    fn make_way(&self, target: &Path, out: &mut Outcome) -> Result<(), Error> {
        match fs::symlink_metadata(target) {
            Ok(meta) if Identity::of(&meta) != self.old => Err(Error::Exists(target.into())),
            Ok(_) => self.trash.trash_into(target, &Control::default(), out),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(failed("look at", target)(error)),
        }
    }
}

/// Puts a finished temporary file in place, tells of it, and syncs the folder.
fn publish(
    temp: &Path,
    from: Option<&Path>,
    target: &Path,
    replace: Option<&Replace>,
    out: &mut Outcome,
) -> Result<(), Error> {
    let from = from.map(Path::to_path_buf);
    let path = target.to_path_buf();
    let id = Identity::at(temp);
    let put = |out: &mut Outcome| {
        let change = |id| Change::Created {
            from: from.clone(),
            path: path.clone(),
            id,
        };
        out.intend(&change(id))?;
        put_in_place(temp, target, &mut out.problems)?;
        out.done(change(Identity::at(target)))
    };
    let placed = match replace {
        Some(replace) => replace.replacing(target, out, put),
        None => put(out),
    };
    if let Err(error) = placed {
        // Gone already if it was put in place.
        discard(temp, &mut out.problems);
        return Err(error);
    }
    sync_dir(parent(target))
}

/// Writes a new file with `fill` and puts it at `target`. `fill` answers
/// whether to keep it.
fn write_file(
    from: Option<&Path>,
    target: &Path,
    replace: Option<&Replace>,
    out: &mut Outcome,
    fill: impl FnOnce(&File, &Path, &mut Vec<Problem>) -> Result<bool, Error>,
) -> Result<bool, Error> {
    let temp = temporary_name(parent(target));
    if let Some(from) = from {
        out.copying(from, target);
    }
    let file = gate(Op::Create, &temp)
        .and_then(|()| {
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
        })
        .map_err(failed("create a file in", parent(target)))?;
    // Held while we live, so that `leftovers` passes over it. Some
    // filesystems have no locks, and the file is as good without.
    let file = Locked::new(file);
    let _ = rustix::fs::flock(&*file, FlockOperation::NonBlockingLockExclusive);
    let filled = fill(&file, &temp, &mut out.problems).and_then(|keep| {
        if keep {
            gate(Op::Sync, &temp)
                .and_then(|()| file.sync_all())
                .map_err(failed("sync", target))?;
        }
        Ok(keep)
    });
    match filled {
        Ok(true) => publish(&temp, from, target, replace, out).map(|()| true),
        other => {
            discard(&temp, &mut out.problems);
            other
        }
    }
}

/// Adds a file that `write` fills. An existing `target` stays as it is.
#[cfg(test)]
pub fn place_new(
    target: &Path,
    control: &Control,
    write: impl FnOnce(&File) -> io::Result<()>,
) -> Outcome {
    let mut out = Outcome::default();
    let placed = control
        .checkpoint()
        .and_then(|()| refuse_taken(target))
        .and_then(|()| {
            write_file(None, target, None, &mut out, |file, _, _| {
                gate(Op::Write, target)
                    .and_then(|()| write(file))
                    .map_err(failed("write", target))?;
                Ok(true)
            })
        });
    out.error = placed.err();
    out
}

/// Errors with which `copy_file_range` says it cannot do this pair of files.
fn no_range_copy(error: &io::Error) -> bool {
    matches!(
        errno(error),
        Some(Errno::XDEV | Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL | Errno::PERM)
    )
}

/// Copies the first `length` bytes into the empty `to`. False if `from` turned
/// out to be shorter.
fn copy_data(
    from: &File,
    to: &File,
    length: u64,
    path: &Path,
    control: &Control,
) -> Result<bool, Error> {
    control.checkpoint()?;
    // A reflink is all or nothing, so any failure just means the long way.
    let cloned = gate(Op::Reflink, path).and_then(|()| Ok(rustix::fs::ioctl_ficlone(to, from)?));
    if cloned.is_ok() {
        control.add_bytes(length);
        return Ok(true);
    }
    let mut ranged = true;
    let mut buffer = Vec::new();
    let mut done = 0;
    while done < length {
        // Only the parts that hold data, so that holes stay holes.
        let data = match rustix::fs::seek(from, SeekFrom::Data(done)) {
            Ok(data) => data.min(length),
            Err(Errno::NXIO) => break,
            Err(_) => done,
        };
        let end = match rustix::fs::seek(from, SeekFrom::Hole(data)) {
            Ok(end) if end > data => end.min(length),
            _ => length,
        };
        control.add_bytes(data - done);
        done = data;
        while done < end {
            control.checkpoint()?;
            let want = (end - done).min(CHUNK) as usize;
            let mut copied = 0;
            if ranged {
                let (mut at_from, mut at_to) = (done, done);
                let result = gate(Op::RangeCopy, path).and_then(|()| {
                    Ok(rustix::fs::copy_file_range(
                        from,
                        Some(&mut at_from),
                        to,
                        Some(&mut at_to),
                        want,
                    )?)
                });
                match result {
                    Ok(n) => copied = n,
                    Err(error) if no_range_copy(&error) => {}
                    Err(error) => return Err(failed("copy", path)(error)),
                }
                // Nothing moved: read and write tell the end of the file apart.
                ranged = copied > 0;
            }
            if !ranged {
                if buffer.is_empty() {
                    buffer = vec![0; length.min(CHUNK) as usize];
                }
                copied = gate(Op::Read, path)
                    .and_then(|()| from.read_at(&mut buffer[..want], done))
                    .map_err(failed("read", path))?;
                if copied == 0 {
                    return Ok(false);
                }
                gate(Op::Write, path)
                    .and_then(|()| to.write_all_at(&buffer[..copied], done))
                    .map_err(failed("write the copy of", path))?;
            }
            done += copied as u64;
            control.add_bytes(copied as u64);
        }
    }
    control.add_bytes(length - done);
    // For a hole at the end.
    gate(Op::Write, path)
        .and_then(|()| to.set_len(length))
        .map_err(failed("write the copy of", path))?;
    Ok(true)
}

/// Notes what could not be kept. A full or failing disk ends the step.
fn kept(
    result: io::Result<()>,
    what: &str,
    path: &Path,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    let Err(error) = result else {
        return Ok(());
    };
    if matches!(
        errno(&error),
        Some(Errno::NOSPC | Errno::DQUOT | Errno::IO | Errno::ROFS)
    ) {
        return Err(failed("set the attributes of the copy of", path)(error));
    }
    problems.push(Problem {
        path: path.into(),
        kind: ProblemKind::NotKept(format!("{what}: {error}")),
    });
    Ok(())
}

/// The value of a list or attribute, whose size `query` tells.
fn sized(
    query: impl Fn() -> rustix::io::Result<usize>,
    read: impl Fn(&mut [u8]) -> rustix::io::Result<usize>,
) -> rustix::io::Result<Vec<u8>> {
    loop {
        let size = query()?;
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut buffer = vec![0; size];
        match read(&mut buffer) {
            Ok(n) => {
                buffer.truncate(n);
                return Ok(buffer);
            }
            // It grew in between.
            Err(Errno::RANGE) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Attributes (ACLs are two of them), group, mode and times, in the order in
/// which none undoes another.
pub(super) fn copy_meta(
    source: &Path,
    meta: &Metadata,
    target: &Path,
    problems: &mut Vec<Problem>,
) -> Result<(), Error> {
    let names = sized(
        || rustix::fs::llistxattr_query(source),
        |buffer| rustix::fs::llistxattr(source, buffer),
    );
    match names {
        Ok(names) => {
            for name in names.split(|&b| b == 0).filter(|name| !name.is_empty()) {
                let value = sized(
                    || rustix::fs::lgetxattr_query(source, name),
                    |buffer| rustix::fs::lgetxattr(source, name, buffer),
                );
                let copied = value.map_err(io::Error::from).and_then(|value| {
                    gate(Op::SetAttr, target)?;
                    let flags = XattrFlags::empty();
                    Ok(rustix::fs::lsetxattr(target, name, &value, flags)?)
                });
                let what = format!("attribute {}", String::from_utf8_lossy(name));
                kept(copied, &what, source, problems)?;
            }
        }
        Err(Errno::OPNOTSUPP) => {}
        Err(error) => kept(Err(error.into()), "attributes", source, problems)?,
    }
    let now = lstat(target)?;
    let mut mode = meta.mode() & 0o7777;
    if now.gid() != meta.gid() {
        let set = gate(Op::SetAttr, target)
            .and_then(|()| std::os::unix::fs::lchown(target, None, Some(meta.gid())));
        if set.is_err() {
            mode &= !0o2000;
        }
        kept(set, "group", source, problems)?;
    }
    if now.uid() != meta.uid() {
        // A set-user-id program of another must not become one of ours.
        mode &= !0o6000;
        let error = io::Error::other("the copy is ours");
        kept(Err(error), "owner", source, problems)?;
    }
    if !meta.is_symlink() {
        let set = gate(Op::SetAttr, target)
            .and_then(|()| fs::set_permissions(target, fs::Permissions::from_mode(mode)));
        kept(set, "mode", source, problems)?;
    }
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec() as _,
        },
        last_modification: Timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec() as _,
        },
    };
    let set = gate(Op::SetAttr, target).and_then(|()| {
        Ok(rustix::fs::utimensat(
            CWD,
            target,
            &times,
            AtFlags::SYMLINK_NOFOLLOW,
        )?)
    });
    kept(set, "times", source, problems)
}

/// Whether a file looks the same as before. `ctime` also catches a write that
/// put the old time back, but a second name removed changes it too.
fn unchanged(before: &Metadata, now: &Metadata) -> bool {
    Identity::of(before) == Identity::of(now)
        && (before.nlink() > 1
            || (before.ctime(), before.ctime_nsec()) == (now.ctime(), now.ctime_nsec()))
}

/// The only unlink of a user's file outside a Trash folder (`purge` deletes
/// what is in one): the source of a move across filesystems, once `copy` is
/// complete and synced. `seen` is the source as it was copied.
pub(super) fn remove_moved_source(
    source: &Path,
    seen: &Metadata,
    copy: &Path,
) -> Result<(), Error> {
    let now = lstat(source)?;
    let there = lstat(copy)?;
    let complete = there.file_type() == now.file_type()
        && (there.dev(), there.ino()) != (now.dev(), now.ino())
        && if now.is_symlink() {
            fs::read_link(source).ok() == fs::read_link(copy).ok()
        } else {
            now.is_file() && there.len() == now.len()
        };
    if !complete || !unchanged(seen, &now) {
        let why = if complete {
            "it changed after it was copied"
        } else {
            "the copy is not complete"
        };
        return Err(failed("remove", source)(io::Error::other(why)));
    }
    gate(Op::Unlink, source)
        .and_then(|()| fs::remove_file(source))
        .map_err(failed("remove", source))
}

/// A source that was copied, and where.
pub(super) struct Copied {
    pub source: PathBuf,
    meta: Metadata,
    target: PathBuf,
}

/// The copying of one step.
pub(super) struct Walk<'a> {
    pub control: &'a Control,
    pub out: &'a mut Outcome,
    /// What makes way for the next file or link.
    pub replace: Option<Replace<'a>>,
    /// Sources that are not copied.
    pub skip: Option<&'a HashSet<PathBuf>>,
    /// Files with more than one name, by their first copy.
    links: HashMap<(u64, u64), (Identity, PathBuf)>,
    /// Folders made here, which must never be read as sources.
    made: HashSet<(u64, u64)>,
    pub files: Vec<Copied>,
    /// Every folder after those inside it.
    pub folders: Vec<Copied>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(control: &'a Control, out: &'a mut Outcome) -> Walk<'a> {
        Walk {
            control,
            out,
            replace: None,
            skip: None,
            links: HashMap::new(),
            made: HashSet::new(),
            files: Vec::new(),
            folders: Vec::new(),
        }
    }

    pub(super) fn skips(&self, source: &Path) -> bool {
        self.skip.is_some_and(|skip| skip.contains(source))
    }

    pub(super) fn entry(&mut self, source: &Path, target: &Path) -> Result<(), Error> {
        self.control.checkpoint()?;
        if self.skips(source) {
            self.control.add_item();
            return Ok(());
        }
        let meta = lstat(source)?;
        let kind = meta.file_type();
        if kind.is_dir() {
            self.folder(source, &meta, target)?;
        } else if kind.is_file() || kind.is_symlink() {
            let placed = if kind.is_symlink() {
                self.link(source, &meta, target)?;
                true
            } else {
                self.file(source, &meta, target)?
            };
            if placed {
                self.files.push(Copied {
                    source: source.into(),
                    meta,
                    target: target.into(),
                });
            }
        } else {
            self.problem(source, ProblemKind::Skipped);
        }
        self.control.add_item();
        Ok(())
    }

    fn problem(&mut self, path: &Path, kind: ProblemKind) {
        self.out.problems.push(Problem {
            path: path.into(),
            kind,
        });
    }

    fn folder(&mut self, source: &Path, meta: &Metadata, target: &Path) -> Result<(), Error> {
        if self.made.contains(&(meta.dev(), meta.ino())) {
            return Err(Error::IntoItself(source.into()));
        }
        let mut names = fs::read_dir(source)
            .and_then(|entries| {
                entries
                    .map(|entry| Ok(entry?.file_name()))
                    .collect::<io::Result<Vec<_>>>()
            })
            .map_err(failed("read", source))?;
        names.sort();
        self.out.intend(&Change::CreatedDir {
            path: target.into(),
            id: Identity::default(),
        })?;
        // Ours alone until it is full; its own mode comes last.
        gate(Op::Mkdir, target)
            .and_then(|()| fs::DirBuilder::new().mode(0o700).create(target))
            .map_err(|error| match error.kind() {
                io::ErrorKind::AlreadyExists => Error::Exists(target.into()),
                _ => failed("create", target)(error),
            })?;
        let change = self.out.changes.len();
        self.out.done(Change::CreatedDir {
            path: target.into(),
            id: Identity::at(target),
        })?;
        let made = lstat(target)?;
        self.made.insert((made.dev(), made.ino()));
        let filled = sync_dir(parent(target)).and_then(|()| {
            names
                .iter()
                .try_for_each(|name| self.entry(&source.join(name), &target.join(name)))
        });
        // Also after a failure, so that what is there looks like the source.
        let finished =
            copy_meta(source, meta, target, &mut self.out.problems).and_then(|()| sync_dir(target));
        if let Change::CreatedDir { id, .. } = &mut self.out.changes[change] {
            *id = Identity::at(target);
        }
        filled.and(finished)?;
        self.folders.push(Copied {
            source: source.into(),
            meta: meta.clone(),
            target: target.into(),
        });
        Ok(())
    }

    fn file(&mut self, source: &Path, meta: &Metadata, target: &Path) -> Result<bool, Error> {
        let key = (meta.dev(), meta.ino());
        let first_name = meta.nlink() > 1 && self.replace.is_none();
        if first_name && self.link_again(source, meta, target)? {
            return Ok(true);
        }
        // Not blocking, in case it has become a pipe since we looked.
        let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32;
        let from = File::options()
            .read(true)
            .custom_flags(flags)
            .open(source)
            .map_err(failed("open", source))?;
        let before = from.metadata().map_err(failed("look at", source))?;
        if !before.is_file() || (before.dev(), before.ino()) != key {
            self.problem(source, ProblemKind::SourceChanged);
            return Ok(false);
        }
        let control = self.control;
        let (replace, out) = (self.replace.as_ref(), &mut *self.out);
        let placed = write_file(Some(source), target, replace, out, |to, temp, problems| {
            let whole = copy_data(&from, to, before.len(), source, control)?;
            if whole {
                copy_meta(source, &before, temp, problems)?;
            }
            let after = from.metadata().map_err(failed("look at", source))?;
            let same = whole
                && Identity::of(&before) == Identity::of(&after)
                && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec());
            if !same {
                problems.push(Problem {
                    path: source.into(),
                    kind: ProblemKind::SourceChanged,
                });
            }
            Ok(same)
        })?;
        if placed && meta.nlink() > 1 {
            self.links
                .insert(key, (Identity::of(meta), target.to_path_buf()));
        }
        Ok(placed)
    }

    /// Gives an earlier copy of the same file its second name. False where
    /// that cannot be done, and the file is copied instead.
    fn link_again(&mut self, source: &Path, meta: &Metadata, target: &Path) -> Result<bool, Error> {
        let Some((seen, first)) = self.links.get(&(meta.dev(), meta.ino())) else {
            return Ok(false);
        };
        if *seen != Identity::of(meta) {
            return Ok(false);
        }
        self.out.intend(&Change::Created {
            from: Some(source.into()),
            path: target.into(),
            id: Identity::at(first),
        })?;
        match gate(Op::Link, target).and_then(|()| fs::hard_link(first, target)) {
            Ok(()) => {}
            Err(error) => {
                return match errno(&error) {
                    Some(Errno::EXIST) => Err(Error::Exists(target.into())),
                    Some(Errno::PERM | Errno::NOSYS | Errno::OPNOTSUPP | Errno::MLINK) => Ok(false),
                    _ => Err(failed("link", target)(error)),
                };
            }
        }
        self.control.add_bytes(meta.len());
        self.out.done(Change::Created {
            from: Some(source.into()),
            path: target.into(),
            id: Identity::at(target),
        })?;
        sync_dir(parent(target))?;
        Ok(true)
    }

    fn link(&mut self, source: &Path, meta: &Metadata, target: &Path) -> Result<(), Error> {
        let points_to = fs::read_link(source).map_err(failed("read", source))?;
        let temp = temporary_name(parent(target));
        gate(Op::Symlink, &temp)
            .and_then(|()| std::os::unix::fs::symlink(&points_to, &temp))
            .map_err(failed("create a link in", parent(target)))?;
        if let Err(error) = copy_meta(source, meta, &temp, &mut self.out.problems) {
            discard(&temp, &mut self.out.problems);
            return Err(error);
        }
        publish(&temp, Some(source), target, self.replace.as_ref(), self.out)?;
        self.control.add_bytes(meta.len());
        Ok(())
    }
}

/// Counts what there is to do, and refuses a source that holds the target's
/// folder, which a bind mount can bring about.
fn survey(
    path: &Path,
    meta: &Metadata,
    folder: (u64, u64),
    control: &Control,
) -> Result<(), Error> {
    control.checkpoint()?;
    let bytes = if meta.is_file() || meta.is_symlink() {
        meta.len()
    } else {
        0
    };
    control.expect(1, bytes);
    if !meta.is_dir() {
        return Ok(());
    }
    if (meta.dev(), meta.ino()) == folder {
        return Err(Error::IntoItself(path.into()));
    }
    for entry in fs::read_dir(path).map_err(failed("read", path))? {
        let path = entry.map_err(failed("read", path))?.path();
        survey(&path, &lstat(&path)?, folder, control)?;
    }
    Ok(())
}

/// Copies `source` to the free name `target`, and answers what a move would
/// then have to remove.
fn copy_into<'a>(
    source: &Path,
    target: &Path,
    control: &'a Control,
    out: &'a mut Outcome,
) -> Result<Walk<'a>, Error> {
    control.checkpoint()?;
    let meta = lstat(source)?;
    refuse_taken(target)?;
    refuse_into_itself(source, &meta, target)?;
    let folder = parent(target);
    let folder = fs::metadata(folder).map_err(failed("open", folder))?;
    survey(source, &meta, (folder.dev(), folder.ino()), control)?;
    let mut walk = Walk::new(control, out);
    walk.entry(source, target)?;
    Ok(walk)
}

/// Copies one file or link.
#[cfg(test)]
pub fn copy_file(source: &Path, target: &Path, control: &Control) -> Outcome {
    let source = plain(source);
    if fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_dir()) {
        let error = io::Error::from(io::ErrorKind::IsADirectory);
        return Outcome {
            error: Some(failed("copy as a file", &source)(error)),
            ..Outcome::default()
        };
    }
    copy_tree(&source, target, control)
}

/// Copies a file, link or folder with all it holds. It stops at the first
/// failure; what was copied by then is whole and told.
#[cfg(test)]
pub fn copy_tree(source: &Path, target: &Path, control: &Control) -> Outcome {
    let mut out = Outcome::default();
    let error = copy_into(&plain(source), &plain(target), control, &mut out).err();
    out.error = error;
    out
}

/// Moves a file, link or folder to the free name `target`.
#[cfg(test)]
pub fn move_entry(source: &Path, target: &Path, control: &Control) -> Outcome {
    let mut out = Outcome::default();
    let error = move_into(&plain(source), &plain(target), control, &mut out).err();
    out.error = error;
    out
}

/// Moves by renaming, replacing nothing. False where that cannot be done and
/// the entry has to be copied.
pub(super) fn rename_entry(source: &Path, target: &Path, out: &mut Outcome) -> Result<bool, Error> {
    let change = Change::Moved {
        from: source.into(),
        path: target.into(),
        id: Identity::at(source),
    };
    out.intend(&change)?;
    let renamed = gate(Op::Rename, target).and_then(|()| {
        Ok(rustix::fs::renameat_with(
            CWD,
            source,
            CWD,
            target,
            RenameFlags::NOREPLACE,
        )?)
    });
    let Err(error) = renamed else {
        out.done(change)?;
        sync_dir(parent(target))?;
        sync_dir(parent(source))?;
        return Ok(true);
    };
    match errno(&error) {
        Some(Errno::EXIST) => Err(Error::Exists(target.into())),
        // Another filesystem, or one that cannot rename without replacing.
        Some(Errno::XDEV | Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => Ok(false),
        _ => Err(failed("move", source)(error)),
    }
}

/// Whether a mode change would take the set-group-ID bit along: Linux drops it
/// for a file of a group the caller is not in.
fn loses_setgid(mode: u32, group: u32) -> bool {
    mode & 0o2000 != 0
        && group != rustix::process::getegid().as_raw()
        && !rustix::process::getgroups()
            .is_ok_and(|groups| groups.iter().any(|own| own.as_raw() == group))
}

/// Gives the file at `path` the mode `new` makes of its own, if it is still
/// `id`; `None` from `new` means it is not as expected. The file is held open
/// without following a link, so that the one looked at is the one changed. The
/// inner error is why it was left as it is, the outer one ends the step.
pub(super) fn change_mode(
    path: &Path,
    id: Identity,
    new: impl FnOnce(u32) -> Option<u32>,
    out: &mut Outcome,
) -> Result<Result<(), Why>, Error> {
    let held = File::options()
        .read(true)
        .custom_flags((OFlags::PATH | OFlags::NOFOLLOW).bits() as i32)
        .open(path)
        .and_then(|file| Ok((file.metadata()?, file)));
    let (meta, file) = match held {
        Ok(held) => held,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Err(Why::Missing)),
        Err(error) => return Ok(Err(Why::Failed(error.to_string()))),
    };
    let now = Identity::of(&meta);
    let same = if meta.is_dir() {
        (now.device, now.inode) == (id.device, id.inode)
    } else {
        now == id
    };
    if !same || meta.file_type().is_symlink() {
        return Ok(Err(Why::Changed));
    }
    let from = meta.mode() & 0o7777;
    let Some(to) = new(from) else {
        return Ok(Err(Why::Changed));
    };
    if to == from {
        return Ok(Ok(()));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Ok(Err(Why::Failed("it belongs to another user".into())));
    }
    if loses_setgid(from, meta.gid()) {
        let why = "its set-group-ID bit would be lost, as you are not in its group";
        return Ok(Err(Why::Failed(why.into())));
    }
    let change = |to| Change::Mode {
        path: path.into(),
        id: now,
        from,
        to,
    };
    out.intend(&change(to))?;
    // The only way to change the file held, and not what has its name now.
    let same_file = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let set = gate(Op::SetAttr, path)
        .and_then(|()| fs::set_permissions(&same_file, fs::Permissions::from_mode(to)))
        .and_then(|()| file.metadata());
    let kept = match set {
        Ok(meta) => meta.mode() & 0o7777,
        Err(error) => return Ok(Err(Why::Failed(error.to_string()))),
    };
    if kept == from {
        let why = "the drive does not keep permissions";
        return Ok(Err(Why::Failed(why.into())));
    }
    out.done(change(kept))?;
    // Not all can be opened to be synced; the journal tells of those.
    if (meta.is_file() || meta.is_dir())
        && let Ok(open) = File::open(&same_file)
    {
        gate(Op::Sync, path)
            .and_then(|()| open.sync_all())
            .map_err(failed("sync", path))?;
    }
    Ok(Ok(()))
}

/// Makes an empty folder at the free name `path`.
pub(super) fn new_folder_into(
    path: &Path,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    control.checkpoint()?;
    let change = |id| Change::CreatedDir {
        path: path.into(),
        id,
    };
    out.intend(&change(Identity::default()))?;
    gate(Op::Mkdir, path)
        .and_then(|()| fs::create_dir(path))
        .map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => Error::Exists(path.into()),
            _ => failed("create", path)(error),
        })?;
    out.done(change(Identity::at(path)))?;
    sync_dir(parent(path))
}

pub(super) fn move_into(
    source: &Path,
    target: &Path,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    control.checkpoint()?;
    let meta = lstat(source)?;
    refuse_taken(target)?;
    refuse_into_itself(source, &meta, target)?;
    if rename_entry(source, target, out)? {
        control.expect(1, 0);
        control.add_item();
        return Ok(());
    }
    // Everything is copied before anything is removed.
    let Walk { files, folders, .. } = copy_into(source, target, control, out)?;
    let removed = remove_sources(&files, &folders, control, out);
    let mut emptied: Vec<&Path> = files
        .iter()
        .chain(&folders)
        .map(|copied| parent(&copied.source))
        .collect();
    emptied.sort();
    emptied.dedup();
    let synced = emptied
        .into_iter()
        .filter(|folder| folder.exists())
        .try_for_each(sync_dir);
    removed.and(synced)
}

pub(super) fn remove_sources(
    files: &[Copied],
    folders: &[Copied],
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    for copied in files {
        control.checkpoint()?;
        let change = Change::RemovedSource {
            path: copied.source.clone(),
            copy: copied.target.clone(),
            id: Identity::of(&copied.meta),
        };
        out.intend(&change)?;
        if let Err(error) = remove_moved_source(&copied.source, &copied.meta, &copied.target) {
            out.problems.push(Problem {
                path: copied.source.clone(),
                kind: ProblemKind::SourceKept(error.to_string()),
            });
            return Err(error);
        }
        out.done(change)?;
    }
    for copied in folders {
        control.checkpoint()?;
        let change = Change::RemovedDir {
            path: copied.source.clone(),
            copy: copied.target.clone(),
            id: Identity::of(&copied.meta),
            mode: copied.meta.mode() & 0o7777,
        };
        out.intend(&change)?;
        // Only an empty folder goes: what was skipped or added keeps it.
        let removed = gate(Op::Rmdir, &copied.source).and_then(|()| fs::remove_dir(&copied.source));
        match removed {
            Ok(()) => out.done(change)?,
            Err(error) => out.problems.push(Problem {
                path: copied.source.clone(),
                kind: ProblemKind::SourceKept(error.to_string()),
            }),
        }
    }
    Ok(())
}

/// Temporary files and staging folders in `folder` that no living process
/// holds. They are only listed: removing them is for the user to decide.
pub fn leftovers(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if !name.starts_with(PREFIX.as_bytes()) || !name.ends_with(SUFFIX.as_bytes()) {
            continue;
        }
        let kind = entry.file_type()?;
        let held = (kind.is_file() || kind.is_dir())
            && File::options()
                .read(true)
                .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
                .open(entry.path())
                .is_ok_and(|file| {
                    let file = Locked::new(file);
                    rustix::fs::flock(&*file, FlockOperation::NonBlockingLockExclusive)
                        == Err(Errno::WOULDBLOCK)
                });
        if !held {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(any(test, debug_assertions))]
pub mod inject {
    use std::cell::RefCell;
    use std::io;
    use std::path::Path;

    use rustix::io::Errno;

    use super::Op;

    type Hook = Box<dyn FnMut(Op, &Path) -> Option<Errno>>;

    thread_local!(static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) });

    pub struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            HOOK.set(None);
        }
    }

    /// Runs `hook` before every call of this thread; an answer fails the call.
    pub fn set(hook: impl FnMut(Op, &Path) -> Option<Errno> + 'static) -> Guard {
        HOOK.set(Some(Box::new(hook)));
        Guard
    }

    pub fn check(op: Op, path: &Path) -> io::Result<()> {
        HOOK.with_borrow_mut(|hook| match hook.as_mut().and_then(|hook| hook(op, path)) {
            Some(errno) => Err(errno.into()),
            None => Ok(()),
        })
    }
}
