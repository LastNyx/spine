//! Finds names in an [`Index`].

use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use super::{Index, lower};

/// The most results that are ranked and returned.
pub const LIMIT: usize = 1000;

/// Entries scanned between two looks for a newer query.
const CHUNK: usize = 8192;

/// The shortest word, in letters, that may hold a typo.
const TYPO_MIN: usize = 4;

#[derive(Debug)]
pub struct Answer {
    /// The best matches, at most [`LIMIT`], best first.
    pub hits: Vec<u32>,
    /// The rank of each hit, lower is better, comparable between indexes.
    pub ranks: Vec<u64>,
    /// How many match in all.
    pub total: usize,
    /// The word as taken to be meant, when nothing matched it as typed.
    pub guess: Option<String>,
}

/// One query's place in line.
#[derive(Clone, Copy)]
pub struct Ticket(u64);

/// What a text asks for. Words are in lower case.
#[derive(Clone, Default)]
struct Query {
    /// Each must be in the name.
    words: Vec<Vec<u8>>,
    /// Each must be in the name of a folder above, `in:`.
    inside: Vec<Vec<u8>>,
    /// The name must end in one of these, `ext:`.
    endings: Vec<Vec<u8>>,
    /// `type:folder` or `type:file`.
    folder: Option<bool>,
}

impl Query {
    fn parse(text: &str) -> Query {
        let mut query = Query::default();
        for token in text.split_whitespace() {
            let token = lower(token.as_bytes());
            if let Some(list) = token.strip_prefix(b"ext:") {
                for ext in list.split(|&byte| byte == b',') {
                    let ext = ext.strip_prefix(b".").unwrap_or(ext);
                    if !ext.is_empty() {
                        query.endings.push([b".", ext].concat());
                    }
                }
            } else if let Some(word) = token.strip_prefix(b"in:") {
                // Every name holds the empty word, so it asks for nothing.
                if !word.is_empty() {
                    query.inside.push(word.to_vec());
                }
            } else if token == b"type:folder" {
                query.folder = Some(true);
            } else if token == b"type:file" {
                query.folder = Some(false);
            } else {
                query.words.push(token);
            }
        }
        // One bit each in the mask of `folders_inside`.
        query.inside.truncate(64);
        query
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.inside.is_empty()
            && self.endings.is_empty()
            && self.folder.is_none()
    }

    /// Whether everything this matches, `old` matched too.
    fn narrows(&self, old: &Query) -> bool {
        let held = |old: &[Vec<u8>], new: &[Vec<u8>]| {
            old.iter()
                .all(|old| new.iter().any(|new| find(new, old).is_some()))
        };
        held(&old.words, &self.words)
            && held(&old.inside, &self.inside)
            && (old.endings.is_empty()
                || (!self.endings.is_empty()
                    && self.endings.iter().all(|end| old.endings.contains(end))))
            && (old.folder.is_none() || old.folder == self.folder)
    }
}

/// Where `word`, which is not empty, first is in `name`.
pub(crate) fn find(name: &[u8], word: &[u8]) -> Option<usize> {
    let last = name.len().checked_sub(word.len())?;
    let mut from = 0;
    while let Some(skip) = name[from..=last].iter().position(|&byte| byte == word[0]) {
        let at = from + skip;
        if name[at..at + word.len()] == *word {
            return Some(at);
        }
        if at == last {
            break;
        }
        from = at + 1;
    }
    None
}

/// 0 the whole name, 1 its start, 2 the start of a word in it, 3 elsewhere.
fn place(name: &[u8], at: usize, len: usize) -> u64 {
    // A byte of a letter outside ASCII does not end a word.
    let ends_word = |byte: u8| byte.is_ascii() && !byte.is_ascii_alphanumeric();
    match at {
        0 if len == name.len() => 0,
        0 => 1,
        _ if ends_word(name[at - 1]) => 2,
        _ => 3,
    }
}

