//! Finds words inside the files of a folder and of all below it. Nothing is
//! written and no index is kept. It blocks, so call it off the UI thread. No
//! GPUI types.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::index::query::find;
use crate::index::walk::{lower_priority, skipped_by_name, unwanted};
use crate::index::{lower, lower_letter};
use crate::sandbox::{Cancel, Error, Ticket};
use crate::{pdf, places, preview, stage};

/// The most hits that are handed over.
pub const MOST: usize = 2000;
/// A bigger file is not read.
const TOO_BIG: u64 = 20 << 20;
/// Bytes of a file read at once.
const PIECE: usize = 64 << 10;
/// The time between two hand-overs.
const EVERY: Duration = Duration::from_millis(250);
/// How often a waiting thread looks around.
const LOOK: Duration = Duration::from_millis(10);
/// Characters of a hit's line.
const CUT: usize = 300;
/// Bytes that surely hold `CUT` characters.
const AROUND: usize = 4 * CUT;

/// A file that has all the words.
#[derive(Debug)]
pub struct Hit {
    pub path: PathBuf,
    /// The places where any of the words is.
    pub count: usize,
    /// The first line with one of the words, or the part of it around that.
    pub line: String,
    /// Where in `line` the words are.
    pub marks: Vec<Range<usize>>,
}

/// What has come in since the last hand-over. The numbers are totals.
#[derive(Debug, Default)]
pub struct Batch {
    pub hits: Vec<Hit>,
    /// Files searched.
    pub read: usize,
    /// Text and PDF files over the size limit.
    pub too_big: usize,
    /// Files and folders that could not be read.
    pub unread: usize,
    /// There are more than [`MOST`] hits, so the search ended there.
    pub full: bool,
    /// There are PDFs, and no `pdftotext` to read them with.
    pub pdfs_left_out: bool,
}

/// Searches `folder` for the words of `text`, split at spaces, and hands `found`
/// what there is a few times a second and once at the end. A cancelled search
/// hands over nothing more.
pub fn search(
    folder: &Path,
    text: &str,
    cancel: &Cancel,
    found: &mut dyn FnMut(Batch),
) -> io::Result<()> {
    // Without the table a network mount could not be told from a folder.
    let table = fs::read("/proc/self/mountinfo")?;
    let mounts: Vec<PathBuf> = places::mounts(&table)
        .into_iter()
        .map(|(point, _)| point)
        .collect();
    let pdfs = pdf::has_text_tool();
    search_with(folder, text, &mounts, pdfs, cancel, &|_| {}, found)
}

/// `search` with the mount points and whether PDFs can be read. `gate` is
/// passed, with what ends the threads, before each piece of a text file.
fn search_with(
    folder: &Path,
    text: &str,
    mounts: &[PathBuf],
    pdf_tool: bool,
    cancel: &Cancel,
    gate: &(dyn Fn(&Cancel) + Sync),
    found: &mut dyn FnMut(Batch),
) -> io::Result<()> {
    let words = Words::parse(text);
    // Where the mount table has it.
    let real = fs::canonicalize(folder)?;
    // Fails here if the folder itself cannot be read.
    fs::read_dir(folder)?;
    let first = (!words.all.is_empty()).then(|| Job::Folder(folder.to_path_buf()));
    let stop = Ticket::default();
    let shared = Shared {
        root: folder,
        real,
        mounts: mounts.iter().map(PathBuf::as_path).collect(),
        pdf_tool,
        gate,
        halt: stop.watch(),
        stop,
        queue: Mutex::new(Queue {
            jobs: first.into_iter().collect(),
            pdfs: Vec::new(),
            busy: 0,
        }),
        more: Condvar::new(),
        hits: Mutex::new(Hits::default()),
        read: AtomicUsize::new(0),
        too_big: AtomicUsize::new(0),
        unread: AtomicUsize::new(0),
        pdfs_left_out: AtomicBool::new(false),
    };
    let threads = thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let mut told = (0, 0, 0);
    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    lower_priority();
                    shared.work(&words);
                })
            })
            .collect();
        let mut handed = Instant::now();
        while !workers.iter().all(|worker| worker.is_finished()) {
            if cancel.is_cancelled() {
                shared.stop.cancel();
            }
            thread::sleep(LOOK);
            if !cancel.is_cancelled() && handed.elapsed() >= EVERY {
                let batch = shared.batch();
                let now = (batch.read, batch.too_big, batch.unread);
                if !batch.hits.is_empty() || now != told {
                    told = now;
                    found(batch);
                }
                handed = Instant::now();
            }
        }
    });
    if !cancel.is_cancelled() {
        found(shared.batch());
    }
    Ok(())
}

/// What is looked for.
struct Words {
    /// In lower case, each once.
    all: Vec<Vec<u8>>,
    /// Bytes that must follow a place before it is searched: enough for the
    /// longest word as a file may write it, and for the line around it.
    ahead: usize,
}

impl Words {
    fn parse(text: &str) -> Words {
        let mut all: Vec<Vec<u8>> = text
            .split_whitespace()
            .map(|word| lower(word.as_bytes()))
            .collect();
        all.sort();
        all.dedup();
        // A letter is at most three times as long as its lower case.
        let longest = all.iter().map(Vec::len).max().unwrap_or(0);
        Words {
            ahead: AROUND + 3 * longest + 4,
            all,
        }
    }
}

/// Text in lower case, with where each byte of it came from.
#[derive(Default)]
struct Folded {
    bytes: Vec<u8>,
    /// Empty if the text is ASCII, where nothing moves.
    from: Vec<u32>,
}

impl Folded {
    fn set(&mut self, text: &[u8]) {
        self.bytes.clear();
        self.from.clear();
        if text.is_ascii() {
            self.bytes.extend(text.iter().map(u8::to_ascii_lowercase));
            return;
        }
        let mut at = 0;
        for chunk in text.utf8_chunks() {
            for letter in chunk.valid().chars() {
                let mut room = [0; 4];
                let lowered = lower_letter(letter).encode_utf8(&mut room);
                self.bytes.extend_from_slice(lowered.as_bytes());
                self.from.resize(self.bytes.len(), at as u32);
                at += letter.len_utf8();
            }
            for &byte in chunk.invalid() {
                self.bytes.push(byte);
                self.from.push(at as u32);
                at += 1;
            }
        }
        self.from.push(at as u32);
    }

