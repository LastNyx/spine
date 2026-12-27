//! Our own store of small versions of pictures, in `spine/previews` under the
//! cache folder, and the order they are made in. It writes and removes nothing
//! outside that folder. No GPUI types; the store blocks, so call it off the UI
//! thread.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use md5::{Digest, Md5};

/// The longest side of a small version.
pub const SIDE: u32 = 512;
/// Bytes the folder may hold.
pub const LIMIT: u64 = 500 << 20;
/// No small version is this big.
const ENTRY_BYTES: u64 = 8 << 20;
const TEMP: &str = ".tmp-";
/// A temporary file this old was left behind.
const ABANDONED: Duration = Duration::from_secs(3600);
/// Pictures of a folder that get a small version before they are seen.
pub const FIRST: usize = 300;
/// Small versions made at once.
const MAKING: usize = 2;

/// The name a small version has: it changes with the file's path, size and
/// modification time.
fn entry_name(path: &Path, len: u64, modified: (i64, i64)) -> String {
    let mut digest = Md5::new();
    digest.update(path.as_os_str().as_bytes());
    // No path holds a NUL, so the parts cannot run into each other.
    digest.update([0]);
    digest.update(len.to_le_bytes());
    digest.update(modified.0.to_le_bytes());
    digest.update(modified.1.to_le_bytes());
    let digest = digest.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_entry_name(name: &OsStr) -> bool {
    name.len() == 32 && name.as_bytes().iter().all(u8::is_ascii_hexdigit)
}

pub struct Store {
    /// `spine` under the cache folder, and `previews` in it.
    spine: PathBuf,
    dir: PathBuf,
}

/// Where the small version of a file as it is now belongs. Take it before
/// reading the file, so that a change meanwhile is not stored as current.
pub struct Entry(PathBuf);

impl Store {
    pub fn under(cache: &Path) -> Store {
        let spine = cache.join("spine");
        let dir = spine.join("previews");
        Store { spine, dir }
    }

    /// Both folders are there and neither is a link to somewhere else.
    fn is_ours(&self) -> bool {
        [&self.spine, &self.dir]
            .iter()
            .all(|dir| fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir()))
    }

    /// `None` for what is not a file, and for the store's own files.
    pub fn entry(&self, path: &Path) -> Option<Entry> {
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() || path.starts_with(&self.dir) {
            return None;
        }
        let modified = (metadata.mtime(), metadata.mtime_nsec());
        let name = entry_name(path, metadata.len(), modified);
        Some(Entry(self.dir.join(name)))
    }

    /// Where the contact sheet of a video belongs, beside its small version.
    pub fn sheet_entry(&self, path: &Path) -> Option<Entry> {
        let Entry(small) = self.entry(path)?;
        let mut digest = Md5::new();
        digest.update(small.file_name()?.as_bytes());
        digest.update(b"sheet");
        let name: String = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Some(Entry(self.dir.join(name)))
    }

    pub fn holds(&self, entry: &Entry) -> bool {
        self.is_ours() && fs::symlink_metadata(&entry.0).is_ok_and(|metadata| metadata.is_file())
    }

    /// The small version, marked as used now.
    pub fn load(&self, entry: &Entry) -> Option<DynamicImage> {
        self.load_within(entry, SIDE)
    }

    /// `load` of a picture stored with a longest side of `most`.
    pub fn load_within(&self, entry: &Entry, most: u32) -> Option<DynamicImage> {
        if !self.is_ours() {
            return None;
        }
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags.bits() as i32)
            .open(&entry.0)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(ENTRY_BYTES).read_to_end(&mut bytes).ok()?;
        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(most);
        limits.max_image_height = Some(most);
        reader.limits(limits);
        let picture = reader.decode().ok()?;
        // Only decides what is trimmed first.
        let _ = file.set_modified(SystemTime::now());
        Some(picture)
    }

    /// Stores `picture`, shrunk to `SIDE`, under `entry`.
    pub fn save(&self, entry: &Entry, picture: &DynamicImage) -> io::Result<()> {
        self.save_within(entry, picture, SIDE)
    }

    /// `save` with a longest side of `most`.
    pub fn save_within(&self, entry: &Entry, picture: &DynamicImage, most: u32) -> io::Result<()> {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let mut folders = fs::DirBuilder::new();
        folders.mode(0o700).recursive(true);
        // One at a time: nothing is made behind a link.
        for folder in [&self.spine, &self.dir] {
            folders.create(folder)?;
            if !fs::symlink_metadata(folder)?.is_dir() {
                return Err(io::Error::other("the preview folder is a link"));
            }
        }
        let shrunk;
        let picture = if picture.width() > most || picture.height() > most {
            shrunk = picture.thumbnail(most, most);
            &shrunk
        } else {
            picture
        };
        let mut bytes = Cursor::new(Vec::new());
        if picture.color().has_alpha() {
            DynamicImage::ImageRgba8(picture.to_rgba8()).write_to(&mut bytes, ImageFormat::Png)
        } else {
            JpegEncoder::new_with_quality(&mut bytes, 85).encode_image(&picture.to_rgb8())
        }
        .map_err(io::Error::other)?;
        // Written aside and renamed, so that no half of it is ever read.
        let temp = self.dir.join(format!(
            "{TEMP}{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let written = file
            .write_all(&bytes.into_inner())
            .and_then(|()| fs::rename(&temp, &entry.0));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }

    /// Removes the longest unused until no more than `limit` bytes are left.
    /// Only plain files with the store's own names are touched.
    pub fn trim(&self, limit: u64) {
        if !self.is_ours() {
            return;
        }
        let Ok(read) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut kept = Vec::new();
        let mut total = 0;
        for entry in read.flatten() {
            let name = entry.file_name();
            let temp = name.as_bytes().starts_with(TEMP.as_bytes());
            // Does not follow a link.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() || !(temp || is_entry_name(&name)) {
                continue;
            }
            let used = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if temp {
                if used.elapsed().is_ok_and(|age| age > ABANDONED) {
                    let _ = fs::remove_file(entry.path());
                }
                continue;
            }
            total += metadata.len();
            kept.push((used, metadata.len(), entry.path()));
        }
        kept.sort();
        for (_, len, path) in kept {
            if total <= limit {
                break;
            }
            if fs::remove_file(path).is_ok() {
                total -= len;
            }
        }
    }
}

