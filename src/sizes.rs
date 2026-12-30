//! The Sizes view: counting everything below a folder, and the map whose tiles
//! have the area of what they stand for. No GPUI types.
//!
//! A count runs on several threads and can be read while it grows. It keeps a
//! record of 16 bytes and the name for each file, and is only in memory.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::listing::format_size;
use crate::mosaic::{self, Rect, Touched};
use crate::stage;

/// A tile whose short side would be under this is not drawn alone.
pub const LEAST: f32 = 26.0;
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
    names: Box<[u8]>,
    files: Box<[File]>,
    folders: Box<[u32]>,
}

impl Folder {
    fn new(parent: Option<u32>, name: &OsStr, bytes: u64) -> Folder {
        Folder {
            parent,
            name: name.into(),
            bytes,
            unread: 0,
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
}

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
    /// Starts counting `root`. Returns at once: nothing is read on this thread.
    pub fn start(root: PathBuf) -> Count {
        let shared = Arc::new(Shared {
            tree: Mutex::default(),
            queue: Mutex::default(),
            more: Condvar::new(),
            stop: AtomicBool::new(false),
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
        let items = rows
            .iter()
            .enumerate()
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
    let (device, own) = meta
        .as_ref()
        .map_or((0, 0), |meta| (meta.dev(), meta.blocks() * 512));
    {
        let mut tree = lock(&shared.tree);
        tree.space = space;
        tree.folders.push(Folder::new(None, root.as_os_str(), own));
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
                    if meta.dev() == device {
                        subs.push((name, bytes));
                    }
                    continue;
                }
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
    let mut tree = lock(&shared.tree);
    for (ix, link) in linked {
        if !tree.links.insert(link) {
            files[ix].bytes = 0;
        }
    }
    let mut total: u64 = files.iter().map(|file| file.bytes).sum();
    let mut found = Vec::with_capacity(subs.len());
    let mut ids = Vec::with_capacity(subs.len());
    for (name, bytes) in subs {
        let id = tree.folders.len() as u32;
        tree.folders.push(Folder::new(Some(at), &name, bytes));
        total += bytes;
        ids.push(id);
        found.push((id, path.join(name)));
    }
    let folder = &mut tree.folders[at as usize];
    folder.names = names.into();
    folder.files = files.into();
    folder.folders = ids.into();
    tree.add(at, total, u32::from(failed));
    found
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
pub fn line(sum: Option<Sum>, hidden: usize) -> String {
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

    fn counted(path: &Path) -> Count {
        let count = Count::start(path.to_path_buf());
        let start = Instant::now();
        while !count.done() {
            assert!(start.elapsed() < Duration::from_secs(120), "never done");
            thread::sleep(Duration::from_millis(1));
        }
        count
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
            assert!(line(count.sum(&temp.0), 0).ends_with("1 folder could not be read."));
        }
    }

    #[test]
    fn sizes_stop_when_cancelled() {
        let temp = Temp::new("cancel");
        for folder in 0..200 {
            temp.file(&format!("{folder}/file"), 1);
        }
        let count = Count::start(temp.0.clone());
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
            line(Some(sum), 1),
            "92 GB here. 47 GB free of 512 GB. 1 item too small to draw."
        );
        sum.done = false;
        assert_eq!(line(Some(sum), 0), "Counting… 92 GB so far");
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
