//! Takes a step back, runs it again, and keeps the history of the session.
//!
//! Undo goes through the changes of a step newest first. Before each one the
//! identity recorded then is compared with what is there now: what changed, is
//! gone or whose old name is taken is left as it is and named. Nothing is
//! replaced: every way back is one of the no-replace calls of `fs` and `trash`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rustix::io::Errno;

use super::fs::{
    Op, change_mode, copy_meta, errno, failed, gate, lstat, move_into, new_folder_into, parent,
    plain, remove_moved_source, sync_dir,
};
use super::journal::Journal;
use super::pack::{Kind as PackKind, pack_into};
use super::plan::{Choice, Clash, Kind, Mode, Plan, Side, plan};
use super::rename_many::{Pair, net, rename_all};
use super::run::{Report, run};
use super::trash::{Item, NAME_MAX, Trash, numbered, put_back, take_out};
use super::unpack::unpack_into;
use super::{Change, Control, Error, Identity, Outcome, Problem, ProblemKind};
use crate::same::{Spares, still_spare};

/// Why a change was not taken back.
#[derive(Clone, Debug, PartialEq)]
pub enum Why {
    /// It is not what the step left there.
    Changed,
    Missing,
    /// Where it was is in use.
    Taken,
    /// A folder the step made now holds something.
    NotEmpty,
    /// Its way back needs what was deleted from the Trash for good.
    Purged,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Left {
    pub path: PathBuf,
    pub why: Why,
}

/// What an undo did.
#[derive(Debug, Default)]
pub struct Undone {
    pub outcome: Outcome,
    pub left: Vec<Left>,
    /// Of the step, what a cancelled undo has not come to.
    remaining: Vec<Change>,
    renewed: Renewed,
    /// What is another file or folder now than the one it was before the undo.
    moved: Renewed,
}

impl Undone {
    pub fn complete(&self) -> bool {
        self.left.is_empty() && self.outcome.error.is_none()
    }
}

/// What came back as a new file or folder, as a move across filesystems does:
/// earlier steps must know it by its new identity.
#[derive(Debug, Default)]
struct Renewed {
    files: HashMap<Identity, Identity>,
    folders: HashMap<(u64, u64), (u64, u64)>,
}

impl Renewed {
    /// What a redo made anew: what is at a path now, in place of what was
    /// there when the step was first run.
    fn remade(before: &[Change], after: &[Change]) -> Renewed {
        let placed = |change: &Change| match change {
            Change::CreatedDir { path, id } => Some((path.clone(), *id, true)),
            Change::Created { path, id, .. } | Change::Moved { path, id, .. } => {
                Some((path.clone(), *id, false))
            }
            Change::RemovedSource { .. }
            | Change::RemovedDir { .. }
            | Change::Trashed { .. }
            | Change::Mode { .. } => None,
        };
        let old: HashMap<PathBuf, Identity> = before
            .iter()
            .filter_map(placed)
            .map(|(path, id, _)| (path, id))
            .collect();
        let mut renewed = Renewed::default();
        for (path, new, folder) in after.iter().filter_map(placed) {
            let Some(old) = old.get(&path) else {
                continue;
            };
            if folder {
                let folders = &mut renewed.folders;
                folders.insert((old.device, old.inode), (new.device, new.inode));
            } else {
                renewed.files.insert(*old, new);
            }
        }
        renewed
    }

    /// Adds what was copied and then removed, as a move across filesystems
    /// does: what was at the source is now its copy. A folder that was merged
    /// into one already there is not that one.
    fn copied(&mut self, changes: &[Change]) {
        let made: HashMap<&Path, Identity> = changes
            .iter()
            .filter_map(|change| match change {
                Change::Created { path, id, .. } | Change::CreatedDir { path, id } => {
                    Some((path.as_path(), *id))
                }
                _ => None,
            })
            .collect();
        for change in changes {
            match change {
                Change::RemovedSource { copy, id, .. } => {
                    if let Some(&new) = made.get(copy.as_path()) {
                        self.files.insert(*id, new);
                    }
                }
                Change::RemovedDir { copy, id, .. } => {
                    if let Some(new) = made.get(copy.as_path()) {
                        let folders = &mut self.folders;
                        folders.insert((id.device, id.inode), (new.device, new.inode));
                    }
                }
                _ => {}
            }
        }
    }

    /// The steps that hold on to what they are to change.
    fn steps(&self, steps: &mut [Step]) {
        for step in steps {
            match &mut step.action {
                Action::Permissions { items, .. } => {
                    items.iter_mut().for_each(|(_, id)| self.renew(id));
                }
                Action::RenameMany { pairs, .. } => {
                    pairs.iter_mut().for_each(|pair| self.renew(&mut pair.id));
                }
                Action::Spares { groups } => {
                    for group in groups {
                        let members = group.kept.iter_mut().chain(&mut group.spares);
                        members.for_each(|member| self.renew(&mut member.id));
                    }
                }
                _ => {}
            }
        }
    }

    fn apply(&self, change: &mut Change) {
        let id = match change {
            Change::CreatedDir { id, .. }
            | Change::Created { id, .. }
            | Change::Moved { id, .. }
            | Change::RemovedSource { id, .. }
            | Change::RemovedDir { id, .. }
            | Change::Trashed { id, .. }
            | Change::Mode { id, .. } => id,
        };
        self.renew(id);
    }

    fn renew(&self, id: &mut Identity) {
        if let Some(new) = self.files.get(id) {
            *id = *new;
        } else if let Some(&(device, inode)) = self.folders.get(&(id.device, id.inode)) {
            (id.device, id.inode) = (device, inode);
        }
    }
}

/// A folder to be given its mode, and its time if it was made again, once
/// nothing more goes in or out.
struct Finish {
    path: PathBuf,
    folder: (u64, u64),
    mode: u32,
    mtime: Option<(i64, i64)>,
}

struct Undo<'a> {
    changes: &'a [Change],
    trash: &'a Trash,
    control: &'a Control,
    out: Outcome,
    left: Vec<Left>,
    renewed: Renewed,
    /// Copies that went back to their source, or must stay because it could
    /// not: their `Created` is dealt with.
    consumed: HashSet<usize>,
    /// Sources made again, for the other names of a file.
    restored: HashMap<Identity, PathBuf>,
    finish: Vec<Finish>,
}

fn look(path: &Path) -> Result<Metadata, Why> {
    fs::symlink_metadata(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => Why::Missing,
        _ => Why::Failed(error.to_string()),
    })
}

