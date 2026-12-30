//! What a copy or move will meet, found out before anything is changed.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, CWD, StatxFlags};

use super::fs::{Op, failed, gate, lstat, parent, plain};
use super::{Control, Error, Identity};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Copy,
    Move,
}

/// What to do about a clash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Keep the one here.
    Keep,
    /// Take the new one; the one here goes to the Trash.
    Take,
    /// Both, the new one as "name (2).ext".
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Link,
    Folder,
    /// A pipe, socket or device.
    Other,
}

/// One of the two versions of a name.
#[derive(Clone, Copy, Debug)]
pub struct Side {
    pub kind: Kind,
    pub id: Identity,
}

impl Side {
    pub(super) fn of(meta: &Metadata) -> Side {
        let kind = meta.file_type();
        let kind = if kind.is_dir() {
            Kind::Folder
        } else if kind.is_file() {
            Kind::File
        } else if kind.is_symlink() {
            Kind::Link
        } else {
            Kind::Other
        };
        Side {
            kind,
            id: Identity::of(meta),
        }
    }

    /// Whether both are one file under one or two names.
    fn same_file(&self, other: &Side) -> bool {
        (self.id.device, self.id.inode) == (other.id.device, other.id.inode)
    }

    /// Whether `now` is still what was seen. What a folder holds is looked at
    /// entry by entry, so only the folder itself counts.
    pub(super) fn still(&self, now: &Side) -> bool {
        self.kind == now.kind
            && if self.kind == Kind::Folder {
                self.same_file(now)
            } else {
                self.id == now.id
            }
    }
}

/// A name that exists on both sides.
#[derive(Clone, Debug)]
pub struct Clash {
    pub source: PathBuf,
    pub target: PathBuf,
    pub new: Side,
    pub old: Side,
}

impl Clash {
    /// A folder and a file cannot take each other's place, and nothing can
    /// take its own.
    pub fn allows(&self, choice: Choice) -> bool {
        choice != Choice::Take
            || (self.new.kind != Kind::Folder
                && self.old.kind != Kind::Folder
                && !self.new.same_file(&self.old))
    }
}

#[derive(Debug)]
pub(super) enum Meets {
    /// The name is free.
    Nothing,
    /// A folder on a folder.
    Merge(Side, Vec<Node>),
    Clash(Side),
}

/// A source entry that the run decides about on its own. Below a free name or
/// a clash there is nothing to decide, and they are one node.
#[derive(Debug)]
pub(super) struct Node {
    pub source: PathBuf,
    pub target: PathBuf,
    pub side: Side,
    pub meets: Meets,
    /// Of this entry and all it holds, unless it merges.
    pub items: u64,
    pub bytes: u64,
    /// What a copy of it takes on disk.
    pub space: u64,
}

#[derive(Debug)]
pub struct Plan {
    pub mode: Mode,
    pub folder: PathBuf,
    /// Every file, link and folder of the sources.
    pub items: u64,
    pub bytes: u64,
    /// Space needed if every clash writes a new file.
    #[cfg_attr(not(test), allow(dead_code))]
    pub needed: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub free: u64,
    pub clashes: Vec<Clash>,
    pub(super) nodes: Vec<Node>,
    /// Sources the run leaves alone, wherever in the plan they are.
    pub(super) skip: HashSet<PathBuf>,
}

impl Plan {
    pub(super) fn sources(&self) -> Vec<PathBuf> {
        self.nodes.iter().map(|node| node.source.clone()).collect()
    }
}

/// Whether a rename from `source` into `folder` stays on one mount.
pub(super) fn same_mount(source: &Path, folder: &Path) -> bool {
    let mount = |path: &Path| {
        let found = rustix::fs::statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).ok()?;
        Some((found.stx_dev_major, found.stx_dev_minor, found.stx_mnt_id))
    };
    gate(Op::Mount, folder).is_ok()
        && mount(parent(source)).is_some_and(|from| Some(from) == mount(folder))
}

/// Free bytes for us in `folder`, and the size of a block.
pub(super) fn space(folder: &Path) -> Result<(u64, u64), Error> {
    let found = rustix::fs::statvfs(folder).map_err(failed("measure", folder))?;
    let block = found.f_frsize.max(1);
    let free = match gate(Op::Space, folder) {
        Ok(()) => found.f_bavail.saturating_mul(block),
        Err(_) => 0,
    };
    Ok((free, block))
}

fn look(path: &Path) -> Result<Option<Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed("look at", path)(error)),
    }
}

