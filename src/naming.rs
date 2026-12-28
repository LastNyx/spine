//! The names a rename or a new folder may give. No GPUI types.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Why `name` cannot be given to a file; `taken` tells the names in its folder.
pub fn check(name: &str, taken: impl Fn(&OsStr) -> bool) -> Result<(), &'static str> {
    match name {
        "" => Err("A name is needed"),
        "." | ".." => Err("That name is taken by the folder itself"),
        _ if name.contains('/') => Err("A name cannot hold \"/\""),
        _ if name.contains('\0') => Err("A name cannot hold that character"),
        _ if name.len() > 255 => Err("That name is too long"),
        _ if taken(OsStr::new(name)) => Err("That name already exists"),
        _ => Ok(()),
    }
}

/// How many bytes of `name` are selected when it is renamed: all but the
/// extension. A folder has none.
pub fn stem(name: &str, is_dir: bool) -> usize {
    match name.rfind('.') {
        Some(dot) if dot > 0 && !is_dir => {
            // `.tar.gz` and its like are one extension.
            let before = &name[..dot];
            before
                .strip_suffix(".tar")
                .filter(|stem| !stem.is_empty())
                .map_or(dot, str::len)
        }
        _ => name.len(),
    }
}

/// The first of "New folder", "New folder (2)" and so on that `taken` lacks.
pub fn new_folder(folder: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let mut path = folder.join("New folder");
    let mut number = 1;
    while taken(&path) {
        number += 1;
        path = folder.join(format!("New folder ({number})"));
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rename_refuses_what_is_no_name_and_what_exists() {
        let taken = |name: &OsStr| name == "there";
        for bad in ["", ".", "..", "a/b", "/", "a\0b", "there"] {
            assert!(check(bad, taken).is_err(), "{bad:?}");
        }
        for good in ["a", ".hidden", "...", "a b.txt", "There"] {
            assert_eq!(check(good, taken), Ok(()), "{good}");
        }
        assert!(check(&"x".repeat(256), taken).is_err());
    }

    #[test]
    fn the_extension_is_not_selected() {
        assert_eq!(stem("photo.jpg", false), 5);
        assert_eq!(stem("a.tar.gz", false), 1);
        assert_eq!(stem("ü.txt", false), 2);
        assert_eq!(stem("Makefile", false), 8);
        assert_eq!(stem(".bashrc", false), 7);
        assert_eq!(stem("v1.2", true), 4);
    }

    #[test]
    fn a_new_folder_gets_a_free_name() {
        let taken = |path: &Path| {
            ["/a/New folder", "/a/New folder (2)"]
                .iter()
                .any(|p| path == Path::new(p))
        };
        assert_eq!(
            new_folder(Path::new("/b"), taken),
            Path::new("/b/New folder")
        );
        assert_eq!(
            new_folder(Path::new("/a"), taken),
            Path::new("/a/New folder (3)")
        );
    }
}