/// Whether `path` still holds what the step left. A folder is the same one
/// whatever has gone in or out of it.
pub(super) fn same(path: &Path, id: Identity) -> Result<Metadata, Why> {
    let meta = look(path)?;
    let now = Identity::of(&meta);
    let same = if meta.is_dir() {
        (now.device, now.inode) == (id.device, id.inode)
    } else {
        now == id
    };
    if same { Ok(meta) } else { Err(Why::Changed) }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    gate(Op::SetAttr, path)?;
    fs::set_permissions(path, Permissions::from_mode(mode))
}

fn set_mtime(path: &Path, (seconds, nanos): (i64, i64)) -> io::Result<()> {
    gate(Op::SetAttr, path)?;
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let time = if seconds < 0 {
        SystemTime::UNIX_EPOCH - whole
    } else {
        SystemTime::UNIX_EPOCH + whole
    } + Duration::from_nanos(nanos as u64);
    File::open(path)?.set_modified(time)
}

impl Undo<'_> {
    fn leave(&mut self, path: &Path, why: Why) {
        self.left.push(Left {
            path: path.into(),
            why,
        });
    }

    fn failed(&mut self, path: &Path, error: Error) {
        let why = match error {
            Error::Exists(_) => Why::Taken,
            error => Why::Failed(error.to_string()),
        };
        self.leave(path, why);
    }

    /// Opens the folders the step made that are not writable, so that what is
    /// in them can go.
    fn unlock(&mut self) {
        for change in self.changes {
            let Change::CreatedDir { path, id } = change else {
                continue;
            };
            let Ok(meta) = same(path, *id) else {
                continue;
            };
            let mode = meta.mode() & 0o7777;
            if meta.is_dir() && mode & 0o300 != 0o300 && set_mode(path, mode | 0o700).is_ok() {
                self.finish.push(Finish {
                    path: path.clone(),
                    folder: (meta.dev(), meta.ino()),
                    mode,
                    mtime: None,
                });
            }
        }
    }

    /// The newest first, so that a folder made again gets its mode and time
    /// after those inside it.
    fn finish(&mut self) {
        for finish in std::mem::take(&mut self.finish).into_iter().rev() {
            let path = &finish.path;
            let still = fs::symlink_metadata(path)
                .is_ok_and(|meta| meta.is_dir() && (meta.dev(), meta.ino()) == finish.folder);
            if !still {
                continue;
            }
            let set = finish
                .mtime
                .map_or(Ok(()), |mtime| set_mtime(path, mtime))
                .and_then(|()| set_mode(path, finish.mode));
            if let Err(error) = set {
                self.out.problems.push(Problem {
                    path: path.clone(),
                    kind: ProblemKind::NotKept(format!("mode and time: {error}")),
                });
            }
        }
    }

    /// Takes back the change at `index`. An error means cancelled.
    fn change(&mut self, index: usize) -> Result<(), Error> {
        let changes = self.changes;
        match &changes[index] {
            Change::Created { path, id, .. } => {
                if self.consumed.contains(&index) {
                    return Ok(());
                }
                if let Err(why) = same(path, *id) {
                    self.leave(path, why);
                    return Ok(());
                }
                match self.trash.trash_into(path, self.control, &mut self.out) {
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(error) => self.failed(path, error),
                    Ok(()) => {}
                }
            }
            Change::CreatedDir { path, id } => self.remove_folder(path, *id),
            Change::Moved { from, path, id } => {
                if let Err(why) = same(path, *id) {
                    self.leave(path, why);
                    return Ok(());
                }
                match move_into(path, from, self.control, &mut self.out) {
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(Error::Exists(_)) => self.leave(from, Why::Taken),
                    Err(error) => self.failed(path, error),
                    Ok(()) => {}
                }
            }
            Change::Trashed {
                from,
                path,
                info,
                id,
            } => {
                if let Err(why) = same(path, *id) {
                    // Told by where it was, which the user knows.
                    self.leave(from, why);
                    return Ok(());
                }
                if let Err(error) = take_out(path, from, info, &mut self.out) {
                    self.failed(from, error);
                }
            }
            Change::RemovedSource { path, copy, id } => self.bring_back(index, path, copy, *id)?,
            Change::RemovedDir {
                path,
                copy,
                id,
                mode,
            } => self.make_again(path, copy, *id, *mode),
            Change::Mode { path, id, from, to } => {
                let old = |now| (now == *to).then_some(*from);
                match change_mode(path, *id, old, &mut self.out) {
                    Ok(Ok(())) => {}
                    Ok(Err(why)) => self.leave(path, why),
                    Err(error) => self.failed(path, error),
                }
            }
        }
        Ok(())
    }

    /// Only an empty folder goes.
    fn remove_folder(&mut self, path: &Path, id: Identity) {
        let mode = match same(path, id) {
            Err(why) => return self.leave(path, why),
            Ok(meta) if !meta.is_dir() => return self.leave(path, Why::Changed),
            Ok(meta) => meta.mode() & 0o7777,
        };
        // Only in the journal: there is nothing to take back about it.
        let change = Change::RemovedDir {
            path: path.into(),
            copy: PathBuf::new(),
            id,
            mode,
        };
        if let Err(error) = self.out.intend(&change) {
            return self.failed(path, error);
        }
        let removed = gate(Op::Rmdir, path).and_then(|()| fs::remove_dir(path));
        match removed {
            Ok(()) => {
                let told = self.out.write_down(true, &change);
                if let Err(error) = told.and_then(|()| sync_dir(parent(path))) {
                    self.failed(path, error);
                }
            }
            Err(error) if errno(&error) == Some(Errno::NOTEMPTY) => {
                self.leave(path, Why::NotEmpty);
            }
            Err(error) => self.leave(path, Why::Failed(error.to_string())),
        }
    }

    /// The source of a move across filesystems: moved back from its copy.
    fn bring_back(
        &mut self,
        index: usize,
        path: &Path,
        copy: &Path,
        id: Identity,
    ) -> Result<(), Error> {
        let created = self.changes[..index]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, change)| match change {
                Change::Created { path, id, .. } if path == copy => Some((at, *id)),
                _ => None,
            });
        let Some((at, copied)) = created else {
            self.leave(path, Why::Failed("its copy is not known".into()));
            return Ok(());
        };
        // Back or not, the copy is not to go to the Trash on its own.
        self.consumed.insert(at);
        let meta = match same(copy, copied) {
            Ok(meta) => meta,
            Err(why) => {
                self.leave(copy, why);
                return Ok(());
            }
        };
        if fs::symlink_metadata(path).is_ok() {
            self.leave(path, Why::Taken);
            return Ok(());
        }
        // Where a rename brought the first name back, this one is the same
        // file still and a rename does for it too.
        let apart = |first: &&PathBuf| {
            fs::symlink_metadata(first)
                .is_ok_and(|first| (first.dev(), first.ino()) != (meta.dev(), meta.ino()))
        };
        let back = match self.restored.get(&id).filter(apart) {
            // Another name of a file that is back already.
            Some(first) => gate(Op::Link, path)
                .and_then(|()| fs::hard_link(first, path))
                .map_err(failed("link", path))
                .and_then(|()| remove_moved_source(copy, &meta, path))
                .and_then(|()| sync_dir(parent(path))),
            None => move_into(copy, path, self.control, &mut self.out),
        };
        // Cancelled between putting the file back and removing the copy:
        // finish, or it would be in both places.
        let back = match back {
            Err(Error::Cancelled) if self.put_in_place(path) => {
                remove_moved_source(copy, &meta, path).and_then(|()| sync_dir(parent(copy)))
            }
            Err(Error::Cancelled) => {
                self.consumed.remove(&at);
                return Err(Error::Cancelled);
            }
            back => back,
        };
        match back {
            Err(error) => self.failed(path, error),
            Ok(()) => self.moved_back(path, copy, id),
        }
        Ok(())
    }

    /// Whether this undo has put a new file at `path`.
    fn put_in_place(&self, path: &Path) -> bool {
        self.out
            .changes
            .iter()
            .any(|change| matches!(change, Change::Created { path: at, .. } if at == path))
    }

    fn moved_back(&mut self, path: &Path, copy: &Path, id: Identity) {
        match fs::symlink_metadata(path) {
            Ok(meta) if fs::symlink_metadata(copy).is_err() => {
                self.renewed.files.insert(id, Identity::of(&meta));
                self.restored.insert(id, path.into());
            }
            _ => self.leave(path, Why::Failed("it could not be moved back".into())),
        }
    }

    /// An emptied source folder of a move.
    fn make_again(&mut self, path: &Path, copy: &Path, id: Identity, mode: u32) {
        // Made again by an undo that was cancelled: only its mode and time
        // are still to be given.
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_dir()
            && (meta.dev(), meta.ino()) == (id.device, id.inode)
        {
            self.finish.push(Finish {
                path: path.into(),
                folder: (id.device, id.inode),
                mode,
                mtime: Some(id.mtime),
            });
            return;
        }
        let change = |id| Change::CreatedDir {
            path: path.into(),
            id,
        };
        if let Err(error) = self.out.intend(&change(Identity::default())) {
            return self.failed(path, error);
        }
        let made = gate(Op::Mkdir, path)
            .and_then(|()| fs::DirBuilder::new().mode(0o700).create(path))
            .and_then(|()| fs::symlink_metadata(path));
        let meta = match made {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return self.leave(path, Why::Taken);
            }
            Err(error) => return self.leave(path, Why::Failed(error.to_string())),
        };
        let folder = (meta.dev(), meta.ino());
        self.renewed.folders.insert((id.device, id.inode), folder);
        self.finish.push(Finish {
            path: path.into(),
            folder,
            mode,
            mtime: Some(id.mtime),
        });
        let told = self
            .out
            .done(change(Identity::of(&meta)))
            .and_then(|()| sync_dir(parent(path)));
        if let Err(error) = told {
            self.failed(path, error);
        }
        // A copy the step made has the attributes of the source. A folder it
        // merged into has its own, which are not the source's.
        let made_by_step = self
            .changes
            .iter()
            .any(|change| matches!(change, Change::CreatedDir { path, .. } if path == copy));
        if made_by_step
            && let Err(error) = lstat(copy)
                .and_then(|meta| copy_meta(copy, &meta, path, &mut self.out.problems))
                .and_then(|()| set_mode(path, 0o700).map_err(failed("open", path)))
        {
            self.failed(path, error);
        }
    }
}

