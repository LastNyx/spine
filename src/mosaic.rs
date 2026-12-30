//! What the stage shows for a folder: a treemap of its contents. Counting the
//! sizes, laying out the tiles and keeping their previews. It only reads. No
//! GPUI types; `Scan::next` blocks, so call it off the UI thread.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::listing::{self, Row, Stat, cut_middle};
use crate::places;
use crate::stage::{self, Text};
use crate::tabs::Tally;

/// Tiles of the folder on the stage, and of a folder framed inside it.
pub const TILES: usize = 16;
pub const INNER_TILES: usize = 9;
/// Area one tile inside a frame wants.
const INNER_AREA: f32 = 11_000.0;
/// A folder tile bigger than this is a frame around its contents.
const FRAME: (f32, f32) = (130.0, 100.0);
/// No tile is narrower or lower than this, unless the whole area is.
const LEAST: (f32, f32) = (88.0, 64.0);
/// Height of a frame's lid, and the space around what is inside, including the
/// tile's own border.
pub const LID: f32 = 34.0;
const EDGE: f32 = 2.0;
const PADDING: f32 = 4.0;
/// Sizes are eased with this power, so that small files stay visible.
const EASE: f32 = 0.42;
const SMALLEST: u64 = 300;
/// The paths a step or a change on disk has touched, kept so that asking about
/// one costs its depth, however many there are.
#[derive(Debug, Default)]
pub struct Touched {
    at: HashSet<PathBuf>,
    /// Those and every folder above them.
    above: HashSet<PathBuf>,
}

impl Touched {
    pub fn of<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Touched {
        let mut touched = Touched::default();
        touched.add(paths);
        touched
    }

    pub fn add<P: AsRef<Path>>(&mut self, paths: impl IntoIterator<Item = P>) {
        for path in paths {
            let path = path.as_ref();
            if self.at.insert(path.to_path_buf()) {
                for above in path.ancestors() {
                    if !self.above.insert(above.to_path_buf()) {
                        break;
                    }
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.at.is_empty()
    }

    /// Whether what is shown of `path` may be out of date: it was touched, or a
    /// folder above or below it.
    pub fn near(&self, path: &Path) -> bool {
        self.above.contains(path) || path.ancestors().any(|above| self.at.contains(above))
    }
}

/// The least a selected folder gets of the selection's mosaic; a little over
/// 12%, as the outer borders lie off the stage.
const FOLDER_SHARE: f32 = 0.13;
/// Selected folders that are sure of a tile.
const SURE_FOLDERS: usize = 7;
/// Entries of a folder looked through for the pictures of its miniature.
const MINIATURE_ENTRIES: usize = 2000;
/// What one folder's size may cost.
const LIMITS: Limits = Limits {
    entries: 20_000,
    time: Duration::from_millis(300),
};
/// A scan shows what it has this often.
const SNAPSHOT: Duration = Duration::from_millis(200);
/// Previews loading at once.
const LOADING: usize = 4;
/// Names that keep only their end when cut are shorter than this.
const SHORT_ROOM: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub bytes: u64,
    /// Not all was counted: there is at least this much.
    pub over: bool,
}

impl Size {
    pub fn text(self) -> String {
        let size = listing::format_size(self.bytes);
        if self.over {
            format!("over {size}")
        } else {
            size
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Folder,
    File,
    /// A link, or anything else that is not to be opened.
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub name: OsString,
    pub kind: Kind,
    /// `None` while it is not counted, or if it may not be.
    pub size: Option<Size>,
    /// What a folder holds, if it was looked into.
    pub inside: Option<Folder>,
}

impl Item {
    fn bytes(&self) -> u64 {
        self.size.map_or(0, |size| size.bytes)
    }
}

/// The size of a selection: the files of `tally` and, of its folders, those
/// `shown` has counted. It is over while anything selected is not counted.
pub fn selected_size(
    tally: Tally,
    shown: Option<&Folder>,
    selected: impl Fn(&OsStr) -> bool,
) -> Size {
    let mut total = Size {
        bytes: tally.bytes,
        over: tally.pending > 0,
    };
    let mut counted = 0;
    for item in shown.into_iter().flat_map(|folder| &folder.items) {
        if item.kind == Kind::Folder
            && item.inside.is_some()
            && selected(&item.name)
            && let Some(size) = item.size
        {
            counted += 1;
            total.bytes += size.bytes;
            total.over |= size.over;
        }
    }
    total.over |= counted < tally.folders;
    total
}

/// The tiles of the selected rows on a stage of `size`, chosen and laid out:
/// it goes through every row, so it is not for the UI thread. `before` is the
/// mosaic on show, whose counted folders are kept. `None` once `stop` is set.
pub fn choose(
    rows: &[Row],
    picked: &HashSet<OsString>,
    before: Option<&Folder>,
    (width, height): (f32, f32),
    stop: &AtomicBool,
) -> Option<(Folder, Vec<Tile>)> {
    let going = || !stop.load(Ordering::Relaxed);
    let selected = rows
        .iter()
        .take_while(|_| going())
        .filter(|row| picked.contains(row.file_name()));
    let mut folder = Folder::of_rows(selected);
    if !going() {
        return None;
    }
    if let Some(before) = before {
        folder.keep(before);
    }
    let tiles = tiles(&folder, width, height);
    Some((folder, tiles))
}

/// What a mosaic of selected rows is made of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Made {
    /// The tab's visit and revision.
    pub visit: u64,
    pub revision: u64,
    /// Counts the times folders among the rows were looked into.
    pub fills: u64,
    /// The stage it is laid out for.
    pub size: (f32, f32),
}

/// Which mosaic of selected rows is on show, and which is being chosen.
#[derive(Default)]
pub struct Choosing {
    shown: Option<Made>,
    running: Option<(Made, Arc<HashSet<OsString>>, Arc<AtomicBool>)>,
}

impl Choosing {
    /// Asks for the mosaic `wanted` of the `picked` names. Returns the flag
    /// that stops the work, if work is to be started. Work for the same
    /// selection is left to finish; a new selection stops it.
    pub fn want(
        &mut self,
        wanted: Made,
        picked: &Arc<HashSet<OsString>>,
    ) -> Option<Arc<AtomicBool>> {
        if let Some((made, names, stop)) = &self.running {
            if made.visit == wanted.visit && Arc::ptr_eq(names, picked) {
                return None;
            }
            stop.store(true, Ordering::Relaxed);
            self.running = None;
        }
        if self.shown == Some(wanted) {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.running = Some((wanted, picked.clone(), stop.clone()));
        Some(stop)
    }

    /// Takes the end of the work that `stop` stops. `None` if its result is to
    /// be dropped; else whether the rows differ from those shown before.
    pub fn finish(&mut self, stop: &Arc<AtomicBool>) -> Option<bool> {
        let (made, ..) = self
            .running
            .take_if(|(_, _, running)| Arc::ptr_eq(running, stop))?;
        let rows = |made: Made| (made.visit, made.revision);
        let fresh = self.shown.map(rows) != Some(rows(made));
        self.shown = Some(made);
        Some(fresh)
    }

    /// Stops the work and forgets what is on show. True if something was.
    pub fn clear(&mut self) -> bool {
        if let Some((_, _, stop)) = self.running.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.shown.take().is_some()
    }

    pub fn shown(&self) -> Option<Made> {
        self.shown
    }

    /// Whether the rows of this visit and revision are on show, and no other
    /// work is going on.
    pub fn settled(&self, visit: u64, revision: u64) -> bool {
        let shown = self.shown.map(|made| (made.visit, made.revision));
        self.running.is_none() && shown == Some((visit, revision))
    }
}

/// The contents of a folder, as far as a mosaic needs them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folder {
    /// The largest first; only as many as can have a tile.
    pub items: Vec<Item>,
    /// How many there are, and their size together.
    pub count: usize,
    pub bytes: u64,
    /// These are selected rows, not what a folder holds.
    pub picked: bool,
}

impl Folder {
    /// Selected rows, to show as a mosaic of their own. Folders among them are
    /// not counted here, as that reads the disk: see `look_into`.
    pub fn of_rows<'a>(rows: impl Iterator<Item = &'a Row>) -> Folder {
        let items: Vec<Item> = rows
            .map(|row| Item {
                name: row.file_name().to_os_string(),
                kind: if row.is_dir { Kind::Folder } else { Kind::File },
                size: (!row.is_dir && row.stat == Stat::Done).then_some(Size {
                    bytes: row.size,
                    over: false,
                }),
                inside: None,
            })
            .collect();
        let mut picked = Folder::of(items.iter(), items.len());
        // The folders go first, so that they are not left to the rest.
        let (mut folders, files): (Vec<Item>, Vec<Item>) = picked
            .items
            .into_iter()
            .partition(|item| item.kind == Kind::Folder);
        let more = folders.split_off(folders.len().min(SURE_FOLDERS));
        picked.items = folders.into_iter().chain(files).chain(more).collect();
        picked.items.truncate(TILES);
        picked.picked = true;
        picked
    }

    /// The names of the folders that have a tile.
    pub fn folder_names(&self) -> Vec<OsString> {
        self.items
            .iter()
            .filter(|item| item.kind == Kind::Folder)
            .map(|item| item.name.clone())
            .collect()
    }

    /// Takes what was found in folders among the items.
    pub fn fill(&mut self, found: Vec<Item>) {
        for found in found {
            let same = |item: &&mut Item| item.kind == Kind::Folder && item.name == found.name;
            if let Some(item) = self.items.iter_mut().find(same) {
                self.bytes = self.bytes - item.bytes() + found.bytes();
                *item = found;
            }
        }
    }

    /// Drops what was found in the touched folders among the selected rows of
    /// `base`. True if something was.
    pub fn forget(&mut self, base: &Path, touched: &Touched) -> bool {
        let mut dropped = false;
        for item in &mut self.items {
            if item.kind == Kind::Folder
                && (item.size.is_some() || item.inside.is_some())
                && touched.near(&base.join(&item.name))
            {
                self.bytes -= item.bytes();
                (item.size, item.inside) = (None, None);
                dropped = true;
            }
        }
        dropped
    }

    /// Takes over what an earlier mosaic of selected rows had found.
    pub fn keep(&mut self, before: &Folder) {
        let looked = before.items.iter().filter(|item| item.inside.is_some());
        self.fill(looked.cloned().collect());
    }

    fn of<'a>(all: impl Iterator<Item = &'a Item>, keep: usize) -> Folder {
        let mut all: Vec<&Item> = all.collect();
        all.sort_by(|a, b| b.bytes().cmp(&a.bytes()).then_with(|| a.name.cmp(&b.name)));
        Folder {
            count: all.len(),
            bytes: all.iter().map(|item| item.bytes()).sum(),
            items: all.into_iter().take(keep).cloned().collect(),
            picked: false,
        }
    }
}

#[derive(Clone, Copy)]
struct Limits {
    entries: usize,
    time: Duration,
}

/// Tells which filesystem something is on.
type Device = Box<dyn Fn(&Path, &Metadata) -> u64 + Send>;

/// What a scan asks about the system.
struct System {
    /// Mount points, and whether each is remote: see `places::mounts`.
    mounts: Vec<(PathBuf, bool)>,
    device: Device,
    /// Whether hidden files are among what a folder is said to hold.
    hidden: bool,
}

impl System {
    fn current(hidden: bool) -> System {
        let table = fs::read("/proc/self/mountinfo").unwrap_or_default();
        System {
            hidden,
            mounts: places::mounts(&table),
            device: Box::new(|_, metadata| metadata.dev()),
        }
    }

