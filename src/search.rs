//! Searching from the folder title: the text being typed, the results on show,
//! paths and the live walk of skipped folders. No GPUI types.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::future;
use std::io;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::task::{Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use crate::index::Index;
use crate::index::query::{self, LIMIT, Searcher};
use crate::inside;
use crate::listing::{self, Meta, Row, Stat, cut_middle};

/// How long the live walk reads before it hands over what it has.
const BATCH: Duration = Duration::from_millis(50);

/// Whether `c` belongs to the letter before it.
fn joins(c: char) -> bool {
    matches!(c,
        '\u{300}'..='\u{36f}'
        | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}'
        | '\u{200d}'
        | '\u{20d0}'..='\u{20ff}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{fe20}'..='\u{fe2f}'
        | '\u{1f3fb}'..='\u{1f3ff}'
        | '\u{e0020}'..='\u{e007f}')
}

/// Where the letters of `text`, as a reader sees them, start, and its end.
/// Accents, joined emoji and flags are kept whole.
fn boundaries(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut before = None;
    // Regional indicators pair up into flags.
    let mut half_flag = false;
    for (at, c) in text.char_indices() {
        let flag = ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
        let kept =
            before.is_some() && (joins(c) || before == Some('\u{200d}') || flag && half_flag);
        if !kept {
            starts.push(at);
        }
        half_flag = flag && !half_flag;
        before = Some(c);
    }
    starts.push(text.len());
    starts
}

/// The one line of text being typed. Positions are bytes.
#[derive(Default)]
pub struct Line {
    text: String,
    cursor: usize,
    /// The other end of the selection.
    anchor: usize,
    /// What an input method is still composing.
    marked: Option<Range<usize>>,
}

impl Line {
    /// A line for a password, with room that typing does not outgrow, so that
    /// no copy of it is left behind by growing.
    pub fn roomy() -> Line {
        Line {
            text: String::with_capacity(1024),
            ..Line::default()
        }
    }

    /// Overwrites the text, as far as safe Rust allows, and empties the line.
    pub fn wipe(&mut self) {
        let mut bytes = std::mem::take(&mut self.text).into_bytes();
        // What was typed and taken back again lies past the length.
        bytes.resize(bytes.capacity(), 0);
        bytes.fill(0);
        // So that the writes are not left out as never read.
        std::hint::black_box(bytes.as_slice());
        bytes.clear();
        // Only zeros: the same buffer serves again.
        self.text = String::from_utf8(bytes).unwrap_or_default();
        (self.cursor, self.anchor, self.marked) = (0, 0, None);
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection(&self) -> Range<usize> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }

    pub fn marked(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }

    /// The start of the letter, or word, before the cursor.
    fn before(&self, word: bool) -> usize {
        let starts = boundaries(&self.text);
        let mut before = starts.iter().rev().filter(|&&at| at < self.cursor).copied();
        if !word {
            return before.next().unwrap_or(0);
        }
        let alnum = |at: usize| self.text[at..].starts_with(char::is_alphanumeric);
        let mut found = None;
        for at in before {
            if alnum(at) {
                found = Some(at);
            } else if found.is_some() {
                break;
            }
        }
        found.unwrap_or(0)
    }

    /// The end of the letter, or word, after the cursor.
    fn after(&self, word: bool) -> usize {
        let starts = boundaries(&self.text);
        let mut after = starts.iter().filter(|&&at| at > self.cursor).copied();
        if !word {
            return after.next().unwrap_or(self.text.len());
        }
        let mut inside = false;
        let mut from = self.cursor;
        for to in after {
            if self.text[from..].starts_with(char::is_alphanumeric) {
                inside = true;
            } else if inside {
                return from;
            }
            from = to;
        }
        self.text.len()
    }

    fn move_to(&mut self, at: usize, extend: bool) {
        self.cursor = at;
        if !extend {
            self.anchor = at;
        }
    }

    pub fn left(&mut self, word: bool, extend: bool) {
        let selection = self.selection();
        let at = if !extend && !word && !selection.is_empty() {
            selection.start
        } else {
            self.before(word)
        };
        self.move_to(at, extend);
    }

    pub fn right(&mut self, word: bool, extend: bool) {
        let selection = self.selection();
        let at = if !extend && !word && !selection.is_empty() {
            selection.end
        } else {
            self.after(word)
        };
        self.move_to(at, extend);
    }

    pub fn home(&mut self, extend: bool) {
        self.move_to(0, extend);
    }

    pub fn end(&mut self, extend: bool) {
        self.move_to(self.text.len(), extend);
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    pub fn backspace(&mut self, word: bool) {
        if self.selection().is_empty() {
            self.anchor = self.before(word);
        }
        self.splice(self.selection(), "");
    }

    pub fn delete(&mut self, word: bool) {
        if self.selection().is_empty() {
            self.anchor = self.after(word);
        }
        self.splice(self.selection(), "");
    }

    /// Puts `new` in place of `range` and returns where it now is.
    fn splice(&mut self, range: Range<usize>, new: &str) -> Range<usize> {
        let new = new.replace(char::is_control, " ");
        self.text.replace_range(range.clone(), &new);
        let put = range.start..range.start + new.len();
        self.move_to(put.end, false);
        self.marked = None;
        put
    }

    /// Types or pastes `new`.
    pub fn insert(&mut self, new: &str) {
        let range = self.marked.clone().unwrap_or_else(|| self.selection());
        self.splice(range, new);
    }

    /// The whole text at once, the cursor at its end.
    pub fn set(&mut self, text: &str) {
        self.splice(0..self.text.len(), text);
    }

    fn range_or_own(&self, range: Option<Range<usize>>) -> Range<usize> {
        range
            .map(|range| self.byte_range(range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection())
    }

    /// What an input method commits; `range` counts in UTF-16.
    pub fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let range = self.range_or_own(range);
        self.splice(range, new);
    }

    /// What an input method is composing, with its own selection inside `new`.
    pub fn mark(&mut self, range: Option<Range<usize>>, new: &str, selected: Option<Range<usize>>) {
        let range = self.range_or_own(range);
        let put = self.splice(range, new);
        self.marked = (!put.is_empty()).then(|| put.clone());
        if let Some(selected) = selected {
            let start = self.to_utf16(put.start..put.start).start;
            let inside = self.byte_range(start + selected.start..start + selected.end);
            (self.anchor, self.cursor) = (inside.start.min(put.end), inside.end.min(put.end));
        }
    }

    pub fn unmark(&mut self) {
        self.marked = None;
    }

    pub fn select(&mut self, range: Range<usize>) {
        let range = self.byte_range(range);
        (self.anchor, self.cursor) = (range.start, range.end);
    }

    pub fn to_utf16(&self, range: Range<usize>) -> Range<usize> {
        let units = |to: usize| self.text[..to].encode_utf16().count();
        units(range.start)..units(range.end)
    }

    pub fn byte_range(&self, range: Range<usize>) -> Range<usize> {
        let byte = |units: usize| {
            let mut seen = 0;
            let found = self.text.char_indices().find(|(_, c)| {
                let here = seen >= units;
                seen += c.len_utf16();
                here
            });
            found.map_or(self.text.len(), |(at, _)| at)
        };
        byte(range.start)..byte(range.end)
    }
}

/// What a query found.
#[derive(Default)]
pub struct Found {
    /// The best, with whether each is a folder.
    pub hits: Vec<(PathBuf, bool)>,
    pub total: usize,
    pub guess: Option<String>,
    /// The places of the hits, once [`Found::place`] has made them.
    places: Vec<Place>,
}

impl Found {
    /// Tells the hits apart here, so that the UI thread need not.
    pub fn place(&mut self) {
        let paths: Vec<&Path> = self.hits.iter().map(|(path, _)| path.as_path()).collect();
        self.places = places(&paths);
    }
}

/// What one root's index answered, each hit with its rank, lower is better.
pub struct Part {
    pub hits: Vec<(u64, PathBuf, bool)>,
    pub total: usize,
    pub guess: Option<String>,
}

/// The answers of the roots as one. A guess counts only if nothing anywhere
/// matched as typed.
pub fn merge(mut parts: Vec<Part>) -> Found {
    if parts.iter().any(|p| p.guess.is_none() && p.total > 0) {
        parts.retain(|part| part.guess.is_none());
    }
    let total = parts.iter().map(|part| part.total).sum();
    let guess = parts
        .iter()
        .filter(|part| part.guess.is_some())
        .min_by_key(|part| part.hits.first().map_or(u64::MAX, |hit| hit.0))
        .and_then(|part| part.guess.clone());
    let mut hits: Vec<_> = parts.into_iter().flat_map(|part| part.hits).collect();
    // Stable: at the same rank home comes first.
    hits.sort_by_key(|hit| hit.0);
    hits.truncate(LIMIT);
    Found {
        hits: hits.into_iter().map(|(_, path, dir)| (path, dir)).collect(),
        total,
        guess,
        places: Vec::new(),
    }
}

/// Runs queries over the indexes of all roots, off the UI thread.
#[derive(Default)]
pub struct Engine {
    searchers: Mutex<HashMap<PathBuf, Arc<Searcher>>>,
    latest: AtomicU64,
}

impl Engine {
    fn searchers(&self) -> MutexGuard<'_, HashMap<PathBuf, Arc<Searcher>>> {
        self.searchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Cancels the running query and numbers the next one.
    pub fn begin(&self) -> u64 {
        let searchers = self.searchers();
        for searcher in searchers.values() {
            searcher.start();
        }
        self.latest.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The answer of query number `at`, or `None` once a newer one has begun.
    pub fn run(&self, indexes: &[Arc<Index>], text: &str, at: u64) -> Option<Found> {
        let mut parts = Vec::with_capacity(indexes.len());
        for index in indexes {
            let (searcher, ticket) = {
                let mut searchers = self.searchers();
                if self.latest.load(Ordering::Relaxed) != at {
                    return None;
                }
                let searcher = searchers.entry(index.root().to_path_buf()).or_default();
                (searcher.clone(), searcher.start())
            };
            let answer = searcher.run(index, text, ticket)?;
            let hits = answer.hits.iter().zip(&answer.ranks);
            parts.push(Part {
                hits: hits
                    .map(|(&id, &rank)| (rank, index.path(id), index.is_dir(id)))
                    .collect(),
                total: answer.total,
                guess: answer.guess,
            });
        }
        Some(merge(parts))
    }
}

/// One result: its row, sized and dated once read, and where it is.
#[derive(Clone)]
pub struct Hit {
    pub row: Row,
    pub path: PathBuf,
    /// The end of the folder's path that tells it from the others of its name.
    pub place: Place,
    /// What was found inside it, for a result of "Inside files".
    pub inside: Option<Arc<InsideLine>>,
}

/// The words of the switch: what is searched.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Searched {
    #[default]
    Names,
    Inside,
}

/// What was found inside a file.
#[derive(Debug)]
pub struct InsideLine {
    pub count: usize,
    pub text: String,
    /// Where in `text` the words are.
    pub marks: Vec<Range<usize>>,
}

/// How far a search inside files is, and what it could not do.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Looked {
    pub running: bool,
    pub read: usize,
    pub too_big: usize,
    pub unread: usize,
    pub full: bool,
    pub pdfs_left_out: bool,
}

