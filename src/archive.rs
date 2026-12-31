//! What an archive holds, from the listing of `bsdtar` run by `sandbox`, as a
//! folder for the mosaic. Nothing is unpacked here (`ops::unpack` does that),
//! and the listed names are only ever text: none is used as a path. It blocks,
//! so call it off the UI thread. No GPUI types.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use crate::mosaic::{Folder, INNER_TILES, Item, Kind, Size, TILES};
use crate::ops::unpack::{Lock, lock_of, says_locked};
use crate::sandbox::{self, Cancel, Error, Limits};

/// Entries read of one archive.
const ENTRIES: usize = 20_000;
/// The most an entry counts for, so that no sum of claims overflows.
const HUGE: u64 = 1 << 40;

const ENDINGS: [&str; 16] = [
    ".zip",
    ".tar",
    ".tar.gz",
    ".tgz",
    ".tar.bz2",
    ".tbz2",
    ".tar.xz",
    ".txz",
    ".tar.zst",
    ".tzst",
    ".tar.lz",
    ".tar.lz4",
    ".tar.lzma",
    ".7z",
    ".rar",
    ".iso",
];

/// Whether the name says it is an archive that can be listed.
pub fn is_archive(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default();
    let name = name.to_string_lossy().to_ascii_lowercase();
    ENDINGS.iter().any(|ending| name.ends_with(ending))
}

/// The name of the archive without its ending, `.tar.gz` as a whole, for the
/// folder that takes what is in it.
pub fn stem(path: &Path) -> OsString {
    let name = path.file_name().unwrap_or_default().as_bytes();
    let lower = name.to_ascii_lowercase();
    let ending = ENDINGS
        .iter()
        .filter(|ending| lower.ends_with(ending.as_bytes()))
        .map(|ending| ending.len())
        .max()
        .unwrap_or(0);
    match &name[..name.len() - ending] {
        // None of these names a new folder.
        b"" | b"." | b".." => "archive".into(),
        stem => OsString::from_vec(stem.to_vec()),
    }
}

/// The bytes a listing of `bsdtar -tvf` claims for the entries in it.
pub fn claimed(said: &[u8]) -> u64 {
    String::from_utf8_lossy(said)
        .split_terminator('\n')
        .filter_map(entry)
        .fold(0, |sum, found| sum.saturating_add(found.bytes.min(HUGE)))
}

/// Undoes how `bsdtar` prints what is not to go to a terminal.
fn unescape(name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let mut plain = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        at += 1;
        if byte != b'\\' || at == bytes.len() {
            plain.push(byte);
            continue;
        }
        let octal = bytes
            .get(at..at + 3)
            .filter(|digits| digits.iter().all(|d| (b'0'..=b'7').contains(d)));
        if let Some(digits) = octal {
            let value = digits
                .iter()
                .fold(0u32, |all, d| all * 8 + u32::from(d - b'0'));
            plain.push(value as u8);
            at += 3;
            continue;
        }
        plain.push(match bytes[at] {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            other => other,
        });
        at += 1;
    }
    plain
}

struct Entry {
    name: Vec<u8>,
    bytes: u64,
    folder: bool,
}

/// One line of `bsdtar -tvf`: mode, links, owner, group, size, date, name.
fn entry(line: &str) -> Option<Entry> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // Each word with where it ends.
    let mut words = Vec::new();
    let mut start = None;
    for (at, c) in line.char_indices().chain([(line.len(), ' ')]) {
        match (c == ' ', start) {
            (false, None) => start = Some(at),
            (true, Some(from)) => {
                words.push((&line[from..at], at));
                start = None;
                // Owner and group may hold spaces, but not without end.
                if words.len() == 24 {
                    break;
                }
            }
            _ => {}
        }
    }
    let month = (4..words.len().saturating_sub(2))
        .find(|&ix| MONTHS.contains(&words[ix].0) && words[ix + 1].0.parse::<u8>().is_ok())?;
    let mode = words[0].0;
    let mut name = line.get(words[month + 2].1 + 1..)?;
    if mode.starts_with('l') {
        name = name.split_once(" -> ").map_or(name, |(name, _)| name);
    } else if mode.starts_with('h') {
        name = name.split_once(" link to ").map_or(name, |(name, _)| name);
    }
    Some(Entry {
        folder: mode.starts_with('d') || name.ends_with('/'),
        bytes: words[month - 1].0.parse().unwrap_or(0),
        name: unescape(name),
    })
}

#[derive(Default)]
struct Node {
    bytes: u64,
    over: bool,
    folder: bool,
    inside: HashMap<Vec<u8>, Node>,
}

impl Node {
    fn add(&mut self, bytes: u64) {
        self.over |= bytes > HUGE;
        self.bytes = self.bytes.saturating_add(bytes.min(HUGE));
    }