    /// Whether `path` is in a remote mount. Looks at the text of the
    /// path only, so a dead server cannot hold it up.
    fn remote(&self, path: &Path) -> bool {
        self.mounts
            .iter()
            .filter(|(point, _)| path.starts_with(point))
            // The deepest; of two at one point the later covers the earlier.
            .max_by_key(|(point, _)| point.components().count())
            .is_some_and(|&(_, remote)| remote)
    }
}

/// Adds up what `folder` holds, staying on its filesystem and following no
/// links, until a limit is hit. Also returns what is directly in it.
fn count(system: &System, folder: &Path, limits: Limits) -> (Size, Vec<Item>) {
    let start = Instant::now();
    let mut total = Size::default();
    let mut children: Vec<Item> = Vec::new();
    let Ok(metadata) = fs::symlink_metadata(folder) else {
        total.over = true;
        return (total, children);
    };
    let device = (system.device)(folder, &metadata);
    let mut entries = 0;
    // Folders still to read, each with the child it counts towards and whether
    // it is that child itself.
    let mut queue: Vec<(PathBuf, Option<usize>, bool)> = vec![(folder.to_path_buf(), None, false)];
    // The direct children come first, then one child after the other.
    while let Some((path, of, child_itself)) = queue.pop() {
        // What that child holds, and the pictures among it.
        let (mut holds, mut pictures) = (0, Vec::new());
        let Ok(read) = fs::read_dir(&path) else {
            total.over = true;
            mark_over(&mut children, of);
            continue;
        };
        for entry in read {
            if entries >= limits.entries || start.elapsed() >= limits.time {
                total.over = true;
                mark_over(&mut children, of);
                for (_, of, _) in queue {
                    mark_over(&mut children, of);
                }
                return (total, children);
            }
            entries += 1;
            let Ok(entry) = entry else {
                total.over = true;
                mark_over(&mut children, of);
                continue;
            };
            let path = entry.path();
            let remote = system.remote(&path);
            // The kind comes from the listing, not from what may be mounted.
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_dir() => Kind::Folder,
                Ok(kind) if kind.is_file() => Kind::File,
                _ => Kind::Other,
            };
            let metadata = if remote { None } else { entry.metadata().ok() };
            let here = metadata
                .as_ref()
                .is_some_and(|metadata| (system.device)(&path, metadata) == device);
            let bytes = match (&metadata, kind) {
                (Some(metadata), Kind::File) if here => metadata.len(),
                _ => 0,
            };
            total.bytes += bytes;
            if child_itself && (system.hidden || !is_hidden(&entry.file_name())) {
                holds += 1;
                let name = entry.file_name();
                if kind == Kind::File && here && stage::is_picture(Path::new(&name)) {
                    pictures.push(Item {
                        name,
                        kind,
                        size: Some(Size { bytes, over: false }),
                        inside: None,
                    });
                }
            }
            let child = of.unwrap_or(children.len());
            if of.is_none() {
                children.push(Item {
                    name: entry.file_name(),
                    kind,
                    size: here.then_some(Size { bytes, over: false }),
                    inside: None,
                });
            } else if let Some(size) = &mut children[child].size {
                size.bytes += bytes;
            }
            if kind == Kind::Folder && here {
                // The folder itself is popped first and alone, so its listing
                // is done before any of these.
                queue.push((path, Some(child), of.is_none()));
            }
        }
        // Only a listing that was read to the end says how many there are.
        if child_itself && let Some(child) = of {
            pictures.sort_by(|a, b| a.name.cmp(&b.name));
            pictures.truncate(FOLDER_PICTURES);
            children[child].inside = Some(Folder {
                items: pictures,
                count: holds,
                ..Folder::default()
            });
        }
    }
    (total, children)
}

fn mark_over(children: &mut [Item], of: Option<usize>) {
    if let Some(size) = of.and_then(|of| children[of].size.as_mut()) {
        size.over = true;
    }
}

/// Counts the folders `names` of the open folder, for the mosaic of selected
/// rows. Links, and folders in a network or FUSE mount or that cannot be read,
/// are left out.
pub fn look_into(open: &Path, names: Vec<OsString>, hidden: bool) -> Vec<Item> {
    let system = System::current(hidden);
    let Ok(open) = fs::canonicalize(open) else {
        return Vec::new();
    };
    let look = |name: OsString| {
        let path = open.join(&name);
        if system.remote(&path) || !fs::symlink_metadata(&path).ok()?.is_dir() {
            return None;
        }
        // All that is directly in it, however long the size count may take.
        let count = fs::read_dir(&path)
            .ok()?
            .flatten()
            .filter(|entry| hidden || !is_hidden(&entry.file_name()))
            .count();
        let (size, mut children) = self::count(&system, &path, LIMITS);
        if !hidden {
            children.retain(|child| !is_hidden(&child.name));
        }
        let mut inside = Folder::of(children.iter(), INNER_TILES);
        inside.count = count;
        Some(Item {
            name,
            kind: Kind::Folder,
            size: Some(size),
            inside: Some(inside),
        })
    };
    names.into_iter().filter_map(look).collect()
}