/// A search inside files that was left, for Back.
pub struct Kept {
    text: String,
    all_home: bool,
    hits: Arc<Vec<Hit>>,
    cursor: usize,
    looked: Looked,
}

/// Where a result is, as told apart from the others of its name.
#[derive(Clone, Default)]
pub struct Place {
    /// Every folder that tells it from one of the others, and the last.
    full: String,
    /// What to say when that is too long, the most wanted first.
    shorter: Vec<String>,
    /// The differing name alone, for when not even the last folder fits.
    bare: Option<String>,
}

impl Place {
    /// The label with all it has to say.
    #[cfg(test)]
    pub fn text(&self) -> &str {
        &self.full
    }

    /// What of it goes into `room`.
    pub fn fit(&self, room: f32, width: impl Fn(&str) -> f32) -> String {
        let fits = |label: &&String| width(label) <= room;
        let mut labels = [&self.full].into_iter().chain(&self.shorter);
        if let Some(label) = labels.find(fits).or(self.bare.as_ref().filter(fits)) {
            return label.clone();
        }
        cut_middle(self.shorter.last().unwrap_or(&self.full), room, width)
    }
}

/// What parts the words of a folder's name.
const SEPARATORS: [char; 4] = ['-', '_', ' ', '.'];

/// The bytes at the start of `a` that `b` starts with too, in whole characters.
fn shared_start(a: &str, b: &str) -> usize {
    let same = a.chars().zip(b.chars()).take_while(|(a, b)| a == b);
    same.map(|(c, _)| c.len_utf8()).sum()
}

/// The same for the end.
fn shared_end(a: &str, b: &str) -> usize {
    let same = a.chars().rev().zip(b.chars().rev());
    let same = same.take_while(|(a, b)| a == b);
    same.map(|(c, _)| c.len_utf8()).sum()
}

/// For each word that `word` takes of the names, how much of them all those
/// with it share, if there is more than one.
fn kin<'a>(
    names: &[&'a str],
    word: fn(&'a str) -> &'a str,
    shared: fn(&str, &str) -> usize,
) -> HashMap<&'a str, usize> {
    // The first name with the word, what is shared so far, and how many.
    let mut kin: HashMap<&str, (&str, usize, usize)> = HashMap::new();
    for &name in names {
        let (first, length, count) = kin.entry(word(name)).or_insert((name, name.len(), 0));
        *length = (*length).min(shared(first, name));
        *count += 1;
    }
    kin.into_iter()
        .filter(|(_, (_, _, count))| *count > 1)
        .map(|(word, (_, length, _))| (word, length))
        .collect()
}

/// A name cut short, if no other of those beside it then reads the same.
#[derive(Default)]
struct Cut {
    /// Without the words it starts with like its relatives.
    led: Option<String>,
    /// And without those it ends with like them.
    both: Option<String>,
}

/// The cuts of the folder names that stand beside each other. Relatives share
/// the first, or last, word.
fn cut_shared<'a>(names: &[&'a str]) -> HashMap<&'a str, Cut> {
    let first = |name: &'a str| name.split(SEPARATORS).next().unwrap_or(name);
    let last = |name: &'a str| name.rsplit(SEPARATORS).next().unwrap_or(name);
    let starts = kin(names, first, shared_start);
    let ends = kin(names, last, shared_end);
    let cuts: Vec<(&str, String, String)> = names
        .iter()
        .map(|&name| {
            let from = starts.get(first(name)).map_or(0, |&shared| {
                if name[shared..].starts_with(SEPARATORS) {
                    shared + 1
                } else {
                    name[..shared].rfind(SEPARATORS).map_or(0, |at| at + 1)
                }
            });
            let to = ends.get(last(name)).map_or(name.len(), |&shared| {
                let shared = name.len() - shared;
                if name[..shared].ends_with(SEPARATORS) {
                    shared - 1
                } else {
                    let after = name[shared..].find(SEPARATORS);
                    after.map_or(name.len(), |at| shared + at)
                }
            });
            let from = if from < name.len() { from } else { 0 };
            let start = if from > 0 { "…" } else { "" };
            let led = format!("{start}{}", &name[from..]);
            let both = if to > from && to < name.len() {
                format!("{start}{}…", &name[from..to])
            } else {
                led.clone()
            };
            (name, led, both)
        })
        .collect();
    let (mut led, mut both): (HashMap<&str, usize>, HashMap<&str, usize>) = Default::default();
    for (_, one, other) in &cuts {
        *led.entry(one).or_default() += 1;
        *both.entry(other).or_default() += 1;
    }
    cuts.iter()
        .map(|(name, one, other)| {
            let cut = Cut {
                led: (led[one.as_str()] == 1).then(|| one.clone()),
                both: (both[other.as_str()] == 1).then(|| other.clone()),
            };
            (*name, cut)
        })
        .collect()
}

/// The folders at these depths above the file, 0 the nearest, from the top
/// down, with a mark where some are left out.
fn label(parent: &[&OsStr], depths: &[usize], top: Option<&str>) -> String {
    let mut shown = Vec::new();
    let mut above = None;
    for &depth in depths.iter().rev() {
        if above.is_some_and(|above| above > depth + 1) {
            shown.push("…".into());
        }
        let name = parent[parent.len() - 1 - depth].to_string_lossy();
        shown.push(match top.filter(|_| above.is_none()) {
            Some(top) => top.into(),
            // The join gives the root its slash.
            None if name == "/" => String::new(),
            None => name.into_owned(),
        });
        above = Some(depth);
    }
    match shown.join("/") {
        root if root.is_empty() => "/".into(),
        label => label,
    }
}