/// Takes the changes of a step back, the newest first. Each new change is
/// recorded in `journal`. Blocks: not for the UI thread.
pub fn undo(
    changes: &[Change],
    trash: &Trash,
    journal: Option<Arc<Journal>>,
    control: &Control,
) -> Undone {
    let mut undo = Undo {
        changes,
        trash,
        control,
        out: Outcome {
            journal,
            ..Outcome::default()
        },
        left: Vec::new(),
        renewed: Renewed::default(),
        consumed: HashSet::new(),
        restored: HashMap::new(),
        finish: Vec::new(),
    };
    control.expect(changes.len() as u64, 0);
    let mut remaining = Vec::new();
    undo.unlock();
    for index in (0..changes.len()).rev() {
        let done = control.checkpoint().and_then(|()| undo.change(index));
        if let Err(error) = done {
            remaining = (0..=index)
                .filter(|at| !undo.consumed.contains(at))
                .map(|at| changes[at].clone())
                .collect();
            // Folders made again get their mode and time once more when the
            // rest has gone back into them.
            let again = changes[index + 1..].iter().filter_map(|change| {
                let mut change = change.clone();
                let Change::RemovedDir { id, .. } = &mut change else {
                    return None;
                };
                let &(device, inode) = undo.renewed.folders.get(&(id.device, id.inode))?;
                (id.device, id.inode) = (device, inode);
                Some(change)
            });
            remaining.extend(again);
            undo.out.error = Some(error);
            break;
        }
        control.add_item();
    }
    undo.finish();
    let mut moved = Renewed::default();
    moved.copied(&undo.out.changes);
    // A folder the step copied, now gone, is the one made again at the source.
    for change in changes {
        let Change::RemovedDir { copy, id, .. } = change else {
            continue;
        };
        let Some(&again) = undo.renewed.folders.get(&(id.device, id.inode)) else {
            continue;
        };
        let made = changes.iter().find_map(|change| match change {
            Change::CreatedDir { path, id } if path == copy => Some((id.device, id.inode)),
            _ => None,
        });
        if let Some(made) = made
            && lstat(copy).is_err()
        {
            moved.folders.insert(made, again);
        }
    }
    Undone {
        outcome: undo.out,
        left: undo.left,
        remaining,
        renewed: undo.renewed,
        moved,
    }
}

