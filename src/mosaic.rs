//! What the stage shows for a folder: a treemap of its contents. Counting the
//! sizes, laying out the tiles and keeping their previews. It only reads. No
//! GPUI types; `Scan::next` blocks, so call it off the UI thread.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::listing::{self, Row, Stat, cut_middle};
use crate::places;
use crate::stage::{self, Text};

/// Tiles of the folder on the stage, and of a folder framed inside it.
const TILES: usize = 16;
const INNER_TILES: usize = 9;
/// Area one tile inside a frame wants.
const INNER_AREA: f32 = 11_000.0;
/// A folder tile bigger than this is a frame around its contents.
const FRAME: (f32, f32) = (130.0, 100.0);
/// Height of a frame's lid, and the space around what is inside, including the
/// tile's own border.
pub const LID: f32 = 34.0;
const EDGE: f32 = 2.0;
const PADDING: f32 = 4.0;
/// Sizes are eased with this power, so that small files stay visible.
const EASE: f32 = 0.42;
const SMALLEST: u64 = 300;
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

/// The contents of a folder, as far as a mosaic needs them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folder {
    /// The largest first; only as many as can have a tile.
    pub items: Vec<Item>,
    /// How many there are, and their size together.
    pub count: usize,
    pub bytes: u64,
}

impl Folder {
    /// Selected rows, to show as a mosaic of their own. Folders among them are
    /// not counted: that would read the disk.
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
        Folder::of(items.iter(), TILES)
    }

    fn of<'a>(all: impl Iterator<Item = &'a Item>, keep: usize) -> Folder {
        let mut all: Vec<&Item> = all.collect();
        all.sort_by(|a, b| b.bytes().cmp(&a.bytes()).then_with(|| a.name.cmp(&b.name)));
        Folder {
            count: all.len(),
            bytes: all.iter().map(|item| item.bytes()).sum(),
            items: all.into_iter().take(keep).cloned().collect(),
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
    /// Mount points, and whether each is a network or FUSE mount.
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

    /// Whether `path` is in a network or FUSE mount. Looks at the text of the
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
                bytes: 0,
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
pub fn squarify(bytes: &[u64], width: f32, height: f32) -> Vec<Rect> {
    let values: Vec<f32> = bytes
        .iter()
        .map(|&bytes| (bytes.max(SMALLEST) as f32).powf(EASE))
        .collect();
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
    let items = &folder.items[..shown.min(folder.items.len())];
    let rest = folder.count - items.len();
    let rest_bytes = folder.bytes - items.iter().map(Item::bytes).sum::<u64>();
    let mut bytes: Vec<u64> = items.iter().map(Item::bytes).collect();
    if rest > 0 {
        bytes.push(rest_bytes);
    }
    let rects = squarify(&bytes, area.w, area.h);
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
    };
    for (item, rect) in items.iter().zip(&rects) {
        let rect = at(rect);
        let inside = item.inside.as_ref();
        let framed = within.is_none() && rect.w > FRAME.0 && rect.h > FRAME.1;
        let face = match item.kind {
            Kind::File => Face::File,
            Kind::Other => Face::Other,
            Kind::Folder if framed && inside.is_some() => Face::Frame,
            Kind::Folder => Face::Folder,
        };
        let mut shown = tile(rect, Some(item.name.clone()), face, item.size);
        shown.holds = inside.map(|inside| inside.count);
        if face == Face::Folder {
            shown.pictures = inside.map(pictures).unwrap_or_default();
        }
        tiles.push(shown);
        if face == Face::Frame
            && let Some(inside) = inside
        {
            let area = Rect {
                x: rect.x + EDGE + PADDING,
                y: rect.y + EDGE + LID,
                w: rect.w - 2.0 * (EDGE + PADDING),
                h: rect.h - 2.0 * EDGE - LID - PADDING,
            };
            place(inside, area, Some(Path::new(&item.name)), tiles);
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
            });
            let stale = preview.wanted != wanted || preview.content.is_none();
            if stale && (!preview.loading || preview.wanted != wanted) && self.running < LOADING {
                // What was there stands in until the new one is.
                preview.wanted = wanted.clone();
                preview.loading = true;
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

    /// Takes a loaded preview. Returns the picture to free, if any.
    pub fn finish(&mut self, wanted: &Wanted, content: Content<T>) -> Option<T> {
        self.running = self.running.saturating_sub(1);
        match self.kept.get_mut(&wanted.path) {
            Some(preview) if preview.wanted == *wanted => {
                preview.loading = false;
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
}