    /// Where in the text the byte `at` of `bytes`, or their end, is.
    fn origin(&self, at: usize) -> usize {
        self.from.get(at).map_or(at, |&from| from as usize)
    }
}

/// Lines read before and after the current match.
const LINES: usize = 200;
/// Characters of a line of a piece; no stage is wider.
const LINE_CHARS: usize = 500;

/// Every place of the words in one file, with its text.
pub struct Matches {
    /// The file's bytes, or the text of a PDF.
    text: Vec<u8>,
    /// Where the places are in `text`, in order.
    all: Vec<(u32, u32)>,
    /// Where the pages of a PDF end in `text`.
    breaks: Vec<u32>,
    pub pdf: bool,
    /// The file's size and time when it was read.
    stamp: (u64, Option<SystemTime>),
}

/// The lines around one match.
#[derive(Debug, PartialEq)]
pub struct Piece {
    pub lines: Vec<PieceLine>,
    /// The line with the current match.
    pub current: usize,
}

#[derive(Debug, PartialEq)]
pub struct PieceLine {
    pub text: String,
    /// Where in `text` the matches are, in order.
    pub marks: Vec<Range<usize>>,
    /// The one of `marks` that is the current match.
    pub current: Option<usize>,
}

fn stamp(metadata: &fs::Metadata) -> (u64, Option<SystemTime>) {
    (metadata.len(), metadata.modified().ok())
}

/// All places of the words of `words` in the file at `path`, counted as
/// [`search`] counts them. `None` if it cannot be read or no longer has all
/// the words. It blocks.
pub fn matches_in(path: &Path, words: &str, cancel: &Cancel) -> Option<Matches> {
    let (metadata, file) = open(path).ok()?;
    if !metadata.is_file() || metadata.len() > TOO_BIG {
        return None;
    }
    let is_pdf = stage::is_pdf(path);
    let text = if is_pdf {
        let (text, ended) = pdf::text_on_show(path, cancel);
        // What came is searched all the same, as in `search`.
        if !matches!(ended, Ok(()) | Err(Error::TooMuch)) {
            return None;
        }
        text
    } else {
        let mut text = Vec::new();
        file.take(TOO_BIG).read_to_end(&mut text).ok()?;
        if !preview::is_text(&text) {
            return None;
        }
        text
    };
    let mut found = matches_of(text, words, is_pdf)?;
    found.stamp = stamp(&metadata);
    Some(found)
}

/// `matches_in` for text that is at hand.
fn matches_of(text: Vec<u8>, words: &str, is_pdf: bool) -> Option<Matches> {
    let words = Words::parse(words);
    if words.all.is_empty() {
        return None;
    }
    let mut scan = Scan::new(&words);
    scan.all = Some(Vec::new());
    for piece in text.chunks(PIECE) {
        scan.feed(piece);
    }
    scan.finish()?;
    let all = scan.all.take().unwrap_or_default();
    let breaks = if is_pdf {
        let ends = text.iter().enumerate().filter(|&(_, &byte)| byte == 0x0c);
        ends.map(|(at, _)| at as u32).collect()
    } else {
        Vec::new()
    };
    Some(Matches {
        text,
        all,
        breaks,
        pdf: is_pdf,
        stamp: (0, None),
    })
}

/// The match `by` steps from `at` among `count`, going round at the ends.
pub fn step(at: usize, by: isize, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (at as isize + by).rem_euclid(count as isize) as usize
}

impl Matches {
    pub fn count(&self) -> usize {
        self.all.len()
    }

    /// The page of match `at`, counted from 1.
    pub fn page(&self, at: usize) -> u32 {
        let start = self.all.get(at).map_or(0, |place| place.0);
        self.breaks.partition_point(|&end| end < start) as u32 + 1
    }

    /// What match `at` says, in lower case.
    pub fn key(&self, at: usize) -> Vec<u8> {
        let (start, end) = self.all.get(at).copied().unwrap_or_default();
        lower(&self.text[start as usize..end as usize])
    }

    /// How many matches before `at`, on its page, say the same.
    pub fn ordinal(&self, at: usize) -> usize {
        let (page, key) = (self.page(at), self.key(at));
        (0..at)
            .rev()
            .take_while(|&before| self.page(before) == page)
            .filter(|&before| self.key(before) == key)
            .count()
    }

    /// Whether the file at `path` is no longer the one that was read. It
    /// blocks.
    pub fn changed(&self, path: &Path) -> bool {
        !fs::symlink_metadata(path).is_ok_and(|now| stamp(&now) == self.stamp)
    }