/// What the user asked for in a step, to run it again.
#[derive(Debug)]
pub enum Action {
    Transfer {
        sources: Vec<PathBuf>,
        folder: PathBuf,
        mode: Mode,
        /// Each choice with what it was made about.
        choices: HashMap<PathBuf, (Choice, Side)>,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    /// Items of one folder renamed together.
    RenameMany {
        folder: PathBuf,
        pairs: Vec<Pair>,
    },
    NewFolder {
        path: PathBuf,
    },
    Trash {
        paths: Vec<PathBuf>,
    },
    /// Spare copies to the Trash. Run again, each is looked at again.
    Spares {
        groups: Vec<Spares>,
    },
    /// Put back from the Trash: each with where it is there and where it was.
    Restore {
        items: Vec<(PathBuf, PathBuf)>,
    },
    /// Permission bits switched on and off, each item as it was looked at.
    Permissions {
        items: Vec<(PathBuf, Identity)>,
        add: u32,
        remove: u32,
    },
    /// An archive unpacked beside itself.
    Unpack {
        archive: PathBuf,
        /// It took a password, which is not kept: it cannot be done again.
        locked: bool,
    },
    /// An archive made of items of one folder.
    Pack {
        sources: Vec<PathBuf>,
        archive: PathBuf,
        kind: PackKind,
    },
}

/// Why a redo of an extraction with a password does nothing. It may be read
/// while another file is picked, so it names the archive.
fn locked_again(archive: &Path) -> String {
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let name = name.replace(char::is_control, " ");
    format!("Extract {name} again: Spine does not keep the password.")
}

impl Action {
    /// The folder the step works in, as its journal tells it.
    fn folder(&self) -> Option<&Path> {
        match self {
            Action::Transfer { folder, .. } | Action::RenameMany { folder, .. } => Some(folder),
            Action::Rename { from: path, .. } | Action::NewFolder { path } => Some(parent(path)),
            Action::Trash { paths } => paths.first().map(|path| parent(path)),
            Action::Spares { groups } => groups
                .iter()
                .find_map(|group| group.spares.first())
                .map(|spare| parent(&spare.path)),
            Action::Restore { items } => items.first().map(|(_, original)| parent(original)),
            Action::Permissions { items, .. } => items.first().map(|(path, _)| parent(path)),
            Action::Unpack { archive, .. } | Action::Pack { archive, .. } => Some(parent(archive)),
        }
    }
}

#[derive(Debug)]
pub struct Step {
    pub action: Action,
    changes: Vec<Change>,
    /// Named for what was taken out of `changes`: what they need to be taken
    /// back is deleted for good.
    gone: Vec<PathBuf>,
    /// The sources of those items of a copy or move, which `gone` names by
    /// where they arrived.
    skip: HashSet<PathBuf>,
}

impl Step {
    /// Every path the step has changed.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.changes.iter().flat_map(Change::paths)
    }

    /// Whether nothing of the step can be taken back, because what that needs
    /// is deleted for good.
    pub fn gone_for_good(&self) -> bool {
        self.changes.is_empty() && !self.gone.is_empty()
    }

    /// Takes out the changes whose way back needs one of `items`, which are
    /// deleted. Looks at the disk: an inode number alone may be another file's.
    fn forget(&mut self, items: &[Item]) {
        // What the way back of a change needs, and the name to tell it by.
        let needs = |change: &Change| match change {
            Change::CreatedDir { path, id }
            | Change::Created { path, id, .. }
            | Change::Moved { path, id, .. }
            | Change::Mode { path, id, .. } => Some((path.clone(), path.clone(), *id)),
            Change::Trashed { from, path, id, .. } => Some((path.clone(), from.clone(), *id)),
            Change::RemovedSource { .. } | Change::RemovedDir { .. } => None,
        };
        // Folders the step made that are deleted, with all it put in them.
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut lost: HashSet<PathBuf> = HashSet::new();
        for change in &self.changes {
            let Some((path, named, id)) = needs(change) else {
                continue;
            };
            if same(&path, id).is_ok() {
                continue;
            }
            let deleted = items
                .iter()
                .any(|item| (item.id.device, item.id.inode) == (id.device, id.inode));
            if !deleted && !folders.iter().any(|folder| path.starts_with(folder)) {
                continue;
            }
            if matches!(change, Change::CreatedDir { .. }) {
                folders.push(path.clone());
            }
            // Of a folder and what is in it, only the folder is named.
            if !self.gone.iter().any(|gone| named.starts_with(gone)) {
                self.gone.push(named);
            }
            lost.insert(path);
        }
        let skip: Vec<PathBuf> = self
            .changes
            .iter()
            .filter(|change| needs(change).is_some_and(|(path, ..)| lost.contains(&path)))
            .filter_map(|change| self.source_of(change))
            .collect();
        self.skip.extend(skip);
        // A source moved across filesystems comes back from its copy.
        self.changes.retain(|change| match change {
            Change::RemovedSource { copy, .. } | Change::RemovedDir { copy, .. } => {
                !lost.contains(copy)
            }
            _ => needs(change).is_none_or(|(path, ..)| !lost.contains(&path)),
        });
    }

    /// What a change of a copy or move took to where it is.
    fn source_of(&self, change: &Change) -> Option<PathBuf> {
        let Action::Transfer {
            sources,
            folder,
            choices,
            ..
        } = &self.action
        else {
            return None;
        };
        let made = match change {
            Change::Created { from, .. } => return from.clone(),
            Change::Moved { from, .. } => return Some(from.clone()),
            Change::CreatedDir { path, .. } => path,
            _ => return None,
        };
        // A made folder does not tell its source: what is in it may.
        let told = self.changes.iter().find_map(|change| match change {
            Change::Created {
                from: Some(from),
                path,
                ..
            }
            | Change::Moved { from, path, .. } => {
                let below = path.strip_prefix(made).ok()?.components().count();
                from.ancestors().nth(below).map(Path::to_path_buf)
            }
            Change::RemovedDir { path, copy, .. } if copy == made => Some(path.clone()),
            _ => None,
        });
        if told.is_some() {
            return told;
        }
        // Empty: by its name, which "Keep both" may have numbered.
        let mut rest = made.strip_prefix(folder).ok()?.components();
        let name = rest.next()?.as_os_str();
        let named = |source: &&PathBuf| source.file_name() == Some(name);
        let numbered_as = |source: &&PathBuf| {
            choices.get(*source).is_some_and(|c| c.0 == Choice::Both)
                && source.file_name().is_some_and(|own| {
                    (2..1000).any(|n| numbered(own, true, &format!(" ({n})"), NAME_MAX) == name)
                })
        };
        let source = sources
            .iter()
            .find(named)
            .or_else(|| sources.iter().find(numbered_as))?;
        Some(source.join(rest.as_path()))
    }

    /// Whether `path` is, or is in, what is deleted for good.
    fn is_gone(&self, path: &Path) -> bool {
        self.gone.iter().any(|gone| path.starts_with(gone))
    }