    /// As a folder of the mosaic, `depth` levels of it filled in.
    fn folder(self, keep: usize, depth: usize, cut: bool) -> Folder {
        let count = self.inside.len();
        let mut all: Vec<(Vec<u8>, Node)> = self.inside.into_iter().collect();
        all.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then_with(|| a.0.cmp(&b.0)));
        let bytes = all
            .iter()
            .fold(0u64, |sum, (_, node)| sum.saturating_add(node.bytes));
        let items = all
            .into_iter()
            .take(keep)
            .map(|(name, node)| {
                let size = Size {
                    bytes: node.bytes,
                    over: node.over || (cut && node.folder),
                };
                let folder = node.folder;
                Item {
                    name: OsString::from_vec(name),
                    kind: if folder { Kind::Folder } else { Kind::File },
                    size: Some(size),
                    inside: (folder && depth > 0).then(|| node.folder(INNER_TILES, depth - 1, cut)),
                }
            })
            .collect();
        Folder {
            items,
            count,
            bytes,
            picked: false,
        }
    }
}

/// What listing an archive came to: what it holds, and whether that was all of
/// it.
pub struct Listing {
    pub folder: Folder,
    pub complete: bool,
    /// How it is locked, if it is.
    pub lock: Option<Lock>,
    /// The names could not be read for that, so `folder` is empty.
    pub names_locked: bool,
}

/// What `list` says of a locked archive that is no 7z or RAR.
const NEEDS_PASSWORD: &str = "encrypted: it needs a password";

/// `list`, with what is known of a lock: a locked archive whose names cannot
/// be read is one too. Blocks: not for the UI thread.
pub fn look(path: &Path, cancel: &Cancel) -> Result<Listing, String> {
    let listed = list(path, cancel);
    let lock = lock_of(path, cancel);
    match listed {
        Ok(listing) => Ok(Listing { lock, ..listing }),
        Err(why) => match locked_names(&why, lock) {
            Some(lock) => Ok(Listing {
                folder: tree(b"", false).0,
                complete: false,
                lock: Some(lock),
                names_locked: true,
            }),
            None => Err(why),
        },
    }
}

/// The lock that keeps the names from being read, if `why` the listing failed
/// is one. A damaged archive with locked entries is not.
fn locked_names(why: &str, lock: Option<Lock>) -> Option<Lock> {
    let refused = [Lock::SevenZip, Lock::Rar]
        .into_iter()
        .find(|kind| kind.refusal() == Some(why));
    refused.or_else(|| lock.filter(|_| why == NEEDS_PASSWORD))
}

/// The first `ENTRIES` of a listing as a folder, and whether that was all of
/// it; `cut` if there is more than was read.
fn tree(said: &[u8], cut: bool) -> (Folder, bool) {
    let said = String::from_utf8_lossy(said);
    let mut lines = said.split_terminator('\n');
    let mut root = Node::default();
    for found in lines.by_ref().take(ENTRIES).filter_map(entry) {
        let absolute = found.name.starts_with(b"/");
        let parts = found
            .name
            .split(|&b| b == b'/')
            .filter(|part| !part.is_empty() && *part != b".");
        // An absolute path stands under a folder of its own.
        let mut parts = absolute
            .then_some(&b"/"[..])
            .into_iter()
            .chain(parts)
            .peekable();
        let mut node = &mut root;
        // Two levels are shown; what lies deeper only adds to them.
        for _ in 0..2 {
            let Some(part) = parts.next() else {
                break;
            };
            node = node.inside.entry(part.to_vec()).or_default();
            node.folder |= found.folder || parts.peek().is_some();
            node.add(found.bytes);
        }
    }
    let cut = cut || lines.next().is_some();
    (root.folder(TILES, 1, cut), !cut)
}