/// The names in a folder, in order.
fn names(folder: &Path) -> Result<Vec<std::ffi::OsString>, Error> {
    let mut names = fs::read_dir(folder)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(failed("read", folder))?;
    names.sort();
    Ok(names)
}

struct Planner<'a> {
    control: &'a Control,
    /// The target folder, which no source may hold.
    into: (u64, u64),
    block: u64,
    items: u64,
    bytes: u64,
    needed: u64,
    clashes: Vec<Clash>,
}

impl Planner<'_> {
    /// Items, bytes and space of an entry and all it holds.
    fn measure(&self, path: &Path, meta: &Metadata) -> Result<(u64, u64, u64), Error> {
        self.control.checkpoint()?;
        if meta.is_dir() {
            if (meta.dev(), meta.ino()) == self.into {
                return Err(Error::IntoItself(path.into()));
            }
            let mut sum = (1, 0, self.block);
            for name in names(path)? {
                let path = path.join(name);
                let (items, bytes, space) = self.measure(&path, &lstat(&path)?)?;
                sum = (sum.0 + items, sum.1 + bytes, sum.2 + space);
            }
            return Ok(sum);
        }
        if !meta.is_file() && !meta.is_symlink() {
            return Ok((1, 0, 0));
        }
        // Holes stay holes.
        let held = meta.len().min(meta.blocks() * 512);
        Ok((1, meta.len(), held.next_multiple_of(self.block)))
    }

    fn node(&mut self, source: PathBuf, target: PathBuf, far: bool) -> Result<Node, Error> {
        self.control.checkpoint()?;
        let meta = lstat(&source)?;
        let side = Side::of(&meta);
        let old = look(&target)?.map(|meta| Side::of(&meta));
        let merges = old.is_some_and(|old| {
            old.kind == Kind::Folder && side.kind == Kind::Folder && !old.same_file(&side)
        });
        let mut node = Node {
            source,
            target,
            side,
            meets: Meets::Nothing,
            items: 1,
            bytes: 0,
            space: 0,
        };
        if let Some(old) = old.filter(|_| merges) {
            if (meta.dev(), meta.ino()) == self.into {
                return Err(Error::IntoItself(node.source));
            }
            let children = names(&node.source)?
                .into_iter()
                .map(|name| self.node(node.source.join(&name), node.target.join(&name), far))
                .collect::<Result<_, _>>()?;
            node.meets = Meets::Merge(old, children);
            self.items += 1;
            return Ok(node);
        }
        (node.items, node.bytes, node.space) = self.measure(&node.source, &meta)?;
        self.items += node.items;
        self.bytes += node.bytes;
        if far {
            self.needed += node.space;
        }
        if let Some(old) = old {
            node.meets = Meets::Clash(old);
            self.clashes.push(Clash {
                source: node.source.clone(),
                target: node.target.clone(),
                new: side,
                old,
            });
        }
        Ok(node)
    }
}

/// Walks all of `sources` as they would arrive in `folder`. Only reads.
pub fn plan(
    sources: &[PathBuf],
    folder: &Path,
    mode: Mode,
    control: &Control,
) -> Result<Plan, Error> {
    let folder = plain(folder);
    let meta = fs::metadata(&folder).map_err(failed("open", &folder))?;
    let real = fs::canonicalize(&folder).map_err(failed("open", &folder))?;
    let (free, block) = space(&folder)?;
    let mut planner = Planner {
        control,
        into: (meta.dev(), meta.ino()),
        block,
        items: 0,
        bytes: 0,
        needed: 0,
        clashes: Vec::new(),
    };
    let mut nodes = Vec::new();
    for source in sources {
        let source = plain(source);
        let unnamed = || failed("copy", &source)(io::Error::other("it has no name"));
        let name = source.file_name().ok_or_else(unnamed)?;
        let target = folder.join(name);
        // Merging into a folder that holds the source would feed on itself.
        let above = parent(&source);
        let above = fs::canonicalize(above).map_err(failed("open", above))?;
        if above.starts_with(real.join(name)) {
            return Err(Error::IntoItself(source));
        }
        let far = mode == Mode::Copy || !same_mount(&source, &folder);
        nodes.push(planner.node(source, target, far)?);
    }
    Ok(Plan {
        mode,
        folder,
        items: planner.items,
        bytes: planner.bytes,
        needed: planner.needed,
        free,
        clashes: planner.clashes,
        nodes,
        skip: HashSet::new(),
    })
}