    /// The lines around match `at`, on a stage `fit` characters wide.
    pub fn piece(&self, at: usize, fit: usize) -> Piece {
        let text = &self.text[..];
        let (start, end) = self.all.get(at).copied().unwrap_or_default();
        let start = start as usize;
        let line_start = |before: usize| {
            let found = text[..before].iter().rposition(|&byte| byte == b'\n');
            found.map_or(0, |found| found + 1)
        };
        let mut from = line_start(start);
        let mut current = 0;
        while current < LINES && from > 0 {
            from = line_start(from - 1);
            current += 1;
        }
        let mut lines = Vec::new();
        while from < text.len() && lines.len() <= current + LINES {
            let to = text[from..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(text.len(), |found| from + found);
            lines.push(self.line(from..to, (start, end as usize), fit));
            from = to + 1;
        }
        Piece { lines, current }
    }

    /// The line at `line` of the text as it is shown: a long one is cut so
    /// that the current match, or else the first, is in sight.
    fn line(&self, line: Range<usize>, current: (usize, usize), fit: usize) -> PieceLine {
        let text = &self.text[..];
        let first = self
            .all
            .partition_point(|&(_, end)| end as usize <= line.start);
        let here = self.all[first..]
            .iter()
            .map(|&(start, end)| (start as usize, end as usize))
            .take_while(|&(start, _)| start < line.end);
        let is_current = line.contains(&current.0);
        let anchor = if is_current {
            Some(current)
        } else {
            here.clone().next()
        };
        let mut from = line.start;
        if let Some((start, end)) = anchor {
            let fit = fit.max(12);
            // A character is at most four bytes, so a far one is not measured.
            if end - line.start > 4 * fit || drawn(&text[line.start..end.min(line.end)]) > fit {
                from = start;
                let mut lead = fit / 3;
                while from > line.start {
                    let mut back = from - 1;
                    while back > line.start && is_inside(text[back]) {
                        back -= 1;
                    }
                    let width = drawn(&text[back..from]);
                    if width > lead {
                        break;
                    }
                    lead -= width;
                    from = back;
                }
            }
        }
        let mut shown = PieceLine {
            text: String::new(),
            marks: Vec::new(),
            current: None,
        };
        if from > line.start {
            shown.text.push('…');
        }
        let to = line.end.min(from + 4 * LINE_CHARS);
        let mut bytes = &text[from..to];
        bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        let letters = bytes.utf8_chunks().flat_map(|chunk| {
            let valid = chunk.valid().chars().map(|c| (c, c.len_utf8()));
            let bad = chunk.invalid().len();
            valid.chain((bad > 0).then_some((char::REPLACEMENT_CHARACTER, bad)))
        });
        let mut at = from;
        let mut here = here.skip_while(|&(_, end)| end <= from).peekable();
        // The match the last mark is of.
        let mut marked = None;
        for (letter, long) in letters.take(LINE_CHARS) {
            let before = shown.text.len();
            match letter {
                '\u{feff}' => {}
                '\t' => shown.text.push_str("    "),
                c if c.is_control() => shown.text.push(' '),
                c => shown.text.push(c),
            }
            while here.peek().is_some_and(|&(_, end)| end <= at) {
                here.next();
            }
            if let Some(&place) = here.peek()
                && place.0 < at + long
                && shown.text.len() > before
            {
                match shown.marks.last_mut() {
                    Some(mark) if marked == Some(place) => mark.end = shown.text.len(),
                    _ => {
                        if is_current && place.0 == current.0 {
                            shown.current = Some(shown.marks.len());
                        }
                        shown.marks.push(before..shown.text.len());
                        marked = Some(place);
                    }
                }
            }
            at += long;
        }
        shown
    }
}

/// Where a match is on a page.
#[derive(Debug, PartialEq)]
pub struct Frame {
    /// What it says, in lower case.
    pub key: Vec<u8>,
    /// Left, top, right and bottom, each as a share of the page.
    pub rect: [f32; 4],
}

/// The places of the words of `words` among the words of a page of `size`
/// points, as it is shown: turned pages have their sides swapped. A word of
/// the search that the page splits over two lines is not found.
pub fn frames(found: &[pdf::Word], words: &str, size: (f32, f32)) -> Vec<Frame> {
    let words = Words::parse(words);
    let mut frames = Vec::new();
    for word in found {
        let [left, top, right, bottom] = word.frame;
        let share = |at: f32, side: f32| (at / side).clamp(0.0, 1.0);
        let rect = [
            share(left, size.0),
            share(top, size.1),
            share(right, size.0),
            share(bottom, size.1),
        ];
        for mark in marks(&word.text, &words) {
            frames.push(Frame {
                key: lower(&word.text.as_bytes()[mark]),
                rect,
            });
        }
    }
    frames
}

/// The frame of the match that says `key` and is number `ordinal` of those on
/// its page, if the page's words have it.
pub fn current_frame(frames: &[Frame], key: &[u8], ordinal: usize) -> Option<usize> {
    let same = frames.iter().enumerate().filter(|(_, f)| f.key == key);
    same.map(|(at, _)| at).nth(ordinal)
}

/// The search through one file, a piece at a time.
struct Scan<'a> {
    words: &'a Words,
    /// A little of what was searched, then what was not.
    held: Vec<u8>,
    /// Where in `held` the part not searched starts.
    next: usize,
    /// Where in the file `held` starts.
    base: usize,
    /// For each word, where in the file it may be next.
    after: Vec<usize>,
    found: Vec<bool>,
    count: usize,
    /// Where in the file the last place counted ends.
    covered: usize,
    first: Option<(String, Vec<Range<usize>>)>,
    folded: Folded,
    places: Vec<(usize, usize)>,
    /// Every place counted, if they are wanted.
    all: Option<Vec<(u32, u32)>>,
}

