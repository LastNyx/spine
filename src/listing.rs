//! The rows of one folder: reading, ordering, naming and selection. No GPUI types.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::iter;
use std::ops::{Deref, Range};
use std::sync::Arc;

/// Characters at the end of a name that are never cut.
const TAIL: usize = 13;

/// How far the second pass has got with a row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stat {
    Pending,
    Done,
    /// A broken link or a vanished file: it stays listed with no size.
    Failed,
}

/// What the second pass finds out about one entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Meta {
    pub size: u64,
    /// Seconds since 1970.
    pub modified: Option<i64>,
    /// Links are followed, so a link to a folder lists as one.
    pub is_dir: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// Stays with the row however it moves; unique within one read.
    pub id: u32,
    /// The name as text to show.
    pub name: String,
    /// The name on disk, kept only when `name` could not hold it.
    pub raw: Option<OsString>,
    pub size: u64,
    pub modified: Option<i64>,
    pub stat: Stat,
    pub is_dir: bool,
}

impl Row {
    pub fn new(id: u32, name: OsString, is_dir: bool) -> Self {
        let (name, raw) = match name.into_string() {
            Ok(name) => (name, None),
            Err(raw) => (raw.to_string_lossy().into_owned(), Some(raw)),
        };
        Row {
            id,
            name,
            raw,
            size: 0,
            modified: None,
            stat: Stat::Pending,
            is_dir,
        }
    }