/// The best [`place`] of any of the words in a name that holds them all.
fn tier(name: &[u8], words: &[Vec<u8>]) -> u64 {
    if words.len() > 1 && name == words.join(&b' ') {
        return 0;
    }
    let mut best = 3;
    for word in words {
        let mut from = 0;
        while let Some(at) = find(&name[from..], word) {
            let here = place(name, from + at, word.len());
            best = best.min(here);
            from += at + 1;
            // A later one is not at the start, so no better than a word start.
            if best <= 2 {
                break;
            }
        }
    }
    best
}

/// How much of `name`, from its start, is `word` with one letter added,
/// missing, changed or swapped with the next. The number first is lower for
/// the likelier mistake.
fn typo_at<T: PartialEq>(name: &[T], word: &[T]) -> Option<(u8, usize)> {
    let same = name.iter().zip(word).take_while(|(a, b)| a == b).count();
    if same == word.len() {
        return None;
    }
    let (name, rest) = (&name[same..], &word[same..]);
    if rest.len() > 1
        && name.len() > 1
        && name[0] == rest[1]
        && name[1] == rest[0]
        && name[2..].starts_with(&rest[2..])
    {
        Some((0, word.len()))
    } else if !name.is_empty() && name[1..].starts_with(rest) {
        // The word lacks a letter of the name.
        Some((1, word.len() + 1))
    } else if !name.is_empty() && name[1..].starts_with(&rest[1..]) {
        Some((2, word.len()))
    } else if name.starts_with(&rest[1..]) {
        // The word has a letter the name lacks.
        Some((3, word.len() - 1))
    } else {
        None
    }
}

/// Where in the folded `name` the word is with one typo: the [`place`] and the
/// bytes matched.
fn typo(name: &[u8], word: &[u8]) -> Option<(u64, Range<usize>)> {
    // Of ASCII, the common case, the bytes are the letters.
    if name.is_ascii() && word.is_ascii() {
        let found = (0..name.len()).filter_map(|at| {
            let (kind, len) = typo_at(&name[at..], word)?;
            Some((place(name, at, len), kind, at, len))
        });
        return found.min().map(|(place, _, at, len)| (place, at..at + len));
    }
    let letters: Vec<(usize, char)> = chars_at(name);
    let word: Vec<char> = String::from_utf8_lossy(word).chars().collect();
    let only: Vec<char> = letters.iter().map(|&(_, letter)| letter).collect();
    let found = (0..only.len()).filter_map(|at| {
        let (kind, len) = typo_at(&only[at..], &word)?;
        let from = letters[at].0;
        let to = letters.get(at + len).map_or(name.len(), |&(byte, _)| byte);
        Some((place(name, from, to - from), kind, from, to))
    });
    found.min().map(|(place, _, from, to)| (place, from..to))
}

/// The letters of a name and the byte each starts at. Bytes that are not UTF-8
/// count as one replacement letter.
fn chars_at(name: &[u8]) -> Vec<(usize, char)> {
    let mut letters = Vec::new();
    let mut start = 0;
    for chunk in name.utf8_chunks() {
        letters.extend(chunk.valid().char_indices().map(|(at, c)| (start + at, c)));
        start += chunk.valid().len();
        if !chunk.invalid().is_empty() {
            letters.push((start, char::REPLACEMENT_CHARACTER));
            start += chunk.invalid().len();
        }
    }
    letters
}

/// Byte runs of which a name that matches holds at least one, so that the
/// others need no look. Empty if every name needs one.
fn needles(query: &Query, typo: bool) -> Vec<Vec<u8>> {
    let mut words: Vec<&Vec<u8>> = query.words.iter().collect();
    words.sort_by_key(|word| std::cmp::Reverse(word.len()));
    match (typo, words.as_slice()) {
        (_, []) => query.endings.clone(),
        (false, [longest, ..]) => vec![(*longest).clone()],
        // Only one word holds the typo, so of two words one is as typed.
        (true, [first, second, ..]) => vec![(*first).clone(), (*second).clone()],
        // One typo leaves a half of the word whole, unless it swaps the two
        // letters where the halves meet.
        (true, [word]) => {
            let Ok(word) = std::str::from_utf8(word) else {
                return Vec::new();
            };
            let mut letters: Vec<char> = word.chars().collect();
            if letters.len() < TYPO_MIN {
                return Vec::new();
            }
            let middle = letters.len() / 2;
            let text = |letters: &[char]| String::from_iter(letters).into_bytes();
            let halves = [text(&letters[..middle]), text(&letters[middle..])];
            letters.swap(middle - 1, middle);
            let mut needles = halves.to_vec();
            needles.push(text(&letters));
            needles
        }
    }
}

