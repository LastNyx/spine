//! The rows of one folder: reading, ordering, naming and selection. No GPUI types.

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;

/// Characters at the end of a name that are never cut.
const TAIL: usize = 13;

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The name as text to show.
    pub name: String,
    /// The name on disk, kept only when `name` could not hold it.
    pub raw: Option<OsString>,
    pub size: u64,
    pub is_dir: bool,
}

impl Row {
    /// The name to open the entry with.
    pub fn file_name(&self) -> &OsStr {
        self.raw.as_deref().unwrap_or(self.name.as_ref())
    }
}

/// Reads one directory, directories first, then in natural order. Blocks: call
/// it off the UI thread. The error is text to show in place of the list.
pub fn read_rows(path: &Path) -> Result<Vec<Row>, String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut rows = Vec::new();
    for entry in fs::read_dir(path).map_err(error)? {
        let entry = entry.map_err(error)?;
        // Follows links, so a link to a folder lists as one. A broken link or
        // a vanished file stays in the list with no size.
        let metadata = fs::metadata(entry.path()).ok();
        let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
        let (name, raw) = match entry.file_name().into_string() {
            Ok(name) => (name, None),
            Err(raw) => (raw.to_string_lossy().into_owned(), Some(raw)),
        };
        rows.push(Row {
            name,
            raw,
            size: metadata.map_or(0, |m| m.len()),
            is_dir,
        });
    }
    rows.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| natural(&a.name, &b.name))
    });
    Ok(rows)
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
            Row {
                name,
                raw: None,
                size: if is_dir {
                    0
                } else {
                    (i as u64 * 7_919) % 5_000_000
                },
                is_dir,
            }
        })
        .collect()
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
    let mut shown = String::from("…");
    for kept in 1..chars.len() {
        let tail = kept / 2;
        let longer: String = chars[..kept - tail]
            .iter()
            .chain(&['…'])
            .chain(&chars[chars.len() - tail..])
            .collect();
        if width(&longer) > room {
            break;
        }
        shown = longer;
    }
    shown
}

/// The row selected after moving `delta` rows, out of `count`.
pub fn step(selected: Option<usize>, delta: isize, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(selected.map_or(0, |i| i.saturating_add_signed(delta).min(last)))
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
    #[test]
    fn a_name_that_is_not_utf8_keeps_its_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let temp = Temp::new("bytes");
        let name = OsStr::from_bytes(b"bad\xff");
        fs::create_dir(temp.0.join(name)).unwrap();
        let rows = read_rows(&temp.0).unwrap();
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
        let rows = read_rows(&temp.0).unwrap();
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
        let error = read_rows(&temp.0.join("not-there")).unwrap_err();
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
}
