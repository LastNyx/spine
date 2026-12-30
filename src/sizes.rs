//! The Sizes view: counting everything below a folder, and the map whose tiles
//! have the area of what they stand for. No GPUI types.
//!
//! A count runs on several threads and can be read while it grows. It keeps a
//! record of 16 bytes and the name for each file, and is only in memory.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use rustix::fs::{Mode, OFlags};

use crate::listing::format_size;
use crate::mosaic::{self, Rect, Touched};
use crate::ops::Identity;
use crate::stage;

/// A tile whose short side would be under this is not drawn alone.
pub const LEAST: f32 = 26.0;
/// What a folder's CACHEDIR.TAG starts with, when the folder is a cache.
const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// How much of a CACHEDIR.TAG is read.
const TAG_HEAD: usize = 128;
/// What an install leaves beside `package.json`, to make the same again.
const LOCKS: [&str; 6] = [
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
];
/// A folder changed less than this before it was listed may be in use.
const IN_USE: i64 = 3600;
/// How deep the map goes, the folder's own tiles included.
const LEVELS: u8 = 4;
/// Around what is in a framed folder.
const SIDE: f32 = 6.0;
const HEAD: f32 = 30.0;
/// The least a folder's tile is to have something inside.
const NEST: (f32, f32) = (110.0, 84.0);
/// The least a tile is to show a picture.
const PICTURE: f32 = 48.0;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One entry that is no folder. Its name is in its folder's `names`.
struct File {
    at: u32,
    len: u32,
    bytes: u64,
}

struct Folder {
    parent: Option<u32>,
    name: Box<OsStr>,
    /// Itself and everything below it, as far as counted.
    bytes: u64,
    /// Folders here and below that could not be read.
    unread: u32,
    /// It or a folder above it is one a build makes again, so neither it nor
    /// what is below it is looked at for more.
    quiet: bool,
    names: Box<[u8]>,
    files: Box<[File]>,
    folders: Box<[u32]>,
}

impl Folder {
    fn new(parent: Option<u32>, name: &OsStr, bytes: u64, quiet: bool) -> Folder {
        Folder {
            parent,
            name: name.into(),
            bytes,
            unread: 0,
            quiet,
            names: Box::default(),
            files: Box::default(),
            folders: Box::default(),
        }
    }

    fn name_of(&self, file: &File) -> &OsStr {
        let at = file.at as usize;
        OsStr::from_bytes(&self.names[at..at + file.len as usize])
    }
}

#[derive(Default)]
struct Tree {
    /// The counted folder first.
    folders: Vec<Folder>,
    /// Files with several names that have been counted.
    links: HashSet<(u64, u64)>,
    /// The folders a build or an install makes again, as they were noted.
    rebuilds: Vec<Noted>,
    /// Folders that are on another filesystem: where they are, by name.
    away: Vec<(u32, OsString)>,
    /// Free and whole, of the drive.
    space: Option<(u64, u64)>,
    done: bool,
}

impl Tree {
    fn add(&mut self, mut at: u32, bytes: u64, unread: u32) {
        loop {
            let folder = &mut self.folders[at as usize];
            folder.bytes += bytes;
            folder.unread += unread;
            match folder.parent {
                Some(parent) => at = parent,
                None => return,
            }
        }
    }

    /// The folder `below` the counted one.
    fn find(&self, below: &Path) -> Option<u32> {
        let mut at = 0;
        self.folders.first()?;
        for part in below.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            let folder = &self.folders[at as usize];
            at = *folder
                .folders
                .iter()
                .find(|&&sub| &*self.folders[sub as usize].name == name)?;
        }
        Some(at)
    }

    /// What `folder` holds, by name: bytes, and the folder if it is one.
    fn inside(&self, folder: u32) -> impl Iterator<Item = (&OsStr, u64, Option<u32>)> {
        let folder = &self.folders[folder as usize];
        let subs = folder.folders.iter().map(|&sub| {
            let it = &self.folders[sub as usize];
            (&*it.name, it.bytes, Some(sub))
        });
        let files = folder.files.iter();
        subs.chain(files.map(|file| (folder.name_of(file), file.bytes, None)))
    }

    /// Whether folder `at` is below `folder`, that one itself not counted.
    fn below(&self, mut at: u32, folder: u32) -> bool {
        while let Some(parent) = self.folders[at as usize].parent {
            if parent == folder {
                return true;
            }
            at = parent;
        }
        false
    }

    /// Where folder `at` is, the counted folder as it was given.
    fn path(&self, at: u32) -> PathBuf {
        let mut parts = Vec::new();
        let mut here = at;
        while let Some(parent) = self.folders[here as usize].parent {
            parts.push(&*self.folders[here as usize].name);
            here = parent;
        }
        let mut path = PathBuf::from(&*self.folders[here as usize].name);
        for part in parts.into_iter().rev() {
            path.push(part);
        }
        path
    }
}

/// A folder a build or an install makes again, as it was noted in the count.
struct Noted {
    /// The folder it is.
    at: u32,
    kind: Kind,
    id: Identity,
    /// The newest change of it and of what is in it, in seconds.
    changed_at: i64,
}

#[derive(Default)]
struct Queue {
    waiting: Vec<(u32, PathBuf)>,
    /// Waiting, and being read.
    left: usize,
}

struct Shared {
    tree: Mutex<Tree>,
    queue: Mutex<Queue>,
    more: Condvar,
    stop: AtomicBool,
    /// Below a dot folder in it nothing is listed.
    home: Option<PathBuf>,
    /// The number of the filesystem a folder is on.
    device_of: DeviceOf,
}

type DeviceOf = fn(&Path, &fs::Metadata) -> u64;

/// The count of one folder. Dropping it stops it.
pub struct Count {
    root: PathBuf,
    shared: Arc<Shared>,
}

impl Drop for Count {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Under the lock, so that no thread falls asleep past it.
        let _queue = lock(&self.shared.queue);
        self.shared.more.notify_all();
    }
}

/// What is known of one folder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sum {
    pub bytes: u64,
    pub unread: u32,
    pub space: Option<(u64, u64)>,
    pub done: bool,
}

impl Count {
    /// Starts counting `root`. Returns at once: nothing is read on this
    /// thread. `home` is the home folder: nothing in or below a dot folder
    /// like `~/.cache` there is listed as something a build makes again.
    pub fn start(root: PathBuf, home: Option<PathBuf>) -> Count {
        Count::start_on(root, home, |_, meta| meta.dev())
    }