impl<'a> Scan<'a> {
    fn new(words: &'a Words) -> Scan<'a> {
        Scan {
            words,
            held: Vec::new(),
            next: 0,
            base: 0,
            after: vec![0; words.all.len()],
            found: vec![false; words.all.len()],
            count: 0,
            covered: 0,
            first: None,
            folded: Folded::default(),
            places: Vec::new(),
            all: None,
        }
    }

    /// For another file; the memory is kept.
    fn reset(&mut self) {
        self.held.clear();
        self.next = 0;
        self.base = 0;
        self.after.fill(0);
        self.found.fill(false);
        self.count = 0;
        self.covered = 0;
        self.first = None;
    }

    fn feed(&mut self, piece: &[u8]) {
        self.held.extend_from_slice(piece);
        self.search(false);
    }

    /// The count, line and marks, if the file has all the words.
    fn finish(&mut self) -> Option<(usize, String, Vec<Range<usize>>)> {
        self.search(true);
        if !self.found.iter().all(|&found| found) {
            return None;
        }
        let (line, marks) = self.first.take()?;
        Some((self.count, line, marks))
    }

    /// Searches what can be: unless this is the `end`, not the last bytes,
    /// where a word or its line may not be whole yet.
    fn search(&mut self, end: bool) {
        let mut limit = if end {
            self.held.len()
        } else {
            self.held.len().saturating_sub(self.words.ahead)
        };
        // Not inside a character.
        for _ in 0..3 {
            if self.held.get(limit).is_some_and(|&byte| is_inside(byte)) {
                limit = limit.saturating_sub(1);
            }
        }
        if limit <= self.next {
            return;
        }
        self.folded.set(&self.held[self.next..]);
        for (ix, word) in self.words.all.iter().enumerate() {
            let mut at = 0;
            while let Some(skip) = find(&self.folded.bytes[at..], word) {
                let here = at + skip;
                let start = self.next + self.folded.origin(here);
                if start >= limit {
                    break;
                }
                if self.base + start < self.after[ix] {
                    at = here + 1;
                    continue;
                }
                at = here + word.len();
                let end = self.next + self.folded.origin(at);
                self.after[ix] = self.base + end;
                self.found[ix] = true;
                self.places.push((self.base + start, self.base + end));
            }
        }
        // Words that lie over each other are one place.
        self.places.sort_unstable();
        if self.first.is_none()
            && let Some(&(start, _)) = self.places.first()
        {
            self.first = Some(cut(&self.held, start - self.base, self.words));
        }
        for (start, end) in self.places.drain(..) {
            if start >= self.covered {
                self.count += 1;
                if let Some(all) = &mut self.all {
                    all.push((start as u32, end as u32));
                }
            } else if let Some(last) = self.all.as_mut().and_then(|all| all.last_mut()) {
                last.1 = last.1.max(end as u32);
            }
            self.covered = self.covered.max(end);
        }
        let gone = limit.saturating_sub(AROUND);
        self.held.drain(..gone);
        self.base += gone;
        self.next = limit - gone;
    }
}

/// Opens a file of the folder searched, and tells what it is.
fn open(path: &Path) -> io::Result<(fs::Metadata, fs::File)> {
    fs::OpenOptions::new()
        .read(true)
        // Should a pipe or a link have taken its place.
        .custom_flags((rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW).bits() as i32)
        .open(path)
        .and_then(|file| Ok((file.metadata()?, file)))
}

/// Whether `byte` is one of a character's bytes after its first.
fn is_inside(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// The columns of the mono font that `bytes` take when drawn: a tab is shown
/// as four spaces, and East Asian wide characters and emoji take two.
fn drawn(bytes: &[u8]) -> usize {
    let columns = |c| match c {
        '\t' => 4,
        '\u{feff}' => 0,
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{303e}'
        | '\u{3041}'..='\u{33ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{a000}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe30}'..='\u{fe4f}'
        | '\u{ff00}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1f64f}'
        | '\u{1f900}'..='\u{1f9ff}'
        | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    };
    String::from_utf8_lossy(bytes).chars().map(columns).sum()
}

/// At most `CUT` characters of the line around `at` in `text`, and where the
/// words are in them.
fn cut(text: &[u8], at: usize, words: &Words) -> (String, Vec<Range<usize>>) {
    let low = at.saturating_sub(AROUND);
    let mut start = text[low..at]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(low, |found| low + found + 1);
    while start < at && is_inside(text[start]) {
        start += 1;
    }
    let high = (at + AROUND).min(text.len());
    let mut end = text[at..high]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(high, |found| at + found);
    while end > at && text.get(end).is_some_and(|&byte| is_inside(byte)) {
        end -= 1;
    }
    let shown = |bytes: &[u8]| -> Vec<char> {
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        String::from_utf8_lossy(bytes)
            .chars()
            .filter(|&c| c != '\u{feff}')
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    };
    let (before, from) = (shown(&text[start..at]), shown(&text[at..end]));
    // Up to a third ahead of the word, more if the line ends soon after it.
    let lead = before
        .len()
        .min(CUT.saturating_sub(from.len()).max(CUT / 3));
    let tail = from.len().min(CUT - lead);
    let line: String = before[before.len() - lead..]
        .iter()
        .chain(&from[..tail])
        .collect();
    let marks = marks(&line, words);
    (line, marks)
}

/// The byte ranges of the words in `line`, in order, none over another.
fn marks(line: &str, words: &Words) -> Vec<Range<usize>> {
    let mut folded = Folded::default();
    folded.set(line.as_bytes());
    let mut all = Vec::new();
    for word in &words.all {
        let mut at = 0;
        while let Some(skip) = find(&folded.bytes[at..], word) {
            let here = at + skip;
            at = here + word.len();
            all.push((folded.origin(here), folded.origin(at)));
        }
    }
    all.sort_unstable();
    let mut marks: Vec<Range<usize>> = Vec::new();
    for (start, end) in all {
        match marks.last_mut() {
            Some(last) if start < last.end => last.end = last.end.max(end),
            _ => marks.push(start..end),
        }
    }
    marks
}

enum Job {
    Folder(PathBuf),
    File(PathBuf),
}

struct Queue {
    /// Folders and the files that are not PDFs; the last comes first, so that
    /// the files of a folder are read before more folders are listed.
    jobs: Vec<Job>,
    /// Read when there are no jobs left.
    pdfs: Vec<PathBuf>,
    /// Jobs being done, which may add to both.
    busy: usize,
}

#[derive(Default)]
struct Hits {
    /// Not handed over yet.
    new: Vec<Hit>,
    kept: usize,
    full: bool,
}

struct Shared<'a> {
    root: &'a Path,
    real: PathBuf,
    mounts: HashSet<&'a Path>,
    pdf_tool: bool,
    gate: &'a (dyn Fn(&Cancel) + Sync),
    /// Ends the threads: the search was cancelled or is full.
    stop: Ticket,
    halt: Cancel,
    queue: Mutex<Queue>,
    more: Condvar,
    hits: Mutex<Hits>,
    read: AtomicUsize,
    too_big: AtomicUsize,
    unread: AtomicUsize,
    pdfs_left_out: AtomicBool,
}

/// Counts a job as done however it ends, so that no thread waits for ever.
struct Busy<'a, 'b>(&'a Shared<'b>);

impl Drop for Busy<'_, '_> {
    fn drop(&mut self) {
        self.0.queue().busy -= 1;
        self.0.more.notify_all();
    }
}

fn add(count: &AtomicUsize) {
    count.fetch_add(1, Ordering::Relaxed);
}

impl Shared<'_> {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn batch(&self) -> Batch {
        let mut hits = self.hits.lock().unwrap_or_else(PoisonError::into_inner);
        Batch {
            hits: std::mem::take(&mut hits.new),
            read: self.read.load(Ordering::Relaxed),
            too_big: self.too_big.load(Ordering::Relaxed),
            unread: self.unread.load(Ordering::Relaxed),
            full: hits.full,
            pdfs_left_out: self.pdfs_left_out.load(Ordering::Relaxed),
        }
    }

    fn keep(&self, path: PathBuf, (count, line, marks): (usize, String, Vec<Range<usize>>)) {
        let mut hits = self.hits.lock().unwrap_or_else(PoisonError::into_inner);
        if hits.kept == MOST {
            hits.full = true;
            self.stop.cancel();
            return;
        }
        hits.kept += 1;
        hits.new.push(Hit {
            path,
            count,
            line,
            marks,
        });
    }

    /// What one thread does.
    fn work(&self, words: &Words) {
        let mut scan = Scan::new(words);
        let mut piece = Vec::new();
        let mut queue = self.queue();
        while !self.halt.is_cancelled() {
            if let Some(job) = queue.jobs.pop() {
                queue.busy += 1;
                drop(queue);
                {
                    let _busy = Busy(self);
                    match job {
                        Job::Folder(path) => self.list(&path),
                        Job::File(path) => self.file(path, &mut scan, &mut piece),
                    }
                }
                queue = self.queue();
            } else if queue.busy > 0 {
                queue = self
                    .more
                    .wait_timeout(queue, LOOK)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            } else if let Some(path) = queue.pdfs.pop() {
                drop(queue);
                self.document(path, &mut scan);
                queue = self.queue();
            } else {
                break;
            }
        }
    }

    /// Adds what is in `folder` to the jobs, unless it is one to leave out.
    fn list(&self, folder: &Path) {
        let Ok(entries) = fs::read_dir(folder) else {
            add(&self.unread);
            return;
        };
        let mut names = Vec::new();
        for entry in entries {
            if self.halt.is_cancelled() {
                return;
            }
            match entry.and_then(|entry| Ok((entry.file_name(), entry.file_type()?))) {
                Ok(named) => names.push(named),
                Err(_) => add(&self.unread),
            }
        }
        let listed = names.iter();
        // The folder asked for is searched whatever it is.
        if folder != self.root
            && unwanted(
                folder,
                listed.map(|(name, kind)| (name.as_os_str(), kind.is_dir())),
            )
        {
            return;
        }
        let mut jobs = Vec::new();
        for (name, kind) in names {
            let path = folder.join(name);
            // A link is neither, so none is followed.
            if kind.is_file() {
                jobs.push(Job::File(path));
            } else if kind.is_dir() {
                let below = path.strip_prefix(self.root).unwrap_or(&path);
                let mounted = self.mounts.contains(self.real.join(below).as_path());
                if !skipped_by_name(&path, mounted) {
                    jobs.push(Job::Folder(path));
                }
            }
        }
        // Folders first here, so last to be taken.
        jobs.sort_by_key(|job| matches!(job, Job::File(_)));
        self.queue().jobs.extend(jobs);
    }

    /// Searches a text file, or puts a PDF aside.
    fn file(&self, path: PathBuf, scan: &mut Scan, piece: &mut Vec<u8>) {
        let Ok((metadata, mut file)) = open(&path) else {
            add(&self.unread);
            return;
        };
        if !metadata.is_file() {
            return;
        }
        let too_big = metadata.len() > TOO_BIG;
        if stage::is_pdf(&path) {
            if too_big {
                add(&self.too_big);
            } else if self.pdf_tool {
                self.queue().pdfs.push(path);
            } else {
                self.pdfs_left_out.store(true, Ordering::Relaxed);
            }
            return;
        }
        piece.clear();
        if (&mut file)
            .take(preview::SNIFF as u64)
            .read_to_end(piece)
            .is_err()
        {
            add(&self.unread);
            return;
        }
        if !preview::is_text(piece) {
            return;
        }
        if too_big {
            add(&self.too_big);
            return;
        }
        scan.reset();
        // A file that grows while it is read ends here too.
        let mut rest = file.take(TOO_BIG - piece.len() as u64);
        while !piece.is_empty() {
            (self.gate)(&self.halt);
            if self.halt.is_cancelled() {
                return;
            }
            scan.feed(piece);
            piece.clear();
            if (&mut rest).take(PIECE as u64).read_to_end(piece).is_err() {
                add(&self.unread);
                return;
            }
        }
        add(&self.read);
        if let Some(found) = scan.finish() {
            self.keep(path, found);
        }
    }

    /// Searches the text of a PDF.
    fn document(&self, path: PathBuf, scan: &mut Scan) {
        let (text, ended) = pdf::text(&path, &self.halt);
        match ended {
            Ok(()) => add(&self.read),
            Err(Error::Cancelled) => return,
            // What came is searched all the same.
            Err(Error::TooMuch) => add(&self.too_big),
            Err(_) => {
                add(&self.unread);
                return;
            }
        }
        scan.reset();
        for piece in text.chunks(PIECE) {
            if self.halt.is_cancelled() {
                return;
            }
            scan.feed(piece);
        }
        if let Some(found) = scan.finish() {
            self.keep(path, found);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::AtomicU32;

    /// A folder of this test's own, removed on drop.
    struct Tree(PathBuf);

    impl Tree {
        fn new() -> Tree {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("spine-inside-{}-{next}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Tree(fs::canonicalize(dir).unwrap())
        }

        fn file(&self, path: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// All that a search hands over, in one, the hits by path.
    fn all_with(folder: &Path, text: &str, mounts: &[PathBuf], pdf_tool: bool) -> Batch {
        let mut all = Batch::default();
        let cancel = Cancel::default();
        search_with(
            folder,
            text,
            mounts,
            pdf_tool,
            &cancel,
            &|_| {},
            &mut |batch| {
                let mut hits = std::mem::take(&mut all.hits);
                all = batch;
                hits.append(&mut all.hits);
                all.hits = hits;
            },
        )
        .unwrap();
        all.hits.sort_by(|a, b| a.path.cmp(&b.path));
        all
    }

    fn all(tree: &Tree, text: &str) -> Batch {
        all_with(&tree.0, text, &[], pdf::has_text_tool())
    }

    fn names(tree: &Tree, batch: &Batch) -> Vec<String> {
        batch
            .hits
            .iter()
            .map(|hit| {
                let path = hit.path.strip_prefix(&tree.0).unwrap();
                path.to_string_lossy().into_owned()
            })
            .collect()
    }

    fn marked(hit: &Hit) -> Vec<&str> {
        hit.marks
            .iter()
            .map(|mark| &hit.line[mark.clone()])
            .collect()
    }

    #[test]
    fn inside_needs_all_words_in_any_order_and_case() {
        let tree = Tree::new();
        tree.file("both.txt", "Beta first\nthen ALPHA\n");
        tree.file("one.txt", "alpha only\n");
        tree.file("deep/er/both.md", "alphabeta\n");
        let found = all(&tree, "  alpha   BETA ");
        assert_eq!(names(&tree, &found), ["both.txt", "deep/er/both.md"]);
        assert_eq!(found.read, 3);
        assert!(all(&tree, "   ").hits.is_empty());
    }

    #[test]
    fn inside_counts_every_place_once() {
        let tree = Tree::new();
        tree.file("a.txt", "ab ab\nAb aaaa b\n");
        let count = |words| all(&tree, words).hits[0].count;
        assert_eq!(count("ab"), 3);
        // Not the ones that lie over each other.
        assert_eq!(count("aa"), 2);
        // `a` and `ab` at one spot are one place.
        assert_eq!(count("a ab"), 7);
    }

    #[test]
    fn inside_gives_the_first_line_cut_around_the_word() {
        let tree = Tree::new();
        let long = format!("{}needle and Thread{}", "x".repeat(1000), "y".repeat(1000));
        tree.file("long.txt", format!("nothing\r\n{long}\r\nneedle\n"));
        tree.file("short.txt", "one\n  a needle, a thread\r\ntwo\n");
        let found = all(&tree, "thread needle");
        let [long, short] = &found.hits[..] else {
            panic!("{found:?}");
        };
        assert_eq!(short.line, "  a needle, a thread");
        assert_eq!(marked(short), ["needle", "thread"]);
        assert_eq!(long.line.chars().count(), CUT);
        assert!(long.line.starts_with(&"x".repeat(CUT / 3)));
        assert_eq!(marked(long), ["needle", "Thread"]);
    }

    #[test]
    fn inside_finds_a_word_across_two_pieces() {
        let tree = Tree::new();
        // Around the ends of the sniffed start and of the pieces after it, and
        // of what a search holds back.
        let ends = [
            preview::SNIFF,
            preview::SNIFF + PIECE,
            preview::SNIFF + 2 * PIECE,
        ];
        let mut text = vec![b'.'; ends[2] + PIECE];
        for end in ends {
            text[end - 3..end + 3].copy_from_slice(b"needle");
            text[end - AROUND - 30..end - AROUND - 24].copy_from_slice(b"needle");
        }
        tree.file("big.txt", &text);
        let found = all(&tree, "needle");
        assert_eq!(found.hits[0].count, 6);
        assert_eq!(marked(&found.hits[0]), ["needle"]);
    }

    #[test]
    fn inside_folds_umlauts_and_marks_whole_characters() {
        let tree = Tree::new();
        tree.file("a.txt", "İ ẞ Über die GRÖẞE\n");
        // Every piece ends inside some character.
        tree.file("b.txt", format!("x{}Ärger", "é".repeat(PIECE)));
        let found = all(&tree, "über größe");
        assert_eq!(names(&tree, &found), ["a.txt"]);
        assert_eq!(marked(&found.hits[0]), ["Über", "GRÖẞE"]);
        let found = all(&tree, "ärger");
        assert_eq!(marked(&found.hits[0]), ["Ärger"]);
        assert_eq!(found.hits[0].line.chars().count(), CUT);
    }

    #[test]
    fn inside_leaves_binary_files_alone() {
        let tree = Tree::new();
        tree.file("a.bin", b"needle\0\x01");
        tree.file("b.bin", b"needle \xff\xfe");
        let utf16: Vec<u8> = "\u{feff}needle"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        tree.file("c.txt", utf16);
        let found = all(&tree, "needle");
        assert!(found.hits.is_empty());
        assert_eq!((found.read, found.unread, found.too_big), (0, 0, 0));
    }

    #[test]
    fn inside_counts_a_file_over_20_mb() {
        let tree = Tree::new();
        let big = vec![b'a'; TOO_BIG as usize + 1];
        tree.file("big.txt", &big);
        tree.file("big.pdf", &big);
        let mut binary = big;
        binary[0] = 0;
        tree.file("big.bin", &binary);
        let mut just = vec![b'.'; TOO_BIG as usize - 1];
        just.push(b'a');
        tree.file("just.txt", just);
        let found = all(&tree, "a");
        assert_eq!(found.too_big, 2);
        assert_eq!(names(&tree, &found), ["just.txt"]);
    }

    #[test]
    fn inside_leaves_out_what_the_index_does() {
        let tree = Tree::new();
        for path in [
            ".hidden/a.txt",
            "node_modules/a.txt",
            "__pycache__/a.txt",
            "env/lib/a.txt",
            "target/debug/a.txt",
            "Trash/files/a.txt",
            "mounted/a.txt",
            "kept/a.txt",
        ] {
            tree.file(path, "needle");
        }
        tree.file("env/pyvenv.cfg", "");
        tree.file("target/CACHEDIR.TAG", "");
        tree.file("Trash/info/a.trashinfo", "");
        let mounts = [tree.0.join("mounted")];
        let found = all_with(&tree.0, "needle", &mounts, false);
        assert_eq!(names(&tree, &found), ["kept/a.txt"]);
        // The folder asked for is searched whatever it is.
        let found = all_with(&tree.0.join(".hidden"), "needle", &[], false);
        assert_eq!(found.hits.len(), 1);
    }

    #[test]
    fn inside_follows_no_link() {
        let tree = Tree::new();
        tree.file("a/a.txt", "needle");
        symlink(&tree.0, tree.0.join("a/loop")).unwrap();
        symlink(tree.0.join("a/a.txt"), tree.0.join("link.txt")).unwrap();
        let found = all(&tree, "needle");
        assert_eq!(names(&tree, &found), ["a/a.txt"]);
    }

    #[test]
    fn inside_counts_what_cannot_be_read() {
        let tree = Tree::new();
        let file = tree.file("closed.txt", "needle");
        let folder = tree.file("closed/a.txt", "needle");
        let folder = folder.parent().unwrap();
        let set = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        set(&file, 0);
        set(folder, 0);
        // Root reads them all the same.
        let root = fs::read(&file).is_ok();
        let found = (!root).then(|| all(&tree, "needle"));
        set(folder, 0o700);
        let Some(found) = found else {
            eprintln!("skipped: permissions do not stop this user");
            return;
        };
        assert!(found.hits.is_empty());
        assert_eq!(found.unread, 2);
    }

    /// Held at a gate, not timed: the first piece cancels, and no thread goes
    /// on before the stop has reached it. Each may then finish the piece it
    /// has, and reads no other. Between looks for a cancel lies only `LOOK`.
    #[test]
    fn inside_stops_within_100_ms_when_cancelled() {
        assert!(LOOK < Duration::from_millis(100));
        let tree = Tree::new();
        for number in 0..16 {
            tree.file(&format!("{number}.txt"), "a ".repeat(PIECE));
        }
        let ticket = Ticket::default();
        let cancel = ticket.watch();
        let pieces = AtomicU32::new(0);
        let gate = |halt: &Cancel| {
            pieces.fetch_add(1, Ordering::SeqCst);
            ticket.cancel();
            let started = Instant::now();
            while !halt.is_cancelled() {
                assert!(started.elapsed() < Duration::from_secs(30), "not stopped");
                thread::yield_now();
            }
        };
        let mut handed = 0;
        search_with(&tree.0, "a", &[], false, &cancel, &gate, &mut |_| {
            handed += 1
        })
        .unwrap();
        let pieces = pieces.into_inner();
        assert!((1..=4).contains(&pieces), "{pieces} pieces");
        assert_eq!(handed, 0);
    }

    #[test]
    fn inside_keeps_2000_of_2001_hits_and_says_so() {
        let tree = Tree::new();
        for number in 0..MOST {
            tree.file(&format!("{number}.txt"), "needle");
        }
        let found = all(&tree, "needle");
        assert_eq!((found.hits.len(), found.full), (MOST, false));
        tree.file("one more.txt", "needle");
        let found = all(&tree, "needle");
        assert_eq!((found.hits.len(), found.full), (MOST, true));
    }

    /// One page that says `words`.
    fn saying(words: &str) -> Vec<u8> {
        let content = format!("BT /F1 12 Tf 20 100 Td ({words}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 200] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
                .to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut at = Vec::new();
        for (ix, object) in objects.iter().enumerate() {
            at.push(pdf.len());
            pdf += &format!("{} 0 obj\n{object}\nendobj\n", ix + 1);
        }
        let xref = pdf.len();
        pdf += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for offset in at {
            pdf += &format!("{offset:010} 00000 n \n");
        }
        pdf += &format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        );
        pdf.into_bytes()
    }

    #[test]
    fn inside_reads_a_pdf() {
        if !pdf::has_text_tool() {
            eprintln!("skipped: no pdftotext or no bwrap");
            return;
        }
        let tree = Tree::new();
        tree.file("Letter.PDF", saying("A Needle in here"));
        tree.file("broken.pdf", "%PDF-1.4\nneedle");
        let found = all(&tree, "needle here");
        assert_eq!(names(&tree, &found), ["Letter.PDF"]);
        assert_eq!(found.hits[0].count, 2);
        assert_eq!(marked(&found.hits[0]), ["Needle", "here"]);
        assert_eq!((found.read, found.unread), (1, 1));
    }

    /// Lines of 99 dots, 10 MB of them, with `needle` at the start of the
    /// first, the middle one and the last.
    fn ten_mb() -> (Vec<u8>, usize) {
        let lines = (10 << 20) / 100;
        let mut text = format!("{}\n", ".".repeat(99)).repeat(lines).into_bytes();
        for line in [0, lines / 2, lines - 1] {
            text[line * 100..line * 100 + 6].copy_from_slice(b"needle");
        }
        (text, lines)
    }

    #[test]
    fn inside_match_steps_round() {
        assert_eq!(step(0, 1, 5), 1);
        assert_eq!(step(4, 1, 5), 0);
        assert_eq!(step(0, -1, 5), 4);
        assert_eq!(step(0, 1, 1), 0);
        assert_eq!(step(3, 1, 0), 0);
    }

    #[test]
    fn inside_match_steps_from_page_to_page() {
        let text = b"Ab ab\x0c\x0cnone here ab\x0cab\x0c".to_vec();
        let found = matches_of(text, "ab", true).unwrap();
        assert_eq!(found.count(), 4);
        let pages: Vec<u32> = (0..4).map(|at| found.page(at)).collect();
        assert_eq!(pages, [1, 1, 3, 4]);
        assert_eq!(found.page(step(3, 1, found.count())), 1);
        assert_eq!(found.page(step(0, -1, found.count())), 4);
        let ordinals: Vec<usize> = (0..4).map(|at| found.ordinal(at)).collect();
        assert_eq!(ordinals, [0, 1, 0, 0]);
        assert_eq!(found.key(0), b"ab");
    }

    #[test]
    fn inside_match_counts_as_the_search_does() {
        let text = "ab ab\nAb aaaa b\n";
        let tree = Tree::new();
        let path = tree.file("a.txt", text);
        for words in ["ab", "aa", "a ab"] {
            let found = matches_in(&path, words, &Cancel::default()).unwrap();
            assert_eq!(found.count(), all(&tree, words).hits[0].count, "{words}");
            assert!(!found.changed(&path));
        }
        let found = matches_in(&path, "ab", &Cancel::default()).unwrap();
        tree.file("a.txt", "gone");
        assert!(found.changed(&path));
        assert!(matches_in(&path, "ab", &Cancel::default()).is_none());
        assert!(matches_of(b"one".to_vec(), "one two", false).is_none());
    }

    #[test]
    fn inside_match_reads_the_piece_around_it() {
        let (text, lines) = ten_mb();
        let found = matches_of(text, "needle", false).unwrap();
        assert_eq!(found.count(), 3);
        let marked = |piece: &Piece| {
            let line = &piece.lines[piece.current];
            line.text[line.marks[line.current.unwrap()].clone()].to_string()
        };
        let first = found.piece(0, 120);
        assert_eq!((first.current, first.lines.len()), (0, LINES + 1));
        assert_eq!(marked(&first), "needle");
        let middle = found.piece(1, 120);
        assert_eq!((middle.current, middle.lines.len()), (LINES, 2 * LINES + 1));
        assert_eq!(marked(&middle), "needle");
        assert!(lines > 2 * LINES);
        let last = found.piece(2, 120);
        assert_eq!((last.current, last.lines.len()), (LINES, LINES + 1));
        assert_eq!(marked(&last), "needle");
    }

    #[test]
    fn inside_match_cuts_a_very_long_line() {
        let long = format!(
            "{}Needle{}needle\r\nshort\tneedle",
            "é".repeat(1 << 20),
            "y".repeat(1 << 20)
        );
        let found = matches_of(long.into_bytes(), "needle", false).unwrap();
        for at in 0..2 {
            let piece = found.piece(at, 60);
            let line = &piece.lines[0];
            assert!(line.text.starts_with('…'), "{at}");
            assert!(line.text.chars().count() <= LINE_CHARS + 1);
            let mark = line.marks[line.current.unwrap()].clone();
            assert!(line.text[..mark.start].chars().count() <= 21);
            assert_eq!(line.text[mark].to_lowercase(), "needle");
        }
        // A short line stays whole, its tab as four spaces.
        let piece = found.piece(2, 60);
        let line = &piece.lines[piece.current];
        assert_eq!(line.text, "short    needle");
        assert_eq!((line.marks.len(), line.marks[0].clone()), (1, 9..15));
        assert_eq!(line.current, Some(0));
    }

    /// With a lead of tabs or of CJK letters, far fewer characters than
    /// columns, the match must still start within the first third.
    fn cut_by_width(letter: &str, many: usize) {
        let line = format!("{}needle", letter.repeat(many));
        let found = matches_of(line.into_bytes(), "needle", false).unwrap();
        let piece = found.piece(0, 60);
        let line = &piece.lines[0];
        assert!(line.text.starts_with('…'), "{}", line.text);
        let mark = line.marks[line.current.unwrap()].clone();
        assert!(drawn(&line.text.as_bytes()[..mark.start]) <= 21);
        assert_eq!(&line.text[mark], "needle");
    }

    #[test]
    fn inside_match_cuts_by_the_drawn_width_of_tabs() {
        cut_by_width("\t", 30);
    }

    #[test]
    fn inside_match_cuts_by_the_drawn_width_of_cjk_letters() {
        cut_by_width("漢", 40);
    }

    #[test]
    fn inside_match_places_from_bbox_output() {
        let said = "<doc>\n  <page width=\"400.000000\" height=\"200.000000\">\n    \
            <word xMin=\"20.000000\" yMin=\"90.000000\" xMax=\"60.000000\" yMax=\"100.000000\">\
            Needle</word>\n    \
            <word xMin=\"70.000000\" yMin=\"90.000000\" xMax=\"90.000000\" yMax=\"100.000000\">\
            &lt;a&amp;b&gt;</word>\n    \
            <word xMin=\"100.000000\" yMin=\"90.000000\" xMax=\"200.000000\" yMax=\"100.000000\">\
            needleneedle</word>\n  </page>\n</doc>\n";
        let words = pdf::parse_words(said);
        assert_eq!(words.len(), 3);
        assert_eq!(words[1].text, "<a&b>");
        let found = frames(&words, "needle", (400.0, 200.0));
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].rect, [0.05, 0.45, 0.15, 0.5]);
        assert_eq!(current_frame(&found, b"needle", 0), Some(0));
        assert_eq!(current_frame(&found, b"needle", 2), Some(2));
        assert_eq!(current_frame(&found, b"needle", 3), None);
        assert_eq!(current_frame(&found, b"other", 0), None);
    }

    #[test]
    fn inside_match_places_on_a_turned_page() {
        // What `pdftotext -cropbox -bbox` prints for a page of 400 by 200
        // points with `/Rotate 90`: the page's size unturned, the word's box
        // turned.
        let said = "  <page width=\"400.000000\" height=\"200.000000\">\n    \
            <word xMin=\"100.000000\" yMin=\"20.000000\" xMax=\"110.000000\" yMax=\"60.000000\">\
            Needle</word>\n";
        // As `pdf::Info::size` says it of a turned page.
        let found = frames(&pdf::parse_words(said), "needle", (200.0, 400.0));
        assert_eq!(found[0].rect, [0.5, 0.05, 0.55, 0.15]);
    }

    #[test]
    fn inside_says_when_pdfs_are_left_out() {
        let tree = Tree::new();
        tree.file("a.pdf", saying("needle"));
        tree.file("a.txt", "needle");
        let found = all_with(&tree.0, "needle", &[], false);
        assert_eq!(names(&tree, &found), ["a.txt"]);
        assert!(found.pdfs_left_out);
    }

    #[test]
    #[ignore = "a measurement: cargo test --release inside_measure -- --ignored --nocapture"]
    fn inside_measure_20000_small_files() {
        let tree = Tree::new();
        let text = "a line of ordinary words to look through\n".repeat(50);
        for folder in 0..200 {
            for number in 0..100 {
                let last = if number == 0 { "needle\n" } else { "" };
                tree.file(&format!("{folder}/{number}.txt"), format!("{text}{last}"));
            }
        }
        let started = Instant::now();
        let found = all(&tree, "needle words");
        println!(
            "inside files={} hits={} seconds={:.2}",
            found.read,
            found.hits.len(),
            started.elapsed().as_secs_f64()
        );
        assert_eq!((found.read, found.hits.len()), (20_000, 200));
    }
}