/// Which small versions to make next for the open folder: those of the rows on
/// screen, then of its first pictures.
#[derive(Default)]
pub struct Warm {
    /// The visit of the folder; `None` once it is closed.
    visit: Option<u64>,
    visible: Vec<OsString>,
    first: Option<Vec<OsString>>,
    tried: HashSet<OsString>,
    /// Also counts those of a folder since closed: they still run.
    running: usize,
}

impl Warm {
    /// Takes which folder is open. Another one drops all that was still to do.
    pub fn open(&mut self, visit: u64) {
        if self.visit != Some(visit) {
            *self = Warm {
                visit: Some(visit),
                running: self.running,
                ..Warm::default()
            };
        }
    }

    pub fn wants_first(&self) -> bool {
        self.first.is_none()
    }

    /// Takes the names of the folder's first pictures, at most `FIRST`.
    pub fn set_first(&mut self, mut names: Vec<OsString>) {
        names.truncate(FIRST);
        self.first = Some(names);
    }

    /// Takes the names of the pictures on screen.
    pub fn see(&mut self, names: Vec<OsString>) {
        self.visible = names;
    }

    /// The pictures to make now.
    pub fn next(&mut self) -> Vec<OsString> {
        let mut jobs = Vec::new();
        for name in self.visible.iter().chain(self.first.iter().flatten()) {
            if self.running >= MAKING {
                break;
            }
            if self.tried.insert(name.clone()) {
                self.running += 1;
                jobs.push(name.clone());
            }
        }
        jobs
    }

    pub fn finished(&mut self) {
        self.running = self.running.saturating_sub(1);
    }