    /// `start`, with the filesystem of each folder told by `device_of`.
    fn start_on(root: PathBuf, home: Option<PathBuf>, device_of: DeviceOf) -> Count {
        let shared = Arc::new(Shared {
            tree: Mutex::default(),
            queue: Mutex::default(),
            more: Condvar::new(),
            stop: AtomicBool::new(false),
            home,
            device_of,
        });
        let (at, theirs) = (root.clone(), shared.clone());
        thread::spawn(move || run(&at, &theirs));
        Count { root, shared }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn done(&self) -> bool {
        lock(&self.shared.tree).done
    }

    /// Whether this count tells, or will tell, about `folder`.
    pub fn covers(&self, folder: &Path) -> bool {
        let Ok(below) = folder.strip_prefix(&self.root) else {
            return false;
        };
        let tree = lock(&self.shared.tree);
        !tree.done || tree.find(below).is_some()
    }

    /// Whether what was counted may be out of date.
    pub fn touched(&self, touched: &Touched) -> bool {
        touched.near(&self.root)
    }

    pub fn sum(&self, folder: &Path) -> Option<Sum> {
        let below = folder.strip_prefix(&self.root).ok()?;
        let tree = lock(&self.shared.tree);
        let it = &tree.folders[tree.find(below)? as usize];
        Some(Sum {
            bytes: it.bytes,
            unread: it.unread,
            space: tree.space,
            done: tree.done,
        })
    }

    /// The folders in `folder` that are on another drive, by name. They are
    /// not counted.
    pub fn away(&self, folder: &Path) -> Vec<OsString> {
        let Ok(below) = folder.strip_prefix(&self.root) else {
            return Vec::new();
        };
        let tree = lock(&self.shared.tree);
        let Some(at) = tree.find(below) else {
            return Vec::new();
        };
        let here = tree.away.iter().filter(|(parent, _)| *parent == at);
        here.map(|(_, name)| name.clone()).collect()
    }

    /// The bytes of those of `paths` that were counted.
    pub fn bytes_of(&self, paths: &[PathBuf]) -> Vec<(PathBuf, u64)> {
        let tree = lock(&self.shared.tree);
        // Each folder is listed once, however many of its things are asked.
        let mut listed: HashMap<&Path, HashMap<&OsStr, u64>> = HashMap::new();
        let mut found = Vec::new();
        for path in paths {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let known = listed.entry(parent).or_insert_with(|| {
                let below = parent.strip_prefix(&self.root).ok();
                let folder = below.and_then(|below| tree.find(below));
                let inside = folder.into_iter().flat_map(|folder| tree.inside(folder));
                inside.map(|(name, bytes, _)| (name, bytes)).collect()
            });
            if let Some(&bytes) = known.get(name) {
                found.push((path.clone(), bytes));
            }
        }
        found
    }

    /// The folders below `folder` that a build or an install makes again, as
    /// far as counted.
    pub fn rebuilds(&self, folder: &Path) -> Vec<Rebuilt> {
        let Ok(below) = folder.strip_prefix(&self.root) else {
            return Vec::new();
        };
        let tree = lock(&self.shared.tree);
        let Some(folder) = tree.find(below) else {
            return Vec::new();
        };
        tree.rebuilds
            .iter()
            .filter(|noted| tree.below(noted.at, folder))
            .map(|noted| Rebuilt {
                path: tree.path(noted.at),
                bytes: tree.folders[noted.at as usize].bytes,
                kind: noted.kind,
                id: noted.id,
                changed_at: noted.changed_at,
            })
            .collect()
    }

    /// The map of `folder` in `width` by `height`. `rows` are the names of its
    /// own tiles.
    pub fn map(&self, folder: &Path, rows: &[&OsStr], width: f32, height: f32) -> Map {
        let mut map = Map::default();
        let Ok(below) = folder.strip_prefix(&self.root) else {
            return map;
        };
        let tree = lock(&self.shared.tree);
        let Some(at) = tree.find(below) else {
            return map;
        };
        let known: HashMap<&OsStr, (u64, Option<u32>)> = tree
            .inside(at)
            .map(|(name, bytes, sub)| (name, (bytes, sub)))
            .collect();
        // One on another drive is not small: it has no size here at all.
        let away: HashSet<&OsStr> = tree
            .away
            .iter()
            .filter(|(parent, _)| *parent == at)
            .map(|(_, name)| &**name)
            .collect();
        let items = rows
            .iter()
            .enumerate()
            .filter(|(_, name)| !away.contains(*name))
            .map(|(row, &name)| {
                let (bytes, sub) = known.get(name).copied().unwrap_or_default();
                Item {
                    name,
                    bytes,
                    sub,
                    row: Some(row),
                }
            })
            .collect();
        let area = Rect {
            x: 0.0,
            y: 0.0,
            w: width,
            h: height,
        };
        map.hidden = place(&tree, items, folder, area, 0, &mut map.tiles);
        map
    }
}

/// Reads the drive's space, then the folders, on this thread and others.
fn run(root: &Path, shared: &Arc<Shared>) {
    let space = rustix::fs::statvfs(root).ok().map(|stat| {
        (
            stat.f_bavail.saturating_mul(stat.f_frsize),
            stat.f_blocks.saturating_mul(stat.f_frsize),
        )
    });
    let meta = fs::metadata(root);
    let (device, own) = meta.as_ref().map_or((0, 0), |meta| {
        ((shared.device_of)(root, meta), meta.blocks() * 512)
    });
    let quiet = barred(root, shared.home.as_deref());
    {
        let mut tree = lock(&shared.tree);
        tree.space = space;
        tree.folders
            .push(Folder::new(None, root.as_os_str(), own, quiet));
    }
    *lock(&shared.queue) = Queue {
        waiting: vec![(0, root.to_path_buf())],
        left: 1,
    };
    let threads = thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    let others: Vec<_> = (1..threads)
        .map(|_| {
            let shared = shared.clone();
            thread::spawn(move || work(&shared, device))
        })
        .collect();
    work(shared, device);
    for other in others {
        // A thread that panicked leaves a count that is not done.
        if other.join().is_err() {
            return;
        }
    }
    if !shared.stop.load(Ordering::Relaxed) {
        lock(&shared.tree).done = true;
    }
}

fn work(shared: &Shared, device: u64) {
    loop {
        let (at, path) = {
            let mut queue = lock(&shared.queue);
            loop {
                if shared.stop.load(Ordering::Relaxed) || queue.left == 0 {
                    return;
                }
                if let Some(job) = queue.waiting.pop() {
                    break job;
                }
                queue = shared
                    .more
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let found = read(shared, at, &path, device);
        let mut queue = lock(&shared.queue);
        queue.left = queue.left + found.len() - 1;
        queue.waiting.extend(found);
        shared.more.notify_all();
    }
}

/// Counts what is directly in one folder and returns the folders found.
fn read(shared: &Shared, at: u32, path: &Path, device: u64) -> Vec<(u32, PathBuf)> {
    let mut names = Vec::new();
    let mut files = Vec::new();
    let mut linked = Vec::new();
    let mut subs = Vec::new();
    let mut away = Vec::new();
    // A folder a build or an install makes again is a `node_modules` with a
    // `package.json` and a lock file beside it, or one with a `CACHEDIR.TAG`
    // of its own.
    let (mut package, mut locked, mut tagged) = (false, false, false);
    let mut failed = false;
    match fs::read_dir(path) {
        Err(_) => failed = true,
        Ok(entries) => {
            for entry in entries {
                if shared.stop.load(Ordering::Relaxed) {
                    return Vec::new();
                }
                // Not following a link.
                let found = entry.and_then(|entry| Ok((entry.file_name(), entry.metadata()?)));
                let (name, meta) = match found {
                    Ok(found) => found,
                    Err(error) => {
                        // One that has just gone is no trouble.
                        failed |= error.kind() != std::io::ErrorKind::NotFound;
                        continue;
                    }
                };
                let bytes = meta.blocks() * 512;
                if meta.is_dir() {
                    // Never onto another filesystem.
                    if (shared.device_of)(&path.join(&name), &meta) == device {
                        subs.push((name, bytes, Identity::of(&meta)));
                    } else {
                        away.push(name);
                    }
                    continue;
                }
                package |= name == "package.json";
                locked |= LOCKS.iter().any(|&lock| name == lock);
                tagged |= name == "CACHEDIR.TAG";
                if meta.nlink() > 1 {
                    linked.push((files.len(), (meta.dev(), meta.ino())));
                }
                files.push(File {
                    at: names.len() as u32,
                    len: name.len() as u32,
                    bytes,
                });
                names.extend_from_slice(name.as_bytes());
            }
        }
    }
    let quiet = lock(&shared.tree).folders[at as usize].quiet;
    let quiet = quiet || shut(path, shared.home.as_deref());
    // Never inside one already noted: one is listed once.
    let cache = (!quiet && tagged && is_tagged(path))
        .then(|| identity_of(path).map(|id| (id, newest(path))))
        .flatten();
    let below = quiet || cache.is_some();
    // Which of the folders here are one, and when each last changed.
    let again: Vec<Option<i64>> = subs
        .iter()
        .map(|(name, _, _)| {
            (package && locked && !below && name.as_bytes() == b"node_modules")
                .then(|| newest(&path.join(name)))
        })
        .collect();
    let mut tree = lock(&shared.tree);
    for (ix, link) in linked {
        if !tree.links.insert(link) {
            files[ix].bytes = 0;
        }
    }
    let mut total: u64 = files.iter().map(|file| file.bytes).sum();
    if let Some((id, changed_at)) = cache {
        tree.rebuilds.push(Noted {
            at,
            kind: Kind::Cache,
            id,
            changed_at,
        });
    }
    tree.away.extend(away.into_iter().map(|name| (at, name)));
    let mut found = Vec::with_capacity(subs.len());
    let mut ids = Vec::with_capacity(subs.len());
    for ((name, bytes, id), changed) in subs.into_iter().zip(again) {
        let folder = tree.folders.len() as u32;
        if let Some(changed_at) = changed {
            tree.rebuilds.push(Noted {
                at: folder,
                kind: Kind::Packages,
                id,
                changed_at,
            });
        }
        tree.folders.push(Folder::new(
            Some(at),
            &name,
            bytes,
            below || changed.is_some(),
        ));
        total += bytes;
        ids.push(folder);
        found.push((folder, path.join(name)));
    }
    let folder = &mut tree.folders[at as usize];
    folder.names = names.into();
    folder.files = files.into();
    folder.folders = ids.into();
    tree.add(at, total, u32::from(failed));
    found
}

/// Whether `path` is a folder holding a CACHEDIR.TAG with the signature line.
fn is_tagged(path: &Path) -> bool {
    // For reading only: nothing outside `ops` may change a file.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(file) = rustix::fs::open(path.join("CACHEDIR.TAG"), flags, Mode::empty()) else {
        return false;
    };
    let file = fs::File::from(file);
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let mut head = [0u8; TAG_HEAD];
    let mut filled = 0;
    let mut reader = &file;
    while filled < head.len() {
        match reader.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    let head = &head[..filled];
    head.starts_with(SIGNATURE)
        && head
            .get(SIGNATURE.len())
            .is_none_or(|&byte| byte == b'\n' || byte == b'\r')
}

/// Whether nothing in `folder` or below it is listed: it is a Trash, or a dot
/// folder directly in `home`, where installed programs keep their things.
fn shut(folder: &Path, home: Option<&Path>) -> bool {
    let Some(name) = folder.file_name().map(OsStr::as_bytes) else {
        return false;
    };
    // The Trash of a drive: `.Trash`, or `.Trash-<uid>`.
    let drives = name == b".Trash"
        || name
            .strip_prefix(b".Trash-")
            .is_some_and(|uid| !uid.is_empty() && uid.iter().all(u8::is_ascii_digit));
    let trash = name == b"Trash" && is_dir(&folder.join("files")) && is_dir(&folder.join("info"));
    drives || trash || (name.starts_with(b".") && in_home(folder, home))
}

/// Whether `folder` is directly in `home`, by whatever links either is reached.
fn in_home(folder: &Path, home: Option<&Path>) -> bool {
    let (Some(parent), Some(home)) = (folder.parent(), home) else {
        return false;
    };
    let known = |path| fs::metadata(path).map(|meta| (meta.dev(), meta.ino()));
    matches!((known(parent), known(home)), (Ok(a), Ok(b)) if a == b)
}

/// Whether `path`, or a folder it is in, is shut. Both as it is written and
/// with its links followed.
fn barred(path: &Path, home: Option<&Path>) -> bool {
    let real = fs::canonicalize(path).ok();
    let real = real.iter().flat_map(|real| real.ancestors());
    path.ancestors()
        .chain(real)
        .any(|folder| shut(folder, home))
}

fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// What the folder at `path` is now, as it is now.
fn identity_of(path: &Path) -> Option<Identity> {
    fs::symlink_metadata(path)
        .ok()
        .map(|meta| Identity::of(&meta))
}

/// The newest change of `path` and of what is directly in it, in seconds.
fn newest(path: &Path) -> i64 {
    let mut newest = fs::symlink_metadata(path).map_or(i64::MIN, |meta| meta.mtime());
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                newest = newest.max(meta.mtime());
            }
        }
    }
    newest
}