    /// The action without what is deleted, where it names its items itself.
    /// A copy or move leaves them out of its plan, by `skip`.
    fn rest(&self) -> Option<Action> {
        match &self.action {
            Action::Trash { paths } => Some(Action::Trash {
                paths: paths.iter().filter(|p| !self.is_gone(p)).cloned().collect(),
            }),
            Action::Spares { groups } => {
                let mut groups = groups.clone();
                for group in &mut groups {
                    group.spares.retain(|spare| !self.is_gone(&spare.path));
                }
                Some(Action::Spares { groups })
            }
            Action::Restore { items } => Some(Action::Restore {
                items: items
                    .iter()
                    .filter(|(_, original)| !self.is_gone(original))
                    .cloned()
                    .collect(),
            }),
            Action::Permissions { items, add, remove } => Some(Action::Permissions {
                items: items
                    .iter()
                    .filter(|(path, _)| !self.is_gone(path))
                    .cloned()
                    .collect(),
                add: *add,
                remove: *remove,
            }),
            Action::RenameMany { folder, pairs } => Some(Action::RenameMany {
                folder: folder.clone(),
                pairs: pairs
                    .iter()
                    .filter(|pair| !self.is_gone(&folder.join(&pair.to)))
                    .cloned()
                    .collect(),
            }),
            Action::Transfer { .. }
            | Action::Rename { .. }
            | Action::NewFolder { .. }
            | Action::Unpack { .. }
            | Action::Pack { .. } => None,
        }
    }

    /// What an undo of the step says of what is deleted.
    fn left_gone(&self) -> impl Iterator<Item = Left> + '_ {
        self.gone.iter().map(|path| Left {
            path: path.clone(),
            why: Why::Purged,
        })
    }
}

/// A step about to be run again.
#[derive(Debug)]
pub struct Redo {
    /// For a copy or move.
    plan: Option<Plan>,
    /// The choices that still hold. The answers to `ask` go here.
    pub choices: HashMap<PathBuf, Choice>,
    /// Clashes without a choice.
    pub ask: Vec<Clash>,
    position: usize,
}

/// The steps of a session, in order, with a position: those before it are
/// done, those after it undone.
pub struct History {
    journals: PathBuf,
    steps: Vec<Step>,
    position: usize,
}

/// Moves `path` to the Trash as a part of a step. What went wrong is noted in
/// `out` or `first`. `false` if the step is to end here.
fn to_trash(
    trash: &Trash,
    path: &Path,
    control: &Control,
    out: &mut Outcome,
    first: &mut Option<Error>,
) -> bool {
    match trash.trash_into(path, control, out) {
        Ok(()) => {}
        Err(Error::TrashUnavailable { path, reason }) => {
            out.problems.push(Problem {
                path,
                kind: ProblemKind::NoTrash(reason),
            });
        }
        Err(Error::Cancelled) => {
            *first = Some(Error::Cancelled);
            return false;
        }
        Err(error) => {
            first.get_or_insert(error);
        }
    }
    true
}

/// `action` with only the spares that `changes` moved to the Trash, so that the
/// step names what it did and runs no more than that again.
fn narrowed(mut action: Action, changes: &[Change]) -> Action {
    if let Action::Spares { groups } = &mut action {
        let went: HashSet<&Path> = changes
            .iter()
            .filter_map(|change| match change {
                Change::Trashed { from, .. } => Some(from.as_path()),
                _ => None,
            })
            .collect();
        for group in groups.iter_mut() {
            group
                .spares
                .retain(|spare| went.contains(spare.path.as_path()));
        }
        groups.retain(|group| !group.spares.is_empty());
    }
    action
}

/// Whether a choice about `then` is one about `now` too. A copy made again is
/// another file with the same size and time. A folder is never replaced, so
/// any folder in that place will do.
fn still_holds(then: &Side, now: &Side) -> bool {
    then.kind == now.kind
        && (then.kind == Kind::Folder
            || (then.id.size, then.id.mtime) == (now.id.size, now.id.mtime))
}

/// The choices to remember: those made about a clash of the plan.
fn remembered(plan: &Plan, choices: &HashMap<PathBuf, Choice>) -> HashMap<PathBuf, (Choice, Side)> {
    plan.clashes
        .iter()
        .filter_map(|clash| {
            let choice = *choices.get(&clash.source)?;
            Some((clash.source.clone(), (choice, clash.old)))
        })
        .collect()
}

impl History {
    /// `journals` is where each step and undo is recorded.
    pub fn new(journals: PathBuf) -> History {
        History {
            journals,
            steps: Vec::new(),
            position: 0,
        }
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// How many steps are done.
    pub fn position(&self) -> usize {
        self.position
    }

    fn journal(&self) -> Result<Arc<Journal>, Error> {
        Journal::create(&self.journals)
            .map(Arc::new)
            .map_err(failed("make a journal in", &self.journals))
    }

    /// Adds a step that changed something, in place of those undone.
    fn push(&mut self, action: Action, changes: &[Change]) {
        if changes.is_empty() {
            return;
        }
        self.steps.truncate(self.position);
        self.steps.push(Step {
            action,
            changes: changes.to_vec(),
            gone: Vec::new(),
            skip: HashSet::new(),
        });
        self.position += 1;
    }

    /// Runs a copy or move as a new step.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn transfer(
        &mut self,
        plan: &Plan,
        choices: &HashMap<PathBuf, Choice>,
        trash: &Trash,
        control: &Control,
    ) -> Report {
        let journal = match self.journal() {
            Ok(journal) => journal,
            Err(error) => {
                let mut report = Report::default();
                report.outcome.error = Some(error);
                return report;
            }
        };
        let report = run(plan, choices, trash, journal, control);
        self.record(plan, choices, &report);
        report
    }

    /// A journal for a `run` made without holding the history, which is then
    /// told of it by `record`.
    pub fn start(&self) -> Result<Arc<Journal>, Error> {
        self.journal()
    }

    /// Adds what a run of `plan` did as a new step.
    pub fn record(&mut self, plan: &Plan, choices: &HashMap<PathBuf, Choice>, report: &Report) {
        let action = Action::Transfer {
            sources: plan.sources(),
            folder: plan.folder.clone(),
            mode: plan.mode,
            choices: remembered(plan, choices),
        };
        self.push(action, &report.outcome.changes);
    }

    /// Adds what unpacking `archive` made as a new step.
    pub fn record_unpack(&mut self, archive: &Path, locked: bool, changes: &[Change]) {
        let archive = plain(archive);
        self.push(Action::Unpack { archive, locked }, changes);
    }

    /// Adds the archive packed of `sources` as a new step.
    pub fn record_pack(
        &mut self,
        sources: &[PathBuf],
        archive: &Path,
        kind: PackKind,
        changes: &[Change],
    ) {
        let action = Action::Pack {
            sources: sources.to_vec(),
            archive: plain(archive),
            kind,
        };
        self.push(action, changes);
    }