    pub fn is_idle(&self) -> bool {
        self.running == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::os::unix::fs::symlink;

    fn picture(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([255, 0, 0]),
        ))
    }

    fn set_age(path: &Path, seconds: u64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn the_key_changes_with_size_and_modification_time() {
        let path = Path::new("/a/b.png");
        let name = entry_name(path, 10, (5, 6));
        assert!(is_entry_name(OsStr::new(&name)), "{name}");
        assert_eq!(name, entry_name(path, 10, (5, 6)));
        for other in [
            entry_name(path, 11, (5, 6)),
            entry_name(path, 10, (4, 6)),
            entry_name(path, 10, (5, 7)),
            entry_name(Path::new("/a/c.png"), 10, (5, 6)),
        ] {
            assert_ne!(name, other);
        }
    }

    #[test]
    fn a_saved_version_is_small_and_goes_stale_with_its_file() {
        let temp = Sample::create().unwrap();
        let store = Store::under(temp.dir());
        let path = temp.dir().join("source.png");
        fs::write(&path, b"one").unwrap();
        let entry = store.entry(&path).unwrap();
        assert!(!store.holds(&entry));
        store.save(&entry, &picture(2048, 1024)).unwrap();
        let small = store.load(&entry).unwrap();
        assert_eq!((small.width(), small.height()), (SIDE, SIDE / 2));
        fs::write(&path, b"three").unwrap();
        assert!(!store.holds(&store.entry(&path).unwrap()));
        // Nothing is made of the store's own files, or of a folder.
        assert!(store.entry(&entry.0).is_none());
        assert!(store.entry(temp.dir()).is_none());
    }

    #[test]
    fn a_half_written_file_is_never_read() {
        let temp = Sample::create().unwrap();
        let store = Store::under(temp.dir());
        let path = temp.dir().join("source.png");
        fs::write(&path, b"one").unwrap();
        let entry = store.entry(&path).unwrap();
        fs::create_dir_all(&store.dir).unwrap();
        let mut whole = Cursor::new(Vec::new());
        picture(64, 64)
            .write_to(&mut whole, ImageFormat::Png)
            .unwrap();
        let half = &whole.get_ref()[..whole.get_ref().len() / 2];
        // What a writer that was stopped leaves behind.
        fs::write(store.dir.join(format!("{TEMP}1-0")), whole.get_ref()).unwrap();
        assert!(!store.holds(&entry));
        assert!(store.load(&entry).is_none());
        // Nor is a damaged entry shown.
        fs::write(&entry.0, half).unwrap();
        assert!(store.load(&entry).is_none());
        store.save(&entry, &picture(64, 64)).unwrap();
        assert!(store.load(&entry).is_some());
    }

    #[test]
    fn trimming_removes_the_oldest_and_stays_in_its_folder() {
        let temp = Sample::create().unwrap();
        let store = Store::under(temp.dir());
        fs::create_dir_all(&store.dir).unwrap();
        let entry = |n: u32| store.dir.join(format!("{n:032x}"));
        for (n, age) in [(1, 300), (2, 100), (3, 200)] {
            fs::write(entry(n), [0; 100]).unwrap();
            set_age(&entry(n), age);
        }
        let outside = temp.dir().join("outside");
        fs::create_dir(&outside).unwrap();
        let theirs = outside.join(format!("{:032x}", 9));
        fs::write(&theirs, [0; 100]).unwrap();
        set_age(&theirs, 9000);
        symlink(&theirs, entry(4)).unwrap();
        symlink(&outside, entry(5)).unwrap();
        fs::write(store.dir.join("notes"), [0; 100]).unwrap();

        store.trim(200);
        assert!(!entry(1).exists());
        assert!(entry(2).exists() && entry(3).exists());
        store.trim(0);
        assert!(!entry(2).exists() && !entry(3).exists());
        assert!(theirs.exists() && store.dir.join("notes").exists());

        // A preview folder that is a link is left alone altogether.
        let linked = temp.dir().join("linked");
        fs::create_dir_all(linked.join("spine")).unwrap();
        symlink(&outside, linked.join("spine/previews")).unwrap();
        let linked = Store::under(&linked);
        linked.trim(0);
        assert!(theirs.exists());
        let source = temp.dir().join("source.png");
        fs::write(&source, b"one").unwrap();
        let entry = linked.entry(&source).unwrap();
        assert!(linked.save(&entry, &picture(8, 8)).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        // Nor is anything made behind a linked `spine`.
        let behind = temp.dir().join("behind");
        fs::create_dir(&behind).unwrap();
        symlink(&outside, behind.join("spine")).unwrap();
        let behind = Store::under(&behind);
        let entry = behind.entry(&source).unwrap();
        assert!(behind.save(&entry, &picture(8, 8)).is_err());
        assert!(!outside.join("previews").exists());
    }

    fn names(names: &[&str]) -> Vec<OsString> {
        names.iter().map(OsString::from).collect()
    }

    #[test]
    fn visible_rows_come_first_two_at_a_time_until_the_folder_closes() {
        let mut warm = Warm::default();
        warm.open(1);
        assert!(warm.wants_first());
        warm.set_first(names(&["a", "b", "c", "d"]));
        warm.see(names(&["c", "d"]));
        assert_eq!(warm.next(), names(&["c", "d"]));
        assert!(warm.next().is_empty());
        warm.finished();
        assert_eq!(warm.next(), names(&["a"]));
        // Another folder: the old one's are not made, but still count while
        // they run.
        warm.open(2);
        warm.set_first(names(&["x", "y", "z"]));
        assert!(warm.next().is_empty());
        warm.finished();
        assert_eq!(warm.next(), names(&["x"]));
        warm.finished();
        warm.finished();
        assert!(warm.is_idle());
    }

    #[test]
    fn only_the_first_pictures_are_made_ahead() {
        let mut warm = Warm::default();
        warm.open(1);
        warm.set_first((0..FIRST + 5).map(|i| i.to_string().into()).collect());
        let mut made = 0;
        loop {
            let jobs = warm.next();
            if jobs.is_empty() {
                break;
            }
            assert!(jobs.len() <= MAKING);
            for _ in jobs {
                made += 1;
                warm.finished();
            }
        }
        assert_eq!(made, FIRST);
    }
}