/// Whether `path` is a `node_modules` with a `package.json` and a lock file
/// beside it.
fn packages_beside(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let file = |name: &str| fs::symlink_metadata(parent.join(name)).is_ok_and(|m| !m.is_dir());
    path.file_name()
        .is_some_and(|name| name.as_bytes() == b"node_modules")
        && file("package.json")
        && LOCKS.iter().any(|&lock| file(lock))
}

/// What a tile stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum What {
    Folder,
    File,
    /// Those too small for a tile of their own, this many.
    More(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    /// From the top left of the map.
    pub rect: Rect,
    /// 0 for the folder's own tiles; what is in them follows each.
    pub depth: u8,
    pub what: What,
    pub name: OsString,
    pub bytes: u64,
    /// The row it is, for the folder's own tiles.
    pub row: Option<usize>,
    /// The file whose picture it shows.
    pub picture: Option<PathBuf>,
    /// Something is drawn inside it.
    pub filled: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Map {
    pub tiles: Vec<Tile>,
    /// Rows without a tile and not in "+N smaller".
    pub hidden: usize,
}

struct Item<'a> {
    name: &'a OsStr,
    bytes: u64,
    sub: Option<u32>,
    row: Option<usize>,
}

/// Lays `items` into `area` with what is in the folders among them. Returns how
/// many are not drawn at all.
fn place(
    tree: &Tree,
    mut items: Vec<Item>,
    folder: &Path,
    area: Rect,
    depth: u8,
    tiles: &mut Vec<Tile>,
) -> usize {
    items.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(b.name)));
    let bytes: Vec<u64> = items.iter().map(|item| item.bytes).collect();
    let group = group(&bytes, area.w, area.h);
    let moved = |rect: Rect| Rect {
        x: rect.x + area.x,
        y: rect.y + area.y,
        ..rect
    };
    for (item, &rect) in items.iter().zip(&group.rects) {
        let rect = moved(rect);
        let path = folder.join(item.name);
        let picture = item.sub.is_none()
            && rect.w >= PICTURE
            && rect.h >= PICTURE
            && (stage::is_picture(&path) || stage::is_video(&path));
        let ix = tiles.len();
        tiles.push(Tile {
            rect,
            depth,
            what: if item.sub.is_some() {
                What::Folder
            } else {
                What::File
            },
            name: item.name.to_os_string(),
            bytes: item.bytes,
            row: item.row,
            picture: picture.then(|| path.clone()),
            filled: false,
        });
        let Some(sub) = item.sub else {
            continue;
        };
        if depth + 1 >= LEVELS || rect.w < NEST.0 || rect.h < NEST.1 {
            continue;
        }
        let inner = Rect {
            x: rect.x + SIDE,
            y: rect.y + HEAD,
            w: rect.w - 2.0 * SIDE,
            h: rect.h - HEAD - SIDE,
        };
        let inside = tree
            .inside(sub)
            .map(|(name, bytes, sub)| Item {
                name,
                bytes,
                sub,
                row: None,
            })
            .collect();
        place(tree, inside, &path, inner, depth + 1, tiles);
        tiles[ix].filled = tiles.len() > ix + 1;
    }
    if let Some((count, bytes, rect)) = group.more {
        tiles.push(Tile {
            rect: moved(rect),
            depth,
            what: What::More(count),
            name: OsString::new(),
            bytes,
            row: None,
            picture: None,
            filled: false,
        });
    }
    group.hidden
}

/// How the sizes of one folder are drawn.
struct Group {
    /// For the first so many.
    rects: Vec<Rect>,
    /// How many the rest are, their bytes and their tile.
    more: Option<(usize, u64, Rect)>,
    hidden: usize,
}