pub fn list(path: &Path, cancel: &Cancel) -> Result<Listing, String> {
    // In a UTF-8 locale names are printed as they are.
    let args = ["LC_ALL=C.UTF-8", "bsdtar", "-tvf", sandbox::INPUT];
    let limits = Limits {
        output: 16 << 20,
        lines: ENTRIES,
        ..Limits::default()
    };
    let (said, ended) = sandbox::run_partial("env", &args, path, limits, cancel);
    match ended {
        Ok(()) => {
            let (folder, complete) = tree(&said, false);
            Ok(Listing {
                folder,
                complete,
                lock: None,
                names_locked: false,
            })
        }
        Err(Error::Cancelled) => Err(Error::Cancelled.to_string()),
        // What was listed before it went wrong is shown.
        Err(_) if said.contains(&b'\n') => {
            let whole = said
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |at| at + 1);
            Ok(Listing {
                folder: tree(&said[..whole], true).0,
                complete: false,
                lock: None,
                names_locked: false,
            })
        }
        Err(Error::Failed(why))
            if why.to_ascii_lowercase().contains("passphrase") || says_locked(&why) =>
        {
            let why = Lock::foreign(path).and_then(Lock::refusal);
            Err(why.unwrap_or(NEEDS_PASSWORD).into())
        }
        Err(Error::Failed(_)) => Err("not a readable archive".into()),
        Err(other) => Err(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::fs;

    /// A tar of empty-bodied headers, each claiming its size.
    fn tar(entries: &[(&str, u64)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(name, size) in entries {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..108].copy_from_slice(b"0000644\0");
            if size < 1 << 33 {
                header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
            } else {
                // The binary form for what has too many digits.
                header[124] = 0x80;
                header[128..136].copy_from_slice(&size.to_be_bytes());
            }
            header[156] = b'0';
            header[257..265].copy_from_slice(b"ustar\x0000");
            header[148..156].fill(b' ');
            let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend(header);
        }
        tar.extend([0; 1024]);
        tar
    }

    fn listed(name: &str, bytes: &[u8]) -> Result<Folder, String> {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join(name);
        fs::write(&path, bytes).unwrap();
        list(&path, &Cancel::default()).map(|listing| listing.folder)
    }

    fn names(folder: &Folder) -> Vec<String> {
        let mut names: Vec<String> = folder
            .items
            .iter()
            .map(|item| item.name.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn odd_names_are_only_text() {
        let odd = [
            ("with  two spaces ", 0),
            ("new\nline", 0),
            ("back\\slash é", 0),
            ("../escape", 0),
            ("/etc/passwd", 0),
            ("./a/b/c/d", 0),
        ];
        let folder = listed("odd.tar", &tar(&odd)).unwrap();
        assert_eq!(
            names(&folder),
            [
                "..",
                "/",
                "a",
                "back\\slash é",
                "new\nline",
                "with  two spaces "
            ]
        );
        let within = |name: &str| {
            let item = folder.items.iter().find(|item| item.name == name).unwrap();
            assert_eq!(item.kind, Kind::Folder, "{name}");
            names(item.inside.as_ref().unwrap())
        };
        assert_eq!(within(".."), ["escape"]);
        assert_eq!(within("/"), ["etc"]);
        assert_eq!(within("a"), ["b"]);
    }

    #[test]
    fn password_names_locked_is_told_from_damage() {
        let seven = Lock::SevenZip.refusal().unwrap();
        assert_eq!(locked_names(seven, None), Some(Lock::SevenZip));
        assert_eq!(
            locked_names(NEEDS_PASSWORD, Some(Lock::Zip)),
            Some(Lock::Zip)
        );
        assert_eq!(locked_names(NEEDS_PASSWORD, None), None);
        assert_eq!(
            locked_names("not a readable archive", Some(Lock::Zip)),
            None
        );
    }

    #[test]
    fn a_listing_says_whether_it_is_whole() {
        let temp = Sample::create().unwrap();
        let whole = temp.dir().join("whole.tar");
        fs::write(&whole, tar(&[("a", 0)])).unwrap();
        let listing = list(&whole, &Cancel::default()).unwrap();
        assert!(listing.complete);
        assert_eq!(listing.folder.items.len(), 1);
        let cut = temp.dir().join("cut.tar");
        fs::write(&cut, tar(&[("big", 1 << 50)])).unwrap();
        let listing = list(&cut, &Cancel::default()).unwrap();
        assert!(!listing.complete);
        assert_eq!(listing.folder.items.len(), 1);
    }

    #[test]
    fn huge_claims_do_not_overflow() {
        // The bodies are missing, so the listing ends early with an error.
        let folder = listed("huge.tar", &tar(&[("big", 1 << 50)])).unwrap();
        let size = folder.items[0].size.unwrap();
        assert_eq!((size.bytes, size.over), (HUGE, true));
        let line = "-rw-r--r--  0 a b 18446744073709551615 Jan  1  1970 x\n";
        let (folder, _) = tree(line.repeat(100).as_bytes(), false);
        assert_eq!(folder.bytes, 100 * HUGE);
    }

    #[test]
    fn only_so_many_entries_are_read() {
        let many: String = (0..ENTRIES + 5)
            .map(|i| format!("drwxr-xr-x  0 a b 0 Jan  1 12:00 d/{i}/\n"))
            .collect();
        let (folder, complete) = tree(many.as_bytes(), false);
        assert_eq!(folder.items[0].inside.as_ref().unwrap().count, ENTRIES);
        assert!(folder.items[0].size.unwrap().over);
        assert!(!complete);
    }

    #[test]
    fn a_zip_is_listed_and_junk_is_refused() {
        // An empty zip is its end record alone.
        let mut empty = b"PK\x05\x06".to_vec();
        empty.extend([0; 18]);
        assert_eq!(listed("empty.zip", &empty).unwrap().count, 0);
        assert_eq!(
            listed("junk.7z", b"junk that is no archive").unwrap_err(),
            "not a readable archive"
        );
        for name in ["a.ZIP", "a.tar.gz", "a.7z", "a.rar", "a.iso"] {
            assert!(is_archive(Path::new(name)), "{name}");
        }
        assert!(!is_archive(Path::new("a.gz")));
    }

    #[test]
    fn links_and_owners_with_spaces_are_read() {
        let link = entry("lrwxrwxrwx  0 a b 0 Jan  1  1970 here -> there").unwrap();
        assert_eq!(link.name, b"here");
        let owned = entry("-rw-r--r--  0 Jan Doe staff 7 Feb 12 09:30 f").unwrap();
        assert_eq!((owned.name, owned.bytes), (b"f".to_vec(), 7));
    }
}
