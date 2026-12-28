//! What Ctrl+C and Ctrl+X picked up, until it is put down somewhere, and the
//! `text/uri-list` form of it. No GPUI types.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use crate::ops::plan::Mode;

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub path: PathBuf,
    pub is_dir: bool,
}

impl AsRef<Path> for Item {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub items: Vec<Item>,
    pub mode: Mode,
}

/// What Ctrl+V is to do.
#[derive(Debug, PartialEq)]
pub enum Paste {
    /// What is on the shelf.
    Shelf(Held),
    /// Files another program named on the clipboard; they are only copied.
    Foreign(Vec<PathBuf>),
}

/// One shelf for the window, so it stays through tabs and folders.
#[derive(Debug, Default)]
pub struct Shelf {
    held: Option<Held>,
    /// The paths held for a move, looked up for every row drawn.
    cut: HashSet<PathBuf>,
    /// What was last written to the clipboard, to know it from another's.
    written: Vec<PathBuf>,
}

impl Shelf {
    /// Puts `items` on the shelf in place of what was there, and returns the
    /// text for the clipboard. Nothing picked leaves the shelf as it was.
    pub fn hold(&mut self, items: Vec<Item>, mode: Mode) -> Option<String> {
        if items.is_empty() {
            return None;
        }
        self.written = items.iter().map(|item| item.path.clone()).collect();
        let text = uri_list(&self.written);
        self.set(Some(Held { items, mode }));
        Some(text)
    }

    pub fn held(&self) -> Option<&Held> {
        self.held.as_ref()
    }

    pub fn put_back(&mut self) {
        self.set(None);
    }

    fn set(&mut self, held: Option<Held>) {
        let moved = held.iter().filter(|held| held.mode == Mode::Move);
        let items = moved.flat_map(|held| &held.items);
        self.cut = items.map(|item| item.path.clone()).collect();
        self.held = held;
    }

    /// Whether the file is to be moved, and so drawn faint.
    pub fn is_cut(&self, path: &Path) -> bool {
        self.cut.contains(path)
    }

    /// What to paste, given the text on the clipboard. A list of files that is
    /// not the one written here is newer than the shelf.
    pub fn paste(&self, clipboard: Option<&str>) -> Option<Paste> {
        let theirs = clipboard
            .and_then(parse_uri_list)
            .filter(|list| *list != self.written);
        match theirs {
            Some(list) => Some(Paste::Foreign(list)),
            None => self.held.clone().map(Paste::Shelf),
        }
    }

    /// Takes off the shelf what a move is about to take away.
    pub fn taken(&mut self) {
        self.set(None);
    }

    /// Puts back on an empty shelf what a move left where it was.
    pub fn give_back(&mut self, left: Held) {
        if self.held.is_none() && !left.items.is_empty() {
            self.set(Some(left));
        }
    }

    /// Forgets files that are no longer where they were.
    pub fn gone(&mut self, paths: &[PathBuf]) {
        let Some(mut held) = self.held.take() else {
            return;
        };
        let gone: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        held.items
            .retain(|item| !item.path.ancestors().any(|path| gone.contains(path)));
        self.set((!held.items.is_empty()).then_some(held));
    }
}

/// The paths as `file://` lines, every byte outside the plain ones escaped.
pub fn uri_list(paths: &[PathBuf]) -> String {
    let mut list = String::new();
    for path in paths {
        list.push_str("file://");
        for &byte in path.as_os_str().as_bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
                list.push(char::from(byte));
            } else {
                list.push_str(&format!("%{byte:02X}"));
            }
        }
        list.push_str("\r\n");
    }
    list
}

/// The paths of a list of `file://` lines. `None` for any other text, also if
/// only one line is not a local file.
pub fn parse_uri_list(text: &str) -> Option<Vec<PathBuf>> {
    let lines = text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let paths: Vec<PathBuf> = lines.map(local_file).collect::<Option<_>>()?;
    (!paths.is_empty()).then_some(paths)
}