/// A treemap in true proportion of `bytes`, largest first. What would be under
/// `LEAST` goes into one tile; that one is left out if it is under it too, and
/// nothing else grows into its place.
fn group(bytes: &[u64], width: f32, height: f32) -> Group {
    let total: u64 = bytes.iter().sum();
    let nothing = Group {
        rects: Vec::new(),
        more: None,
        hidden: bytes.len(),
    };
    if total == 0 || width < LEAST || height < LEAST {
        return nothing;
    }
    let area = |bytes: u64| (bytes as f64 / total as f64 * f64::from(width * height)) as f32;
    // A tile with less area than the smallest square cannot be large enough.
    let mut n = bytes.partition_point(|&bytes| area(bytes) >= LEAST * LEAST);
    loop {
        let rest: u64 = bytes[n..].iter().sum();
        let mut values: Vec<f32> = bytes[..n].iter().map(|&bytes| area(bytes)).collect();
        if rest > 0 {
            values.push(area(rest));
        }
        let mut rects = mosaic::lay_out(&values, width, height);
        let small = |rect: &&Rect| rect.w.min(rect.h) < LEAST;
        let bad = rects[..n].iter().filter(small).count();
        if bad > 0 {
            n -= (bad / 2).max(1);
            continue;
        }
        let more = (rest > 0).then(|| rects.pop()).flatten();
        let more = more.filter(|rect| rect.w.min(rect.h) >= LEAST);
        let others = bytes.len() - n;
        return Group {
            rects,
            more: more.map(|rect| (others, rest, rect)),
            hidden: if more.is_some() { 0 } else { others },
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Toward {
    Left,
    Right,
    Up,
    Down,
}

/// The row whose tile lies next to that of row `from`, in that direction.
pub fn next(tiles: &[Tile], from: usize, toward: Toward) -> Option<usize> {
    let own = || tiles.iter().filter(|tile| tile.depth == 0);
    let at = own().find(|tile| tile.row == Some(from))?.rect;
    // Along the way and across it: where each starts and ends.
    let turned = |r: Rect| match toward {
        Toward::Right => ((r.x, r.x + r.w), (r.y, r.y + r.h)),
        Toward::Left => ((-r.x - r.w, -r.x), (r.y, r.y + r.h)),
        Toward::Down => ((r.y, r.y + r.h), (r.x, r.x + r.w)),
        Toward::Up => ((-r.y - r.h, -r.y), (r.x, r.x + r.w)),
    };
    let (along, across) = turned(at);
    own()
        .filter_map(|tile| {
            let row = tile.row.filter(|&row| row != from)?;
            let (a, c) = turned(tile.rect);
            if a.0 < along.1 - 0.5 {
                return None;
            }
            let apart = (c.0.max(across.0) - c.1.min(across.1) + 0.5).max(0.0);
            let middle = ((c.0 + c.1) - (across.0 + across.1)).abs();
            let score = (a.0 - along.1) + apart * 1000.0 + middle * 0.01;
            Some((row, score))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|found| found.0)
}

fn folders(count: u32) -> String {
    match count {
        1 => "1 folder could not be read.".into(),
        _ => format!("{count} folders could not be read."),
    }
}

/// The line above the map.
pub fn line(sum: Option<Sum>, hidden: usize, away: &[OsString]) -> String {
    let Some(sum) = sum.filter(|sum| sum.done) else {
        let so_far = format_size(sum.map_or(0, |sum| sum.bytes));
        return format!("Counting… {so_far} so far");
    };
    let mut line = format!("{} here.", format_size(sum.bytes));
    if let Some((free, whole)) = sum.space {
        line += &format!(" {} free of {}.", format_size(free), format_size(whole));
    }
    match hidden {
        0 => {}
        1 => line += " 1 item too small to draw.",
        _ => line += &format!(" {hidden} items too small to draw."),
    }
    match away {
        [] => {}
        [name] => {
            let name = name.to_string_lossy().replace(char::is_control, " ");
            line += &format!(" {name} is on another drive and not counted.");
        }
        _ => {
            line += &format!(
                " {} folders are on other drives and not counted.",
                away.len()
            );
        }
    }
    if sum.unread > 0 {
        line += " ";
        line += &folders(sum.unread);
    }
    line
}

/// What the notice says after a move to the Trash.
pub fn freed(bytes: u64) -> String {
    format!("{} is free once you empty the Trash", format_size(bytes))
}

/// What makes a folder one that a build or an install makes again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// A `node_modules` with a `package.json` and a lock file beside it.
    Packages,
    /// A folder with a `CACHEDIR.TAG` carrying the signature line.
    Cache,
}

/// One folder a build makes again, as it was when the count found it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rebuilt {
    pub path: PathBuf,
    pub bytes: u64,
    pub kind: Kind,
    /// What it was when the count found it.
    pub id: Identity,
    /// The newest change of it and of what is in it, in seconds.
    pub changed_at: i64,
}

impl Rebuilt {
    /// Whether it changed so recently that it may be in use.
    pub fn just_changed(&self, now: i64) -> bool {
        now - self.changed_at < IN_USE
    }
}

/// Whether `item` may still go: it is still there as it was when it was
/// listed, and still rebuildable. Otherwise what is wrong with it. `home` is
/// the home folder, as for [`Count::start`].
pub fn still_rebuildable(item: &Rebuilt, home: Option<&Path>) -> Result<(), &'static str> {
    let meta = fs::symlink_metadata(&item.path).map_err(|_| "is not there")?;
    if !meta.is_dir() {
        return Err("is not a folder now");
    }
    if Identity::of(&meta) != item.id {
        return Err("changed since it was listed");
    }
    let rebuildable = match item.kind {
        Kind::Packages => packages_beside(&item.path),
        Kind::Cache => is_tagged(&item.path),
    };
    if !rebuildable || barred(&item.path, home) {
        return Err("is not rebuildable now");
    }
    Ok(())
}

/// Where `path` is, with `home` called Home and each part apart.
pub fn place_text(path: &Path, home: Option<&Path>) -> String {
    let shown = |name: &OsStr| name.to_string_lossy().replace(char::is_control, " ");
    if let Some(home) = home
        && let Ok(below) = path.strip_prefix(home)
    {
        let mut parts = vec!["Home".to_string()];
        for part in below.components() {
            if let Component::Normal(name) = part {
                parts.push(shown(name));
            }
        }
        return parts.join(" / ");
    }
    let parts: Vec<String> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(shown(name)),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        "/".into()
    } else {
        parts.join(" / ")
    }
}

/// Where the keyboard is in the "Can be rebuilt" panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spot {
    /// The box of this row.
    Row(usize),
    Cancel,
    Trash,
}

/// What a key does while the "Can be rebuilt" panel is open.
#[derive(Debug, PartialEq)]
pub enum Press {
    /// The key does what it always does.
    Pass,
    Nothing,
    Close,
    Trash,
}

/// One row of the panel.
pub struct Row {
    pub folder: Rebuilt,
    /// Its box is ticked.
    pub picked: bool,
    /// It changed so recently that it may be in use.
    pub changed: bool,
}

/// The "Can be rebuilt" panel, holding the folders as they were when it was
/// opened.
pub struct Panel {
    rows: Vec<Row>,
    spot: Spot,
}