/// Whether `path`, or what it links to, is in a network or FUSE mount, where no
/// program is run for a tile or a row. What cannot be resolved counts as such.
pub fn is_remote(path: &Path) -> bool {
    leads_far(&System::current(false), path)
}

fn leads_far(system: &System, path: &Path) -> bool {
    fs::canonicalize(path).map_or(true, |path| system.remote(&path))
}

/// The pictures directly in `folder`, by name, for its miniature. None for a
/// link, or in a network or FUSE mount.
pub fn folder_pictures(folder: &Path) -> Vec<PathBuf> {
    let system = System::current(false);
    let (Some(parent), Some(name)) = (folder.parent(), folder.file_name()) else {
        return Vec::new();
    };
    // The user opened the parent, so it may be asked where it leads.
    let Ok(parent) = fs::canonicalize(parent) else {
        return Vec::new();
    };
    let folder = parent.join(name);
    if system.remote(&folder) || !fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(read) = fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut pictures: Vec<PathBuf> = read
        .take(MINIATURE_ENTRIES)
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| !is_hidden(&entry.file_name()))
        .map(|entry| entry.path())
        .filter(|path| stage::is_picture(path))
        .collect();
    pictures.sort();
    pictures
}

/// What a folder's tile in the grid shows.
pub struct Peek {
    /// How many entries it has; `None` if there are too many to read.
    pub count: Option<usize>,
    /// The first of them, folders before files and the largest first, each
    /// with its size.
    pub things: Vec<(PathBuf, u64)>,
}

/// The first `most` things directly in `folder`. `None` for a link, for a
/// folder that may not be read, or in a network or FUSE mount.
pub fn peek(folder: &Path, hidden: bool, most: usize) -> Option<Peek> {
    let system = System::current(hidden);
    let (parent, name) = (folder.parent()?, folder.file_name()?);
    // The user opened the parent, so it may be asked where it leads.
    let folder = fs::canonicalize(parent).ok()?.join(name);
    if system.remote(&folder) || !fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let mut read = fs::read_dir(&folder).ok()?;
    let mut entries: Vec<(bool, u64, PathBuf)> = read
        .by_ref()
        .take(MINIATURE_ENTRIES)
        .flatten()
        .filter(|entry| hidden || !is_hidden(&entry.file_name()))
        .map(|entry| {
            // Of a link, the link itself: nothing is followed.
            let meta = entry.metadata().ok();
            let is_dir = meta.as_ref().is_some_and(Metadata::is_dir);
            let bytes = meta.filter(|m| m.is_file()).map_or(0, |m| m.len());
            (is_dir, bytes, entry.path())
        })
        .collect();
    let count = read.next().is_none().then_some(entries.len());
    entries.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)).then_with(|| a.2.cmp(&b.2)));
    entries.truncate(most);
    let things = entries.into_iter().map(|(_, bytes, path)| (path, bytes));
    Some(Peek {
        count,
        things: things.collect(),
    })
}

/// Which folder a scan reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Key {
    /// The folder that is open in the list.
    pub open: PathBuf,
    /// The folder selected in it; without one, the open folder is shown.
    pub selected: Option<OsString>,
    pub hidden: bool,
    /// Counts the changes seen on disk.
    pub revision: u64,
}

impl Key {
    pub fn path(&self) -> PathBuf {
        match &self.selected {
            Some(name) => self.open.join(name),
            None => self.open.clone(),
        }
    }

    /// Whether only what is in the folder may differ.
    pub fn same_folder(&self, other: &Key) -> bool {
        (&self.open, &self.selected, self.hidden) == (&other.open, &other.selected, other.hidden)
    }
}

/// Reads a folder for its mosaic, a part at a time.
pub struct Scan {
    key: Key,
    system: Option<System>,
    /// The folder with the links of the open folder resolved.
    path: PathBuf,
    items: Vec<Item>,
    next: usize,
    done: bool,
}

impl Scan {
    pub fn new(key: Key) -> Scan {
        Scan {
            key,
            system: None,
            path: PathBuf::new(),
            items: Vec::new(),
            next: 0,
            done: false,
        }
    }

    pub fn key(&self) -> &Key {
        &self.key
    }

    /// The folder as far as it is counted; `None` once all has been returned.
    /// A folder that may not be looked into comes out as `None` inside.
    pub fn next(&mut self) -> Option<Option<Folder>> {
        if self.done {
            return None;
        }
        let start = Instant::now();
        if self.system.is_none() {
            let system = System::current(self.key.hidden);
            let listed = self.list(&system);
            self.system = Some(system);
            if !listed {
                self.done = true;
                return Some(None);
            }
        }
        let system = self.system.as_ref()?;
        while self.next < self.items.len() && start.elapsed() < SNAPSHOT {
            let item = &mut self.items[self.next];
            self.next += 1;
            // Only a folder that was found on this filesystem has a size to
            // come; nothing is counted in a network or FUSE mount.
            if item.kind != Kind::Folder || item.size.is_none() {
                continue;
            }
            let path = self.path.join(&item.name);
            if system.remote(&path) {
                item.size = None;
                continue;
            }
            let (size, mut children) = count(system, &path, LIMITS);
            if !self.key.hidden {
                children.retain(|child| !is_hidden(&child.name));
            }
            item.size = Some(size);
            item.inside = Some(Folder::of(children.iter(), INNER_TILES));
        }
        self.done = self.next >= self.items.len();
        Some(Some(Folder::of(self.items.iter(), TILES)))
    }

    /// Lists the folder itself. False if it may not be or cannot be read.
    fn list(&mut self, system: &System) -> bool {
        // The user opened this one, so it may be asked where it leads.
        let Ok(open) = fs::canonicalize(&self.key.open) else {
            return false;
        };
        self.path = match &self.key.selected {
            Some(name) => open.join(name),
            None => open,
        };
        // A folder that was not opened is not read inside such a mount.
        if self.key.selected.is_some() && system.remote(&self.path) {
            return false;
        }
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return false;
        };
        if !metadata.is_dir() {
            return false;
        }
        let device = (system.device)(&self.path, &metadata);
        let Ok(read) = fs::read_dir(&self.path) else {
            return false;
        };
        for entry in read.flatten() {
            let name = entry.file_name();
            if !self.key.hidden && is_hidden(&name) {
                continue;
            }
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_dir() => Kind::Folder,
                Ok(kind) if kind.is_file() => Kind::File,
                _ => Kind::Other,
            };
            // A mount point of a dead server is not even asked for its size.
            let metadata = if system.remote(&path) && kind == Kind::Folder {
                None
            } else {
                entry.metadata().ok()
            };
            let size = metadata
                .filter(|metadata| (system.device)(&path, metadata) == device)
                .map(|metadata| Size {
                    bytes: if kind == Kind::File {
                        metadata.len()
                    } else {
                        0
                    },
                    over: false,
                });
            self.items.push(Item {
                name,
                kind,
                size,
                inside: None,
            });
        }
        true
    }
}

fn is_hidden(name: &OsString) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Squarified treemap: a rectangle for each of `bytes`, in their order, which
/// together cover `width` by `height`.
#[cfg(test)]
pub fn squarify(bytes: &[u64], width: f32, height: f32) -> Vec<Rect> {
    let values: Vec<f32> = bytes.iter().map(|&bytes| eased(bytes)).collect();
    lay_out(&values, width, height)
}

fn eased(bytes: u64) -> f32 {
    (bytes.max(SMALLEST) as f32).powf(EASE)
}

/// Raises the `values` of the folders until each has `FOLDER_SHARE` of them
/// all, or less if there are too many for that.
fn raise(values: &mut [f32], folders: &[bool]) {
    let count = folders.iter().filter(|&&folder| folder).count();
    let share = FOLDER_SHARE.min(0.96 / count.max(1) as f32);
    let mut raised = vec![false; values.len()];
    loop {
        let (mut others, mut low) = (0.0, 0);
        for (&value, &raised) in values.iter().zip(&raised) {
            if raised {
                low += 1;
            } else {
                others += value;
            }
        }
        let least = share * others / (1.0 - share * low as f32);
        let mut again = false;
        for ((&value, &folder), raised) in values.iter().zip(folders).zip(&mut raised) {
            if folder && !*raised && value < least {
                (*raised, again) = (true, true);
            }
        }
        if !again {
            for (value, &raised) in values.iter_mut().zip(&raised) {
                if raised {
                    *value = least;
                }
            }
            return;
        }
    }
}