/// For each folder, which of the `inside` words are in its name or in the name
/// of a folder above it.
fn folders_inside(index: &Index, inside: &[Vec<u8>]) -> Vec<u64> {
    if inside.is_empty() {
        return Vec::new();
    }
    let mut masks = vec![0; index.len()];
    for id in 0..index.len() as u32 {
        if index.is_dir(id) {
            let mut mask = index.parent(id).map_or(0, |up| masks[up as usize]);
            for (bit, word) in inside.iter().enumerate() {
                mask |= u64::from(find(index.folded(id), word).is_some()) << bit;
            }
            masks[id as usize] = mask;
        }
    }
    masks
}

/// The matches of one chunk, or of all of them.
#[derive(Default)]
struct Found {
    matches: Vec<u32>,
    /// Sort keys of the best, the entry number in the low 32 bits.
    keys: Vec<u64>,
    /// The best key that needed a typo, with the letters it matched.
    guess: Option<(u64, String)>,
}

/// Keeps the [`LIMIT`] smallest, in no order.
fn keep_best(keys: &mut Vec<u64>) {
    if keys.len() > LIMIT {
        keys.select_nth_unstable(LIMIT);
        keys.truncate(LIMIT);
    }
}

struct Scan<'a> {
    index: &'a Index,
    query: &'a Query,
    inside: Vec<u64>,
    /// Allow one typo in one word.
    typo: bool,
}

impl Scan<'_> {
    fn test(&self, id: u32, found: &mut Found) {
        let (index, query) = (self.index, self.query);
        if index.is_dead(id) || query.folder.is_some_and(|dir| dir != index.is_dir(id)) {
            return;
        }
        let name = index.folded(id);
        let mut missed = query.words.iter().filter(|word| find(name, word).is_none());
        let missed = match (missed.next(), missed.next()) {
            (None, _) if !self.typo => None,
            (Some(word), None)
                if self.typo && String::from_utf8_lossy(word).chars().count() >= TYPO_MIN =>
            {
                Some(word)
            }
            _ => return,
        };
        let ends_so = |end: &Vec<u8>| name.len() > end.len() && name.ends_with(end);
        if !query.endings.is_empty() && !query.endings.iter().any(ends_so) {
            return;
        }
        if !query.inside.is_empty() {
            let all = u64::MAX >> (64 - query.inside.len());
            if index
                .parent(id)
                .is_none_or(|up| self.inside[up as usize] != all)
            {
                return;
            }
        }
        let (tier, matched) = match missed {
            None => (tier(name, &query.words), None),
            Some(word) => match typo(name, word) {
                Some((tier, matched)) => (tier, Some(matched)),
                None => return,
            },
        };
        let entry = index.entries[id as usize];
        // Better place, then shorter name, then fewer folders above.
        let key =
            tier << 56 | u64::from(entry.len) << 40 | u64::from(entry.depth) << 32 | u64::from(id);
        found.matches.push(id);
        found.keys.push(key);
        if let Some(matched) = matched
            && found.guess.as_ref().is_none_or(|(best, _)| key < *best)
        {
            let guess = String::from_utf8_lossy(&name[matched]).into_owned();
            found.guess = Some((key, guess));
        }
    }

    /// Scans the entries of `among`, or all, in parallel; `None` once
    /// `cancelled`.
    fn run(&self, among: Option<&[u32]>, cancelled: impl Fn() -> bool + Sync) -> Option<Found> {
        let needles = needles(self.query, self.typo);
        // Over much of the index, searching the name bytes is quicker than
        // going through the last matches.
        let among = among.filter(|among| needles.is_empty() || among.len() < self.index.len() / 16);
        let count = among.map_or(self.index.len(), <[u32]>::len);
        let chunks: Vec<Found> = (0..count.div_ceil(CHUNK))
            .into_par_iter()
            .map(|chunk| {
                if cancelled() {
                    return None;
                }
                let mut found = Found::default();
                let range = chunk * CHUNK..count.min((chunk + 1) * CHUNK);
                match among {
                    Some(among) => among[range]
                        .iter()
                        .for_each(|&id| self.test(id, &mut found)),
                    None if needles.is_empty() => {
                        range.for_each(|id| self.test(id as u32, &mut found));
                    }
                    None => {
                        let mut ids = Vec::new();
                        for needle in &needles {
                            self.index.holding(range.clone(), needle, &mut ids);
                        }
                        if needles.len() > 1 {
                            ids.sort_unstable();
                            ids.dedup();
                        }
                        ids.iter().for_each(|&id| self.test(id, &mut found));
                    }
                }
                keep_best(&mut found.keys);
                Some(found)
            })
            .collect::<Option<_>>()?;
        let mut all = Found::default();
        for mut chunk in chunks {
            all.matches.append(&mut chunk.matches);
            all.keys.append(&mut chunk.keys);
            all.guess = match (all.guess, chunk.guess) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        keep_best(&mut all.keys);
        all.keys.sort_unstable();
        Some(all)
    }
}

