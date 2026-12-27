//! What the stage shows: which picture or text is wanted, what to load next and
//! the decoded pictures kept. No GPUI types.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::listing::Row;
use crate::sandbox::{Cancel, Ticket};

/// Bytes of decoded pictures kept.
const LIMIT: usize = 256 << 20;
/// Loads of one kind running at once; a huge one must not hold up the next
/// selection.
const LOADING: usize = 2;
/// Rows looked through, each way, for the next picture.
const SCANNED: usize = 64;

/// One picture file, decoded for one stage size in device pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub path: PathBuf,
    pub len: u64,
    pub size: (u32, u32),
    /// The page of a PDF, from 1; 1 for all else.
    pub page: u32,
}

/// A file that is not a picture, by its name.
#[derive(Clone, Debug, PartialEq)]
pub struct File {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<i64>,
}

/// Whether the name says it is a picture that can be decoded.
pub fn is_picture(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        ["png", "jpg", "jpeg", "webp"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn is_named(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

pub fn is_pdf(path: &Path) -> bool {
    is_named(path, "pdf")
}

/// A PDF or an SVG: shown whole, as a sheet.
pub fn is_document(path: &Path) -> bool {
    is_pdf(path) || is_named(path, "svg")
}

/// Whether there is a picture to show of the file.
pub fn has_picture(path: &Path) -> bool {
    is_picture(path) || is_document(path)
}

/// What the selection asks the stage to show.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Target {
    #[default]
    Nothing,
    /// Text, or else its size.
    File(File),
    Picture(Picture),
}

impl Target {
    pub fn of(folder: &Path, row: Option<&Row>, size: (u32, u32)) -> Target {
        let Some(row) = row.filter(|row| !row.is_dir) else {
            return Target::Nothing;
        };
        let path = folder.join(row.file_name());
        if has_picture(&path) {
            Target::Picture(Picture {
                path,
                len: row.size,
                size,
                page: 1,
            })
        } else {
            Target::File(File {
                path,
                len: row.size,
                modified: row.modified,
            })
        }
    }
}

/// Most times a small picture is enlarged.
const ZOOM: u32 = 4;

/// The whole number of times a picture is enlarged to be shown on a stage, both
/// in pixels; `None` for one that does not fit, which covers the stage.
pub fn zoom(picture: (u32, u32), stage: (u32, u32)) -> Option<u32> {
    let times = |stage: u32, picture: u32| stage.checked_div(picture).unwrap_or(0);
    let most = times(stage.0, picture.0).min(times(stage.1, picture.1));
    (most > 0).then(|| most.min(ZOOM))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Quality {
    Small,
    Sharp,
}

/// Something to load off the UI thread.
#[derive(Clone, Debug, PartialEq)]
pub enum Job {
    /// A document picture is asked for with `Stage::cancel_of`.
    /// The answer to `Small` may be sharp, if nothing quicker is to be had.
    Picture(Picture, Quality),
    Text(File),
}

/// The first lines of a text file.
pub type Text = Arc<[String]>;

/// What is on the stage.
#[derive(Default)]
pub enum View<T> {
    #[default]
    Nothing,
    Number(u64),
    /// Its size, and why it cannot be shown.
    Refused(u64, String),
    /// A picture that is not decoded yet: its name and size.
    Coming(String, u64),
    Text(Text),
    Picture(T),
}

struct Kept<T> {
    picture: Picture,
    quality: Quality,
    value: T,
    bytes: usize,
}

/// Decoded pictures, one for each path, the most recently used last.
struct Cache<T> {
    kept: Vec<Kept<T>>,
    limit: usize,
}

impl<T> Cache<T> {
    /// The picture as wanted, or else another decode of the same file.
    fn find(&self, wanted: &Picture) -> Option<(&Kept<T>, Quality)> {
        let kept = self.kept.iter().find(|kept| kept.picture.same_as(wanted))?;
        // One made for another size stands in until the right one is there.
        let quality = if kept.picture == *wanted {
            kept.quality
        } else {
            Quality::Small
        };
        Some((kept, quality))
    }

    fn is_sharp(&self, wanted: &Picture) -> bool {
        matches!(self.find(wanted), Some((_, Quality::Sharp)))
    }

    fn touch(&mut self, path: &Path) {
        if let Some(at) = self.kept.iter().position(|kept| kept.picture.path == path) {
            let kept = self.kept.remove(at);
            self.kept.push(kept);
        }
    }

    /// Keeps `new` and returns what is to be freed: what it replaces, then the
    /// oldest until the rest is within the limit. Pictures in `held` stay.
    fn insert(&mut self, new: Kept<T>, held: &[Option<(&Path, u32)>]) -> Vec<T> {
        let mut free = Vec::new();
        if let Some(at) = self.kept.iter().position(|kept| {
            kept.picture.path == new.picture.path && kept.picture.page == new.picture.page
        }) {
            free.push(self.kept.remove(at).value);
        }
        self.kept.push(new);
        let mut total: usize = self.kept.iter().map(|kept| kept.bytes).sum();
        let mut at = 0;
        while total > self.limit && at < self.kept.len() {
            let picture = &self.kept[at].picture;
            if held.contains(&Some((picture.path.as_path(), picture.page))) {
                at += 1;
            } else {
                let out = self.kept.remove(at);
                total -= out.bytes;
                free.push(out.value);
            }
        }
        free
    }
}

impl Picture {
    /// The same page of the same file, whatever it was decoded for.
    fn same_as(&self, other: &Picture) -> bool {
        (&self.path, self.len, self.page) == (&other.path, other.len, other.page)
    }
}

/// `T` is a decoded picture, as the window holds it.
pub struct Stage<T> {
    target: Target,
    view: View<T>,
    /// The picture and page `view` holds.
    shown: Option<(PathBuf, u32)>,
    /// How good the wanted picture on the stage is, if it is there.
    quality: Option<Quality>,
    /// The wanted file has been looked at.
    read: bool,
    /// An arrow key is held: no sharp decodes.
    held: bool,
    /// Pictures to have ready, the likeliest first.
    ahead: Vec<Picture>,
    cache: Cache<T>,
    /// Running decodes, each with what stops it if it is no longer wanted.
    decoding: Vec<(Picture, Quality, Ticket)>,
    /// How many pages the PDFs seen have.
    counts: HashMap<PathBuf, u32>,
    reading: Vec<File>,
    /// Not to be tried again while they stay wanted.
    failed: Vec<Picture>,
}

impl<T: Clone> Default for Stage<T> {
    fn default() -> Self {
        Stage::with_limit(LIMIT)
    }
}

impl<T: Clone> Stage<T> {
    fn with_limit(limit: usize) -> Self {
        Stage {
            target: Target::Nothing,
            view: View::Nothing,
            shown: None,
            quality: None,
            read: false,
            held: false,
            ahead: Vec::new(),
            cache: Cache {
                kept: Vec::new(),
                limit,
            },
            decoding: Vec::new(),
            counts: HashMap::new(),
            reading: Vec::new(),
            failed: Vec::new(),
        }
    }

    pub fn view(&self) -> &View<T> {
        &self.view
    }

    /// The wanted picture, once it is the one on the stage.
    pub fn showing(&self) -> Option<(&Picture, Quality)> {
        match &self.target {
            Target::Picture(picture) => self.quality.map(|quality| (picture, quality)),
            _ => None,
        }
    }

    /// Whether the picture on the stage is a document, drawn as a sheet.
    pub fn sheet(&self) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|(path, _)| is_document(path))
    }

    /// Nothing is being loaded.
    pub fn is_idle(&self) -> bool {
        self.decoding.is_empty() && self.reading.is_empty()
    }

    /// Forgets every picture, and returns them to be freed.
    pub fn clear(&mut self) -> Vec<T> {
        self.target = Target::Nothing;
        self.view = View::Nothing;
        self.shown = None;
        self.quality = None;
        self.ahead.clear();
        self.drop_unwanted();
        self.cache.kept.drain(..).map(|kept| kept.value).collect()
    }

    /// Takes the selection's target, the pictures likely to be next, and
    /// whether an arrow key is held. Returns what to load now.
    pub fn want(&mut self, target: Target, ahead: Vec<Picture>, held: bool) -> Vec<Job> {
        let mut target = target;
        // A document stays on its page, also when the stage changes size.
        if let (Target::Picture(new), Target::Picture(old)) = (&mut target, &self.target)
            && (&new.path, new.len) == (&old.path, old.len)
        {
            new.page = old.page;
        }
        self.held = held;
        self.ahead = ahead;
        let changed = target != self.target;
        self.target = target;
        self.next_page_ahead();
        if changed {
            self.show_target();
        }
        self.drop_unwanted();
        self.jobs()
    }

    /// For a PDF, what to have ready is its next page.
    fn next_page_ahead(&mut self) {
        let Target::Picture(wanted) = &self.target else {
            return;
        };
        if !is_pdf(&wanted.path) {
            return;
        }
        let pages = self.counts.get(&wanted.path);
        self.ahead = pages
            .filter(|&&pages| wanted.page < pages)
            .map(|_| Picture {
                page: wanted.page + 1,
                ..wanted.clone()
            })
            .into_iter()
            .collect();
    }

    /// Stops the programs that work for what is no longer wanted.
    fn drop_unwanted(&mut self) {
        for (picture, _, ticket) in &self.decoding {
            let wanted = matches!(&self.target, Target::Picture(wanted) if wanted == picture);
            if !wanted && !self.ahead.contains(picture) {
                ticket.cancel();
            }
        }
    }

    /// What tells the decode of a job to stop.
    pub fn cancel_of(&self, picture: &Picture, quality: Quality) -> Cancel {
        self.decoding
            .iter()
            .find(|(running, asked, _)| running == picture && *asked == quality)
            .map(|(_, _, ticket)| ticket.watch())
            .unwrap_or_default()
    }

    /// Takes that a decode stopped because it was told to: nothing failed.
    pub fn cancelled(&mut self, picture: &Picture, quality: Quality) -> Vec<Job> {
        self.decoding
            .retain(|(running, asked, _)| (running, *asked) != (picture, quality));
        self.jobs()
    }

    /// Takes how many pages a PDF has, before the answer that found out.
    pub fn counted(&mut self, path: &Path, pages: u32) {
        self.counts.insert(path.to_path_buf(), pages);
        self.next_page_ahead();
    }

    /// The page of the selected PDF and how many there are.
    pub fn page(&self) -> Option<(u32, u32)> {
        let Target::Picture(wanted) = &self.target else {
            return None;
        };
        let pages = self
            .counts
            .get(&wanted.path)
            .filter(|_| is_pdf(&wanted.path))?;
        Some((wanted.page.min(*pages), *pages))
    }

    /// Turns `by` pages of the selected PDF and returns what to load now.
    pub fn turn(&mut self, by: i32) -> Vec<Job> {
        let Some((page, pages)) = self.page() else {
            return Vec::new();
        };
        let to = page.saturating_add_signed(by).clamp(1, pages);
        let Target::Picture(wanted) = &mut self.target else {
            return Vec::new();
        };
        if to == page {
            return Vec::new();
        }
        wanted.page = to;
        self.next_page_ahead();
        self.show_target();
        self.drop_unwanted();
        self.jobs()
    }

    /// Takes a selected file that cannot be loaded yet: the picture of another
    /// one does not stay under it.
    pub fn leave(&mut self, selected: &Path) {
        if matches!(&self.target, Target::Picture(picture) if picture.path != selected) {
            self.target = Target::Nothing;
            self.ahead.clear();
            self.show_target();
            self.drop_unwanted();
        }
    }

    fn show_target(&mut self) {
        self.quality = None;
        self.read = false;
        let wanted = match &self.target {
            Target::Picture(picture) => Some(picture),
            _ => None,
        };
        self.failed
            .retain(|failed| Some(failed) != wanted && self.ahead.contains(failed));
        // A page to come leaves the sheet of its file where it is.
        let turning = wanted
            .is_some_and(|wanted| matches!(&self.shown, Some((path, _)) if *path == wanted.path));
        // What is likely to be seen soon is the last to be thrown out.
        for picture in self.ahead.iter().rev() {
            self.cache.touch(&picture.path);
        }
        match &self.target {
            Target::Nothing => {
                self.view = View::Nothing;
                self.shown = None;
            }
            Target::File(file) => {
                // Only an old text stays while the new one is read.
                if !matches!(self.view, View::Text(_)) {
                    self.view = View::Number(file.len);
                    self.shown = None;
                }
            }
            Target::Picture(picture) => {
                self.cache.touch(&picture.path);
                if let Some((kept, quality)) = self.cache.find(picture) {
                    self.view = View::Picture(kept.value.clone());
                    self.shown = Some((picture.path.clone(), picture.page));
                    self.quality = Some(quality);
                } else if !turning {
                    // Never the last picture under the new selection.
                    let name = picture.path.file_name().unwrap_or_default();
                    let name = name.to_string_lossy().replace(char::is_control, " ");
                    self.view = View::Coming(name, picture.len);
                    self.shown = None;
                }
            }
        }
    }

    /// Takes the answer to a picture job: the version decoded with its size in
    /// bytes, or `None` if it failed. Returns the pictures to free and what to
    /// load now.
    pub fn finish(
        &mut self,
        picture: &Picture,
        asked: Quality,
        decoded: Option<(Quality, T, usize)>,
    ) -> (Vec<T>, Vec<Job>) {
        if let Some(at) = self
            .decoding
            .iter()
            .position(|(running, quality, _)| running == picture && *quality == asked)
        {
            self.decoding.remove(at);
        }
        let wanted = matches!(&self.target, Target::Picture(wanted) if wanted == picture);
        let mut free = Vec::new();
        // A result the selection has moved on from is dropped.
        if wanted || self.ahead.contains(picture) {
            match decoded {
                // A small version that comes late is no use.
                Some((quality, value, bytes))
                    if quality == Quality::Sharp || !self.cache.is_sharp(picture) =>
                {
                    let on_show = self
                        .shown
                        .as_ref()
                        .is_some_and(|(path, page)| (path, *page) == (&picture.path, picture.page));
                    if wanted || on_show {
                        self.view = View::Picture(value.clone());
                        self.shown = Some((picture.path.clone(), picture.page));
                    }
                    if wanted {
                        self.quality = Some(quality);
                    }
                    let on_stage = match &self.target {
                        Target::Picture(wanted) => Some((wanted.path.as_path(), wanted.page)),
                        _ => None,
                    };
                    let kept = Kept {
                        picture: picture.clone(),
                        quality,
                        value,
                        bytes,
                    };
                    let shown = self
                        .shown
                        .as_ref()
                        .map(|(path, page)| (path.as_path(), *page));
                    free = self.cache.insert(kept, &[on_stage, shown]);
                }
                Some(_) => {}
                None => {
                    self.failed.push(picture.clone());
                    if wanted && self.quality.is_none() {
                        self.view = View::Number(picture.len);
                        self.shown = None;
                    }
                }
            }
        }
        (free, self.jobs())
    }

    /// `finish` for a decode that failed, saying why on the stage.
    pub fn refuse(&mut self, picture: &Picture, asked: Quality, why: String) -> Vec<Job> {
        let jobs = self.finish(picture, asked, None).1;
        let wanted = matches!(&self.target, Target::Picture(wanted) if wanted == picture);
        if wanted && self.quality.is_none() {
            self.view = View::Refused(picture.len, why);
        }
        jobs
    }

    /// Takes the answer to a text job, `None` if the file is not text.
    pub fn finish_text(&mut self, file: &File, text: Option<Text>) -> Vec<Job> {
        self.reading.retain(|running| running != file);
        if matches!(&self.target, Target::File(wanted) if wanted == file) {
            self.read = true;
            self.view = match text {
                Some(text) => View::Text(text),
                None => View::Number(file.len),
            };
            self.shown = None;
        }
        self.jobs()
    }

    fn jobs(&mut self) -> Vec<Job> {
        let mut jobs = Vec::new();
        match &self.target {
            Target::Nothing => {}
            Target::File(file) => {
                if !self.read && self.reading.len() < LOADING && !self.reading.contains(file) {
                    self.reading.push(file.clone());
                    jobs.push(Job::Text(file.clone()));
                }
            }
            Target::Picture(wanted) => {
                let next = match self.quality {
                    _ if self.failed.contains(wanted) => None,
                    // Later pages of a PDF have no small version.
                    None if wanted.page > 1 => Some((wanted, Quality::Sharp)),
                    None => Some((wanted, Quality::Small)),
                    _ if self.held => None,
                    Some(Quality::Small) => Some((wanted, Quality::Sharp)),
                    Some(Quality::Sharp) => self.prefetch(wanted).map(|p| (p, Quality::Sharp)),
                };
                if let Some((picture, quality)) = next {
                    let running = |of: Quality| self.decoding.iter().filter(move |d| d.1 == of);
                    if running(quality).count() < LOADING
                        && !running(quality).any(|d| d.0 == *picture)
                    {
                        let picture = picture.clone();
                        self.decoding
                            .push((picture.clone(), quality, Ticket::default()));
                        jobs.push(Job::Picture(picture, quality));
                    }
                }
            }
        }
        jobs
    }

    /// The next picture to decode ahead of time. One at a time, so that a decode
    /// is free for the selection, and only what fits beside what comes before
    /// it: more would push those out again.
    fn prefetch(&self, wanted: &Picture) -> Option<&Picture> {
        if self.decoding.iter().any(|d| d.1 == Quality::Sharp) {
            return None;
        }
        let bytes = |picture: &Picture| {
            (picture.size.0 as usize)
                .saturating_mul(picture.size.1 as usize)
                .saturating_mul(4)
        };
        let mut room = self.cache.limit.saturating_sub(bytes(wanted));
        for picture in &self.ahead {
            room = room.checked_sub(bytes(picture))?;
            if !self.cache.is_sharp(picture) && !self.failed.contains(picture) {
                return Some(picture);
            }
        }
        None
    }
}

/// Keyboard steps closer together than this are a run.
const RUN: Duration = Duration::from_millis(150);

/// Tells a single keyboard step from repeated ones.
#[derive(Default)]
pub struct Steps {
    last: Option<Instant>,
}

impl Steps {
    /// Takes a step made at `now`. True if the sharp picture is to wait until
    /// the keyboard is still again; a single step has it decoded at once.
    pub fn repeats(&mut self, now: Instant) -> bool {
        self.last
            .replace(now)
            .is_some_and(|last| now.saturating_duration_since(last) < RUN)
    }
}

/// A turn of the wheel that is a page.
const NOTCH: f32 = 40.0;

/// Adds up the wheel, so that a touchpad does not race through the pages.
#[derive(Default)]
pub struct Wheel(f32);

impl Wheel {
    /// Takes a scroll of `down` pixels and returns the pages to turn.
    pub fn pages(&mut self, down: f32) -> i32 {
        if down * self.0 < 0.0 {
            self.0 = 0.0;
        }
        self.0 += down;
        let pages = (self.0 / NOTCH) as i32;
        self.0 -= pages as f32 * NOTCH;
        pages
    }
}

/// The room of a document on a stage of `size`, `margin` kept free around it;
/// other targets stay as they are.
pub fn inset(mut target: Target, margin: u32) -> Target {
    if let Target::Picture(picture) = &mut target
        && is_document(&picture.path)
    {
        let less = |side: u32| side.saturating_sub(2 * margin).max(1);
        picture.size = (less(picture.size.0), less(picture.size.1));
    }
    target
}

/// Which way the selection last moved.
#[derive(Default)]
pub struct Travel {
    at: usize,
    pub backwards: bool,
}

impl Travel {
    pub fn to(&mut self, at: usize) {
        if at != self.at {
            self.backwards = at < self.at;
            self.at = at;
        }
    }
}

/// The pictures on either side of row `at`, the one in the direction of travel
/// first.
pub fn neighbours(
    rows: usize,
    at: usize,
    backwards: bool,
    picture: impl Fn(usize) -> Option<Picture>,
) -> Vec<Picture> {
    let after = (at + 1..rows).take(SCANNED).find_map(&picture);
    let before = (0..at.min(rows)).rev().take(SCANNED).find_map(&picture);
    let sides = if backwards {
        [before, after]
    } else {
        [after, before]
    };
    sides.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Quality::{Sharp, Small};

    fn picture(name: &str) -> Picture {
        Picture {
            path: PathBuf::from(name),
            len: 1,
            size: (5, 5),
            page: 1,
        }
    }

    fn target(name: &str) -> Target {
        Target::Picture(picture(name))
    }

    fn file(name: &str) -> File {
        File {
            path: PathBuf::from(name),
            len: 7,
            modified: None,
        }
    }

    fn job(name: &str, quality: Quality) -> Job {
        Job::Picture(picture(name), quality)
    }

    fn want(stage: &mut Stage<u32>, name: &str) -> Vec<Job> {
        stage.want(target(name), Vec::new(), false)
    }

    /// A decode of `quality` that answers the job of the same quality, 100 bytes.
    fn done(
        stage: &mut Stage<u32>,
        name: &str,
        quality: Quality,
        value: u32,
    ) -> (Vec<u32>, Vec<Job>) {
        stage.finish(&picture(name), quality, Some((quality, value, 100)))
    }

    /// Selects `name`, which has no quick small version, and finishes its decode.
    fn show(stage: &mut Stage<u32>, name: &str, value: u32) -> Vec<u32> {
        assert_eq!(want(stage, name), [job(name, Small)]);
        stage
            .finish(&picture(name), Small, Some((Sharp, value, 100)))
            .0
    }

    fn shown(stage: &Stage<u32>) -> Option<u32> {
        match stage.view() {
            View::Picture(value) => Some(*value),
            _ => None,
        }
    }

    #[test]
    fn small_first_then_sharp() {
        let mut stage = Stage::default();
        assert_eq!(want(&mut stage, "a"), [job("a", Small)]);
        assert_eq!(want(&mut stage, "a"), []);
        let (free, jobs) = done(&mut stage, "a", Small, 1);
        assert_eq!((free, jobs), (vec![], vec![job("a", Sharp)]));
        assert_eq!(shown(&stage), Some(1));
        assert_eq!(stage.showing(), Some((&picture("a"), Small)));
        // The small one is freed once the sharp one takes its place.
        assert_eq!(done(&mut stage, "a", Sharp, 2), (vec![1], vec![]));
        assert_eq!(stage.showing(), Some((&picture("a"), Sharp)));
        assert_eq!(shown(&stage), Some(2));
    }

    #[test]
    fn a_held_key_shows_only_small_versions() {
        let mut stage = Stage::default();
        let held = |stage: &mut Stage<u32>, name| stage.want(target(name), vec![], true);
        assert_eq!(held(&mut stage, "a"), [job("a", Small)]);
        assert_eq!(done(&mut stage, "a", Small, 1).1, []);
        assert_eq!(held(&mut stage, "b"), [job("b", Small)]);
        assert_eq!(done(&mut stage, "b", Small, 2).1, []);
        // Released: the sharp one of the last.
        assert_eq!(want(&mut stage, "b"), [job("b", Sharp)]);
    }

    #[test]
    fn the_cache_stays_under_its_limit_and_reports_what_to_free() {
        let mut stage = Stage::with_limit(300);
        for (i, name) in ["0", "1", "2"].iter().enumerate() {
            assert!(show(&mut stage, name, i as u32).is_empty());
        }
        // Looking at the first again makes the second the oldest.
        assert_eq!(want(&mut stage, "0"), []);
        assert_eq!(shown(&stage), Some(0));
        assert_eq!(show(&mut stage, "3", 3), [1]);
        // A bigger one takes the place of two.
        want(&mut stage, "4");
        let free = stage.finish(&picture("4"), Small, Some((Sharp, 4, 200))).0;
        assert_eq!(free, [2, 0]);
        let total: usize = stage.cache.kept.iter().map(|kept| kept.bytes).sum();
        assert_eq!(total, 300);
        assert_eq!(stage.clear(), [3, 4]);
    }

    #[test]
    fn prefetch_follows_the_direction_of_travel() {
        let row = |ix: usize| (ix % 2 == 0).then(|| picture(&ix.to_string()));
        let forward = neighbours(9, 4, false, row);
        assert_eq!(forward, [picture("6"), picture("2")]);
        assert_eq!(neighbours(9, 4, true, row), [picture("2"), picture("6")]);
        assert_eq!(neighbours(9, 0, false, row), [picture("2")]);

        let mut travel = Travel::default();
        travel.to(3);
        assert!(!travel.backwards);
        travel.to(2);
        travel.to(2);
        assert!(travel.backwards);

        let mut stage = Stage::default();
        let ahead = vec![picture("6"), picture("2")];
        let want = |stage: &mut Stage<u32>| stage.want(target("4"), ahead.clone(), false);
        assert_eq!(want(&mut stage), [job("4", Small)]);
        // Only once the selection is sharp, and one at a time.
        assert_eq!(done(&mut stage, "4", Small, 4).1, [job("4", Sharp)]);
        assert_eq!(done(&mut stage, "4", Sharp, 44).1, [job("6", Sharp)]);
        assert_eq!(want(&mut stage), []);
        assert_eq!(done(&mut stage, "6", Sharp, 6).1, [job("2", Sharp)]);
        assert_eq!(done(&mut stage, "2", Sharp, 2).1, []);
        assert_eq!(shown(&stage), Some(44));
        // Ready at once when it is selected.
        assert_eq!(stage.want(target("6"), vec![], false), []);
        assert_eq!(stage.showing(), Some((&picture("6"), Sharp)));
    }

    #[test]
    fn prefetch_stops_where_it_would_push_out_what_it_made() {
        // Each picture is 100 bytes: room for the selection and one more.
        let mut stage = Stage::with_limit(250);
        let ahead = vec![picture("b"), picture("c")];
        stage.want(target("a"), ahead.clone(), false);
        let answer = Some((Sharp, 1, 100));
        let jobs = stage.finish(&picture("a"), Small, answer).1;
        assert_eq!(jobs, [job("b", Sharp)]);
        assert_eq!(done(&mut stage, "b", Sharp, 2), (vec![], vec![]));
        assert_eq!(stage.want(target("a"), ahead, false), []);
    }

    #[test]
    fn a_single_step_does_not_wait_and_repeated_ones_do() {
        let mut steps = Steps::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!steps.repeats(at(0)));
        assert!(!steps.repeats(at(150)));
        assert!(steps.repeats(at(299)));
        assert!(steps.repeats(at(330)));
        assert!(!steps.repeats(at(900)));
    }

    #[test]
    fn a_new_stage_size_replaces_and_frees_the_old_one() {
        let mut stage = Stage::default();
        show(&mut stage, "a", 1);
        let bigger = Picture {
            size: (20, 20),
            ..picture("a")
        };
        // No small version again: the old one stands in.
        let jobs = stage.want(Target::Picture(bigger.clone()), vec![], false);
        assert_eq!(jobs, [Job::Picture(bigger.clone(), Sharp)]);
        assert_eq!(shown(&stage), Some(1));
        let free = stage.finish(&bigger, Sharp, Some((Sharp, 2, 100))).0;
        assert_eq!(free, [1]);
        assert_eq!(shown(&stage), Some(2));
    }

    #[test]
    fn a_stale_decode_is_ignored() {
        let mut stage = Stage::default();
        show(&mut stage, "a", 1);
        want(&mut stage, "b");
        // The old picture is gone at once: the name and size stand in.
        let coming = |stage: &Stage<u32>, expected: &str| matches!(stage.view(), View::Coming(name, 1) if name == expected);
        assert!(coming(&stage, "b"));
        want(&mut stage, "c");
        assert_eq!(done(&mut stage, "b", Small, 2), (vec![], vec![]));
        assert!(coming(&stage, "c"));
        assert_eq!(stage.showing(), None);
        done(&mut stage, "c", Small, 3);
        assert_eq!(shown(&stage), Some(3));
        assert_eq!(stage.showing(), Some((&picture("c"), Small)));
        // A selection whose size is still to come takes the old one away too.
        stage.leave(Path::new("c"));
        assert_eq!(shown(&stage), Some(3));
        stage.leave(Path::new("x"));
        assert_eq!(shown(&stage), None);
        want(&mut stage, "c");
        // The dropped one was not kept.
        assert_eq!(want(&mut stage, "b"), [job("b", Small)]);
    }

    #[test]
    fn only_two_decodes_run_and_the_latest_wanted_follows() {
        let mut stage = Stage::<u32>::default();
        assert_eq!(want(&mut stage, "a").len(), 1);
        assert_eq!(want(&mut stage, "b").len(), 1);
        assert_eq!(want(&mut stage, "c"), []);
        assert_eq!(want(&mut stage, "d"), []);
        assert_eq!(done(&mut stage, "a", Small, 1).1, [job("d", Small)]);
    }

    #[test]
    fn a_failed_decode_shows_the_size_and_is_not_repeated() {
        let mut stage = Stage::<u32>::default();
        want(&mut stage, "a");
        assert_eq!(stage.finish(&picture("a"), Small, None), (vec![], vec![]));
        assert!(matches!(stage.view(), View::Number(1)));
        assert_eq!(want(&mut stage, "a"), []);
        // Coming back to it tries again.
        stage.want(Target::File(file("x")), vec![], false);
        assert_eq!(want(&mut stage, "a"), [job("a", Small)]);
        // A small version stays if the sharp one cannot be had.
        done(&mut stage, "a", Small, 1);
        assert_eq!(stage.finish(&picture("a"), Sharp, None), (vec![], vec![]));
        assert_eq!(shown(&stage), Some(1));
    }

    #[test]
    fn a_file_shows_its_text_or_else_its_size() {
        let mut stage = Stage::<u32>::default();
        let select =
            |stage: &mut Stage<u32>, name| stage.want(Target::File(file(name)), vec![], false);
        let text: Text = vec!["hi".to_string()].into();
        assert_eq!(select(&mut stage, "a"), [Job::Text(file("a"))]);
        assert!(matches!(stage.view(), View::Number(7)));
        assert_eq!(stage.finish_text(&file("a"), Some(text.clone())), []);
        assert!(matches!(stage.view(), View::Text(_)));
        assert_eq!(select(&mut stage, "a"), []);
        // The old text stays while the next file is read, and a late answer for
        // another file changes nothing.
        select(&mut stage, "b");
        assert!(matches!(stage.view(), View::Text(_)));
        select(&mut stage, "c");
        stage.finish_text(&file("b"), None);
        assert!(matches!(stage.view(), View::Text(_)));
        stage.finish_text(&file("c"), None);
        assert!(matches!(stage.view(), View::Number(7)));
    }

    #[test]
    fn small_pictures_are_zoomed_by_whole_numbers() {
        let square = |side| zoom((side, side), (900, 800));
        assert_eq!(square(16), Some(4));
        assert_eq!(square(48), Some(4));
        assert_eq!(square(300), Some(2));
        assert_eq!(square(2000), None);
        // As large as the stage is still shown as it is; wider is not small.
        assert_eq!(square(800), Some(1));
        assert_eq!(zoom((901, 10), (900, 800)), None);
        assert_eq!(zoom((10, 400), (900, 800)), Some(2));
    }

    fn paged(page: u32) -> Picture {
        Picture {
            page,
            ..picture("a.pdf")
        }
    }

    /// Selects a PDF of three pages and shows its first one sharp.
    fn opened(stage: &mut Stage<u32>) -> Vec<Job> {
        assert_eq!(want(stage, "a.pdf"), [job("a.pdf", Small)]);
        stage.counted(Path::new("a.pdf"), 3);
        done(stage, "a.pdf", Small, 1);
        done(stage, "a.pdf", Sharp, 11).1
    }

    #[test]
    fn pages_turn_and_the_next_one_is_made_ahead() {
        let mut stage = Stage::default();
        let second = || Job::Picture(paged(2), Sharp);
        assert_eq!(stage.page(), None);
        assert_eq!(opened(&mut stage), [second()]);
        assert_eq!(stage.page(), Some((1, 3)));
        assert_eq!(stage.finish(&paged(2), Sharp, Some((Sharp, 2, 100))).1, []);
        assert_eq!(shown(&stage), Some(11));
        // Ready at once, and the third follows.
        assert_eq!(stage.turn(1), [Job::Picture(paged(3), Sharp)]);
        assert_eq!(shown(&stage), Some(2));
        assert_eq!(stage.page(), Some((2, 3)));
        // The selection says page 1 each frame: the page stays.
        assert_eq!(want(&mut stage, "a.pdf"), []);
        // The sheet stays while a page that is not ready is made, once.
        assert_eq!(stage.turn(5), []);
        assert_eq!(stage.page(), Some((3, 3)));
        assert_eq!(stage.showing(), None);
        assert_eq!(shown(&stage), Some(2));
        stage.finish(&paged(3), Sharp, Some((Sharp, 3, 100)));
        assert_eq!(shown(&stage), Some(3));
        assert_eq!(stage.turn(1), []);
        stage.turn(-9);
        assert_eq!(shown(&stage), Some(11));
        // Another file starts at its first page.
        want(&mut stage, "b.pdf");
        assert_eq!(want(&mut stage, "a.pdf"), []);
        assert_eq!(stage.page(), Some((1, 3)));
    }

    #[test]
    fn moving_on_stops_the_work_and_nothing_has_failed() {
        let mut stage = Stage::<u32>::default();
        want(&mut stage, "a.pdf");
        let cancel = stage.cancel_of(&picture("a.pdf"), Small);
        assert!(!cancel.is_cancelled());
        want(&mut stage, "b.pdf");
        assert!(cancel.is_cancelled());
        assert!(!stage.cancel_of(&picture("b.pdf"), Small).is_cancelled());
        // A selection still to come stops it too.
        let second = stage.cancel_of(&picture("b.pdf"), Small);
        stage.leave(Path::new("c"));
        assert!(second.is_cancelled());
        // Back before the stopped one has ended: asked anew once it has.
        assert_eq!(want(&mut stage, "a.pdf"), []);
        assert_eq!(
            stage.cancelled(&picture("a.pdf"), Small),
            [job("a.pdf", Small)]
        );
    }

    #[test]
    fn a_refused_document_says_why_beside_its_size() {
        let mut stage = Stage::<u32>::default();
        want(&mut stage, "a.pdf");
        stage.refuse(&picture("a.pdf"), Small, "locked".into());
        assert!(matches!(stage.view(), View::Refused(1, why) if why == "locked"));
        assert_eq!(want(&mut stage, "a.pdf"), []);
    }

    #[test]
    fn the_wheel_turns_a_page_each_notch_and_documents_get_a_margin() {
        let mut wheel = Wheel::default();
        assert_eq!(wheel.pages(15.0), 0);
        assert_eq!(wheel.pages(30.0), 1);
        assert_eq!(wheel.pages(-60.0), -1);
        assert_eq!(wheel.pages(120.0), 3);
        let room = |name: &str| match inset(target(name), 2) {
            Target::Picture(picture) => picture.size,
            _ => (0, 0),
        };
        assert_eq!((room("a.svg"), room("a.png")), ((1, 1), (5, 5)));
    }

    #[test]
    fn only_pictures_are_decoded() {
        let row = |name: &str, is_dir| {
            let mut row = Row::new(0, name.into(), is_dir);
            row.size = 7;
            row
        };
        let of = |row: &Row| Target::of(Path::new("/d"), Some(row), (10, 20));
        for name in ["a.png", "a.JPG", "a.jpeg", "a.WebP", "a.PDF", "a.svg"] {
            let expected = Picture {
                path: Path::new("/d").join(name),
                len: 7,
                size: (10, 20),
                page: 1,
            };
            assert_eq!(of(&row(name, false)), Target::Picture(expected));
        }
        for name in ["a.txt", "png", "a.gif"] {
            let expected = File {
                path: Path::new("/d").join(name),
                len: 7,
                modified: None,
            };
            assert_eq!(of(&row(name, false)), Target::File(expected), "{name}");
        }
        assert_eq!(of(&row("a.png", true)), Target::Nothing);
        assert_eq!(Target::of(Path::new("/d"), None, (1, 1)), Target::Nothing);
    }
}