/// For each of `paths`, what tells its folder from those of the others of the
/// same name: the folder's own name if the name is alone.
pub fn places(paths: &[&Path]) -> Vec<Place> {
    let parents: Vec<Vec<&OsStr>> = paths
        .iter()
        .map(|path| {
            let parent = path.parent().unwrap_or(path);
            parent.components().map(|part| part.as_os_str()).collect()
        })
        .collect();
    let mut named: HashMap<Option<&OsStr>, Vec<usize>> = HashMap::new();
    for (at, path) in paths.iter().enumerate() {
        named.entry(path.file_name()).or_default().push(at);
    }
    let mut places = vec![Place::default(); paths.len()];
    for group in named.into_values() {
        place_group(&parents, &group, &mut places);
    }
    places
}

/// [`places`] for the paths of one name, given the folders each is in.
fn place_group(parents: &[Vec<&OsStr>], group: &[usize], places: &mut [Place]) {
    let end = |at: usize, length: usize| &parents[at][parents[at].len().saturating_sub(length)..];
    let folder = |at: usize, depth: usize| {
        let above = parents[at].len().checked_sub(depth + 1);
        above.map(|above| parents[at][above])
    };
    // The depths at which each differs from one that was the same below.
    let mut telling: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut untold = group.to_vec();
    let deepest = group.iter().map(|&at| parents[at].len()).max().unwrap_or(0);
    // Each told apart, with how far up that was and the cuts of the names there.
    let mut told = Vec::new();
    for length in 1..=deepest {
        let depth = length - 1;
        let mut beside: HashMap<&[&OsStr], HashSet<Option<&OsStr>>> = HashMap::new();
        for &at in group {
            let names = beside.entry(end(at, depth)).or_default();
            names.insert(folder(at, depth));
        }
        let mut seen: HashMap<&[&OsStr], usize> = HashMap::new();
        for &at in group {
            *seen.entry(end(at, length)).or_default() += 1;
        }
        let mut cuts: HashMap<&[&OsStr], Rc<HashMap<&str, Cut>>> = HashMap::new();
        untold.retain(|&at| {
            let names = &beside[end(at, depth)];
            if names.len() > 1 && depth < parents[at].len() {
                telling.entry(at).or_default().push(depth);
            }
            // The same path twice is never told apart.
            let done = seen[end(at, length)] == 1 || length == deepest;
            if done {
                let top = depth.min(parents[at].len().saturating_sub(1));
                let cuts = cuts.entry(end(at, depth)).or_insert_with(|| {
                    let names = names.iter().flatten().filter_map(|name| name.to_str());
                    Rc::new(cut_shared(&names.collect::<Vec<_>>()))
                });
                told.push((at, top, cuts.clone()));
            }
            !done
        });
        if untold.is_empty() {
            break;
        }
    }
    let mut labels = Vec::with_capacity(told.len());
    for (at, top, cuts) in told {
        let parent = &parents[at];
        if parent.is_empty() {
            continue;
        }
        let mut depths = telling.remove(&at).unwrap_or_default();
        // The nearest and the highest are always said.
        depths.extend([0, top]);
        depths.sort_unstable();
        depths.dedup();
        let context = telling_context(top);
        labels.push((at, top, cuts, label(parent, &depths, None), context));
    }
    let mut full: HashMap<&str, usize> = HashMap::new();
    let mut brief: HashMap<String, usize> = HashMap::new();
    for (at, _, _, long, context) in &labels {
        *full.entry(long).or_default() += 1;
        *brief
            .entry(label(&parents[*at], context, None))
            .or_default() += 1;
    }
    for (at, top, cuts, long, context) in &labels {
        let parent = &parents[*at];
        let mut place = Place {
            full: long.clone(),
            ..Place::default()
        };
        // Two that would read the same say every folder.
        if full[long.as_str()] > 1 {
            let every: Vec<usize> = (0..=*top).collect();
            place.full = label(parent, &every, None);
        } else if brief[&label(parent, context, None)] == 1 {
            place.shorter.push(label(parent, context, None));
            if let Some(name) = parent[parent.len() - 1 - top].to_str()
                && name != "/"
            {
                let cut = cuts.get(name);
                let mut shown = name;
                if let Some(led) = cut.and_then(|cut| cut.led.as_deref()) {
                    place.shorter.push(label(parent, context, Some(led)));
                    shown = led;
                }
                if let Some(both) = cut.and_then(|cut| cut.both.as_deref()) {
                    place.shorter.push(label(parent, context, Some(both)));
                    shown = both;
                }
                if context.len() > 1 {
                    place.bare = Some(format!("{shown}/…"));
                }
            }
        }
        places[*at] = place;
    }
}

/// The depths of the short label: the highest and the nearest folder.
fn telling_context(top: usize) -> Vec<usize> {
    if top == 0 { vec![0] } else { vec![0, top] }
}

type Job = Box<dyn FnOnce() + Send>;

/// A thread of its own for queries, at the priority of the one that made it,
/// so that none waits behind a picture decode. They run one after the other.
pub struct Queries {
    /// `None` if the thread could not be made.
    jobs: Option<mpsc::Sender<Job>>,
}

impl Default for Queries {
    fn default() -> Self {
        let (jobs, asked) = mpsc::channel::<Job>();
        let thread = thread::Builder::new().name("spine-query".into());
        let started = thread.spawn(move || {
            for job in asked {
                // A query that fails must not take the later ones with it.
                let _ = panic::catch_unwind(AssertUnwindSafe(job));
            }
        });
        if let Err(error) = &started {
            log::error!("no thread for queries: {error}");
        }
        Queries {
            jobs: started.is_ok().then_some(jobs),
        }
    }
}

impl Queries {
    /// Hands `work` to the thread and does not wait. The answer is `None` if
    /// it was never done.
    pub fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> impl Future<Output = Option<T>> + 'static {
        let slot = Arc::new(Mutex::new(Slot {
            answer: None,
            over: false,
            waker: None,
        }));
        // Dropped with the job, done or not, it wakes whoever waits.
        let done = Done(slot.clone());
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Box::new(move || done.answer(work())));
        }
        future::poll_fn(move |context| {
            let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.over {
                return Poll::Ready(slot.answer.take());
            }
            slot.waker = Some(context.waker().clone());
            Poll::Pending
        })
    }
}

struct Slot<T> {
    answer: Option<T>,
    over: bool,
    waker: Option<Waker>,
}

/// The query thread's end of an answer.
struct Done<T>(Arc<Mutex<Slot<T>>>);

impl<T> Done<T> {
    fn answer(self, answer: T) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).answer = Some(answer);
    }
}

impl<T> Drop for Done<T> {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slot.over = true;
        if let Some(waker) = slot.waker.take() {
            waker.wake();
        }
    }
}

/// The search that is open: what is typed and what is shown for it.
#[derive(Default)]
pub struct Search {
    pub line: Line,
    hits: Arc<Vec<Hit>>,
    pub cursor: usize,
    pub total: usize,
    pub guess: Option<String>,
    /// The number of the query for the text as it is.
    asked: u64,
    /// The number of the query whose answer is shown.
    answered: Option<u64>,
    /// Rows ever made, so that each has an id of its own.
    rows: u32,
    pub searched: Searched,
    /// "Search all of Home" was pressed.
    pub all_home: bool,
    pub looked: Looked,
}

impl Search {
    /// Forgets all of it. What was asked before stays too late.
    pub fn clear(&mut self) {
        *self = Search {
            asked: self.asked + 1,
            rows: self.rows,
            ..Search::default()
        };
    }