impl Panel {
    /// Holds `items` as they are now, largest first. All are picked but those
    /// that changed just now, which may be in use.
    pub fn open(items: &[Rebuilt], now: i64) -> Panel {
        let mut items = items.to_vec();
        items.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
        let rows = items
            .into_iter()
            .map(|folder| {
                let changed = folder.just_changed(now);
                Row {
                    folder,
                    picked: !changed,
                    changed,
                }
            })
            .collect();
        Panel {
            rows,
            spot: Spot::Cancel,
        }
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn spot(&self) -> Spot {
        self.spot
    }

    /// Switches the box of one row.
    pub fn flip(&mut self, ix: usize) {
        if let Some(row) = self.rows.get_mut(ix) {
            row.picked = !row.picked;
        }
    }

    /// Those picked, in the order shown.
    pub fn picked(&self) -> Vec<Rebuilt> {
        self.rows
            .iter()
            .filter(|row| row.picked)
            .map(|row| row.folder.clone())
            .collect()
    }

    /// What the foot says of what is picked.
    pub fn foot(&self) -> String {
        let bytes: u64 = self
            .rows
            .iter()
            .filter(|row| row.picked)
            .map(|row| row.folder.bytes)
            .sum();
        if bytes == 0 {
            return "Pick what may go.".into();
        }
        format!(
            "{}. The space is free once you empty the Trash.",
            format_size(bytes)
        )
    }

    /// Tab, or Shift+Tab with `by` -1: the rows, "Cancel" and "Move to
    /// Trash", round the end.
    pub fn tab(&mut self, by: isize) {
        let rows = self.rows.len();
        let at = match self.spot {
            Spot::Row(ix) => ix,
            Spot::Cancel => rows,
            Spot::Trash => rows + 1,
        };
        let next = (at as isize + by).rem_euclid(rows as isize + 2) as usize;
        self.spot = match next {
            ix if ix < rows => Spot::Row(ix),
            ix if ix == rows => Spot::Cancel,
            _ => Spot::Trash,
        };
    }

    /// A key while the panel is open. A held key that repeats presses nothing,
    /// as in the question on emptying the Trash.
    pub fn key(&mut self, key: &str, combined: bool, repeated: bool) -> Press {
        if repeated {
            return Press::Nothing;
        }
        if combined {
            return Press::Pass;
        }
        match key {
            "escape" => Press::Close,
            "tab" => {
                self.tab(1);
                Press::Nothing
            }
            "space" | "enter" => match self.spot {
                Spot::Row(ix) => {
                    self.flip(ix);
                    Press::Nothing
                }
                Spot::Cancel => Press::Close,
                Spot::Trash if self.rows.iter().any(|row| row.picked) => Press::Trash,
                Spot::Trash => Press::Nothing,
            },
            _ => Press::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, Instant};

    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            let path =
                std::env::temp_dir().join(format!("spine-sizes-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        fn file(&self, name: &str, bytes: usize) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, vec![1; bytes]).unwrap();
            path
        }

        fn text(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn on_disk(path: &Path) -> u64 {
        fs::symlink_metadata(path).unwrap().blocks() * 512
    }

    /// Everything below `path`, itself included, with no links twice.
    fn walked(path: &Path, seen: &mut HashSet<u64>) -> u64 {
        let meta = fs::symlink_metadata(path).unwrap();
        if !seen.insert(meta.ino()) {
            return 0;
        }
        let mut bytes = meta.blocks() * 512;
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(path)
        {
            for entry in entries {
                bytes += walked(&entry.unwrap().path(), seen);
            }
        }
        bytes
    }

    fn waited(count: Count) -> Count {
        let start = Instant::now();
        while !count.done() {
            assert!(start.elapsed() < Duration::from_secs(120), "never done");
            thread::sleep(Duration::from_millis(1));
        }
        count
    }

    fn counted(path: &Path) -> Count {
        waited(Count::start(path.to_path_buf(), None))
    }

    /// Counted with `home` as the home folder.
    fn counted_in(path: &Path, home: &Path) -> Count {
        waited(Count::start(path.to_path_buf(), Some(home.to_path_buf())))
    }

    fn bytes(count: &Count, folder: &Path) -> u64 {
        count.sum(folder).unwrap().bytes
    }

    #[test]
    fn sizes_sum_is_that_of_the_tree() {
        let temp = Temp::new("sum");
        temp.file("a", 5000);
        temp.file(".hidden/b", 70_000);
        temp.file("deep/er/c", 1);
        let count = counted(&temp.0);
        assert_eq!(bytes(&count, &temp.0), walked(&temp.0, &mut HashSet::new()));
        let deep = temp.0.join("deep");
        assert_eq!(bytes(&count, &deep), walked(&deep, &mut HashSet::new()));
    }

    #[test]
    fn sizes_of_a_sparse_file_are_its_blocks() {
        let temp = Temp::new("sparse");
        let path = temp.0.join("sparse");
        let mut file = fs::File::create(&path).unwrap();
        file.seek(SeekFrom::Start(1 << 30)).unwrap();
        file.write_all(b"x").unwrap();
        drop(file);
        let count = counted(&temp.0);
        let path = [path];
        assert_eq!(
            count.bytes_of(&path),
            [(path[0].clone(), on_disk(&path[0]))]
        );
        assert!(bytes(&count, &temp.0) < 1 << 24);
    }

    #[test]
    fn sizes_count_a_hard_link_once() {
        let temp = Temp::new("links");
        let first = temp.file("a/one", 100_000);
        fs::create_dir(temp.0.join("b")).unwrap();
        fs::hard_link(&first, temp.0.join("b/two")).unwrap();
        let count = counted(&temp.0);
        assert_eq!(bytes(&count, &temp.0), walked(&temp.0, &mut HashSet::new()));
    }

    #[test]
    fn sizes_do_not_follow_a_link_loop() {
        let temp = Temp::new("loop");
        temp.file("a/file", 10_000);
        symlink(&temp.0, temp.0.join("a/up")).unwrap();
        symlink("self", temp.0.join("self")).unwrap();
        let count = counted(&temp.0);
        assert_eq!(bytes(&count, &temp.0), walked(&temp.0, &mut HashSet::new()));
    }

    #[test]
    fn sizes_say_a_locked_folder_was_not_read() {
        let temp = Temp::new("locked");
        temp.file("locked/file", 10);
        let locked = temp.0.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o0)).unwrap();
        // Root reads it all the same.
        let readable = fs::read_dir(&locked).is_ok();
        let count = counted(&temp.0);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if !readable {
            assert_eq!(count.sum(&temp.0).unwrap().unread, 1);
            assert!(line(count.sum(&temp.0), 0, &[]).ends_with("1 folder could not be read."));
        }
    }

    #[test]
    fn sizes_stop_when_cancelled() {
        let temp = Temp::new("cancel");
        for folder in 0..200 {
            temp.file(&format!("{folder}/file"), 1);
        }
        let count = Count::start(temp.0.clone(), None);
        let shared = count.shared.clone();
        drop(count);
        let start = Instant::now();
        // Every thread lets go of it.
        while Arc::strong_count(&shared) > 1 {
            assert!(start.elapsed() < Duration::from_secs(60), "did not stop");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn sizes_are_reused_below_and_dropped_after_a_change() {
        let temp = Temp::new("reuse");
        temp.file("a/b/file", 10_000);
        let count = counted(&temp.0);
        let below = temp.0.join("a/b");
        assert!(count.covers(&temp.0));
        assert!(count.covers(&below));
        assert!(!count.covers(temp.0.parent().unwrap()));
        assert!(!count.covers(&temp.0.join("new")));
        assert!(count.touched(&Touched::of([below.join("other")])));
        assert!(!count.touched(&Touched::of([temp.0.with_file_name("elsewhere")])));
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= b * 0.01
    }

    fn inside(rect: Rect, w: f32, h: f32) -> bool {
        rect.x >= -0.1 && rect.y >= -0.1 && rect.x + rect.w <= w + 0.1 && rect.y + rect.h <= h + 0.1
    }

    fn overlap(a: Rect, b: Rect) -> bool {
        a.x + 0.1 < b.x + b.w
            && b.x + 0.1 < a.x + a.w
            && a.y + 0.1 < b.y + b.h
            && b.y + 0.1 < a.y + a.h
    }

    #[test]
    fn sizes_layout_has_true_areas_in_the_box_without_overlap() {
        let bytes = [500u64, 250, 120, 60, 40, 30];
        let group = group(&bytes, 800.0, 500.0);
        assert_eq!((group.rects.len(), group.more, group.hidden), (6, None, 0));
        for (i, (&rect, &bytes)) in group.rects.iter().zip(&bytes).enumerate() {
            assert!(close(rect.w * rect.h, bytes as f32 * 400.0), "{rect:?}");
            assert!(inside(rect, 800.0, 500.0), "{rect:?}");
            for &other in &group.rects[i + 1..] {
                assert!(!overlap(rect, other), "{rect:?} {other:?}");
            }
        }
    }

    #[test]
    fn sizes_layout_puts_the_small_ones_in_one_tile() {
        let mut bytes = vec![1_000_000u64, 500_000];
        bytes.extend([1000; 200]);
        let group = group(&bytes, 800.0, 500.0);
        let (count, rest, rect) = group.more.unwrap();
        assert_eq!(count, bytes.len() - group.rects.len());
        assert_eq!(group.hidden, 0);
        let total: u64 = bytes.iter().sum();
        assert!(close(
            rect.w * rect.h,
            rest as f32 / total as f32 * 400_000.0
        ));
        assert!(group.rects.iter().all(|r| r.w.min(r.h) >= LEAST));
    }

    #[test]
    fn sizes_layout_leaves_out_a_rest_too_small_to_see() {
        let group = group(&[1_000_000, 1, 1, 0], 800.0, 500.0);
        assert_eq!((group.rects.len(), group.more, group.hidden), (1, None, 3));
        // It does not grow into the place of those left out.
        assert!(group.rects[0].w * group.rects[0].h < 400_000.0 + 0.1);
    }

    #[test]
    fn sizes_map_frames_folders_around_what_they_hold() {
        let temp = Temp::new("map");
        temp.file("big/inner/file", 2_000_000);
        temp.file("small", 500_000);
        let count = counted(&temp.0);
        let names = [OsStr::new("small"), OsStr::new("big")];
        let map = count.map(&temp.0, &names, 800.0, 500.0);
        let depths: Vec<_> = map.tiles.iter().map(|t| (t.depth, t.row)).collect();
        assert_eq!(depths, [(0, Some(1)), (1, None), (2, None), (0, Some(0))]);
        assert!(map.tiles[0].filled);
    }

    fn tile(row: usize, x: f32, y: f32, w: f32, h: f32) -> Tile {
        Tile {
            rect: Rect { x, y, w, h },
            depth: 0,
            what: What::File,
            name: OsString::new(),
            bytes: 1,
            row: Some(row),
            picture: None,
            filled: false,
        }
    }

    #[test]
    fn sizes_arrows_go_to_the_next_tile() {
        let tiles = [
            tile(0, 0.0, 0.0, 100.0, 200.0),
            tile(1, 100.0, 0.0, 100.0, 100.0),
            tile(2, 100.0, 100.0, 50.0, 100.0),
            tile(3, 150.0, 100.0, 50.0, 100.0),
        ];
        assert_eq!(next(&tiles, 0, Toward::Right), Some(1));
        assert_eq!(next(&tiles, 1, Toward::Down), Some(2));
        assert_eq!(next(&tiles, 2, Toward::Right), Some(3));
        assert_eq!(next(&tiles, 3, Toward::Up), Some(1));
        assert_eq!(next(&tiles, 2, Toward::Left), Some(0));
        assert_eq!(next(&tiles, 0, Toward::Left), None);
    }

    #[test]
    fn sizes_line_says_what_is_counted() {
        let mut sum = Sum {
            bytes: 92_300_000_000,
            unread: 0,
            space: Some((47_000_000_000, 512_000_000_000)),
            done: true,
        };
        assert_eq!(
            line(Some(sum), 1, &[]),
            "92 GB here. 47 GB free of 512 GB. 1 item too small to draw."
        );
        sum.done = false;
        assert_eq!(line(Some(sum), 0, &[]), "Counting… 92 GB so far");
    }

    /// Stands in for mounts: a folder whose name starts with "drive" is on
    /// another filesystem.
    fn stand_in(path: &Path, meta: &fs::Metadata) -> u64 {
        let name = path.file_name().unwrap_or_default();
        match name.as_bytes().starts_with(b"drive") {
            true => meta.dev() + 1,
            false => meta.dev(),
        }
    }

    #[test]
    fn sizes_a_folder_on_another_drive_is_said_not_called_small() {
        let temp = Temp::new("away");
        temp.file("here", 500_000);
        temp.file("drive/big", 900_000);
        let count = waited(Count::start_on(temp.0.clone(), None, stand_in));
        let rows = [OsStr::new("here"), OsStr::new("drive")];
        let map = count.map(&temp.0, &rows, 600.0, 400.0);
        assert_eq!((map.tiles.len(), map.hidden), (1, 0));
        let away = count.away(&temp.0);
        assert_eq!(away, ["drive"]);
        let sum = count.sum(&temp.0).unwrap();
        assert!(sum.bytes < 900_000);
        let said = line(Some(sum), map.hidden, &away);
        assert!(
            said.ends_with(" drive is on another drive and not counted."),
            "{said}"
        );
        assert!(!said.contains("too small"), "{said}");
        let three = ["a", "b", "c"].map(OsString::from);
        let said = line(Some(sum), 0, &three);
        assert!(
            said.ends_with(" 3 folders are on other drives and not counted."),
            "{said}"
        );
    }

    /// A CACHEDIR.TAG that says its folder is a cache.
    const TAG: &str =
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag.\n";

    /// A folder that says it is a cache, with something in it.
    fn tagged(temp: &Temp, folder: &str) {
        temp.text(&format!("{folder}/CACHEDIR.TAG"), TAG);
        temp.file(&format!("{folder}/debug/object"), 20_000);
    }

    /// The folders below `folder` a build makes again, and what makes each one.
    fn rebuilt(count: &Count, folder: &Path) -> Vec<(PathBuf, Kind)> {
        let mut found: Vec<(PathBuf, Kind)> = count
            .rebuilds(folder)
            .into_iter()
            .map(|item| (item.path, item.kind))
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    fn folder(path: &str, bytes: u64, changed_at: i64) -> Rebuilt {
        Rebuilt {
            path: PathBuf::from(path),
            bytes,
            kind: Kind::Cache,
            id: Identity::default(),
            changed_at,
        }
    }

    #[test]
    fn rebuild_both_kinds_are_listed_with_their_size() {
        let temp = Temp::new("rebuild-kinds");
        temp.file("app/src/main.rs", 100);
        temp.text("app/package.json", "{}");
        temp.text("app/package-lock.json", "{}");
        temp.file("app/node_modules/a/index.js", 30_000);
        tagged(&temp, "app/menu/target");
        // The signature and nothing else is one too.
        temp.text(
            "plain/CACHEDIR.TAG",
            std::str::from_utf8(SIGNATURE).unwrap(),
        );
        temp.file("plain/blob", 1_000);
        let count = counted(&temp.0);
        assert_eq!(
            rebuilt(&count, &temp.0),
            [
                (temp.0.join("app/menu/target"), Kind::Cache),
                (temp.0.join("app/node_modules"), Kind::Packages),
                (temp.0.join("plain"), Kind::Cache),
            ]
        );
        for item in count.rebuilds(&temp.0) {
            assert_eq!(
                item.bytes,
                walked(&item.path, &mut HashSet::new()),
                "{item:?}"
            );
        }
        // What is inside one is counted as it always was.
        assert_eq!(bytes(&count, &temp.0), walked(&temp.0, &mut HashSet::new()));
        // Never the folder itself, and only those below the one asked about.
        assert!(count.rebuilds(&temp.0.join("app/menu/target")).is_empty());
        assert_eq!(
            rebuilt(&count, &temp.0.join("app/menu")),
            [(temp.0.join("app/menu/target"), Kind::Cache)]
        );
    }

    #[test]
    fn rebuild_a_node_modules_without_a_package_json_beside_it_is_not_listed() {
        let temp = Temp::new("rebuild-alone");
        temp.file("app/node_modules/a/index.js", 3_000);
        temp.file("web/node_modules/b/index.js", 3_000);
        // In the folder above, not beside it.
        temp.text("package.json", "{}");
        temp.text("app/yarn.lock", "");
        temp.text("web/yarn.lock", "");
        let count = counted(&temp.0);
        assert!(count.rebuilds(&temp.0).is_empty());
    }

    #[test]
    fn rebuild_a_folder_needs_the_signature_line() {
        let temp = Temp::new("rebuild-sign");
        // The same line with the last sign changed.
        temp.text(
            "wrong/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc56\n",
        );
        temp.text("text/CACHEDIR.TAG", "This folder is a cache.\n");
        temp.file("empty/CACHEDIR.TAG", 0);
        // A folder named CACHEDIR.TAG is no tag.
        fs::create_dir_all(temp.0.join("folder/CACHEDIR.TAG")).unwrap();
        let count = counted(&temp.0);
        assert!(count.rebuilds(&temp.0).is_empty());
    }

    #[test]
    fn rebuild_nested_ones_are_listed_once() {
        let temp = Temp::new("rebuild-nested");
        temp.text("app/package.json", "{}");
        temp.text("app/yarn.lock", "");
        temp.file("app/node_modules/x.js", 1_000);
        // A cache and another node_modules inside it.
        tagged(&temp, "app/node_modules/a/target");
        temp.text("app/node_modules/a/package.json", "{}");
        temp.text("app/node_modules/a/yarn.lock", "");
        temp.file("app/node_modules/a/node_modules/y.js", 1_000);
        // A node_modules inside a cache.
        tagged(&temp, "site/target");
        temp.text("site/target/debug/package.json", "{}");
        temp.text("site/target/debug/yarn.lock", "");
        temp.file("site/target/debug/node_modules/z.js", 1_000);
        let count = counted(&temp.0);
        assert_eq!(
            rebuilt(&count, &temp.0),
            [
                (temp.0.join("app/node_modules"), Kind::Packages),
                (temp.0.join("site/target"), Kind::Cache),
            ]
        );
    }

    #[test]
    fn rebuild_a_dot_folder_in_the_home_itself_is_not_listed() {
        let temp = Temp::new("rebuild-home");
        tagged(&temp, ".cache");
        tagged(&temp, "projects/.cache");
        temp.text("app/package.json", "{}");
        temp.text("app/yarn.lock", "");
        temp.file("app/node_modules/a.js", 1_000);
        let count = counted_in(&temp.0, &temp.0);
        assert_eq!(
            rebuilt(&count, &temp.0),
            [
                (temp.0.join("app/node_modules"), Kind::Packages),
                (temp.0.join("projects/.cache"), Kind::Cache),
            ]
        );
    }

    /// A project with what an install made: `package.json`, `lock` and
    /// `node_modules`.
    fn project(temp: &Temp, folder: &str, lock: &str) {
        temp.text(&format!("{folder}/package.json"), "{}");
        temp.text(&format!("{folder}/{lock}"), "");
        temp.file(&format!("{folder}/node_modules/a.js"), 1_000);
    }

    /// A Trash folder holding a trashed target and a trashed project.
    fn trash_of(temp: &Temp, trash: &str) {
        fs::create_dir_all(temp.0.join(trash).join("info")).unwrap();
        tagged(temp, &format!("{trash}/files/target"));
        project(temp, &format!("{trash}/files/app"), "package-lock.json");
    }

    #[test]
    fn rebuild_nothing_in_a_trash_is_listed() {
        let temp = Temp::new("rebuild-trash");
        trash_of(&temp, ".local/share/Trash");
        trash_of(&temp, "data/Trash");
        // Named Trash alone is an ordinary folder.
        tagged(&temp, "notes/Trash/target");
        symlink(temp.0.join("data/Trash/files"), temp.0.join("link")).unwrap();
        let listed = [(temp.0.join("notes/Trash/target"), Kind::Cache)];
        for home in [Some(temp.0.as_path()), None] {
            let count = waited(Count::start(temp.0.clone(), home.map(Path::to_path_buf)));
            assert_eq!(rebuilt(&count, &temp.0), listed);
            assert!(count.rebuilds(&temp.0.join("data")).is_empty());
            assert!(count.rebuilds(&temp.0.join("data/Trash/files")).is_empty());
        }
        for inside in [
            "data/Trash",
            "data/Trash/files",
            "data/Trash/files/app",
            "link",
        ] {
            let count = counted(&temp.0.join(inside));
            assert!(count.rebuilds(count.root()).is_empty(), "{inside}");
        }
        // The sizes go on counting it.
        let count = counted(&temp.0);
        assert_eq!(bytes(&count, &temp.0), walked(&temp.0, &mut HashSet::new()));
    }

    #[test]
    fn rebuild_nothing_in_a_drives_trash_is_listed() {
        let temp = Temp::new("rebuild-drive");
        trash_of(&temp, ".Trash-1000");
        trash_of(&temp, ".Trash/1000");
        tagged(&temp, "site/target");
        let count = counted(&temp.0);
        assert_eq!(
            rebuilt(&count, &temp.0),
            [(temp.0.join("site/target"), Kind::Cache)]
        );
        for inside in [".Trash-1000/files", ".Trash/1000/files"] {
            let count = counted(&temp.0.join(inside));
            assert!(count.rebuilds(count.root()).is_empty(), "{inside}");
        }
    }

    #[test]
    fn rebuild_a_node_modules_needs_a_lock_file() {
        let temp = Temp::new("rebuild-lock");
        temp.text("bare/package.json", "{}");
        temp.file("bare/node_modules/a.js", 1_000);
        temp.text("locked/package-lock.json", "{}");
        temp.file("locked/node_modules/a.js", 1_000);
        let locks = [
            "bun.lock",
            "bun.lockb",
            "npm-shrinkwrap.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
        ];
        for lock in locks {
            project(&temp, &format!("with/{lock}"), lock);
        }
        let count = counted(&temp.0);
        let listed = locks.map(|lock| {
            let path = temp.0.join("with").join(lock).join("node_modules");
            (path, Kind::Packages)
        });
        assert_eq!(rebuilt(&count, &temp.0), listed);
    }

    #[test]
    fn rebuild_nothing_below_a_dot_folder_in_the_home_is_listed() {
        let temp = Temp::new("rebuild-installed");
        project(&temp, ".vscode/extensions/x", "package-lock.json");
        project(&temp, ".npm/_npx/y", "package-lock.json");
        tagged(&temp, ".rustup/toolchains/z/target");
        project(&temp, "projects/app/.worktrees/a", "yarn.lock");
        let listed = [(
            temp.0.join("projects/app/.worktrees/a/node_modules"),
            Kind::Packages,
        )];
        let count = counted_in(&temp.0, &temp.0);
        assert_eq!(rebuilt(&count, &temp.0), listed);
        for inside in [".vscode", ".vscode/extensions/x", ".rustup/toolchains"] {
            let count = counted_in(&temp.0.join(inside), &temp.0);
            assert!(count.rebuilds(count.root()).is_empty(), "{inside}");
        }
    }

    #[test]
    fn rebuild_the_press_refuses_by_the_same_rules() {
        let temp = Temp::new("rebuild-press");
        tagged(&temp, "Trash/target");
        project(&temp, "app", "yarn.lock");
        tagged(&temp, ".rustup/target");
        let count = counted(&temp.0);
        let items = count.rebuilds(&temp.0);
        assert_eq!(items.len(), 3);
        let at = |name: &str| {
            let path = temp.0.join(name);
            items.iter().find(|item| item.path == path).unwrap()
        };
        let refused = Err("is not rebuildable now");
        // Its folder has become a Trash since it was listed.
        fs::create_dir(temp.0.join("Trash/files")).unwrap();
        fs::create_dir(temp.0.join("Trash/info")).unwrap();
        assert_eq!(still_rebuildable(at("Trash/target"), None), refused);
        // Below a dot folder in the home.
        let installed = at(".rustup/target");
        assert_eq!(still_rebuildable(installed, None), Ok(()));
        assert_eq!(still_rebuildable(installed, Some(&temp.0)), refused);
        // Its lock file is gone.
        fs::remove_file(temp.0.join("app/yarn.lock")).unwrap();
        assert_eq!(still_rebuildable(at("app/node_modules"), None), refused);
    }

    #[test]
    fn rebuild_a_folder_named_target_build_or_dist_is_not_listed_alone() {
        let temp = Temp::new("rebuild-names");
        temp.file("target/debug/object", 20_000);
        temp.file("build/object", 20_000);
        temp.file("dist/app.js", 20_000);
        temp.file("site/target/debug/object", 20_000);
        let count = counted(&temp.0);
        assert!(count.rebuilds(&temp.0).is_empty());
    }

    #[test]
    fn rebuild_one_that_changed_between_listing_and_pressing_stays() {
        let temp = Temp::new("rebuild-changed");
        temp.text("app/package.json", "{}");
        temp.text("app/yarn.lock", "");
        temp.file("app/node_modules/a.js", 10_000);
        tagged(&temp, "menu/target");
        temp.text("site/package.json", "{}");
        temp.text("site/yarn.lock", "");
        temp.file("site/node_modules/b.js", 10_000);
        let count = counted(&temp.0);
        let items = count.rebuilds(&temp.0);
        assert_eq!(items.len(), 3);
        let at = |name: &str| {
            items
                .iter()
                .find(|item| item.path == temp.0.join(name))
                .unwrap()
        };
        // Each one is still as it was listed.
        assert!(
            items
                .iter()
                .all(|item| still_rebuildable(item, None).is_ok())
        );
        // A new file in it, and it is no longer the one that was listed.
        thread::sleep(Duration::from_millis(10));
        temp.file("menu/target/new", 10);
        assert_eq!(
            still_rebuildable(at("menu/target"), None),
            Err("changed since it was listed")
        );
        // Its package.json is gone: no longer one a build makes again.
        fs::remove_file(temp.0.join("app/package.json")).unwrap();
        assert_eq!(
            still_rebuildable(at("app/node_modules"), None),
            Err("is not rebuildable now")
        );
        // And one that is gone.
        fs::remove_dir_all(temp.0.join("site/node_modules")).unwrap();
        assert_eq!(
            still_rebuildable(at("site/node_modules"), None),
            Err("is not there")
        );
    }

    #[test]
    fn rebuild_panel_picks_all_but_those_changed_just_now() {
        let now = 2_000_000;
        let items = [
            folder("/a/old", 5_000_000, now - 2 * IN_USE),
            folder("/a/busy", 9_000_000, now - 60),
            folder("/a/older", 1_000, now - 3 * IN_USE),
        ];
        let mut panel = Panel::open(&items, now);
        let shown: Vec<_> = panel
            .rows()
            .iter()
            .map(|row| (row.folder.path.to_str().unwrap(), row.picked, row.changed))
            .collect();
        // Largest first, and the one that changed just now is not picked.
        assert_eq!(
            shown,
            [
                ("/a/busy", false, true),
                ("/a/old", true, false),
                ("/a/older", true, false),
            ]
        );
        assert_eq!(panel.spot(), Spot::Cancel);
        assert_eq!(panel.picked().len(), 2);
        assert_eq!(
            panel.foot(),
            format!(
                "{}. The space is free once you empty the Trash.",
                format_size(5_001_000)
            )
        );
        panel.flip(0);
        assert_eq!(panel.picked().len(), 3);
        panel.flip(0);
        panel.flip(1);
        panel.flip(2);
        assert!(panel.picked().is_empty());
        assert_eq!(panel.foot(), "Pick what may go.");
    }

    #[test]
    fn rebuild_panel_keys_do_not_repeat() {
        let now = 2_000_000;
        let items = [folder("/a/cache", 5_000_000, now - 2 * IN_USE)];
        let mut panel = Panel::open(&items, now);
        // A held key that repeats presses nothing.
        assert_eq!(panel.key("tab", false, true), Press::Nothing);
        assert_eq!(panel.spot(), Spot::Cancel);
        assert_eq!(panel.key("space", false, true), Press::Nothing);
        assert_eq!(panel.spot(), Spot::Cancel);
        // Tab goes to Move to Trash, the row and back, and Space presses.
        assert_eq!(panel.key("tab", false, false), Press::Nothing);
        assert_eq!(panel.spot(), Spot::Trash);
        assert_eq!(panel.key("tab", false, false), Press::Nothing);
        assert_eq!(panel.spot(), Spot::Row(0));
        assert_eq!(panel.key("space", false, false), Press::Nothing);
        assert!(panel.picked().is_empty());
        assert_eq!(panel.key("enter", false, false), Press::Nothing);
        assert_eq!(panel.picked().len(), 1);
        assert_eq!(panel.key("tab", false, false), Press::Nothing);
        assert_eq!(panel.spot(), Spot::Cancel);
        assert_eq!(panel.key("space", false, false), Press::Close);
        assert_eq!(panel.key("escape", false, false), Press::Close);
        // Shift+Tab goes back.
        panel.tab(-1);
        assert_eq!(panel.spot(), Spot::Row(0));
        panel.tab(2);
        assert_eq!(panel.key("enter", false, false), Press::Trash);
        // With nothing picked there is nothing to press.
        panel.flip(0);
        assert_eq!(panel.key("enter", false, false), Press::Nothing);
        // A command goes on to do what it always does.
        assert_eq!(panel.key("z", true, false), Press::Pass);
    }

    #[test]
    fn rebuild_place_text_names_the_home() {
        let home = Path::new("/home/ben");
        assert_eq!(
            place_text(Path::new("/home/ben/Projects/spine"), Some(home)),
            "Home / Projects / spine"
        );
        assert_eq!(place_text(home, Some(home)), "Home");
        assert_eq!(place_text(Path::new("/"), Some(home)), "/");
        assert_eq!(place_text(Path::new("/mnt/data"), Some(home)), "mnt / data");
        assert_eq!(place_text(Path::new("/home/ben/a"), None), "home / ben / a");
    }

    /// Run by name, for the figures of the ticket.
    #[test]
    #[ignore]
    fn sizes_time_and_memory() {
        let temp = Temp::new("large");
        for folder in 0..2000 {
            let path = temp.0.join(format!("folder-{folder:05}"));
            fs::create_dir(&path).unwrap();
            for file in 0..100 {
                fs::File::create(path.join(format!("some-file-name-{file:04}.txt"))).unwrap();
            }
        }
        let resident = || {
            let status = fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|line| line.starts_with("VmRSS:"));
            line.unwrap().to_string()
        };
        eprintln!("before {}", resident());
        let start = Instant::now();
        let count = counted(&temp.0);
        eprintln!("200,000 files counted in {:?}", start.elapsed());
        eprintln!("after {}", resident());
        let tree = lock(&count.shared.tree);
        let kept: usize = tree
            .folders
            .iter()
            .map(|f| {
                size_of::<Folder>()
                    + f.name.len()
                    + f.names.len()
                    + f.files.len() * size_of::<File>()
                    + f.folders.len() * 4
            })
            .sum();
        eprintln!("kept {kept} bytes");
    }
}