    /// The name to open the entry with.
    pub fn file_name(&self) -> &OsStr {
        self.raw.as_deref().unwrap_or(self.name.as_ref())
    }

    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.')
    }

    pub fn set_meta(&mut self, meta: Option<Meta>) {
        match meta {
            Some(meta) => {
                self.size = meta.size;
                self.modified = meta.modified;
                self.is_dir = meta.is_dir;
                self.stat = Stat::Done;
            }
            None => self.stat = Stat::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Key {
    #[default]
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Order {
    pub key: Key,
    pub reverse: bool,
}

impl Order {
    /// The order after a click on the header of `key`: the same column turns
    /// round; a new one starts A to Z, largest first or newest first.
    pub fn click(self, key: Key) -> Order {
        let reverse = if self.key == key {
            !self.reverse
        } else {
            key != Key::Name
        };
        Order { key, reverse }
    }

    /// Folders stay first in both directions. Sorted by size or date, they are
    /// in name order.
    pub fn compare(self, a: &Row, b: &Row) -> Ordering {
        let names = || natural(&a.name, &b.name).then_with(|| a.file_name().cmp(b.file_name()));
        let directed = |order: Ordering| {
            if self.reverse { order.reverse() } else { order }
        };
        // A file not looked at yet has no size.
        let size = |row: &Row| (row.stat == Stat::Done).then_some(row.size);
        b.is_dir.cmp(&a.is_dir).then_with(|| match self.key {
            Key::Name => directed(names()),
            Key::Size | Key::Modified if a.is_dir => names(),
            Key::Size => directed(size(a).cmp(&size(b)).then_with(names)),
            Key::Modified => directed(a.modified.cmp(&b.modified).then_with(names)),
        })
    }
}

/// Puts `new` into the already sorted `rows`, sorting only `new`.
fn merge(rows: &mut Vec<Row>, mut new: Vec<Row>, order: Order) {
    if new.is_empty() {
        return;
    }
    new.sort_by(|a, b| order.compare(a, b));
    let old = std::mem::take(rows);
    rows.reserve(old.len() + new.len());
    let mut new = new.into_iter().peekable();
    for row in old {
        while let Some(first) = new.next_if(|first| order.compare(first, &row).is_lt()) {
            rows.push(first);
        }
        rows.push(row);
    }
    rows.extend(new);
}

/// The rows of one folder as far as they are read: those on show, in order,
/// and the hidden ones put aside.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub shown: Arc<Vec<Row>>,
    hidden: Vec<Row>,
    order: Order,
    show_hidden: bool,
    /// Every name has arrived.
    pub listed: bool,
    /// Every size and date has arrived too.
    pub done: bool,
}

impl Deref for Listing {
    type Target = [Row];

    fn deref(&self) -> &[Row] {
        &self.shown
    }
}

impl Listing {
    pub fn new(order: Order, show_hidden: bool) -> Self {
        Listing {
            order,
            show_hidden,
            ..Listing::default()
        }
    }

    /// A whole listing with the rows exactly as given.
    #[cfg(test)]
    pub fn as_given(rows: Vec<Row>) -> Self {
        Listing {
            shown: Arc::new(rows),
            listed: true,
            done: true,
            ..Listing::default()
        }
    }

    pub fn order(&self) -> Order {
        self.order
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    /// Takes a batch of new rows.
    pub fn add(&mut self, batch: Vec<Row>) {
        if batch.is_empty() {
            return;
        }
        let (hidden, shown): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .partition(|row| !self.show_hidden && row.is_hidden());
        merge(&mut self.hidden, hidden, self.order);
        merge(Arc::make_mut(&mut self.shown), shown, self.order);
    }

    /// Takes sizes and dates, moving the rows whose place they change.
    pub fn apply(&mut self, stats: Vec<(u32, Option<Meta>)>) {
        if stats.is_empty() {
            return;
        }
        let stats: HashMap<_, _> = stats.into_iter().collect();
        let order = self.order;
        for rows in [Arc::make_mut(&mut self.shown), &mut self.hidden] {
            let mut moved = false;
            for row in rows.iter_mut() {
                if let Some(meta) = stats.get(&row.id) {
                    let was_dir = row.is_dir;
                    row.set_meta(*meta);
                    moved |= order.key != Key::Name || was_dir != row.is_dir;
                }
            }
            if moved {
                let (changed, rest) = std::mem::take(rows)
                    .into_iter()
                    .partition(|row| stats.contains_key(&row.id));
                *rows = rest;
                merge(rows, changed, order);
            }
        }
    }

    /// An id above every one in use.
    pub fn next_id(&self) -> u32 {
        let ids = self.shown.iter().chain(&self.hidden).map(|row| row.id);
        ids.max().map_or(0, |id| id + 1)
    }

    /// Drops the names in `gone` and puts in the rows of `put`, each in place
    /// of the row of its name, whose id it takes over.
    pub fn change(&mut self, gone: &HashSet<OsString>, put: Vec<Row>) {
        let mut next = self.next_id();
        let mut put: HashMap<OsString, (Option<u32>, Row)> = put
            .into_iter()
            .map(|row| (row.file_name().to_os_string(), (None, row)))
            .collect();
        for rows in [Arc::make_mut(&mut self.shown), &mut self.hidden] {
            rows.retain(|row| match put.get_mut(row.file_name()) {
                Some((id, _)) => {
                    *id = Some(row.id);
                    false
                }
                None => !gone.contains(row.file_name()),
            });
        }
        let put = put.into_values().map(|(id, mut row)| {
            row.id = id.unwrap_or_else(|| {
                next += 1;
                next - 1
            });
            row
        });
        self.add(put.collect());
    }

    /// Re-sorts and shows or hides dot files, without reading again.
    pub fn set_view(&mut self, order: Order, show_hidden: bool) {
        if (order, show_hidden) == (self.order, self.show_hidden) {
            return;
        }
        let shown = Arc::make_mut(&mut self.shown);
        if order != self.order {
            shown.sort_by(|a, b| order.compare(a, b));
            self.hidden.sort_by(|a, b| order.compare(a, b));
            self.order = order;
        }
        if show_hidden != self.show_hidden {
            self.show_hidden = show_hidden;
            if show_hidden {
                merge(shown, std::mem::take(&mut self.hidden), order);
            } else {
                (self.hidden, *shown) = std::mem::take(shown).into_iter().partition(Row::is_hidden);
            }
        }
    }
}

/// Case-insensitive order in which runs of digits compare as numbers.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut left, mut right) = (a, b);
    loop {
        let (Some(x), Some(y)) = (left.chars().next(), right.chars().next()) else {
            return left.len().cmp(&right.len()).then_with(|| a.cmp(b));
        };
        let order = if x.is_ascii_digit() && y.is_ascii_digit() {
            let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let (m, n) = (digits(left), digits(right));
            let (p, q) = (
                left[..m].trim_start_matches('0'),
                right[..n].trim_start_matches('0'),
            );
            (left, right) = (&left[m..], &right[n..]);
            p.len().cmp(&q.len()).then_with(|| p.cmp(q))
        } else {
            (left, right) = (&left[x.len_utf8()..], &right[y.len_utf8()..]);
            x.to_lowercase().cmp(y.to_lowercase())
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

/// Made-up rows for measuring the list: a tenth are folders, some names are long.
pub fn generate(count: usize) -> Vec<Row> {
    let folders = count / 10;
    (0..count)
        .map(|i| {
            let is_dir = i < folders;
            let name = if is_dir {
                format!("folder {}", i + 1)
            } else if i % 7 == 0 {
                format!(
                    "A very long file name that keeps the version at the end - final version {i}.txt"
                )
            } else {
                format!("IMG_{i:06}.jpg")
            };
            let mut row = Row::new(i as u32, name.into(), is_dir);
            row.set_meta(Some(Meta {
                size: if is_dir {
                    0
                } else {
                    (i as u64 * 7_919) % 5_000_000
                },
                modified: Some(1_700_000_000 + i as i64),
                is_dir,
            }));
            row
        })
        .collect()
}

/// A day and a time of day on the local clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

impl Date {
    /// Days since 1 March of year 0, for telling yesterday.
    fn number(self) -> i64 {
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let month = i64::from((self.month + 9) % 12);
        year * 365 + year.div_euclid(4) - year.div_euclid(100)
            + year.div_euclid(400)
            + (153 * month + 2) / 5
            + i64::from(self.day)
    }

    /// `seconds` since 1970 on the local clock.
    pub fn local(seconds: i64) -> Option<Date> {
        Date::local_to_the_second(seconds).map(|(date, _)| date)
    }

    /// `local`, and the second of the minute.
    pub fn local_to_the_second(seconds: i64) -> Option<(Date, u32)> {
        /// `struct tm` of glibc and musl.
        #[repr(C)]
        struct Tm {
            sec: i32,
            min: i32,
            hour: i32,
            mday: i32,
            mon: i32,
            year: i32,
            wday: i32,
            yday: i32,
            isdst: i32,
            gmtoff: std::ffi::c_long,
            zone: *const std::ffi::c_char,
        }
        unsafe extern "C" {
            fn localtime_r(time: *const std::ffi::c_long, out: *mut Tm) -> *mut Tm;
        }
        let time = std::ffi::c_long::try_from(seconds).ok()?;
        let mut out = std::mem::MaybeUninit::<Tm>::zeroed();
        // SAFETY: both pointers are valid for the call, and `Tm` is laid out
        // as the C library's, which `localtime_r` fills.
        let tm = unsafe {
            if localtime_r(&time, out.as_mut_ptr()).is_null() {
                return None;
            }
            out.assume_init()
        };
        let date = Date {
            year: tm.year.checked_add(1900)?,
            month: tm.mon as u32 + 1,
            day: tm.mday as u32,
            hour: tm.hour as u32,
            minute: tm.min as u32,
        };
        Some((date, tm.sec as u32))
    }
}

/// The time for today, "Yesterday", else "24 Dec", with the year if it is
/// not this one.
pub fn format_date(then: Date, now: Date) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    match now.number() - then.number() {
        0 => format!("{:02}:{:02}", then.hour, then.minute),
        1 => "Yesterday".into(),
        _ => {
            let month = MONTHS[(then.month as usize + 11) % 12];
            if then.year == now.year {
                format!("{} {month}", then.day)
            } else {
                format!("{} {month} {:02}", then.day, then.year.rem_euclid(100))
            }
        }
    }
}

/// Splits a name into a head that may be cut and the last `TAIL` characters,
/// which may not.
pub fn split_tail(name: &str) -> (&str, &str) {
    let at = name
        .char_indices()
        .rev()
        .nth(TAIL - 1)
        .map_or(0, |(at, _)| at);
    name.split_at(at)
}

/// `name`, or as much of its head as fits in `room` before an ellipsis and the
/// last `TAIL` characters. Cut in the middle if not even those fit.
pub fn cut_tail(name: &str, room: f32, width: impl Fn(&str) -> f32) -> String {
    if width(name) <= room {
        return name.to_string();
    }
    let (head, tail) = split_tail(name);
    let end = format!("…{tail}");
    if head.is_empty() || width(&end) > room {
        return cut_middle(name, room, width);
    }
    // Where the head may end: before each of its characters.
    let ends: Vec<usize> = head.char_indices().map(|(at, _)| at).collect();
    let shown = |kept: usize| format!("{}{end}", &head[..ends[kept]]);
    // `low` characters fit, `high` do not or are the whole head.
    let (mut low, mut high) = (0, ends.len());
    while high - low > 1 {
        let kept = (low + high) / 2;
        if width(&shown(kept)) <= room {
            low = kept;
        } else {
            high = kept;
        }
    }
    shown(low)
}

/// `name` with its middle replaced by an ellipsis until `width` of it is at
/// most `room`. Keeps as many characters as fit, half from each end.
pub fn cut_middle(name: &str, room: f32, width: impl Fn(&str) -> f32) -> String {
    if width(name) <= room {
        return name.to_string();
    }
    let chars: Vec<char> = name.chars().collect();
    let cut = |kept: usize| {
        let tail = kept / 2;
        chars[..kept - tail]
            .iter()
            .chain(&['…'])
            .chain(&chars[chars.len() - tail..])
            .collect::<String>()
    };
    // The most that fits.
    let (mut fits, mut over) = (0, chars.len());
    while over - fits > 1 {
        let middle = (fits + over) / 2;
        if width(&cut(middle)) <= room {
            fits = middle;
        } else {
            over = middle;
        }
    }
    cut(fits)
}

/// A name as drawn in a result, and where in it the matched parts are. The
/// name is cut as [`cut_tail`] does it, unless that loses the first match:
/// then the cut moves so that it stays.
pub fn cut_name(
    name: &str,
    matched: &[Range<usize>],
    room: f32,
    width: impl Fn(&str) -> f32,
) -> (String, Vec<Range<usize>>) {
    let cut = cut_tail(name, room, &width);
    if cut == name {
        return (cut, matched.to_vec());
    }
    // The start and end of the name that are left of it.
    let kept = cut.match_indices('…').find_map(|(at, mark)| {
        let (head, tail) = (&cut[..at], &cut[at + mark.len()..]);
        (name.starts_with(head) && name.ends_with(tail)).then(|| (at, name.len() - tail.len()))
    });
    let (head, tail) = kept.unwrap_or((0, name.len()));
    let mut kept = vec![0..head, tail..name.len()];
    if let Some(first) = matched.first()
        && !(first.end <= head || first.start >= tail)
    {
        kept = keeping(name, first.clone(), room, &width);
    }
    let shown = draw(name, &kept);
    let mut marks = Vec::new();
    let (mut at, mut end) = (0, 0);
    for part in &kept {
        if part.start > end {
            at += '…'.len_utf8();
        }
        for mark in matched {
            let (from, to) = (mark.start.max(part.start), mark.end.min(part.end));
            if from < to {
                marks.push(at + from - part.start..at + to - part.start);
            }
        }
        at += part.len();
        end = part.end;
    }
    (shown, marks)
}

/// The parts `kept` of `name`, with an ellipsis for what is between them.
fn draw(name: &str, kept: &[Range<usize>]) -> String {
    let mut shown = String::new();
    let mut end = 0;
    for part in kept {
        if part.start > end {
            shown.push('…');
        }
        shown.push_str(&name[part.clone()]);
        end = part.end;
    }
    if end < name.len() {
        shown.push('…');
    }
    shown
}

/// The parts of a name too long for `room` that keep `matched` in sight.
fn keeping(
    name: &str,
    matched: Range<usize>,
    room: f32,
    width: impl Fn(&str) -> f32,
) -> Vec<Range<usize>> {
    let fits = |kept: &[Range<usize>]| width(&draw(name, kept)) <= room;
    // Where characters start and end.
    let edges: Vec<usize> = name
        .char_indices()
        .map(|(at, _)| at)
        .chain([name.len()])
        .collect();
    let within = |from: usize, to: usize| {
        let edges = edges.iter().copied();
        edges.filter(move |&at| at >= from && at <= to)
    };
    // The longest of these, given shortest first, that fits. Each width is a
    // layout on the UI thread, so few are asked for.
    let longest = |mut parts: Vec<Vec<Range<usize>>>| {
        // The longest of all may have one ellipsis less, so it is tried first.
        if parts.last().is_some_and(|kept| fits(kept)) {
            return parts.pop();
        }
        let count = parts.partition_point(|kept| fits(kept));
        parts.truncate(count);
        parts.pop()
    };
    // All from the match on, and as much of the start as goes with it.
    let tail = matched.start..name.len();
    let with_tail = within(0, matched.start).map(|head| vec![0..head, tail.clone()]);
    if let Some(kept) = longest(with_tail.collect()) {
        return kept;
    }
    let dot = name.rfind('.').filter(|&at| at > matched.end);
    let ending = dot.unwrap_or(name.len())..name.len();
    // The start up to the match or past it, and the extension.
    let with_head = within(matched.end, ending.start).map(|to| vec![0..to, ending.clone()]);
    if let Some(kept) = longest(with_head.collect()) {
        return kept;
    }
    // The match in the middle, with the extension if that goes too.
    for ending in [ending, name.len()..name.len()] {
        let around =
            within(0, matched.start).map(|head| vec![0..head, matched.clone(), ending.clone()]);
        if let Some(kept) = longest(around.collect()) {
            return kept;
        }
    }
    // Not even the match: as much of its start as fits.
    let start =
        within(matched.start, matched.end).map(|to| iter::once(matched.start..to).collect());
    longest(start.collect()).unwrap_or_default()
}

/// The row selected after moving `delta` rows, out of `count`.
pub fn step(selected: Option<usize>, delta: isize, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(selected.map_or(0, |i| i.saturating_add_signed(delta).min(last)))
}

/// `count` with a comma between thousands.
pub fn group(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// A size in decimal units, two or three figures.
pub fn format_size(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut units = ["KB", "MB", "GB", "TB", "PB", "EB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    // 999.5 would round to "1000".
    while value >= 999.5 {
        let Some(next) = units.next() else { break };
        unit = next;
        value /= 1000.0;
    }
    if value < 9.95 {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::read_all;
    use std::fs;
    use std::path::PathBuf;

    /// A directory of this test's own, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("spine-{label}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn truncation_keeps_the_last_13_characters() {
        let name = "A very long file name - final version 3.txt";
        let (head, tail) = split_tail(name);
        assert_eq!(tail, "version 3.txt");
        assert_eq!(format!("{head}{tail}"), name);
        assert_eq!(split_tail("short.txt"), ("", "short.txt"));
    }

    #[test]
    fn a_name_is_cut_in_the_middle_to_fit() {
        let width = |text: &str| text.chars().count() as f32;
        assert_eq!(cut_middle("Documents", 9.0, width), "Documents");
        assert_eq!(cut_middle("Documents", 6.0, width), "Doc…ts");
        assert_eq!(cut_middle("é写真🎞é写真", 4.0, width), "é写…真");
        assert_eq!(cut_middle("Documents", 0.0, width), "…");
        assert_eq!(cut_middle("spine/src", 9.0, width), "spine/src");
        assert_eq!(cut_middle("abcdefghij", 7.0, width), "abc…hij");
        assert_eq!(cut_middle("abcdefghij", 6.0, width), "abc…ij");
        assert_eq!(cut_middle("ünïcödé", 4.0, width), "ün…é");
    }

    /// A font of uneven widths: narrow `i`, wide `M`.
    fn uneven(text: &str) -> f32 {
        text.chars()
            .map(|c| match c {
                'i' => 3.0,
                'M' => 12.0,
                _ => 7.0,
            })
            .sum()
    }

    #[test]
    fn a_name_that_fits_is_never_cut() {
        for name in ["", "a.txt", "A very long file name - final version 3.txt"] {
            assert_eq!(cut_tail(name, uneven(name), uneven), name);
        }
    }

    #[test]
    fn a_cut_name_uses_the_room_within_one_character() {
        let name = "Mii invoice MiMi from the shop in town - final version 3.txt";
        let mut room = uneven("…version 3.txt");
        while room < uneven(name) {
            let shown = cut_tail(name, room, uneven);
            assert!(shown.ends_with("…version 3.txt"), "{shown}");
            assert!(name.starts_with(shown.split('…').next().unwrap()));
            let used = uneven(&shown);
            assert!(used <= room && room - used < 12.0, "{room}: {shown}");
            room += 1.0;
        }
    }

    #[test]
    fn too_little_room_for_the_tail_cuts_the_middle() {
        let width = |text: &str| text.chars().count() as f32;
        assert_eq!(cut_tail("Documents", 6.0, width), "Doc…ts");
        let name = "é写真🎞".repeat(9);
        assert_eq!(cut_tail(&name, 5.0, width).chars().count(), 5);
    }

    #[cfg(unix)]
    /// The drawn name and the underlined parts, with every letter 1 wide.
    fn underlined(name: &str, word: &str, room: f32) -> (String, Vec<String>) {
        let at = name.find(word).unwrap();
        let width = |text: &str| text.chars().count() as f32;
        let (shown, marks) = cut_name(
            name,
            std::slice::from_ref(&(at..at + word.len())),
            room,
            width,
        );
        assert!(width(&shown) <= room, "{shown}");
        let marks = marks.into_iter().map(|mark| shown[mark].to_string());
        let marks = marks.collect();
        (shown, marks)
    }

    #[test]
    fn the_underline_of_a_cut_name_follows_the_match() {
        const NAME: &str = "signal_strength_dark_orange.9.png";
        let shown = |word, room| underlined(NAME, word, room);
        let is = |text: &str, mark: &str| (text.to_string(), vec![mark.to_string()]);
        // Before the cut.
        assert_eq!(shown("sig", 20.0), is("signal…_orange.9.png", "sig"));
        // After it.
        assert_eq!(shown("orange", 20.0), is("signal…_orange.9.png", "orange"));
        // Inside it: the cut moves.
        assert_eq!(shown("dark", 24.0), is("signal…dark_orange.9.png", "dark"));
        assert_eq!(shown("strength", 16.0), is("si…strength….png", "strength"));
        // Across its edge.
        assert_eq!(shown("l_str", 20.0), is("signal_strength….png", "l_str"));
        // More than fits: as much of its start as does.
        assert_eq!(shown("strength_dark", 8.0), is("…streng…", "streng"));
        // Accents and the like keep their bytes.
        assert_eq!(
            underlined("ünïcödé-ünïcödé-report-of-the-year.pdf", "report", 20.0),
            is("ünïcödé-…report….pdf", "report")
        );
    }

    #[test]
    fn a_name_that_fits_keeps_every_underline() {
        let width = |text: &str| text.chars().count() as f32;
        let marks = [0..1, 3..4];
        assert_eq!(
            cut_name("abcd", &marks, 10.0, width),
            ("abcd".into(), marks.to_vec())
        );
    }

    #[test]
    fn a_name_that_is_not_utf8_keeps_its_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let temp = Temp::new("bytes");
        let name = OsStr::from_bytes(b"bad\xff");
        fs::create_dir(temp.0.join(name)).unwrap();
        let rows = read_all(&temp.0).unwrap();
        assert_eq!(rows[0].file_name(), name);
        assert_eq!(rows[0].name, "bad\u{fffd}");
    }

    #[test]
    fn truncation_never_splits_a_character() {
        let name = "é写真🎞".repeat(9);
        let (head, tail) = split_tail(&name);
        assert_eq!(tail.chars().count(), 13);
        assert_eq!(format!("{head}{tail}"), name);
    }

    #[test]
    fn reads_directories_first_in_natural_order() {
        let temp = Temp::new("order");
        for file in ["file10.txt", "File2.txt", "file1.txt"] {
            fs::write(temp.0.join(file), "abc").unwrap();
        }
        for dir in ["z10", "z9"] {
            fs::create_dir(temp.0.join(dir)).unwrap();
        }
        let rows = read_all(&temp.0).unwrap();
        assert_eq!(
            names(&rows),
            ["z9", "z10", "file1.txt", "File2.txt", "file10.txt"]
        );
        assert!(rows[0].is_dir && !rows[2].is_dir);
        assert_eq!(rows[2].size, 3);
    }

    #[test]
    fn unreadable_directory_returns_its_error_text() {
        let temp = Temp::new("missing");
        let error = read_all(&temp.0.join("not-there")).unwrap_err();
        assert!(error.contains("not-there"), "{error}");
    }

    #[test]
    fn generates_the_requested_rows_with_long_names_among_them() {
        let rows = generate(100_000);
        assert_eq!(rows.len(), 100_000);
        assert!(rows[0].is_dir && !rows[99_999].is_dir);
        assert!(rows.iter().any(|row| row.name.chars().count() > 60));
    }

    #[test]
    fn selection_steps_and_stops_at_the_ends() {
        assert_eq!(step(None, 1, 3), Some(0));
        assert_eq!(step(None, -1, 3), Some(0));
        assert_eq!(step(Some(0), -1, 3), Some(0));
        assert_eq!(step(Some(1), 1, 3), Some(2));
        assert_eq!(step(Some(2), 1, 3), Some(2));
        assert_eq!(step(None, 1, 0), None);
    }

    #[test]
    fn sizes_are_short() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1_500), "1.5 KB");
        assert_eq!(format_size(75_200), "75 KB");
        assert_eq!(format_size(999_999), "1.0 MB");
        assert_eq!(format_size(2_600_000_000), "2.6 GB");
    }

    fn file(id: u32, name: &str, size: u64, modified: i64) -> Row {
        let mut row = Row::new(id, name.into(), false);
        row.set_meta(Some(Meta {
            size,
            modified: Some(modified),
            is_dir: false,
        }));
        row
    }

    /// Folders, dot files, equal sizes and dates, and names that differ by case.
    fn mixed() -> Vec<Row> {
        (0..60u32)
            .map(|i| {
                let name = match i % 4 {
                    0 => format!("item{}", 61 - i),
                    1 => format!("Item{i}"),
                    2 => format!(".item{i}"),
                    _ => format!("b{}", i * 7 % 60),
                };
                let mut row = file(i, &name, u64::from(i * 13 % 10), i64::from(i * 17 % 8));
                row.is_dir = i % 9 == 0;
                row
            })
            .collect()
    }

    fn orders() -> impl Iterator<Item = Order> {
        [Key::Name, Key::Size, Key::Modified]
            .into_iter()
            .flat_map(|key| [false, true].map(|reverse| Order { key, reverse }))
    }

    fn sorted(order: Order) -> Vec<Row> {
        let mut rows = mixed();
        rows.sort_by(|a, b| order.compare(a, b));
        rows
    }

    #[test]
    fn batches_in_any_order_give_one_full_sort() {
        for order in orders() {
            // Scattered batches of uneven size, first to last and last to first.
            for (stride, reversed) in [(1, false), (7, false), (7, true), (23, true)] {
                let all = mixed();
                let mut batches: Vec<Vec<Row>> = (0..stride)
                    .map(|start| all.iter().skip(start).step_by(stride).cloned().collect())
                    .collect();
                if reversed {
                    batches.reverse();
                }
                let mut listing = Listing::new(order, true);
                batches.into_iter().for_each(|batch| listing.add(batch));
                assert_eq!(listing.to_vec(), sorted(order), "{order:?} {stride}");
            }
        }
    }

    #[test]
    fn sizes_arriving_later_move_rows_to_their_place() {
        for order in orders() {
            let mut listing = Listing::new(order, true);
            listing.add(
                mixed()
                    .into_iter()
                    .map(|row| Row::new(row.id, row.name.into(), false))
                    .collect(),
            );
            let mut stats: Vec<_> = mixed()
                .iter()
                .map(|row| {
                    let meta = Meta {
                        size: row.size,
                        modified: row.modified,
                        is_dir: row.is_dir,
                    };
                    (row.id, Some(meta))
                })
                .collect();
            let later = stats.split_off(25);
            listing.apply(later);
            listing.apply(stats);
            assert_eq!(listing.to_vec(), sorted(order), "{order:?}");
        }
    }

    #[test]
    fn folders_stay_first_by_name_in_both_directions() {
        let mut listing = Listing::new(Order::default(), false);
        let folder = Row::new(2, "z".into(), true);
        listing.add(vec![file(0, "a", 1, 1), file(1, "b", 1, 1), folder]);
        assert_eq!(names(&listing), ["z", "a", "b"]);
        listing.set_view(Order::default().click(Key::Name), false);
        assert_eq!(names(&listing), ["z", "b", "a"]);
    }

    #[test]
    fn folders_stay_first_by_name_when_sorted_by_size_or_date() {
        let folder = |id, name: &str, modified| {
            let mut row = file(id, name, 0, modified);
            row.is_dir = true;
            row
        };
        for key in [Key::Size, Key::Modified] {
            for reverse in [false, true] {
                let mut listing = Listing::new(Order { key, reverse }, false);
                // The dates of the folders run against their names.
                listing.add(vec![
                    file(0, "small", 1, 1),
                    folder(1, "b10", 5),
                    file(2, "big", 9, 9),
                    folder(3, "b9", 7),
                    folder(4, "a", 8),
                ]);
                let files = if reverse {
                    ["big", "small"]
                } else {
                    ["small", "big"]
                };
                assert_eq!(
                    names(&listing)[..3],
                    ["a", "b9", "b10"],
                    "{key:?} {reverse}"
                );
                assert_eq!(names(&listing)[3..], files, "{key:?} {reverse}");
            }
        }
    }

    #[test]
    fn a_header_click_picks_the_direction() {
        let size = Order::default().click(Key::Size);
        assert_eq!((size.key, size.reverse), (Key::Size, true));
        assert!(!size.click(Key::Size).reverse);
        assert!(size.click(Key::Modified).reverse);
        assert_eq!(size.click(Key::Name), Order::default());
    }

    #[test]
    fn hidden_files_toggle_without_reading_again() {
        for order in orders() {
            let mut listing = Listing::new(order, false);
            listing.add(mixed());
            let visible: Vec<Row> = sorted(order)
                .into_iter()
                .filter(|row| !row.is_hidden())
                .collect();
            assert_eq!(listing.to_vec(), visible);
            listing.set_view(order, true);
            assert_eq!(listing.to_vec(), sorted(order));
            listing.set_view(order, false);
            assert_eq!(listing.to_vec(), visible);
        }
    }

    #[test]
    fn dates_are_short() {
        let date = |year, month, day| Date {
            year,
            month,
            day,
            hour: 7,
            minute: 5,
        };
        let now = date(2026, 3, 1);
        assert_eq!(format_date(now, now), "07:05");
        assert_eq!(format_date(date(2026, 2, 28), now), "Yesterday");
        assert_eq!(format_date(date(2026, 2, 27), now), "27 Feb");
        assert_eq!(format_date(date(2025, 12, 24), now), "24 Dec 25");
        assert_eq!(
            format_date(date(2025, 12, 31), date(2026, 1, 1)),
            "Yesterday"
        );
        assert_eq!(
            format_date(date(2028, 2, 29), date(2028, 3, 1)),
            "Yesterday"
        );
        assert_eq!(format_date(date(2026, 3, 2), now), "2 Mar");
    }

    #[test]
    fn the_local_clock_is_read() {
        // Mid June 2001 is the same year and month in every time zone.
        let date = Date::local(992_600_000).unwrap();
        assert_eq!((date.year, date.month), (2001, 6));
    }
}