    /// The text has changed: answers to what was asked before are too late.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    pub fn asked(&self) -> u64 {
        self.asked
    }

    /// Whether what is shown answers the text as it is.
    pub fn ready(&self) -> bool {
        self.answered == Some(self.asked)
    }

    fn hit(&mut self, path: PathBuf, is_dir: bool) -> Hit {
        let name = path.file_name().unwrap_or(path.as_os_str()).to_os_string();
        let row = Row::new(self.rows, name, is_dir);
        self.rows += 1;
        Hit {
            row,
            path,
            place: Place::default(),
            inside: None,
        }
    }

    /// Whether the files are looked into: a typed path has no switch.
    pub fn inside(&self) -> bool {
        self.searched == Searched::Inside && !is_path(self.line.text())
    }

    /// Ctrl+F and the switch. False where there is none.
    pub fn toggle_searched(&mut self) -> bool {
        if is_path(self.line.text()) {
            return false;
        }
        self.searched = match self.searched {
            Searched::Names => Searched::Inside,
            Searched::Inside => Searched::Names,
        };
        self.forget_hits();
        true
    }

    /// Empties the list; what is typed and chosen stays.
    pub fn forget_hits(&mut self) {
        self.hits = Arc::default();
        (self.cursor, self.total, self.guess) = (0, 0, None);
        self.answered = None;
        self.looked = Looked::default();
    }

    /// The search inside files number `asked` starts, unless it is an old one.
    pub fn begin_inside(&mut self, asked: u64) -> bool {
        if asked != self.asked {
            return false;
        }
        self.forget_hits();
        self.looked.running = true;
        true
    }

    /// Takes what that search has found since the last time. Rows are only
    /// added at the end.
    pub fn found_inside(&mut self, asked: u64, batch: inside::Batch) -> bool {
        if asked != self.asked || !self.looked.running {
            return false;
        }
        let new: Vec<Hit> = batch
            .hits
            .into_iter()
            .map(|found| {
                let mut hit = self.hit(found.path, false);
                hit.inside = Some(Arc::new(InsideLine {
                    count: found.count,
                    text: found.line,
                    marks: found.marks,
                }));
                hit
            })
            .collect();
        Arc::make_mut(&mut self.hits).extend(new);
        self.total = self.hits.len();
        self.looked = Looked {
            running: true,
            read: batch.read,
            too_big: batch.too_big,
            unread: batch.unread,
            full: batch.full,
            pdfs_left_out: batch.pdfs_left_out,
        };
        // The first hit can be opened while the rest is looked for.
        if !self.hits.is_empty() {
            self.answered = Some(asked);
        }
        true
    }

    /// That search is over: the most matches first, then by name. The picked
    /// row stays picked.
    pub fn inside_over(&mut self, asked: u64) -> bool {
        if asked != self.asked || !self.looked.running {
            return false;
        }
        self.looked.running = false;
        let picked = self.selected().map(|hit| hit.row.id);
        let count = |hit: &Hit| hit.inside.as_ref().map_or(0, |found| found.count);
        Arc::make_mut(&mut self.hits).sort_by_cached_key(|hit| {
            let name = hit.path.file_name().unwrap_or_default().to_string_lossy();
            (
                std::cmp::Reverse(count(hit)),
                name.to_lowercase(),
                hit.path.clone(),
            )
        });
        self.cursor = picked
            .and_then(|id| self.hits.iter().position(|hit| hit.row.id == id))
            .unwrap_or(0);
        self.answered = Some(asked);
        true
    }

    /// The places found in all the files shown.
    pub fn matches(&self) -> usize {
        let found = self.hits.iter().filter_map(|hit| hit.inside.as_ref());
        found.map(|found| found.count).sum()
    }

    /// What Back is to bring again.
    pub fn keep(&self) -> Kept {
        Kept {
            text: self.line.text().to_string(),
            all_home: self.all_home,
            hits: self.hits.clone(),
            cursor: self.cursor,
            looked: self.looked,
        }
    }

    /// Brings a left search back. True if its results were all there; else it
    /// is to be run anew.
    pub fn restore(&mut self, kept: Kept) -> bool {
        let done = !kept.looked.running && !kept.hits.is_empty();
        self.line.set(&kept.text);
        self.searched = Searched::Inside;
        self.all_home = kept.all_home;
        self.forget_hits();
        let asked = self.ask();
        if done {
            self.total = kept.hits.len();
            (self.hits, self.cursor, self.looked) = (kept.hits, kept.cursor, kept.looked);
            self.answered = Some(asked);
        }
        done
    }

    /// Takes the answer to query number `asked`, unless it is an old one. A
    /// new query selects the first result; the same one asked again keeps the
    /// cursor on its file.
    pub fn answer(&mut self, asked: u64, found: Found) -> bool {
        if asked != self.asked {
            return false;
        }
        let again = self.ready();
        let at = self.selected().filter(|_| again).map(|h| h.path.clone());
        let before = std::mem::take(&mut self.hits);
        let known: HashMap<&Path, &Row> = before
            .iter()
            .map(|hit| (hit.path.as_path(), &hit.row))
            .collect();
        let hits: Vec<Hit> = found
            .hits
            .into_iter()
            .map(|(path, is_dir)| {
                let mut hit = self.hit(path, is_dir);
                // So that sizes do not blink while they are read again.
                if let Some(old) = known.get(hit.path.as_path()) {
                    (hit.row.size, hit.row.modified, hit.row.stat) =
                        (old.size, old.modified, old.stat);
                }
                hit
            })
            .collect();
        self.cursor = at
            .and_then(|at| hits.iter().position(|hit| hit.path == at))
            .unwrap_or(0);
        self.hits = Arc::new(hits);
        if found.places.len() == self.hits.len() {
            self.put_places(found.places);
        } else {
            self.place_hits();
        }
        (self.total, self.guess) = (found.total, found.guess);
        self.looked = Looked::default();
        self.answered = Some(asked);
        true
    }

    /// Tells the results apart again, after they have changed.
    fn place_hits(&mut self) {
        let hits = Arc::make_mut(&mut self.hits);
        let paths: Vec<&Path> = hits.iter().map(|hit| hit.path.as_path()).collect();
        let places = places(&paths);
        self.put_places(places);
    }

    fn put_places(&mut self, places: Vec<Place>) {
        for (hit, place) in Arc::make_mut(&mut self.hits).iter_mut().zip(places) {
            hit.place = place;
        }
    }

    /// The folder for the stage while a path is typed: the selected one, or
    /// else the one the path is in. Never what an older text selected.
    pub fn path_stage(&self, home: &Path) -> Option<PathBuf> {
        match self.selected().filter(|_| self.ready()) {
            Some(hit) => Some(hit.path.clone()),
            None => expand(&split(self.line.text()).0, home),
        }
    }

    /// Adds what a live walk has found, up to the most that are shown.
    pub fn stream(&mut self, asked: u64, batch: Vec<(PathBuf, bool)>) -> bool {
        if asked != self.asked {
            return false;
        }
        self.total += batch.len();
        let room = LIMIT.saturating_sub(self.hits.len());
        let new: Vec<Hit> = batch
            .into_iter()
            .take(room)
            .map(|(path, is_dir)| self.hit(path, is_dir))
            .collect();
        Arc::make_mut(&mut self.hits).extend(new);
        self.place_hits();
        true
    }

    /// Takes the sizes and dates of the rows with these ids.
    pub fn stats(&mut self, asked: u64, stats: Vec<(u32, Option<Meta>)>) -> bool {
        if asked != self.asked {
            return false;
        }
        let hits = Arc::make_mut(&mut self.hits);
        // Sorting by matches leaves the ids in no order.
        let rows: HashMap<u32, usize> = hits
            .iter()
            .enumerate()
            .map(|(at, hit)| (hit.row.id, at))
            .collect();
        for (id, meta) in stats {
            if let Some(&at) = rows.get(&id) {
                hits[at].row.set_meta(meta);
            }
        }
        true
    }

    /// The rows whose size and date are still to be read.
    pub fn unread(&self, most: usize) -> Vec<(u32, PathBuf)> {
        let pending = self.hits.iter().filter(|hit| hit.row.stat == Stat::Pending);
        let pending = pending.take(most);
        pending.map(|hit| (hit.row.id, hit.path.clone())).collect()
    }

    pub fn hits(&self) -> &Arc<Vec<Hit>> {
        &self.hits
    }

    pub fn selected(&self) -> Option<&Hit> {
        self.hits.get(self.cursor)
    }

    /// Moves the cursor `delta` results and returns where it is.
    pub fn step(&mut self, delta: isize) -> usize {
        let last = self.hits.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
        self.cursor
    }

    /// Takes out a result that is gone and returns what to say of it.
    pub fn drop_result(&mut self, path: &Path) -> String {
        if let Some(at) = self.hits.iter().position(|hit| hit.path == path) {
            Arc::make_mut(&mut self.hits).remove(at);
            self.total = self.total.saturating_sub(1);
            if at < self.cursor {
                self.cursor -= 1;
            }
            self.cursor = self.cursor.min(self.hits.len().saturating_sub(1));
            self.place_hits();
        }
        let name = path.file_name().unwrap_or(path.as_os_str());
        format!("{} is no longer there", name.to_string_lossy())
    }
}