/// A query asked of one name at a time, for a walk of the disk. No typos.
pub struct Filter(Query);

impl Filter {
    pub fn new(text: &str) -> Filter {
        Filter(Query::parse(text))
    }

    /// `above` is the path of the folders between the root and the name.
    pub fn matches(&self, name: &OsStr, is_dir: bool, above: &Path) -> bool {
        let query = &self.0;
        if query.is_empty() || query.folder.is_some_and(|dir| dir != is_dir) {
            return false;
        }
        let name = lower(name.as_bytes());
        let ends_so = |end: &Vec<u8>| name.len() > end.len() && name.ends_with(end);
        query.words.iter().all(|word| find(&name, word).is_some())
            && (query.endings.is_empty() || query.endings.iter().any(ends_so))
            && query.inside.iter().all(|word| {
                above
                    .iter()
                    .any(|folder| find(&lower(folder.as_bytes()), word).is_some())
            })
    }
}

/// The last query answered and all it matched as typed.
#[derive(Clone)]
struct Last {
    /// The index it was asked of.
    index: (u64, usize),
    query: Query,
    matches: Arc<Vec<u32>>,
}

/// Runs the queries of one search box, one after the other.
#[derive(Default)]
pub struct Searcher {
    latest: AtomicU64,
    last: Mutex<Option<Last>>,
}

impl Searcher {
    /// Cancels the running query and gives the next one its ticket.
    pub fn start(&self) -> Ticket {
        Ticket(self.latest.fetch_add(1, Ordering::Relaxed) + 1)
    }