/// `lay_out` with the small values lifted until every tile is at least
/// `least` wide and high; `None` if even equal values do not get there.
fn lift(values: &[f32], area: Rect, least: (f32, f32)) -> Option<Vec<Rect>> {
    let largest = values.iter().copied().fold(0.0, f32::max);
    let smallest = values.iter().copied().fold(largest, f32::min);
    let mut floor = smallest.max(largest * 1e-6);
    loop {
        let lifted: Vec<f32> = values.iter().map(|value| value.max(floor)).collect();
        let rects = lay_out(&lifted, area.w, area.h);
        let fits = |r: &Rect| r.w >= least.0 && r.h >= least.1;
        if rects.iter().all(fits) {
            return Some(rects);
        }
        if floor >= largest {
            return None;
        }
        floor = (floor * 1.1).min(largest);
    }
}

/// `squarify` of values that are areas already.
fn lay_out(values: &[f32], width: f32, height: f32) -> Vec<Rect> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|&a, &b| values[b].total_cmp(&values[a]));
    let mut rects = vec![
        Rect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0
        };
        values.len()
    ];
    let (mut x, mut y) = (0.0, 0.0);
    let (mut w, mut h) = (width.max(1.0), height.max(1.0));
    let mut left: f32 = values.iter().sum();
    let mut at = 0;
    while at < order.len() {
        let short = w.min(h);
        let scale = w * h / left;
        let (mut end, mut sum, mut best) = (at, 0.0, f32::INFINITY);
        while end < order.len() {
            let longer = sum + values[order[end]];
            let thickness = longer * scale / short;
            // The first is the largest and the new one the smallest.
            let worst = [order[at], order[end]]
                .into_iter()
                .map(|i| {
                    let length = values[i] * scale / thickness;
                    (length / thickness).max(thickness / length)
                })
                .fold(0.0, f32::max);
            if worst > best {
                break;
            }
            (best, sum) = (worst, longer);
            end += 1;
        }
        let thickness = sum * scale / short;
        let mut along = 0.0;
        for &i in &order[at..end] {
            let length = values[i] * scale / thickness;
            rects[i] = if w >= h {
                Rect {
                    x,
                    y: y + along,
                    w: thickness,
                    h: length,
                }
            } else {
                Rect {
                    x: x + along,
                    y,
                    w: length,
                    h: thickness,
                }
            };
            along += length;
        }
        if w >= h {
            x += thickness;
            w -= thickness;
        } else {
            y += thickness;
            h -= thickness;
        }
        left -= sum;
        at = end;
    }
    rects
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Face {
    File,
    Other,
    /// A folder too small to show what it holds.
    Folder,
    /// A lid over what the folder holds.
    Frame,
    /// Those without a tile of their own, this many.
    More(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    /// Including its border.
    pub rect: Rect,
    /// The folder it is in, from the one shown; empty for that one.
    pub within: PathBuf,
    /// `None` for the tile of the rest.
    pub name: Option<OsString>,
    pub face: Face,
    pub size: Option<Size>,
    /// How many a folder holds, if it was looked into.
    pub holds: Option<usize>,
    /// Pictures of a folder that has no frame, to show in its tile: name and
    /// size.
    pub pictures: Vec<(OsString, u64)>,
    /// Inside a frame.
    pub inner: bool,
    /// A selected folder: its lid tells how many it holds.
    pub picked: bool,
}

/// Pictures one folder tile shows.
const FOLDER_PICTURES: usize = 4;

/// Whether a tile has its name on it; a lower one shows it on hover.
pub fn chip(rect: Rect) -> bool {
    rect.w >= 40.0 && rect.h >= 90.0
}

/// Whether a text file's tile has room for its first lines.
pub fn reads_text(rect: Rect) -> bool {
    rect.w >= 40.0 && rect.h >= 40.0
}

/// The pictures directly in `folder`, among those it kept.
fn pictures(folder: &Folder) -> Vec<(OsString, u64)> {
    folder
        .items
        .iter()
        .filter(|item| item.kind == Kind::File && stage::is_picture(Path::new(&item.name)))
        .filter_map(|item| Some((item.name.clone(), item.size?.bytes)))
        .take(FOLDER_PICTURES)
        .collect()
}

/// The tiles of `folder` on a stage of `width` by `height`, each frame before
/// what is in it. The outer borders lie just off the stage.
pub fn tiles(folder: &Folder, width: f32, height: f32) -> Vec<Tile> {
    let mut tiles = Vec::new();
    let area = Rect {
        x: -EDGE,
        y: -EDGE,
        w: width + 2.0 * EDGE,
        h: height + 2.0 * EDGE,
    };
    place(folder, area, None, &mut tiles);
    tiles
}

fn place(folder: &Folder, area: Rect, within: Option<&Path>, tiles: &mut Vec<Tile>) {
    let cap = match within {
        None => TILES,
        Some(_) => ((area.w * area.h / INNER_AREA) as usize).clamp(2, INNER_TILES),
    };
    let shown = if folder.count > cap {
        cap - 1
    } else {
        folder.items.len()
    };
    let mut items: Vec<&Item> = folder.items.iter().take(shown).collect();
    // The outer tiles lose a border off the stage.
    let off = if within.is_none() { EDGE } else { 0.0 };
    let least = (LEAST.0 + off, LEAST.1 + off);
    let (rest, rest_bytes, rects) = loop {
        let rest = folder.count - items.len();
        let rest_bytes = folder.bytes - items.iter().map(|item| item.bytes()).sum::<u64>();
        let mut values: Vec<f32> = items.iter().map(|item| eased(item.bytes())).collect();
        if rest > 0 {
            values.push(eased(rest_bytes));
        }
        if folder.picked {
            let mut folders: Vec<bool> =
                items.iter().map(|item| item.kind == Kind::Folder).collect();
            folders.resize(values.len(), false);
            raise(&mut values, &folders);
        }
        if let Some(rects) = lift(&values, area, least) {
            break (rest, rest_bytes, rects);
        }
        // One tile is all there is room for, or nearly: it takes the area.
        if values.len() <= 1 {
            break (rest, rest_bytes, lay_out(&values, area.w, area.h));
        }
        // No room for all: the smallest joins the rest, a selected folder last.
        let smallest = (0..items.len()).rev().min_by_key(|&i| {
            let folder = folder.picked && items[i].kind == Kind::Folder;
            (folder, items[i].bytes())
        });
        match smallest {
            Some(i) => items.remove(i),
            None => break (rest, rest_bytes, lay_out(&values, area.w, area.h)),
        };
    };
    let at = |rect: &Rect| Rect {
        x: area.x + rect.x,
        y: area.y + rect.y,
        ..*rect
    };
    let tile = |rect, name, face, size| Tile {
        rect,
        within: within.map(Path::to_path_buf).unwrap_or_default(),
        name,
        face,
        size,
        holds: None,
        pictures: Vec::new(),
        inner: within.is_some(),
        picked: false,
    };
    for (item, rect) in items.iter().zip(&rects) {
        let rect = at(rect);
        let inside = item.inside.as_ref();
        let roomy = rect.w > FRAME.0 && rect.h > FRAME.1;
        // What is inside needs room for a tile under the lid.
        let holding = Rect {
            x: rect.x + EDGE + PADDING,
            y: rect.y + EDGE + LID,
            w: rect.w - 2.0 * (EDGE + PADDING),
            h: rect.h - 2.0 * EDGE - LID - PADDING,
        };
        let holds_tiles = holding.w >= LEAST.0 && holding.h >= LEAST.1;
        let framed = within.is_none() && roomy && holds_tiles && inside.is_some();
        // A selected folder has its lid wherever one fits.
        let lidded = folder.picked && rect.w >= 40.0 && rect.h >= LID + 2.0 * EDGE;
        let face = match item.kind {
            Kind::File => Face::File,
            Kind::Other => Face::Other,
            Kind::Folder if framed || lidded => Face::Frame,
            Kind::Folder => Face::Folder,
        };
        let mut shown = tile(rect, Some(item.name.clone()), face, item.size);
        shown.holds = inside.map(|inside| inside.count);
        shown.picked = folder.picked && item.kind == Kind::Folder;
        if face == Face::Folder {
            shown.pictures = inside.map(pictures).unwrap_or_default();
        }
        tiles.push(shown);
        if face == Face::Frame
            && roomy
            && holds_tiles
            && let Some(inside) = inside
        {
            place(inside, holding, Some(Path::new(&item.name)), tiles);
        }
    }
    if rest > 0
        && let Some(rect) = rects.last()
    {
        let size = Some(Size {
            bytes: rest_bytes,
            over: false,
        });
        tiles.push(tile(at(rect), None, Face::More(rest), size));
    }
}

/// `name` cut to `room`, keeping its ending: only the end if little fits, else
/// both ends.
pub fn label(name: &str, room: f32, width: impl Fn(&str) -> f32) -> String {
    if width(name) <= room {
        return name.to_string();
    }
    let middle = cut_middle(name, room, &width);
    if middle.chars().count() >= SHORT_ROOM {
        return middle;
    }
    let mut shown = String::from("…");
    for (at, _) in name.char_indices().rev() {
        let longer = format!("…{}", &name[at..]);
        if width(&longer) > room {
            break;
        }
        shown = longer;
    }
    shown
}

/// A preview to load for a tile.
#[derive(Clone, Debug, PartialEq)]
pub struct Wanted {
    pub path: PathBuf,
    pub len: u64,
    /// Device pixels of a picture; (0, 0) for text.
    pub size: (u32, u32),
    pub picture: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Content<T> {
    Picture(T),
    Text(Text),
    /// Neither: the size says what there is to say.
    Number,
}

struct Preview<T> {
    wanted: Wanted,
    content: Option<Content<T>>,
    loading: bool,
    /// Touched while it loads: what comes is out of date.
    again: bool,
}

/// The previews of the tiles on screen. `T` is a decoded picture.
pub struct Previews<T> {
    kept: HashMap<PathBuf, Preview<T>>,
    running: usize,
}

impl<T> Default for Previews<T> {
    fn default() -> Self {
        Previews {
            kept: HashMap::new(),
            running: 0,
        }
    }
}

fn picture<T>(content: Option<Content<T>>) -> Option<T> {
    match content {
        Some(Content::Picture(picture)) => Some(picture),
        _ => None,
    }
}

impl<T> Previews<T> {
    pub fn get(&self, path: &Path) -> Option<&Content<T>> {
        self.kept.get(path)?.content.as_ref()
    }

    /// Whether every preview wanted has been loaded.
    pub fn is_idle(&self) -> bool {
        let loaded = |preview: &Preview<T>| preview.content.is_some() && !preview.loading;
        self.kept.values().all(loaded)
    }

    /// Takes the previews the tiles need. Returns those to load now and the
    /// pictures to free.
    pub fn want(&mut self, wanted: Vec<Wanted>) -> (Vec<Wanted>, Vec<T>) {
        let mut before = std::mem::take(&mut self.kept);
        let mut jobs = Vec::new();
        for wanted in wanted {
            let mut preview = before.remove(&wanted.path).unwrap_or_else(|| Preview {
                wanted: wanted.clone(),
                content: None,
                loading: false,
                again: false,
            });
            let stale = preview.wanted != wanted || preview.content.is_none();
            if stale && (!preview.loading || preview.wanted != wanted) && self.running < LOADING {
                // What was there stands in until the new one is.
                preview.wanted = wanted.clone();
                preview.loading = true;
                preview.again = false;
                self.running += 1;
                jobs.push(wanted.clone());
            }
            self.kept.insert(wanted.path, preview);
        }
        let free = before
            .into_values()
            .filter_map(|preview| picture(preview.content))
            .collect();
        (jobs, free)
    }

    /// Drops what is kept of touched paths. Returns the pictures to free.
    pub fn forget(&mut self, touched: &Touched) -> Vec<T> {
        let near = self.kept.iter_mut().filter(|(path, _)| touched.near(path));
        near.filter_map(|(_, preview)| {
            preview.again = preview.loading;
            picture(preview.content.take())
        })
        .collect()
    }

    /// Takes a loaded preview. Returns the picture to free, if any.
    pub fn finish(&mut self, wanted: &Wanted, content: Content<T>) -> Option<T> {
        self.running = self.running.saturating_sub(1);
        match self.kept.get_mut(&wanted.path) {
            Some(preview) if preview.wanted == *wanted => {
                preview.loading = false;
                if std::mem::take(&mut preview.again) {
                    return picture(Some(content));
                }
                picture(preview.content.replace(content))
            }
            // The tile has gone or changed meanwhile.
            _ => picture(Some(content)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_folder_face_takes_folders_first_and_counts_all() {
        let name = format!("spine-grid-peek-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("in/sub")).unwrap();
        fs::write(dir.join("in/small"), "a").unwrap();
        fs::write(dir.join("in/large"), "aaaa").unwrap();
        fs::write(dir.join("in/.hidden"), "a").unwrap();
        let seen = peek(&dir.join("in"), false, 2).unwrap();
        assert_eq!(seen.count, Some(3));
        let names: Vec<_> = seen
            .things
            .iter()
            .map(|(path, _)| path.file_name())
            .collect();
        assert_eq!(names, [Some(OsStr::new("sub")), Some(OsStr::new("large"))]);
        assert_eq!(peek(&dir.join("in"), true, 6).unwrap().count, Some(4));
        assert_eq!(peek(&dir.join("in/sub"), false, 6).unwrap().count, Some(0));
        std::os::unix::fs::symlink(dir.join("in"), dir.join("link")).unwrap();
        assert!(peek(&dir.join("link"), false, 6).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }
    use crate::dnd::Sample;
    use std::os::unix::fs::symlink;

    fn system() -> System {
        System {
            mounts: Vec::new(),
            device: Box::new(|_, metadata| metadata.dev()),
            hidden: false,
        }
    }

    const ROOMY: Limits = Limits {
        entries: 1000,
        time: Duration::from_secs(60),
    };

    fn file(path: PathBuf, len: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; len]).unwrap();
    }

    fn item(name: &str, kind: Kind, bytes: u64) -> Item {
        Item {
            name: name.into(),
            kind,
            size: Some(Size { bytes, over: false }),
            inside: None,
        }
    }

    fn assert_cover(rects: &[Rect], width: f32, height: f32) {
        let area: f32 = rects.iter().map(|r| r.w * r.h).sum();
        assert!((area / (width * height) - 1.0).abs() < 0.001, "{area}");
        for (i, a) in rects.iter().enumerate() {
            assert!(a.w > 0.0 && a.h > 0.0, "{a:?}");
            assert!(a.x >= -0.1 && a.y >= -0.1, "{a:?}");
            assert!(
                a.x + a.w <= width + 0.1 && a.y + a.h <= height + 0.1,
                "{a:?}"
            );
            for b in &rects[i + 1..] {
                let across = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let down = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(across < 0.1 || down < 0.1, "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn tiles_cover_the_area_without_overlap() {
        for count in [1usize, 2, 16, 500] {
            for bytes in [
                vec![0; count],
                (0..count).map(|i| (i as u64 * 7919) % 5_000_000).collect(),
            ] {
                for (width, height) in [(878.0, 830.0), (300.0, 900.0)] {
                    let rects = squarify(&bytes, width, height);
                    assert_eq!(rects.len(), count);
                    assert_cover(&rects, width, height);
                }
            }
        }
    }

    #[test]
    fn sixteen_tiles_at_most_and_frames_hold_nine() {
        let items: Vec<Item> = (0..40)
            .map(|i| item(&format!("{i:02}"), Kind::File, 1000))
            .collect();
        let inner = Folder::of(items.iter(), INNER_TILES);
        let mut folder = item("sub", Kind::Folder, 1_000_000_000);
        folder.inside = Some(inner);
        let all: Vec<Item> = items.into_iter().chain([folder]).collect();
        let shown = tiles(&Folder::of(all.iter(), TILES), 1200.0, 900.0);

        let outer: Vec<&Tile> = shown.iter().filter(|tile| !tile.inner).collect();
        assert_eq!(outer.len(), 16);
        assert_eq!(outer[0].face, Face::Frame);
        assert_eq!(outer[15].face, Face::More(26));
        assert_eq!(outer[15].size.unwrap().bytes, 26_000);
        let inside: Vec<&Tile> = shown.iter().filter(|tile| tile.inner).collect();
        assert!((2..=9).contains(&inside.len()), "{}", inside.len());
        assert_eq!(inside[0].within, Path::new("sub"));
        assert_eq!(
            inside.last().unwrap().face,
            Face::More(40 - (inside.len() - 1))
        );
        let frame = outer[0].rect;
        for tile in inside {
            assert!(tile.rect.y >= frame.y + LID);
            assert!(tile.rect.x >= frame.x && tile.rect.x + tile.rect.w <= frame.x + frame.w);
        }
        // Too small for a frame, a folder is a plain tile.
        let small = tiles(&Folder::of(all.iter(), TILES), 120.0, 90.0);
        assert!(
            small
                .iter()
                .all(|tile| !tile.inner && tile.face != Face::Frame)
        );
    }

    #[test]
    fn a_folder_inside_a_frame_knows_its_pictures_and_count() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        file(root.join("outer/shots/b.png"), 20);
        file(root.join("outer/shots/a.jpg"), 10);
        file(root.join("outer/shots/.hidden.png"), 10);
        file(root.join("outer/shots/deep/c.png"), 10);
        file(root.join("outer/papers/x.txt"), 10);
        fs::create_dir_all(root.join("outer/none")).unwrap();
        let mut scan = Scan::new(Key {
            open: root,
            selected: None,
            hidden: false,
            revision: 0,
        });
        let mut folder = None;
        while let Some(next) = scan.next() {
            folder = next;
        }
        let shown = tiles(&folder.unwrap(), 1200.0, 900.0);
        let inner = |name: &str| {
            let found = shown.iter().find(|tile| {
                tile.inner && tile.name.as_deref() == Some(std::ffi::OsStr::new(name))
            });
            found.unwrap()
        };
        assert_eq!(inner("shots").holds, Some(3));
        assert_eq!(
            inner("shots").pictures,
            [("a.jpg".into(), 10), ("b.png".into(), 20)]
        );
        assert_eq!(inner("papers").holds, Some(1));
        assert!(inner("papers").pictures.is_empty());
        assert_eq!(inner("none").holds, Some(0));
    }

    /// Every tile is at least 88 by 64 on the stage, the outer ones cover it,
    /// and each of the `count` items has a tile or is among the "+N".
    fn assert_no_sliver(folder: &Folder, width: f32, height: f32) -> Vec<Tile> {
        let shown = tiles(folder, width, height);
        for tile in &shown {
            let r = tile.rect;
            let across = (r.x + r.w).min(width) - r.x.max(0.0);
            let down = (r.y + r.h).min(height) - r.y.max(0.0);
            assert!(
                across >= 87.99 && down >= 63.99,
                "{width}x{height}: {across}x{down} {tile:?}"
            );
        }
        let outer: Vec<&Tile> = shown.iter().filter(|tile| !tile.inner).collect();
        let rects: Vec<Rect> = outer
            .iter()
            .map(|tile| Rect {
                x: tile.rect.x + EDGE,
                y: tile.rect.y + EDGE,
                ..tile.rect
            })
            .collect();
        assert_cover(&rects, width + 2.0 * EDGE, height + 2.0 * EDGE);
        let count: usize = outer
            .iter()
            .map(|tile| match tile.face {
                Face::More(rest) => rest,
                _ => 1,
            })
            .sum();
        assert_eq!(count, folder.count);
        shown
    }

    const STAGES: [(f32, f32); 2] = [(1010.0, 840.0), (420.0, 400.0)];

    fn one_huge(count: usize, kind: Kind) -> Vec<Item> {
        let mut items = vec![item("huge", kind, 3_000_000_000)];
        items.extend((1..count).map(|i| item(&format!("small {i:02}"), kind, 300)));
        items
    }

    #[test]
    fn no_sliver_beside_an_item_ten_million_times_larger() {
        for kind in [Kind::File, Kind::Folder] {
            let items = [item("tiny", kind, 1), item("huge", kind, 10_000_000)];
            for (width, height) in STAGES {
                let shown = assert_no_sliver(&Folder::of(items.iter(), TILES), width, height);
                assert_eq!(shown.len(), 2);
            }
        }
    }

    #[test]
    fn no_sliver_among_sixteen_with_one_huge() {
        for kind in [Kind::File, Kind::Folder] {
            let folder = Folder::of(one_huge(16, kind).iter(), TILES);
            for (width, height) in STAGES {
                let shown = assert_no_sliver(&folder, width, height);
                assert_eq!(shown.len(), 16);
                assert_eq!(shown[0].name, Some("huge".into()));
            }
        }
    }

    #[test]
    fn no_sliver_when_there_is_no_room_the_smallest_join_the_rest() {
        let items: Vec<Item> = (0..16)
            .map(|i| item(&format!("{i:02}"), Kind::File, 1_000_000 >> i))
            .collect();
        let shown = assert_no_sliver(&Folder::of(items.iter(), TILES), 300.0, 200.0);
        let (more, named) = shown.split_last().unwrap();
        assert!(!named.is_empty() && matches!(more.face, Face::More(_)));
        for (tile, item) in named.iter().zip(&items) {
            assert_eq!(tile.name.as_ref(), Some(&item.name));
        }
        let rest: u64 = items[named.len()..].iter().map(Item::bytes).sum();
        assert_eq!(more.size.unwrap().bytes, rest);
    }

    #[test]
    fn no_sliver_in_the_mosaic_of_selected_rows() {
        // Selected rows are not in order of size.
        let mut rows = vec![row("folder", true, 0), row("small", false, 10)];
        rows.extend((0..8).map(|i| row(&format!("film {i}"), false, 4_000_000_000)));
        let picked = Folder::of_rows(rows.iter());
        for (width, height) in STAGES {
            assert_no_sliver(&picked, width, height);
        }
        let shown = assert_no_sliver(&picked, 300.0, 200.0);
        let named = |name: &str| shown.iter().any(|t| t.name == Some(name.into()));
        assert!(named("folder") && !named("small"));
    }

    #[test]
    fn no_sliver_inside_a_framed_folder() {
        let mut folder = item("sub", Kind::Folder, 40_000_000_000);
        folder.inside = Some(Folder::of(one_huge(30, Kind::File).iter(), INNER_TILES));
        let items = [folder, item("note", Kind::File, 5)];
        let folder = Folder::of(items.iter(), TILES);
        for (width, height) in STAGES {
            let shown = assert_no_sliver(&folder, width, height);
            assert_eq!(shown[0].face, Face::Frame);
            let inside: Vec<&Tile> = shown.iter().filter(|tile| tile.inner).collect();
            assert!(inside.len() > 1);
            let count: usize = inside
                .iter()
                .map(|tile| match tile.face {
                    Face::More(rest) => rest,
                    _ => 1,
                })
                .sum();
            assert_eq!(count, 30);
        }
    }

    #[test]
    fn no_sliver_at_any_stage_size() {
        let mut items = one_huge(40, Kind::File);
        let mut sub = item("sub", Kind::Folder, 1_000_000);
        sub.inside = Some(Folder::of(items.iter(), INNER_TILES));
        items.push(sub);
        let folder = Folder::of(items.iter(), TILES);
        for width in (90..1400).step_by(41) {
            for height in (70..1000).step_by(13) {
                assert_no_sliver(&folder, width as f32, height as f32);
            }
        }
    }

    fn row(name: &str, is_dir: bool, size: u64) -> Row {
        let mut row = Row::new(0, name.into(), is_dir);
        (row.size, row.stat) = (size, Stat::Done);
        row
    }

    #[test]
    fn a_selected_folder_has_its_share_and_a_lid_among_large_files() {
        let mut rows: Vec<Row> = (0..5)
            .map(|i| row(&format!("film {i}"), false, 4_000_000_000))
            .collect();
        rows.push(row("folder", true, 0));
        let picked = Folder::of_rows(rows.iter());
        for (width, height) in [(878.0, 830.0), (300.0, 900.0), (600.0, 300.0)] {
            let shown = tiles(&picked, width, height);
            let folder = shown
                .iter()
                .find(|tile| tile.name.as_deref() == Some("folder".as_ref()))
                .unwrap();
            let r = folder.rect;
            let across = (r.x + r.w).min(width) - r.x.max(0.0);
            let down = (r.y + r.h).min(height) - r.y.max(0.0);
            let share = across * down / (width * height);
            assert!((0.12..0.2).contains(&share), "{share}");
            assert_eq!((folder.face, folder.picked), (Face::Frame, true));
        }
    }

    #[test]
    fn many_selected_folders_stay_in_sight_beside_files() {
        let mut rows: Vec<Row> = (0..30)
            .map(|i| row(&format!("film {i:02}"), false, 4_000_000_000))
            .collect();
        rows.extend((0..3).map(|i| row(&format!("folder {i}"), true, 0)));
        let shown = tiles(&Folder::of_rows(rows.iter()), 878.0, 830.0);
        let framed = shown.iter().filter(|tile| tile.face == Face::Frame);
        assert_eq!(framed.count(), 3);
        // Nothing but folders: they share the area.
        let only = tiles(&Folder::of_rows(rows[30..].iter()), 878.0, 830.0);
        assert_eq!(only.len(), 3);
        assert!(only.iter().all(|tile| tile.face == Face::Frame));
        assert!(
            only.iter()
                .all(|tile| tile.rect.w * tile.rect.h > 100_000.0)
        );
    }

    #[test]
    fn selected_folders_are_looked_into() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        file(root.join("folder/a.png"), 30);
        file(root.join("folder/sub/b"), 70);
        file(root.join("folder/.hidden"), 5);
        file(root.join("film"), 10);
        symlink(root.join("folder"), root.join("link")).unwrap();
        let rows = [
            row("folder", true, 0),
            row("film", false, 10),
            row("link", true, 0),
        ];
        let mut picked = Folder::of_rows(rows.iter());
        let found = look_into(&root, picked.folder_names(), false);
        picked.fill(found);
        let folder = |picked: &Folder, name: &str| {
            let found = picked.items.iter().find(|item| item.name == name);
            found.unwrap().clone()
        };
        assert_eq!(folder(&picked, "folder").size.unwrap().bytes, 105);
        assert_eq!(folder(&picked, "folder").inside.unwrap().count, 2);
        assert_eq!(picked.bytes, 115);
        // A link is not followed.
        assert_eq!(folder(&picked, "link").inside, None);
        // What was found stays when the selection changes.
        let mut again = Folder::of_rows(rows[..2].iter());
        again.keep(&picked);
        assert_eq!(folder(&again, "folder"), folder(&picked, "folder"));
        assert_eq!(again.bytes, 115);
    }

    #[test]
    fn a_selection_is_over_only_while_a_folder_is_not_counted() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        fs::create_dir_all(root.join("empty")).unwrap();
        file(root.join("folder/a"), 30);
        let rows = [
            row("empty", true, 0),
            row("folder", true, 0),
            row("film", false, 10),
        ];
        let tally = Tally {
            bytes: 10,
            pending: 0,
            folders: 2,
        };
        let size = |bytes, over| Size { bytes, over };
        let mut shown = Folder::of_rows(rows.iter());
        assert_eq!(selected_size(tally, None, |_| true), size(10, true));
        assert_eq!(selected_size(tally, Some(&shown), |_| true), size(10, true));
        shown.fill(look_into(&root, vec!["empty".into()], false));
        assert_eq!(selected_size(tally, Some(&shown), |_| true), size(10, true));
        shown.fill(look_into(&root, vec!["folder".into()], false));
        assert_eq!(
            selected_size(tally, Some(&shown), |_| true),
            size(40, false)
        );
        // Only the empty one stays selected: its size is exact too.
        let one = Tally {
            bytes: 0,
            pending: 0,
            folders: 1,
        };
        let only = |name: &OsStr| name == "empty";
        assert_eq!(selected_size(one, Some(&shown), only), size(0, false));
        let pending = Tally {
            pending: 1,
            ..tally
        };
        assert!(selected_size(pending, Some(&shown), |_| true).over);
    }

    #[test]
    fn the_selected_rows_are_chosen_and_laid_out_until_told_to_stop() {
        let rows = [
            row("a", false, 10),
            row("b", false, 20),
            row("c", false, 30),
        ];
        let picked = HashSet::from(["a".into(), "c".into()]);
        let stop = AtomicBool::new(false);
        let (folder, tiles) = choose(&rows, &picked, None, (600.0, 400.0), &stop).unwrap();
        assert_eq!((folder.picked, folder.count, folder.bytes), (true, 2, 40));
        assert_eq!(tiles, super::tiles(&folder, 600.0, 400.0));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(choose(&rows, &picked, None, (600.0, 400.0), &stop), None);
    }

    #[test]
    fn a_new_selection_drops_the_older_work() {
        let made = |visit, revision, width| Made {
            visit,
            revision,
            fills: 0,
            size: (width, 400.0),
        };
        let first: Arc<HashSet<OsString>> = Arc::new(HashSet::from(["a".into()]));
        let second = Arc::new(HashSet::from(["b".into()]));
        let mut choosing = Choosing::default();
        let old = choosing.want(made(1, 1, 600.0), &first).unwrap();
        // The same selection, read further: the work goes on.
        assert!(choosing.want(made(1, 2, 600.0), &first).is_none());
        assert!(!old.load(Ordering::Relaxed));
        let new = choosing.want(made(1, 3, 600.0), &second).unwrap();
        assert!(old.load(Ordering::Relaxed));
        assert_eq!(choosing.finish(&old), None);
        assert!(!choosing.settled(1, 3));
        assert_eq!(choosing.finish(&new), Some(true));
        assert!(choosing.settled(1, 3));
        assert!(choosing.want(made(1, 3, 600.0), &second).is_none());
        // Another size of the stage is laid out again, of the same rows.
        let resized = choosing.want(made(1, 3, 700.0), &second).unwrap();
        assert_eq!(choosing.finish(&resized), Some(false));
        let last = choosing.want(made(2, 3, 700.0), &second).unwrap();
        assert!(choosing.clear());
        assert!(last.load(Ordering::Relaxed));
        assert_eq!((choosing.finish(&last), choosing.shown()), (None, None));
    }

    #[test]
    fn a_folder_row_finds_its_pictures() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        for name in ["b.png", "a.jpg", "notes.txt", ".c.png", "sub/d.png"] {
            file(root.join("folder").join(name), 1);
        }
        symlink(root.join("folder/a.jpg"), root.join("folder/e.jpg")).unwrap();
        symlink(root.join("folder"), root.join("link")).unwrap();
        let folder = fs::canonicalize(root.join("folder")).unwrap();
        assert_eq!(
            folder_pictures(&root.join("folder")),
            [folder.join("a.jpg"), folder.join("b.png")]
        );
        assert!(folder_pictures(&root.join("link")).is_empty());
        assert!(folder_pictures(&root.join("gone")).is_empty());
    }

    #[test]
    fn narrow_tiles_keep_their_text_and_low_ones_lose_the_name() {
        let rect = |w, h| Rect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        };
        assert!(reads_text(rect(72.0, 120.0)) && chip(rect(72.0, 120.0)));
        assert!(!chip(rect(300.0, 89.0)) && chip(rect(300.0, 90.0)));
        assert!(reads_text(rect(72.0, 60.0)));
        assert!(!reads_text(rect(30.0, 120.0)));
    }

    #[test]
    fn the_size_count_adds_up_and_skips_links_and_other_filesystems() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        file(root.join("a"), 10);
        file(root.join("sub/deep/b"), 100);
        file(root.join("mounted/c"), 1000);
        let outside = temp.dir().join("outside");
        file(outside.join("d"), 10_000);
        symlink(&outside, root.join("sub/link")).unwrap();
        symlink(outside.join("d"), root.join("file-link")).unwrap();
        let mut system = system();
        system.device =
            Box::new(|path, metadata| u64::from(path.ends_with("mounted")) + metadata.dev() * 2);

        let (size, children) = count(&system, &root, ROOMY);
        assert_eq!(
            size,
            Size {
                bytes: 110,
                over: false
            }
        );
        let child = |name: &str| children.iter().find(|child| child.name == name).unwrap();
        assert_eq!(child("sub").size.unwrap().bytes, 100);
        assert_eq!(child("mounted").size, None);
        assert_eq!(child("file-link").kind, Kind::Other);
        assert_eq!(child("file-link").size.unwrap().bytes, 0);
    }

    #[test]
    fn a_network_or_fuse_mount_is_not_read() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        file(root.join("nas/big"), 1000);
        file(root.join("a"), 10);
        let mut system = system();
        system.mounts = vec![("/".into(), false), (root.join("nas"), true)];
        assert!(system.remote(&root.join("nas/big")));
        assert!(!system.remote(&root.join("nas-2")));
        let (size, children) = count(&system, &root, ROOMY);
        assert_eq!(size.bytes, 10);
        assert!(children.iter().any(|c| c.name == "nas" && c.size.is_none()));
    }

    #[test]
    fn a_link_into_a_network_mount_is_remote() {
        let temp = Sample::create().unwrap();
        let root = fs::canonicalize(temp.dir()).unwrap().join("root");
        file(root.join("nas/far.pdf"), 10);
        file(root.join("near.pdf"), 10);
        symlink(root.join("nas/far.pdf"), root.join("far-link.pdf")).unwrap();
        symlink(root.join("near.pdf"), root.join("near-link.pdf")).unwrap();
        symlink(root.join("gone.pdf"), root.join("broken.pdf")).unwrap();
        let mut system = system();
        system.mounts = vec![("/".into(), false), (root.join("nas"), true)];
        let far = |name: &str| leads_far(&system, &root.join(name));
        assert!(far("nas/far.pdf"));
        assert!(far("far-link.pdf"));
        assert!(far("broken.pdf"));
        assert!(!far("near.pdf"));
        assert!(!far("near-link.pdf"));
    }

    #[test]
    fn the_size_count_stops_at_its_limits() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        for i in 0..5 {
            file(root.join(format!("sub/{i}")), 10);
        }
        let limits = |entries, time| Limits { entries, time };
        let (size, children) = count(&system(), &root, limits(3, ROOMY.time));
        assert_eq!(
            size,
            Size {
                bytes: 20,
                over: true
            }
        );
        assert_eq!(children[0].size, Some(size));
        assert_eq!(size.text(), "over 20 B");
        let (size, _) = count(&system(), &root, limits(1000, Duration::ZERO));
        assert_eq!(
            size,
            Size {
                bytes: 0,
                over: true
            }
        );
        assert!(!count(&system(), &root, limits(6, ROOMY.time)).0.over);
    }

    #[test]
    fn a_scan_shows_the_selected_folder_with_sizes_and_hidden_files_as_set() {
        let temp = Sample::create().unwrap();
        let root = temp.dir().join("root");
        file(root.join("folder/sub/a"), 500);
        file(root.join("folder/sub/.b"), 20);
        file(root.join("folder/.hidden"), 9);
        file(root.join("folder/c"), 100);
        let key = |selected: Option<&str>, hidden| Key {
            open: root.clone(),
            selected: selected.map(OsString::from),
            hidden,
            revision: 0,
        };
        let read = |key| {
            let mut scan = Scan::new(key);
            let mut last = None;
            while let Some(folder) = scan.next() {
                last = folder;
            }
            last
        };
        let folder = read(key(Some("folder"), false)).unwrap();
        assert_eq!((folder.count, folder.bytes), (2, 620));
        assert_eq!(folder.items[0].name, "sub");
        assert_eq!(folder.items[0].inside.as_ref().unwrap().count, 1);
        assert_eq!(read(key(Some("folder"), true)).unwrap().count, 3);
        assert_eq!(read(key(None, false)).unwrap().items[0].bytes(), 629);
        assert_eq!(read(key(Some("missing"), false)), None);
    }

    #[test]
    fn names_that_do_not_fit_keep_their_ending() {
        let width = |text: &str| text.chars().count() as f32;
        let name = "Invoice from the shop 2026-04.pdf";
        assert_eq!(label(name, 40.0, width), name);
        assert_eq!(label(name, 9.0, width), "…6-04.pdf");
        let long = label(name, 20.0, width);
        assert!(
            long.starts_with("Invoice") && long.ends_with("-04.pdf"),
            "{long}"
        );
        for room in 8..33 {
            let shown = label(name, room as f32, width);
            assert!(shown.ends_with("-04.pdf"), "{shown}");
            assert!(width(&shown) <= room as f32, "{shown}");
        }
    }

    #[test]
    fn previews_load_a_few_at_a_time_and_free_what_leaves() {
        let wanted = |name: &str, side| Wanted {
            path: name.into(),
            len: 1,
            size: (side, side),
            picture: true,
        };
        let all: Vec<Wanted> = (0..6).map(|i| wanted(&i.to_string(), 10)).collect();
        let mut previews: Previews<u32> = Previews::default();
        let (jobs, free) = previews.want(all.clone());
        assert_eq!((jobs.len(), free.len()), (LOADING, 0));
        assert!(previews.want(all.clone()).0.is_empty());
        assert_eq!(previews.finish(&jobs[0], Content::Picture(1)), None);
        assert_eq!(previews.want(all.clone()).0, [all[4].clone()]);
        // A new size: the old picture stays until the new one is there.
        previews.finish(&jobs[1], Content::Number);
        let (again, _) = previews.want(vec![wanted("0", 20)]);
        assert_eq!(again, [wanted("0", 20)]);
        assert_eq!(previews.get(Path::new("0")), Some(&Content::Picture(1)));
        // A late answer for a tile that has gone is freed.
        assert_eq!(previews.finish(&jobs[2], Content::Picture(3)), Some(3));
        assert_eq!(previews.finish(&again[0], Content::Picture(2)), Some(1));
        assert_eq!(previews.want(Vec::new()).1, [2]);
    }

    #[test]
    fn stale_a_step_below_a_shown_folder_drops_what_is_kept_of_it_and_one_elsewhere_does_not() {
        let touched = Touched::of(["/h/docs/in/new.txt"]);
        let near = |shown: &str| touched.near(Path::new(shown));
        // Above, the path itself and below it; not beside, nor a like name.
        assert!(near("/h/docs") && near("/h/docs/in/new.txt") && near("/h/docs/in/new.txt/x"));
        assert!(!near("/h/other") && !near("/h/docs/in/old.txt") && !near("/h/doc"));

        let wanted = |path: &str| Wanted {
            path: path.into(),
            len: 1,
            size: (1, 1),
            picture: true,
        };
        let all = vec![wanted("/h/docs"), wanted("/h/other")];
        let mut previews: Previews<u32> = Previews::default();
        previews.want(all.clone());
        previews.finish(&all[0], Content::Picture(1));
        previews.finish(&all[1], Content::Picture(2));
        assert_eq!(previews.forget(&touched), [1]);
        assert_eq!(previews.get(Path::new("/h/docs")), None);
        assert_eq!(
            previews.get(Path::new("/h/other")),
            Some(&Content::Picture(2))
        );
        assert_eq!(previews.want(all.clone()).0, [all[0].clone()]);
    }

    #[test]
    fn stale_a_preview_still_loading_is_loaded_again() {
        let wanted = Wanted {
            path: "/h/docs/a".into(),
            len: 1,
            size: (1, 1),
            picture: true,
        };
        let mut previews: Previews<u32> = Previews::default();
        previews.want(vec![wanted.clone()]);
        previews.forget(&Touched::of(["/h/docs"]));
        // Read before the step: not to be shown.
        assert_eq!(previews.finish(&wanted, Content::Picture(1)), Some(1));
        assert_eq!(previews.get(&wanted.path), None);
        assert_eq!(previews.want(vec![wanted.clone()]).0, [wanted]);
    }

    #[test]
    fn stale_a_selected_folder_loses_what_was_found_in_it() {
        let inside = |name: &str| Item {
            inside: Some(Folder::default()),
            ..item(name, Kind::Folder, 10)
        };
        let mut picked = Folder {
            items: vec![inside("docs"), inside("other")],
            count: 2,
            bytes: 20,
            picked: true,
        };
        assert!(!picked.forget(Path::new("/h"), &Touched::of(["/elsewhere"])));
        assert!(picked.forget(Path::new("/h"), &Touched::of(["/h/docs/in/new.txt"])));
        assert_eq!(
            (&picked.items[0].size, &picked.items[0].inside),
            (&None, &None)
        );
        assert!(picked.items[1].inside.is_some());
        assert_eq!(picked.bytes, 10);
    }
}