/// Whether the text is a path rather than words to look for.
pub fn is_path(text: &str) -> bool {
    text.starts_with('/') || text.starts_with('~')
}

/// The path meant by `text`; another user's home is not known.
pub fn expand(text: &str, home: &Path) -> Option<PathBuf> {
    match text.strip_prefix('~') {
        None => text.starts_with('/').then(|| text.into()),
        Some("") => Some(home.to_path_buf()),
        Some(rest) => {
            let rest = rest.strip_prefix('/')?;
            Some(home.join(rest.trim_start_matches('/')))
        }
    }
}

/// A typed path cut into its folder, with the slash, and the name begun.
fn split(text: &str) -> (String, &str) {
    if text == "~" {
        return ("~/".into(), "");
    }
    let cut = text.rfind('/').map_or(0, |at| at + 1);
    (text[..cut].into(), &text[cut..])
}

/// The folders that the typed path may go on with.
pub fn folders_for(text: &str, home: &Path) -> Found {
    let (folder, begun) = split(text);
    let Some(listing) = expand(&folder, home).and_then(|folder| fs::read_dir(folder).ok()) else {
        return Found::default();
    };
    let begun = begun.to_lowercase();
    let mut names: Vec<(String, PathBuf)> = listing
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let hidden = name.starts_with('.') && !begun.starts_with('.');
            if hidden || !name.starts_with(&begun) || !entry.path().is_dir() {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect();
    names.sort();
    Found {
        total: names.len(),
        hits: names
            .into_iter()
            .take(LIMIT)
            .map(|(_, path)| (path, true))
            .collect(),
        guess: None,
        places: Vec::new(),
    }
}

/// What Tab makes of the typed path, given the folders it may go on with: the
/// only one, else what they all start with, else the selected one.
pub fn complete(text: &str, folders: &[(PathBuf, bool)], selected: usize) -> Option<String> {
    let (folder, begun) = split(text);
    let name = |hit: &(PathBuf, bool)| hit.0.file_name()?.to_str().map(String::from);
    let names: Vec<String> = folders.iter().filter_map(name).collect();
    let mut common = names.first()?.clone();
    for other in &names {
        let same = common
            .chars()
            .zip(other.chars())
            .take_while(|(a, b)| a == b);
        let same = same.map(|(c, _)| c.len_utf8()).sum();
        common.truncate(same);
    }
    if names.len() > 1 && common.chars().count() > begun.chars().count() {
        return Some(folder + &common);
    }
    let chosen = folders.get(selected).and_then(name).unwrap_or(common);
    Some(folder + &chosen + "/")
}

/// Whether `path` leads to a folder; `None` if nothing is there any more.
pub fn look(path: &Path) -> Option<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        // Anything else is left for opening it to tell.
        _ => Some(path.is_dir()),
    }
}

/// A walk of the disk for one query, skipped folders included. Each step
/// gives what it has found in a short while.
pub struct Live {
    /// Folders to read, each with its root.
    queue: VecDeque<(Arc<Path>, PathBuf)>,
    /// Not entered.
    mounts: HashSet<PathBuf>,
    filter: query::Filter,
}

impl Live {
    pub fn new(roots: Vec<PathBuf>, mounts: Vec<PathBuf>, text: &str) -> Live {
        Live {
            queue: roots
                .into_iter()
                .map(|root| (Arc::from(root.as_path()), root))
                .collect(),
            mounts: mounts.into_iter().collect(),
            filter: query::Filter::new(text),
        }
    }
}

impl Iterator for Live {
    type Item = Vec<(PathBuf, bool)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.queue.is_empty() {
            return None;
        }
        let start = Instant::now();
        let mut found = Vec::new();
        while start.elapsed() < BATCH
            && let Some((root, folder)) = self.queue.pop_front()
        {
            let Ok(listing) = fs::read_dir(&folder) else {
                continue;
            };
            let above = folder.strip_prefix(&root).unwrap_or(&folder);
            for entry in listing.filter_map(Result::ok) {
                // Links are not followed.
                let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
                let path = entry.path();
                if self.filter.matches(&entry.file_name(), is_dir, above) {
                    found.push((path.clone(), is_dir));
                }
                if is_dir && !self.mounts.contains(&path) {
                    self.queue.push_back((root.clone(), path));
                }
            }
        }
        Some(found)
    }
}

/// The parts of `name` that `text`, or the guess made of it, matched.
pub fn matched(name: &str, text: &str, guess: Option<&str>) -> Vec<Range<usize>> {
    // The name in lower case, and for each of its bytes where that was.
    let (mut lowered, mut from) = (String::new(), Vec::new());
    for (at, c) in name.char_indices() {
        lowered.push(c.to_lowercase().next().unwrap_or(c));
        from.resize(lowered.len(), at);
    }
    from.push(name.len());
    let text = text.to_lowercase();
    let words = text.split_whitespace().filter(|word| {
        !["ext:", "in:", "type:"]
            .iter()
            .any(|filter| word.starts_with(filter))
    });
    let mut ranges: Vec<Range<usize>> = words
        .chain(guess)
        .filter_map(|word| {
            let at = lowered.find(word)?;
            Some(from[at]..from[at + word.len()])
        })
        .collect();
    ranges.sort_by_key(|range| range.start);
    ranges.dedup_by(|next, last| {
        let overlaps = next.start <= last.end;
        if overlaps {
            last.end = last.end.max(next.end);
        }
        overlaps
    });
    ranges
}

/// What a search of the index leaves out, told over the count.
pub const SKIPPED: &str = "Not searched: what is inside hidden folders, ~/.cache, node_modules,\n\
    __pycache__, virtual environments, Trash, target folders with a CACHEDIR.TAG,\n\
    and network or FUSE mounts. The skipped folders themselves are found.";

/// How many results there are, as said above the list.
pub fn count_text(total: usize) -> String {
    match total {
        1 => "1 result".into(),
        _ if total <= LIMIT => format!("{} results", listing::group(total)),
        _ => format!(
            "first {} of {}",
            listing::group(LIMIT),
            listing::group(total)
        ),
    }
}

/// Whether the text is long enough to look for inside files.
pub fn enough(text: &str) -> bool {
    text.chars().filter(|c| !c.is_whitespace()).count() >= 2
}

fn counted(count: usize, one: &str, more: &str) -> String {
    format!(
        "{} {}",
        listing::group(count),
        if count == 1 { one } else { more }
    )
}

/// The line over the results of "Inside files", if there is one to say.
pub fn inside_line(looked: Looked, matches: usize, files: usize) -> Option<String> {
    let found = counted(matches, "match", "matches");
    if looked.running {
        let read = counted(looked.read, "file", "files");
        return Some(format!("Looking… {read} so far, {found}"));
    }
    (files > 0).then(|| format!("{found} in {}", counted(files, "file", "files")))
}

/// What is said below that line once the search is over.
pub fn inside_notes(looked: Looked) -> Vec<String> {
    if looked.running {
        return Vec::new();
    }
    let mut notes = Vec::new();
    match looked.too_big {
        0 => {}
        1 => notes.push("1 file was too big to read".into()),
        n => notes.push(format!("{} files were too big to read", listing::group(n))),
    }
    if looked.unread > 0 {
        let files = counted(looked.unread, "file", "files");
        notes.push(format!("{files} could not be read"));
    }
    if looked.full {
        let most = listing::group(inside::MOST);
        notes.push(format!("Only the first {most} files are shown"));
    }
    if looked.pdfs_left_out {
        notes.push("PDFs were not searched: pdftotext is not installed".into());
    }
    notes
}

/// A folder as said over and in the results of "Inside files".
pub fn told_folder(folder: &Path, home: &Path) -> String {
    let told = match folder.strip_prefix(home) {
        Ok(rest) => std::iter::once("Home".into())
            .chain(rest.iter().map(OsStr::to_string_lossy))
            .collect::<Vec<_>>()
            .join(" / "),
        Err(_) => folder.display().to_string(),
    };
    told.replace(char::is_control, " ")
}

/// Whether "Search all of Home" is there: not when the home, or a folder above
/// it, is searched already.
pub fn offers_all_home(searched: &Path, home: &Path) -> bool {
    !home.starts_with(searched)
}