    /// The answer to `text`, or `None` once a newer query has started.
    pub fn run(&self, index: &Index, text: &str, ticket: Ticket) -> Option<Answer> {
        let cancelled = || self.latest.load(Ordering::Relaxed) != ticket.0;
        if cancelled() {
            return None;
        }
        let query = Query::parse(text);
        if query.is_empty() {
            return Some(Answer {
                hits: Vec::new(),
                ranks: Vec::new(),
                total: 0,
                guess: None,
            });
        }
        let stamp = (index.id, index.len());
        let among = self
            .last
            .lock()
            .expect("no query panicked")
            .as_ref()
            .filter(|last| last.index == stamp && query.narrows(&last.query))
            .map(|last| last.matches.clone());
        let mut scan = Scan {
            index,
            query: &query,
            inside: folders_inside(index, &query.inside),
            typo: false,
        };
        let mut found = scan.run(among.as_deref().map(Vec::as_slice), cancelled)?;
        let matches = Arc::new(std::mem::take(&mut found.matches));
        let mut total = matches.len();
        if total == 0 && !query.words.is_empty() {
            scan.typo = true;
            found = scan.run(None, cancelled)?;
            total = found.matches.len();
        }
        *self.last.lock().expect("no query panicked") = Some(Last {
            index: stamp,
            query: query.clone(),
            matches,
        });
        Some(Answer {
            hits: found.keys.iter().map(|&key| key as u32).collect(),
            ranks: found.keys.iter().map(|&key| key >> 32).collect(),
            total,
            guess: found.guess.map(|(_, guess)| guess),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index of paths; a trailing `/` makes a folder.
    fn index(paths: &[&[u8]]) -> Index {
        let mut index = Index::new("/r".into());
        let mut folders = std::collections::HashMap::new();
        for path in paths {
            let is_dir = path.ends_with(b"/");
            let path = &path[..path.len() - usize::from(is_dir)];
            let split = path.iter().rposition(|&byte| byte == b'/');
            let parent = split.map(|at| folders[&path[..at]]);
            let id = index.push(parent, &path[split.map_or(0, |at| at + 1)..], is_dir);
            folders.insert(path.to_vec(), id);
        }
        index
    }

    fn ask(searcher: &Searcher, index: &Index, text: &str) -> (Vec<String>, usize, Option<String>) {
        let answer = searcher.run(index, text, searcher.start()).unwrap();
        let paths = answer.hits.iter().map(|&id| {
            let path = index.path(id);
            path.strip_prefix("/r").unwrap().to_string_lossy().into()
        });
        (paths.collect(), answer.total, answer.guess)
    }

    fn found(index: &Index, text: &str) -> Vec<String> {
        ask(&Searcher::default(), index, text).0
    }

    fn sorted(mut paths: Vec<String>) -> Vec<String> {
        paths.sort();
        paths
    }

    #[test]
    fn every_word_must_be_in_the_name_in_any_order() {
        let index = index(&[b"Tax Report 2025.pdf", b"report.txt", b"tax/", b"tax/notes"]);
        for text in ["tax report", "REPORT  Tax"] {
            assert_eq!(found(&index, text), ["Tax Report 2025.pdf"], "{text}");
        }
        assert!(found(&index, "tax notes").is_empty());
        assert!(found(&index, "  ").is_empty());
    }

    #[test]
    fn filters() {
        let index = index(&[
            b"Projects/",
            b"Projects/spine/",
            b"Projects/spine/shot.JPG",
            b"Projects/spine/shot.png",
            b"Projects/spine/shot.pdf",
            b"shot.jpg",
            b"shot/",
            b"jpg",
        ]);
        let found = |text| sorted(found(&index, text));
        assert_eq!(
            found("ext:jpg,png in:projects"),
            ["Projects/spine/shot.JPG", "Projects/spine/shot.png"]
        );
        assert_eq!(found("ext:jpg in:spi in:proj").len(), 1);
        assert_eq!(found("shot type:folder"), ["shot"]);
        assert_eq!(found("shot type:file").len(), 4);
        assert_eq!(found("ext:pdf"), ["Projects/spine/shot.pdf"]);
        // Only the folders above count, not the name itself.
        assert!(found("in:shot").is_empty());
        assert_eq!(found("spine in:projects"), ["Projects/spine"]);
    }

    #[test]
    fn ranking() {
        let index = index(&[
            b"prelog",
            b"a-log",
            b"logbooks",
            b"d/",
            b"d/log.txt",
            b"log.txt",
            b"deep/",
            b"deep/log",
            b"log",
            b"log.text.old",
        ]);
        assert_eq!(
            found(&index, "log"),
            [
                "log",
                "deep/log",
                "log.txt",
                "d/log.txt",
                "logbooks",
                "log.text.old",
                "a-log",
                "prelog"
            ]
        );
    }

    #[test]
    fn only_the_first_thousand_are_returned() {
        let mut index = Index::new("/r".into());
        for i in 0..20_000 {
            index.push(None, format!("file {i}").as_bytes(), false);
        }
        let exact = index.push(None, b"file", false);
        let searcher = Searcher::default();
        let answer = searcher.run(&index, "file", searcher.start()).unwrap();
        assert_eq!((answer.hits.len(), answer.total), (LIMIT, 20_001));
        assert_eq!(answer.hits[..2], [exact, 0]);
    }

    #[test]
    fn one_typo_when_nothing_matches() {
        let index = index(&[b"Invoice May.pdf", b"voice.ogg"]);
        // Added, missing, changed, swapped.
        for text in ["invoicce", "invoce", "invoise", "invocie", "may invocie"] {
            let (paths, total, guess) = ask(&Searcher::default(), &index, text);
            assert_eq!(paths, ["Invoice May.pdf"], "{text}");
            assert_eq!((total, guess.as_deref()), (1, Some("invoice")), "{text}");
        }
        // As typed, too short, two typos.
        assert_eq!(ask(&Searcher::default(), &index, "voice").2, None);
        assert!(found(&index, "mzy").is_empty());
        assert!(found(&index, "invocei").is_empty());
    }

    #[test]
    fn the_typo_shortcuts_lose_nothing() {
        // Every single edit of a word, in an index of more than one chunk.
        let mut index = Index::new("/r".into());
        for i in 0..2 * CHUNK {
            index.push(None, format!("Other {i}").as_bytes(), false);
        }
        let ascii = index.push(None, b"a Holiday", false);
        let accented = index.push(None, "Gr\u{fc}\u{df}e".as_bytes(), false);
        for (word, id) in [("holiday", ascii), ("gr\u{fc}\u{df}e", accented)] {
            let letters: Vec<char> = word.chars().collect();
            for at in 0..letters.len() {
                let mut edits = vec![letters.clone(); 4];
                edits[0].remove(at);
                edits[1].insert(at, 'q');
                edits[2][at] = 'q';
                edits[3].swap(at, (at + 1).min(letters.len() - 1));
                for edit in edits {
                    let text = String::from_iter(edit);
                    let searcher = Searcher::default();
                    let answer = searcher.run(&index, &text, searcher.start()).unwrap();
                    assert_eq!(answer.hits, [id], "{text}");
                }
            }
        }
    }

    #[test]
    fn names_that_are_not_utf8_and_letters_outside_ascii() {
        let index = index(&[b"Caf\xe9 MENU", "ÉTÉ.txt".as_bytes()]);
        assert_eq!(found(&index, "menu").len(), 1);
        assert_eq!(found(&index, "été"), ["ÉTÉ.txt"]);
    }

    #[test]
    fn a_longer_query_answers_as_a_fresh_one_does() {
        let index = index(&[
            b"projects/",
            b"projects/report.jpg",
            b"projects/report.png",
            b"reports/",
            b"reports/rep.jp",
            b"type:folder",
        ]);
        for typed in [
            "r re rep repo report report e report ext:jp report ext:jpg report ext:jpg,png",
            "rep in:pro",
        ]
        .into_iter()
        .chain([
            "ext:jpg,png",
            "type:fo",
            "type:folder",
            "in:r in:re",
            "reprot",
        ]) {
            let searcher = Searcher::default();
            for (end, last) in typed.char_indices() {
                let text = &typed[..end + last.len_utf8()];
                let fresh = ask(&Searcher::default(), &index, text);
                assert_eq!(ask(&searcher, &index, text), fresh, "{text}");
            }
        }
    }

    #[test]
    fn an_answer_is_not_kept_for_another_index() {
        let searcher = Searcher::default();
        let mut one = index(&[b"abc"]);
        assert_eq!(ask(&searcher, &one, "ab").1, 1);
        one.push(None, b"abd", false);
        assert_eq!(ask(&searcher, &one, "ab").1, 2);
        assert_eq!(
            ask(&searcher, &index(&[b"x", b"y", b"abe"]), "ab").0,
            ["abe"]
        );
    }

    #[test]
    fn a_new_query_cancels_the_one_before() {
        let index = index(&[b"abc"]);
        let searcher = Searcher::default();
        let old = searcher.start();
        let new = searcher.start();
        assert!(searcher.run(&index, "abc", old).is_none());
        assert!(searcher.run(&index, "abc", new).is_some());
    }
}