    /// Does what needs no plan, recording it.
    fn act(&self, action: &Action, trash: Option<&Trash>, control: &Control) -> Outcome {
        let mut out = Outcome::default();
        match self.journal() {
            Ok(journal) => out.journal = Some(journal),
            Err(error) => {
                out.error = Some(error);
                return out;
            }
        }
        let doing = match action {
            Action::Transfer { .. } => "copy",
            Action::Rename { .. } | Action::RenameMany { .. } => "rename",
            Action::NewFolder { .. } => "new folder",
            Action::Trash { .. } | Action::Spares { .. } => "trash",
            Action::Restore { .. } => "put back",
            Action::Permissions { .. } => "permissions",
            Action::Unpack { .. } => "unpack",
            Action::Pack { .. } => "pack",
        };
        if let Some(folder) = action.folder() {
            out.begin(doing, folder);
        }
        let done = match action {
            // Run from its plan.
            Action::Transfer { .. } => Ok(()),
            Action::Permissions { items, add, remove } => {
                // Read, write and run only: set-id and sticky stay.
                let (add, remove) = (add & 0o777, remove & 0o777);
                let new = |old| Some((old & !remove) | add);
                items.iter().try_for_each(|(path, id)| {
                    control.checkpoint()?;
                    if let Err(why) = change_mode(path, *id, new, &mut out)? {
                        let why = match why {
                            Why::Failed(why) => why,
                            Why::Missing => "it is not there any more".into(),
                            Why::Changed | Why::Taken | Why::NotEmpty | Why::Purged => {
                                "it changed since it was looked at".into()
                            }
                        };
                        out.problems.push(Problem {
                            path: path.clone(),
                            kind: ProblemKind::ModeKept(why),
                        });
                    }
                    Ok(())
                })
            }
            Action::Rename { from, to } => move_into(from, to, control, &mut out),
            Action::Unpack {
                archive,
                locked: true,
            } => Err(Error::Unpack(locked_again(archive))),
            Action::Unpack { archive, .. } => {
                unpack_into(archive, None, &mut false, control, &mut out)
            }
            Action::RenameMany { folder, pairs } => {
                let (left, done) = rename_all(folder, pairs, true, control, &mut out);
                for (at, why) in left {
                    let why = match why {
                        Why::Taken => "its new name is in use".into(),
                        Why::Missing => "it is not there any more".into(),
                        Why::Failed(why) => why,
                        Why::Changed | Why::NotEmpty | Why::Purged => {
                            "it changed since it was looked at".into()
                        }
                    };
                    out.problems.push(Problem {
                        path: folder.join(&pairs[at].from),
                        kind: ProblemKind::NotRenamed(why),
                    });
                }
                done
            }
            Action::Pack {
                sources,
                archive,
                kind,
            } => pack_into(sources, archive, *kind, control, &mut out),
            Action::NewFolder { path } => new_folder_into(path, control, &mut out),
            Action::Trash { paths } => {
                let mut first = None;
                for path in paths {
                    let Some(trash) = trash else {
                        break;
                    };
                    if !to_trash(trash, path, control, &mut out, &mut first) {
                        break;
                    }
                }
                first.map_or(Ok(()), Err)
            }
            Action::Spares { groups } => trash.map_or(Ok(()), |trash| {
                let mut first = None;
                'groups: for group in groups {
                    let kept = group
                        .kept
                        .as_ref()
                        .filter(|kept| group.spares.iter().all(|spare| spare.path != kept.path));
                    for spare in &group.spares {
                        if let Err(error) = control.checkpoint() {
                            first = Some(error);
                            break 'groups;
                        }
                        // Asked right before each goes, not all at the start.
                        let may_go = match kept {
                            Some(kept) => still_spare(kept, spare, &|| control.is_cancelled()),
                            None => Err("no copy of it is to be kept"),
                        };
                        if let Err(why) = may_go {
                            if control.is_cancelled() {
                                first = Some(Error::Cancelled);
                                break 'groups;
                            }
                            out.problems.push(Problem {
                                path: spare.path.clone(),
                                kind: ProblemKind::Stays(why.into()),
                            });
                        } else if !to_trash(trash, &spare.path, control, &mut out, &mut first) {
                            break 'groups;
                        }
                    }
                }
                first.map_or(Ok(()), Err)
            }),
            Action::Restore { items } => trash.map_or(Ok(()), |trash| {
                // Listed again: the Trash may have changed since it was seen.
                let listed = trash.list().items;
                let mut first = None;
                for (file, original) in items {
                    let found = listed
                        .iter()
                        .find(|item| item.file == *file && item.original == *original);
                    let done = match found {
                        Some(item) => put_back(item, control, &mut out),
                        None => Err(failed("put back", original)(io::Error::other(
                            "it is not in the Trash any more",
                        ))),
                    };
                    match done {
                        Ok(()) => {}
                        Err(Error::Cancelled) => {
                            first = Some(Error::Cancelled);
                            break;
                        }
                        Err(error) => {
                            first.get_or_insert(error);
                        }
                    }
                }
                first.map_or(Ok(()), Err)
            }),
        };
        out.error = done.err();
        out.close();
        out
    }

    fn step(&mut self, action: Action, trash: Option<&Trash>, control: &Control) -> Outcome {
        let out = self.act(&action, trash, control);
        self.push(action, &out.changes);
        out
    }

    /// Gives `from` another name in its folder, which must be free.
    pub fn rename(&mut self, from: &Path, name: &OsStr, control: &Control) -> Outcome {
        let from = plain(from);
        let mut parts = Path::new(name).components();
        let plain_name = matches!(parts.next(), Some(std::path::Component::Normal(part)) if part == name)
            && parts.next().is_none();
        if !plain_name {
            let why = io::Error::other("that is not a name");
            return Outcome {
                error: Some(failed("rename", &from)(why)),
                ..Outcome::default()
            };
        }
        let to = parent(&from).join(name);
        self.step(Action::Rename { from, to }, None, control)
    }

    /// Gives items of `folder` their new names together, as one step.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn rename_many(&mut self, folder: &Path, pairs: Vec<Pair>, control: &Control) -> Outcome {
        let folder = plain(folder);
        let action = Action::RenameMany { folder, pairs };
        let out = self.act(&action, None, control);
        // One change an item: the hops and what went back are of the journal.
        let changes = net(&out.changes);
        let Action::RenameMany { folder, mut pairs } = action else {
            return out;
        };
        let renamed: HashSet<&Path> = changes
            .iter()
            .filter_map(|change| match change {
                Change::Moved { from, .. } => Some(from.as_path()),
                _ => None,
            })
            .collect();
        pairs.retain(|pair| renamed.contains(folder.join(&pair.from).as_path()));
        self.push(Action::RenameMany { folder, pairs }, &changes);
        out
    }

    pub fn new_folder(&mut self, path: &Path, control: &Control) -> Outcome {
        let path = plain(path);
        self.step(Action::NewFolder { path }, None, control)
    }

    /// Moves each to the Trash. One that cannot go is told and the rest do.
    pub fn trash(&mut self, paths: &[PathBuf], trash: &Trash, control: &Control) -> Outcome {
        let paths = paths.iter().map(|path| plain(path)).collect();
        self.step(Action::Trash { paths }, Some(trash), control)
    }

    /// Moves the spare copies of `groups` to the Trash, each only while its
    /// kept copy holds the same. One that may not or cannot go is told and the
    /// rest do.
    pub fn trash_spares(
        &mut self,
        mut groups: Vec<Spares>,
        trash: &Trash,
        control: &Control,
    ) -> Outcome {
        for group in &mut groups {
            for member in group.kept.iter_mut().chain(&mut group.spares) {
                member.path = plain(&member.path);
            }
        }
        let action = Action::Spares { groups };
        let out = self.act(&action, Some(trash), control);
        self.push(narrowed(action, &out.changes), &out.changes);
        out
    }

    /// Switches the permission bits of `add` on and those of `remove` off, as
    /// one step. A link, or another file than was looked at, is left.
    pub fn permissions(
        &mut self,
        items: Vec<(PathBuf, Identity)>,
        add: u32,
        remove: u32,
        control: &Control,
    ) -> Outcome {
        self.step(Action::Permissions { items, add, remove }, None, control)
    }

    /// Takes back the latest step that is done. It counts as undone also if
    /// parts had to be left; only a cancelled undo keeps the rest of it done.
    pub fn undo(&mut self, trash: &Trash, control: &Control) -> Option<Undone> {
        let at = self.position.checked_sub(1)?;
        // Nothing is touched; the steps before can then be undone.
        if self.steps[at].gone_for_good() {
            self.position = at;
            return Some(Undone {
                left: self.steps[at].left_gone().collect(),
                ..Undone::default()
            });
        }
        let journal = match self.journal() {
            Ok(journal) => journal,
            Err(error) => {
                let mut undone = Undone::default();
                undone.outcome.error = Some(error);
                return Some(undone);
            }
        };
        if let Some(folder) = self.steps[at].action.folder() {
            journal.begin("undo", folder);
        }
        if matches!(self.steps[at].action, Action::Restore { .. }) {
            let mut undone = self.trash_again(at, trash, journal, control);
            if self.position == at {
                undone.left.extend(self.steps[at].left_gone());
            }
            undone.outcome.close();
            return Some(undone);
        }
        if let Action::RenameMany { folder, .. } = &self.steps[at].action {
            let folder = folder.clone();
            let mut undone = self.rename_back(at, &folder, journal, control);
            if self.position == at {
                undone.left.extend(self.steps[at].left_gone());
            }
            undone.outcome.close();
            return Some(undone);
        }
        let mut undone = undo(&self.steps[at].changes, trash, Some(journal), control);
        undone.outcome.close();
        // The steps before this one also learn what was copied. Those from it
        // on hold on to what they are to change when run again.
        undone.renewed.files.extend(&undone.moved.files);
        undone.renewed.folders.extend(&undone.moved.folders);
        for step in &mut self.steps[..at] {
            step.changes
                .iter_mut()
                .for_each(|change| undone.renewed.apply(change));
        }
        undone.renewed.steps(&mut self.steps[..at]);
        undone.moved.steps(&mut self.steps[at..]);
        if undone.remaining.is_empty() {
            self.position = at;
            undone.left.extend(self.steps[at].left_gone());
        } else {
            self.steps[at].changes = std::mem::take(&mut undone.remaining);
        }
        Some(undone)
    }

    /// Told after `items` of the Trash were deleted for good: the done steps
    /// give up what needed one of them. Blocks: not for the UI thread.
    pub fn purged(&mut self, items: &[Item]) {
        if items.is_empty() {
            return;
        }
        // An undone step has no way back to lose: it is run anew.
        for step in &mut self.steps[..self.position] {
            step.forget(items);
        }
    }

    /// Puts items of the Trash back where they were, as a new step.
    pub fn restore(&mut self, items: &[Item], trash: &Trash, control: &Control) -> Outcome {
        let items = items
            .iter()
            .map(|item| (item.file.clone(), item.original.clone()))
            .collect();
        self.step(Action::Restore { items }, Some(trash), control)
    }

    /// The undo of a put back: each goes to the Trash anew, with a new
    /// `.trashinfo`. Moving it back to its old place there would leave a file
    /// that no Trash shows.
    fn trash_again(
        &mut self,
        at: usize,
        trash: &Trash,
        journal: Arc<Journal>,
        control: &Control,
    ) -> Undone {
        let changes = self.steps[at].changes.clone();
        let mut undone = Undone {
            outcome: Outcome {
                journal: Some(journal.clone()),
                ..Outcome::default()
            },
            ..Undone::default()
        };
        control.expect(changes.len() as u64, 0);
        let mut folders = Vec::new();
        for (index, change) in changes.iter().enumerate().rev() {
            let Change::Moved { from, path, id } = change else {
                folders.push(change.clone());
                continue;
            };
            if let Err(error) = control.checkpoint() {
                undone.outcome.error = Some(error);
                undone.remaining = changes[..=index].to_vec();
                break;
            }
            if let Err(why) = same(path, *id) {
                undone.left.push(Left {
                    path: path.clone(),
                    why,
                });
                continue;
            }
            if let Err(error) = trash.trash_into(path, control, &mut undone.outcome) {
                // Not dealt with: it stays for the next undo.
                if matches!(error, Error::Cancelled) {
                    undone.outcome.error = Some(error);
                    undone.remaining = changes[..=index].to_vec();
                    break;
                }
                undone.left.push(Left {
                    path: path.clone(),
                    why: Why::Failed(error.to_string()),
                });
                continue;
            }
            if let Some(Change::Trashed {
                path: file,
                info: written,
                ..
            }) = undone.outcome.changes.last()
            {
                // Earlier steps know it by its old place in the Trash.
                for step in &mut self.steps[..at] {
                    for change in &mut step.changes {
                        if let Change::Trashed {
                            path: then,
                            info,
                            id: known,
                            ..
                        } = change
                            && then == from
                            && known == id
                        {
                            *then = file.clone();
                            *info = written.clone();
                        }
                    }
                }
                if let Action::Restore { items } = &mut self.steps[at].action {
                    for item in items.iter_mut().filter(|item| item.0 == *from) {
                        *item = (file.clone(), path.clone());
                    }
                }
            }
            control.add_item();
        }
        if undone.outcome.error.is_none() {
            // The folders made for them go, if nothing else is in them now.
            folders.reverse();
            let cleared = undo(&folders, trash, Some(journal), control);
            undone.left.extend(cleared.left);
            undone.outcome.changes.extend(cleared.outcome.changes);
            undone.outcome.problems.extend(cleared.outcome.problems);
            undone.outcome.error = cleared.outcome.error;
            self.position = at;
        } else {
            self.steps[at].changes = std::mem::take(&mut undone.remaining);
        }
        undone
    }

    /// The undo of a batch of renames is a batch the other way, so that names
    /// that go round come back with the same care.
    fn rename_back(
        &mut self,
        at: usize,
        folder: &Path,
        journal: Arc<Journal>,
        control: &Control,
    ) -> Undone {
        let name = |path: &Path| path.file_name().unwrap_or_default().to_os_string();
        let pairs: Vec<Pair> = self.steps[at]
            .changes
            .iter()
            .filter_map(|change| match change {
                Change::Moved { from, path, id } => Some(Pair {
                    from: name(path),
                    to: name(from),
                    id: *id,
                }),
                _ => None,
            })
            .collect();
        let mut undone = Undone {
            outcome: Outcome {
                journal: Some(journal),
                ..Outcome::default()
            },
            ..Undone::default()
        };
        let (left, done) = rename_all(folder, &pairs, false, control, &mut undone.outcome);
        undone.left = left
            .into_iter()
            .map(|(ix, why)| {
                // A name in use is told by the old name, which the user knows.
                let name = match why {
                    Why::Taken => &pairs[ix].to,
                    _ => &pairs[ix].from,
                };
                Left {
                    path: folder.join(name),
                    why,
                }
            })
            .collect();
        let cancelled = matches!(done, Err(Error::Cancelled));
        undone.outcome.error = done.err();
        let back: HashSet<PathBuf> = net(&undone.outcome.changes)
            .into_iter()
            .filter_map(|change| match change {
                Change::Moved { from, .. } => Some(from),
                _ => None,
            })
            .collect();
        let step = &mut self.steps[at];
        if cancelled && step.changes.iter().any(|c| !back.contains(c.path())) {
            step.changes.retain(|change| !back.contains(change.path()));
        } else {
            self.position = at;
        }
        undone
    }

    /// Undoes the steps after `position`, the newest first, and stops at the
    /// first that could not be undone completely.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn back_to(&mut self, position: usize, trash: &Trash, control: &Control) -> Vec<Undone> {
        let mut all = Vec::new();
        while self.position > position {
            let Some(undone) = self.undo(trash, control) else {
                break;
            };
            let complete = undone.complete();
            all.push(undone);
            if !complete {
                break;
            }
        }
        all
    }

    /// What is said of the next step to be done again about what `redo` leaves
    /// alone, it being deleted for good; empty if nothing of it is.
    pub fn passed_over(&self) -> Vec<Left> {
        let next = self.steps.get(self.position);
        next.map_or_else(Vec::new, |step| step.left_gone().collect())
    }

    /// Looks at what running the next undone step again would meet. `None` if
    /// there is none.
    pub fn prepare_redo(&self, control: &Control) -> Option<Result<Redo, Error>> {
        let step = self.steps.get(self.position)?;
        let mut redo = Redo {
            plan: None,
            choices: HashMap::new(),
            ask: Vec::new(),
            position: self.position,
        };
        // `redo` passes over it, so there is nothing to look at.
        if step.gone_for_good() {
            return Some(Ok(redo));
        }
        if let Action::Transfer {
            sources,
            folder,
            mode,
            choices,
        } = &step.action
        {
            let sources: Vec<PathBuf> = sources
                .iter()
                .filter(|source| !step.skip.contains(*source))
                .cloned()
                .collect();
            let mut plan = match plan(&sources, folder, *mode, control) {
                Ok(plan) => plan,
                Err(error) => return Some(Err(error)),
            };
            // Below the sources too, and nothing is asked about them.
            plan.skip.clone_from(&step.skip);
            let gone = |path: &Path| path.ancestors().any(|path| step.skip.contains(path));
            for clash in plan.clashes.iter().filter(|clash| !gone(&clash.source)) {
                match choices.get(&clash.source) {
                    Some((choice, old)) if still_holds(old, &clash.old) => {
                        redo.choices.insert(clash.source.clone(), *choice);
                    }
                    _ => redo.ask.push(clash.clone()),
                }
            }
            redo.plan = Some(plan);
        }
        Some(Ok(redo))
    }

    /// Runs the step again. `None` if the history has moved on since
    /// `prepare_redo`. A redo that changes nothing leaves the step undone.
    pub fn redo(&mut self, redo: Redo, trash: &Trash, control: &Control) -> Option<Report> {
        if redo.position != self.position {
            return None;
        }
        let step = self.steps.get(self.position)?;
        // Run again, it would act on whatever has the paths of the deleted now.
        if step.gone_for_good() {
            self.position += 1;
            return Some(Report::default());
        }
        let (report, choices) = match &redo.plan {
            Some(plan) => {
                let report = match self.journal() {
                    Ok(journal) => run(plan, &redo.choices, trash, journal, control),
                    Err(error) => {
                        let mut report = Report::default();
                        report.outcome.error = Some(error);
                        report
                    }
                };
                (report, Some(remembered(plan, &redo.choices)))
            }
            None => {
                let report = Report {
                    outcome: self.act(
                        step.rest().as_ref().unwrap_or(&step.action),
                        Some(trash),
                        control,
                    ),
                    ..Report::default()
                };
                (report, None)
            }
        };
        let changes = match step.action {
            Action::RenameMany { .. } => net(&report.outcome.changes),
            _ => report.outcome.changes.clone(),
        };
        if !changes.is_empty() {
            let step = &mut self.steps[self.position];
            let before = std::mem::replace(&mut step.changes, changes);
            if let Action::Spares { .. } = step.action {
                let action = std::mem::replace(&mut step.action, Action::Spares { groups: vec![] });
                step.action = narrowed(action, &step.changes);
            }
            if let (Action::Transfer { choices: old, .. }, Some(new)) = (&mut step.action, choices)
            {
                *old = new;
            }
            self.position += 1;
            let mut renewed = Renewed::remade(&before, &report.outcome.changes);
            // A rename then and a copy now leaves no path to pair them by.
            renewed.copied(&report.outcome.changes);
            renewed.steps(&mut self.steps[self.position..]);
        }
        Some(report)
    }
}