/// The path of one `file://` line: absolute, with a name and without `..`.
fn local_file(line: &str) -> Option<PathBuf> {
    let rest = line.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let mut bytes = rest.bytes();
    let mut path = Vec::with_capacity(rest.len());
    while let Some(byte) = bytes.next() {
        path.push(match byte {
            b'%' => {
                let digit = |byte: Option<u8>| char::from(byte?).to_digit(16);
                let (high, low) = (digit(bytes.next())?, digit(bytes.next())?);
                (high * 16 + low) as u8
            }
            byte => byte,
        });
    }
    if path.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsString::from_vec(path));
    let up = path.components().any(|part| part == Component::ParentDir);
    (!up && path.file_name().is_some()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(paths: &[&str]) -> Vec<Item> {
        paths
            .iter()
            .map(|path| Item {
                path: path.into(),
                is_dir: false,
            })
            .collect()
    }

    fn paths(all: &[&str]) -> Vec<PathBuf> {
        all.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn the_shelf_stays_through_tabs_and_folders_until_put_back() {
        let mut shelf = Shelf::default();
        assert_eq!(shelf.paste(None), None);
        assert_eq!(shelf.hold(Vec::new(), Mode::Move), None);
        let text = shelf.hold(items(&["/a/x", "/a/y"]), Mode::Move).unwrap();
        assert_eq!(text, "file:///a/x\r\nfile:///a/y\r\n");
        // Nothing about a tab or folder is kept, only full paths.
        assert!(shelf.is_cut(Path::new("/a/x")));
        assert!(!shelf.is_cut(Path::new("/b/x")));
        // Picking nothing keeps what is held.
        assert_eq!(shelf.hold(Vec::new(), Mode::Copy), None);
        let held = Held {
            items: items(&["/a/x", "/a/y"]),
            mode: Mode::Move,
        };
        assert_eq!(shelf.held(), Some(&held));
        assert_eq!(shelf.paste(Some(&text)), Some(Paste::Shelf(held.clone())));
        // The clipboard gives lines back with `\n` alone, or other text.
        for other in [Some("file:///a/x\nfile:///a/y\n"), Some("words"), None] {
            assert_eq!(shelf.paste(other), Some(Paste::Shelf(held.clone())));
        }
        shelf.put_back();
        assert_eq!(shelf.held(), None);
        // Our own list, still on the clipboard, is not pasted after that.
        assert_eq!(shelf.paste(Some(&text)), None);
    }

    #[test]
    fn a_copy_is_not_drawn_faint() {
        let mut shelf = Shelf::default();
        shelf.hold(items(&["/a/x"]), Mode::Copy);
        assert!(!shelf.is_cut(Path::new("/a/x")));
    }

    #[test]
    fn another_programs_files_come_before_the_shelf_and_are_only_copied() {
        let mut shelf = Shelf::default();
        shelf.hold(items(&["/a/x"]), Mode::Move);
        let theirs = shelf.paste(Some("file:///b/z\r\n"));
        assert_eq!(theirs, Some(Paste::Foreign(paths(&["/b/z"]))));
    }

    #[test]
    fn a_move_takes_the_shelf_and_gives_back_what_stayed() {
        let mut shelf = Shelf::default();
        shelf.hold(items(&["/a/x", "/a/y"]), Mode::Move);
        let held = shelf.held().unwrap().clone();
        shelf.taken();
        assert_eq!(shelf.held(), None);
        shelf.give_back(Held {
            items: items(&["/a/y"]),
            ..held.clone()
        });
        assert_eq!(shelf.held().unwrap().items, items(&["/a/y"]));
        // What was picked up since wins.
        shelf.give_back(held);
        assert_eq!(shelf.held().unwrap().items, items(&["/a/y"]));
        shelf.gone(&paths(&["/a/y"]));
        assert_eq!(shelf.held(), None);
    }

    #[test]
    fn a_uri_list_keeps_spaces_percent_signs_and_bytes_that_are_no_utf8() {
        let odd = PathBuf::from(OsString::from_vec(b"/tmp/\xff\xfe\n#?".to_vec()));
        let all = vec![PathBuf::from("/tmp/a b/100% ü.txt"), odd];
        let text = uri_list(&all);
        assert_eq!(
            text,
            "file:///tmp/a%20b/100%25%20%C3%BC.txt\r\nfile:///tmp/%FF%FE%0A%23%3F\r\n"
        );
        assert_eq!(parse_uri_list(&text), Some(all));
    }

    #[test]
    fn a_uri_list_of_another_program_is_read() {
        let text = "# copied\r\nfile://localhost/a%20b\r\n\r\nfile:///c d\n";
        assert_eq!(parse_uri_list(text), Some(paths(&["/a b", "/c d"])));
        for no in [
            "",
            "words",
            "/a/b",
            "file:///a\r\nwords",
            "file://host/a",
            "https://a/b",
            "file:a",
            "file:///a/../b",
            "file:///a/%2e%2E/b",
            "file:///a%00",
            "file:///a%2",
            "file:///",
        ] {
            assert_eq!(parse_uri_list(no), None, "{no}");
        }
    }
}