/// A found line as drawn in a row: without control characters, and started
/// late enough that the first word is in sight.
pub fn shown_line(text: &str, marks: &[Range<usize>]) -> (String, Vec<Range<usize>>) {
    /// Characters before the first word that are drawn as they are.
    const LEAD: usize = 30;
    // As many bytes as before, so that the marks stay true.
    let mut clean = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            clean.extend(std::iter::repeat_n(' ', c.len_utf8()));
        } else {
            clean.push(c);
        }
    }
    let first = marks.first().map_or(0, |mark| mark.start);
    let from = clean[..first]
        .char_indices()
        .rev()
        .nth(LEAD - 1)
        .map_or(0, |(at, _)| at);
    if from == 0 {
        return (clean, marks.to_vec());
    }
    // At a word, if one starts before the first mark.
    let from = clean[from..first]
        .find(' ')
        .map_or(from, |space| from + space + 1);
    let shown = format!("…{}", &clean[from..]);
    let moved = |at: usize| at - from + '…'.len_utf8();
    let marks = marks.iter().filter(|mark| mark.start >= from);
    let marks = marks.map(|mark| moved(mark.start)..moved(mark.end));
    (shown, marks.collect())
}

/// Where Tab goes from button `on`, or from the list, among `buttons` of them;
/// `None` is the list.
pub fn next_button(on: Option<usize>, buttons: usize, back: bool) -> Option<usize> {
    match (on, back) {
        (None, false) => (buttons > 0).then_some(0),
        (None, true) => buttons.checked_sub(1),
        (Some(at), false) => (at + 1 < buttons).then_some(at + 1),
        (Some(at), true) => at.checked_sub(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabs::Tabs;

    fn batch(files: &[(&str, usize)]) -> inside::Batch {
        inside::Batch {
            hits: files
                .iter()
                .map(|&(path, count)| inside::Hit {
                    path: path.into(),
                    count,
                    line: "the deposit".into(),
                    marks: std::iter::once(4..11).collect(),
                })
                .collect(),
            read: 10,
            ..inside::Batch::default()
        }
    }

    /// A search inside files for "deposit" that has started.
    fn looking() -> (Search, u64) {
        let mut search = Search::default();
        search.line.insert("deposit");
        assert!(search.toggle_searched());
        let asked = search.ask();
        assert!(search.begin_inside(asked));
        (search, asked)
    }

    #[test]
    fn inside_view_says_each_line_for_one_and_more() {
        let mut looked = Looked {
            running: true,
            read: 1,
            ..Looked::default()
        };
        assert_eq!(
            inside_line(looked, 1, 1).unwrap(),
            "Looking… 1 file so far, 1 match"
        );
        looked.read = 1240;
        assert_eq!(
            inside_line(looked, 6, 2).unwrap(),
            "Looking… 1,240 files so far, 6 matches"
        );
        (looked.too_big, looked.unread) = (1, 1);
        assert!(inside_notes(looked).is_empty());
        looked.running = false;
        assert_eq!(inside_line(looked, 1, 1).unwrap(), "1 match in 1 file");
        assert_eq!(inside_line(looked, 9, 4).unwrap(), "9 matches in 4 files");
        assert_eq!(inside_line(looked, 0, 0), None);
        assert_eq!(
            inside_notes(looked),
            ["1 file was too big to read", "1 file could not be read"]
        );
        (looked.too_big, looked.unread, looked.full) = (12, 3, true);
        assert_eq!(
            inside_notes(looked),
            [
                "12 files were too big to read",
                "3 files could not be read",
                "Only the first 2,000 files are shown"
            ]
        );
    }

    #[test]
    fn inside_view_offers_all_of_home_only_below_or_beside_it() {
        let home = Path::new("/home/ben");
        assert!(offers_all_home(Path::new("/home/ben/Documents"), home));
        assert!(offers_all_home(Path::new("/mnt/usb"), home));
        for searched in ["/home/ben", "/home", "/"] {
            assert!(!offers_all_home(Path::new(searched), home), "{searched}");
        }
        assert_eq!(told_folder(home, home), "Home");
        assert_eq!(
            told_folder(Path::new("/home/ben/Documents/a"), home),
            "Home / Documents / a"
        );
    }

    #[test]
    fn inside_view_adds_at_the_end_while_running_and_sorts_after() {
        let (mut search, asked) = looking();
        assert!(!search.ready());
        assert!(search.found_inside(asked, batch(&[("/b", 1), ("/z", 5)])));
        assert!(search.ready());
        assert!(search.found_inside(asked, batch(&[("/c", 9), ("/a", 1)])));
        assert_eq!(shown(&search), ["/b", "/z", "/c", "/a"]);
        assert_eq!(search.cursor, 0);
        assert_eq!(search.matches(), 16);
        assert!(search.inside_over(asked));
        assert_eq!(shown(&search), ["/c", "/z", "/a", "/b"]);
        // The first hit was picked and still is.
        assert_eq!(search.cursor, 3);
        assert!(!search.found_inside(asked, batch(&[("/late", 1)])));
    }

    #[test]
    fn inside_view_keeps_the_picked_row_and_its_size_after_sorting() {
        let (mut search, asked) = looking();
        search.found_inside(asked, batch(&[("/a", 1), ("/b", 2), ("/c", 3)]));
        search.step(1);
        search.inside_over(asked);
        assert_eq!(search.selected().unwrap().path, Path::new("/b"));
        let ids = search.unread(10);
        assert!(search.stats(asked, ids.into_iter().map(|(id, _)| (id, None)).collect()));
        assert!(search.unread(10).is_empty());
    }

    #[test]
    fn inside_view_drops_late_results_of_an_old_search() {
        let (mut search, old) = looking();
        let new = search.ask();
        assert!(!search.found_inside(old, batch(&[("/old", 1)])));
        assert!(!search.inside_over(old));
        assert!(!search.begin_inside(old));
        assert!(search.begin_inside(new));
        assert!(search.found_inside(new, batch(&[("/new", 1)])));
        assert_eq!(shown(&search), ["/new"]);
    }

    #[test]
    fn inside_view_ctrl_f_toggles_and_a_new_search_starts_with_names() {
        let mut search = Search::default();
        assert_eq!(search.searched, Searched::Names);
        search.line.insert("de");
        assert!(search.toggle_searched());
        assert!(search.inside());
        assert_eq!(search.line.text(), "de");
        assert!(search.toggle_searched());
        assert!(!search.inside());
        search.toggle_searched();
        search.clear();
        assert_eq!(search.searched, Searched::Names);
        search.line.insert("/usr");
        assert!(!search.toggle_searched());
        assert!(!enough("a "));
        assert!(enough("a b"));
    }

    #[test]
    fn inside_view_comes_back_with_its_results_or_searches_anew() {
        let (mut search, asked) = looking();
        search.found_inside(asked, batch(&[("/a", 1)]));
        let unfinished = search.keep();
        search.inside_over(asked);
        let finished = search.keep();
        search.clear();
        assert!(search.restore(finished));
        assert!(search.inside() && search.ready());
        assert_eq!(
            (search.line.text(), shown(&search)),
            ("deposit", vec!["/a"])
        );
        search.clear();
        assert!(!search.restore(unfinished));
        assert!(search.hits().is_empty() && !search.ready());
    }

    #[test]
    fn inside_view_line_keeps_the_marks_on_their_words() {
        let text = "a\tb deposit";
        let (shown, marks) = shown_line(text, std::slice::from_ref(&(4..11)));
        assert_eq!(
            (shown.as_str(), &shown[marks[0].clone()]),
            ("a b deposit", "deposit")
        );
        let long = format!("{}deposit", "word ".repeat(20));
        let (shown, marks) = shown_line(&long, std::slice::from_ref(&(100..107)));
        assert!(shown.starts_with('…'));
        assert_eq!(&shown[marks[0].clone()], "deposit");
    }

    #[test]
    fn inside_view_tab_goes_round_the_buttons_and_the_list() {
        assert_eq!(next_button(None, 3, false), Some(0));
        assert_eq!(next_button(Some(2), 3, false), None);
        assert_eq!(next_button(None, 3, true), Some(2));
        assert_eq!(next_button(Some(0), 3, true), None);
    }

    fn line(text: &str) -> Line {
        let mut line = Line::default();
        line.insert(text);
        line
    }

    #[test]
    fn editing_steps_over_whole_letters_with_accents_and_emoji() {
        // An accent of its own, a family joined into one, and a flag.
        let text = "e\u{301}é👨\u{200d}👩\u{200d}👧🇮🇩x";
        let mut line = line(text);
        for left in [
            "e\u{301}é👨\u{200d}👩\u{200d}👧🇮🇩",
            "e\u{301}é👨\u{200d}👩\u{200d}👧",
            "e\u{301}é",
            "e\u{301}",
            "",
        ] {
            line.backspace(false);
            assert_eq!(line.text(), left);
        }
        line.insert(text);
        line.home(false);
        line.right(false, false);
        assert_eq!(line.cursor(), "e\u{301}".len());
        line.delete(false);
        assert!(line.text().starts_with("e\u{301}👨"));
        line.end(false);
        line.left(false, false);
        line.left(false, false);
        line.delete(false);
        assert!(line.text().ends_with("👧x"));
    }

    #[test]
    fn editing_by_words_and_selections() {
        let mut line = line("ünï report-2 ");
        line.left(true, false);
        assert_eq!(line.cursor(), "ünï report-".len());
        line.backspace(true);
        assert_eq!(line.text(), "ünï 2 ");
        line.home(false);
        line.right(true, false);
        assert_eq!(line.cursor(), "ünï".len());
        line.delete(true);
        assert_eq!(line.text(), "ünï ");
        line.home(true);
        line.insert("a\nb");
        assert_eq!(line.text(), "a b ");
        line.select_all();
        line.backspace(false);
        assert_eq!(line.text(), "");
    }

    #[test]
    fn input_methods_count_in_utf16() {
        let mut line = line("a😀");
        assert_eq!(line.to_utf16(1..5), 1..3);
        line.mark(None, "ni", None);
        assert_eq!((line.text(), line.marked()), ("a😀ni", Some(5..7)));
        line.mark(None, "你", None);
        assert_eq!(line.text(), "a😀你");
        line.replace(None, "好");
        assert_eq!((line.text(), line.marked()), ("a😀好", None));
        line.replace(Some(1..3), "b");
        assert_eq!(line.text(), "ab好");
    }

    fn found(names: &[&str]) -> Found {
        Found {
            hits: names.iter().map(|&name| (name.into(), false)).collect(),
            total: names.len(),
            guess: None,
            places: Vec::new(),
        }
    }

    fn shown(search: &Search) -> Vec<&str> {
        search
            .hits()
            .iter()
            .map(|hit| hit.path.to_str().unwrap())
            .collect()
    }

    #[test]
    fn an_answer_to_an_old_query_never_replaces_a_newer_one() {
        let mut search = Search::default();
        let old = search.ask();
        let new = search.ask();
        assert!(search.answer(new, found(&["/new"])));
        assert!(!search.answer(old, found(&["/old"])));
        assert!(!search.stream(old, vec![("/old".into(), false)]));
        assert_eq!(shown(&search), ["/new"]);
        // The same query asked again keeps the cursor on its file.
        assert!(search.answer(new, found(&["/a", "/b"])));
        search.step(1);
        assert!(search.answer(new, found(&["/c", "/a", "/b"])));
        assert_eq!(search.cursor, 2);
        let next = search.ask();
        assert!(!search.ready());
        assert!(search.answer(next, found(&["/c", "/b"])));
        assert_eq!(search.cursor, 0);
    }

    #[test]
    fn entering_and_leaving_search_restores_the_tab() {
        let mut tabs = Tabs::new("/r".into());
        let visit = tabs.active().visit();
        let rows = |name: &str| Row::new(0, name.into(), false);
        tabs.finish_read(visit, Ok(vec![rows("a"), rows("b")]));
        tabs.select(1);
        tabs.set_scroll(40.0);
        let mut search = Search::default();
        let asked = search.ask();
        search.line.insert("x");
        search.answer(asked, found(&["/elsewhere/x"]));
        search.clear();
        assert_eq!((search.line.text(), search.hits().len()), ("", 0));
        // The next search does not take the last one's answer.
        assert!(!search.answer(asked, found(&["/elsewhere/x"])));
        let tab = tabs.active();
        assert_eq!(tab.visit(), visit);
        assert_eq!((tab.selected(), tab.scroll()), (Some(1), Some(40.0)));
    }

    #[test]
    fn an_old_query_of_the_engine_gives_no_answer() {
        let mut index = Index::new("/r".into());
        index.push(None, b"invoice.pdf", false);
        let indexes = [Arc::new(index)];
        let engine = Engine::default();
        let old = engine.begin();
        let new = engine.begin();
        assert!(engine.run(&indexes, "inv", old).is_none());
        let found = engine.run(&indexes, "inv", new).unwrap();
        assert_eq!(found.hits, [(PathBuf::from("/r/invoice.pdf"), false)]);
    }

    #[test]
    fn a_deleted_result_is_told_and_dropped() {
        let temp = Temp::new("gone");
        let file = temp.0.join("a.txt");
        fs::write(&file, "").unwrap();
        assert_eq!(look(&file), Some(false));
        assert_eq!(look(&temp.0), Some(true));
        fs::remove_file(&file).unwrap();
        assert_eq!(look(&file), None);
        let mut search = Search::default();
        let asked = search.ask();
        search.answer(asked, found(&[file.to_str().unwrap(), "/b"]));
        assert_eq!(search.drop_result(&file), "a.txt is no longer there");
        assert_eq!((shown(&search), search.total), (vec!["/b"], 1));
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("spine-search-{label}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn paths_are_completed_folder_by_folder() {
        let temp = Temp::new("path");
        let home = &temp.0;
        for folder in ["Documents", "Downloads", ".config", "Music"] {
            fs::create_dir(home.join(folder)).unwrap();
        }
        fs::write(home.join("Dofile"), "").unwrap();
        assert_eq!(expand("~", home), Some(home.clone()));
        assert_eq!(expand("~/Music", home), Some(home.join("Music")));
        assert_eq!(expand("/usr", home), Some("/usr".into()));
        assert_eq!(expand("~someone", home), None);
        let names = |text: &str| {
            let found = folders_for(text, home);
            let names = found
                .hits
                .iter()
                .map(|(path, _)| path.file_name().unwrap().to_str().unwrap().to_string());
            (names.collect::<Vec<_>>(), found)
        };
        let (shown, found) = names("~/do");
        assert_eq!(shown, ["Documents", "Downloads"]);
        // Nothing more in common: the selected one is taken.
        assert_eq!(complete("~/Do", &found.hits, 1).unwrap(), "~/Downloads/");
        assert_eq!(complete("~/d", &found.hits, 0).unwrap(), "~/Do");
        let (shown, found) = names("~/mu");
        assert_eq!(shown, ["Music"]);
        assert_eq!(complete("~/mu", &found.hits, 0).unwrap(), "~/Music/");
        assert_eq!(names("~/").0, ["Documents", "Downloads", "Music"]);
        assert_eq!(names("~/.").0, [".config"]);
        assert_eq!(names("~").0, ["Documents", "Downloads", "Music"]);
        let full = format!("{}/Mu", home.display());
        assert_eq!(names(&full).0, ["Music"]);
        assert_eq!(complete("~/x", &[], 0), None);
    }

    #[test]
    fn a_live_search_walks_skipped_folders_too() {
        let temp = Temp::new("live");
        let root = &temp.0;
        for folder in ["node_modules/pkg", ".cache", "mounted", "Sub"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in [
            "node_modules/pkg/Invoice.pdf",
            ".cache/invoice.tmp",
            "mounted/invoice",
            "Sub/other",
        ] {
            fs::write(root.join(file), "").unwrap();
        }
        std::os::unix::fs::symlink(root.join("node_modules"), root.join("Sub/link")).unwrap();
        let search = |text| {
            let mounts = vec![root.join("mounted")];
            let live = Live::new(vec![root.clone()], mounts, text);
            let mut paths: Vec<String> = live
                .flatten()
                .map(|(path, _)| path.strip_prefix(root).unwrap().to_str().unwrap().into())
                .collect();
            paths.sort();
            paths
        };
        assert_eq!(
            search("invoice"),
            [".cache/invoice.tmp", "node_modules/pkg/Invoice.pdf"]
        );
        assert_eq!(search("inv ext:pdf"), ["node_modules/pkg/Invoice.pdf"]);
        assert_eq!(search("invoice in:pkg"), ["node_modules/pkg/Invoice.pdf"]);
        assert!(search("nothing").is_empty());
    }

    #[test]
    fn answers_of_several_roots_are_ranked_together() {
        let part = |hits: &[(u64, &str)], total, guess: Option<&str>| Part {
            hits: hits
                .iter()
                .map(|&(rank, path)| (rank, path.into(), false))
                .collect(),
            total,
            guess: guess.map(String::from),
        };
        let merged = merge(vec![
            part(&[(1, "/h/a"), (5, "/h/b")], 2, None),
            part(&[(3, "/d/c")], 1500, None),
            part(&[(0, "/e/typo")], 1, Some("tpyo")),
        ]);
        let paths: Vec<_> = merged.hits.iter().map(|hit| hit.0.to_str()).collect();
        assert_eq!(paths, [Some("/h/a"), Some("/d/c"), Some("/h/b")]);
        assert_eq!((merged.total, merged.guess), (1502, None));
        // Only guesses: they are what there is.
        let merged = merge(vec![
            part(&[], 0, None),
            part(&[(0, "/e/x")], 1, Some("invoice")),
        ]);
        assert_eq!(
            (merged.total, merged.guess.as_deref()),
            (1, Some("invoice"))
        );
    }

    #[test]
    fn in_path_mode_the_stage_shows_the_selected_or_else_the_typed_folder() {
        let home = Path::new("/home/x");
        let mut search = Search::default();
        let stage = |search: &Search| search.path_stage(home);
        let ask = |search: &mut Search, text: &str| {
            search.line.set(text);
            search.ask()
        };
        let asked = ask(&mut search, "/tmp/demo/Pi");
        // Not answered yet: the typed folder.
        assert_eq!(stage(&search), Some("/tmp/demo".into()));
        search.answer(asked, found(&["/tmp/demo/Pictures"]));
        assert_eq!(stage(&search), Some("/tmp/demo/Pictures".into()));
        // Tab: what was selected for the older text does not stay.
        let asked = ask(&mut search, "/tmp/demo/Pictures/");
        assert_eq!(stage(&search), Some("/tmp/demo/Pictures".into()));
        search.answer(asked, found(&[]));
        assert_eq!(stage(&search), Some("/tmp/demo/Pictures".into()));
        ask(&mut search, "~/Mu");
        assert_eq!(stage(&search), Some("/home/x".into()));
        ask(&mut search, "~someone/");
        assert_eq!(stage(&search), None);
    }

    #[test]
    fn places_tell_results_of_one_name_apart() {
        let told = |paths: &[&str]| -> Vec<String> {
            let paths: Vec<&Path> = paths.iter().map(Path::new).collect();
            places(&paths)
                .iter()
                .map(|place| place.text().into())
                .collect()
        };
        assert_eq!(
            told(&[
                "/h/spine/src/main.rs",
                "/h/sill/src-tauri/src/main.rs",
                "/h/old/sill/src-tauri/src/main.rs",
                "/h/docs/notes.md",
            ]),
            [
                "spine/src",
                "h/…/src-tauri/src",
                "old/…/src-tauri/src",
                "docs"
            ]
        );
        assert_eq!(
            told(&["/h/a/projects/x/src/lib.rs", "/h/b/projects/x/src/lib.rs"]),
            ["a/…/src", "b/…/src"]
        );
        // One parent is the end of the other; a file in the root.
        assert_eq!(told(&["/a/f", "/x/a/f", "/f"]), ["/a", "x/a", "/"]);
        // Answers carry them.
        let mut search = Search::default();
        let asked = search.ask();
        search.answer(asked, found(&["/p/one/src/m", "/p/two/src/m"]));
        let of = |search: &Search| -> Vec<String> {
            search
                .hits()
                .iter()
                .map(|hit| hit.place.text().into())
                .collect()
        };
        assert_eq!(of(&search), ["one/src", "two/src"]);
        search.stream(asked, vec![("/q/one/src/m".into(), false)]);
        assert_eq!(of(&search), ["p/one/src", "two/src", "q/one/src"]);
        search.drop_result(Path::new("/q/one/src/m"));
        assert_eq!(of(&search), ["one/src", "two/src"]);
    }

    /// The place column, with every letter 7 px wide.
    fn column(paths: &[&str]) -> Vec<String> {
        let width = |text: &str| 7.0 * text.chars().count() as f32;
        let paths: Vec<&Path> = paths.iter().map(Path::new).collect();
        let places = places(&paths);
        places.iter().map(|place| place.fit(170.0, width)).collect()
    }

    #[test]
    fn places_differ_in_the_first_folder() {
        assert_eq!(
            column(&[
                "/h/p/hermes-mobile/src-tauri/src/main.rs",
                "/h/p/hermes-mobile-wt-taskbar/src-tauri/src/main.rs",
                "/h/p/hermes-mobile-wt-share/src-tauri/src/main.rs",
                "/h/p/spine/src/main.rs",
            ]),
            [
                "hermes-mobile/…/src",
                "…wt-taskbar/…/src",
                "…wt-share/…/src",
                "spine/src",
            ]
        );
        // The shared end of a name goes too, when its start is not enough.
        assert_eq!(
            column(&[
                "/h/alpha-service-of-the-company/app/src/m",
                "/h/gamma-service-of-the-company/app/src/m",
            ]),
            ["alpha…/…/src", "gamma…/…/src"]
        );
    }

    #[test]
    fn places_differ_in_a_middle_folder() {
        assert_eq!(
            column(&[
                "/home/someone/projects/alpha-frontend/packages/app/src/m",
                "/home/someone/projects/beta-frontend/packages/app/src/m",
            ]),
            ["alpha-frontend/…/src", "beta-frontend/…/src"]
        );
    }

    #[test]
    fn places_differ_in_the_last_folder() {
        assert_eq!(
            column(&[
                "/h/projects/application/source/components-buttons-primary/m",
                "/h/projects/application/source/components-buttons-secondary/m",
            ]),
            ["…primary", "…secondary"]
        );
    }

    #[test]
    fn places_differ_by_a_name_too_long_to_fit() {
        let shown = column(&[
            "/h/a-name-that-no-column-could-ever-hold-one/src/m",
            "/h/b/src/m",
        ]);
        assert!(
            shown[0].starts_with("a-name") && shown[0].contains('…'),
            "{shown:?}"
        );
        assert!(shown[0].chars().count() <= 24, "{shown:?}");
        assert_eq!(shown[1], "b/src");
    }

    /// Waits for a future on this thread.
    fn wait<T>(future: impl Future<Output = T>) -> T {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Arc::new(Unpark(std::thread::current())).into();
        let mut context = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
            std::thread::park();
        }
    }

    #[test]
    fn queries_run_in_order_on_a_thread_of_their_own() {
        let queries = Queries::default();
        let name = || std::thread::current().name().map(String::from);
        let (release, held) = std::sync::mpsc::channel::<()>();
        // Asking never waits for the answer.
        let first = queries.run(move || {
            let _ = held.recv_timeout(Duration::from_secs(5));
            name()
        });
        let second = queries.run(name);
        release.send(()).expect("the first is still waiting");
        let own = Some("spine-query".to_string());
        assert_eq!(wait(first), Some(own.clone()));
        assert_eq!(wait(second), Some(own));
        // A query that fails says so, and the next still runs.
        assert_eq!(wait(queries.run(|| -> u8 { panic!("boom") })), None);
        assert_eq!(wait(queries.run(|| 7)), Some(7));
    }

    #[test]
    fn places_made_off_the_ui_thread_are_the_ones_shown() {
        let mut answered = found(&["/p/one/src/m", "/p/two/src/m"]);
        answered.place();
        let mut search = Search::default();
        let asked = search.ask();
        search.answer(asked, answered);
        let places: Vec<&str> = search.hits().iter().map(|hit| hit.place.text()).collect();
        assert_eq!(places, ["one/src", "two/src"]);
    }

    #[test]
    fn the_matched_part_is_found_in_any_case() {
        let spans = |name, text, guess| {
            let found = matched(name, text, guess).into_iter();
            found
                .map(|range| (range.start, range.end))
                .collect::<Vec<_>>()
        };
        assert_eq!(spans("Ünï Report.pdf", "ünï ext:pdf", None), [(0, 5)]);
        assert_eq!(spans("Report", "port rep", None), [(0, 6)]);
        assert_eq!(spans("invoice.pdf", "invocie", Some("invoice")), [(0, 7)]);
        assert!(matched("abc", "x", None).is_empty());
        assert_eq!(count_text(1), "1 result");
        assert_eq!(count_text(1000), "1,000 results");
        assert_eq!(count_text(48_210), "first 1,000 of 48,210");
    }
}
