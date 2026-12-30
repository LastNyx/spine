//! Deleting for good, only ever in a Trash inside the test's own folder. A
//! marker file beside the Trash must be untouched after each test.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::fs::{Op, inject};
use super::purge::Purged;
use super::tests::{Temp, tree};
use super::trash::{Item, Trash};
use super::*;

const MARKER: &str = "keep me";

/// A Trash of its own: the temp folder is the home filesystem, and `drive`
/// below it counts as another. The marker lies beside the home Trash.
fn setup() -> (Temp, PathBuf, Trash) {
    let t = Temp::new();
    let root = fs::canonicalize(t.at("")).unwrap();
    fs::create_dir(root.join("drive")).unwrap();
    fs::create_dir(root.join("data")).unwrap();
    fs::write(root.join("data/marker"), MARKER).unwrap();
    let trash = Trash::new(
        root.join("data"),
        vec![root.clone(), root.join("drive")],
        fs::metadata("/proc/self").unwrap().uid(),
    );
    (t, root, trash)
}

fn intact(root: &Path) {
    assert_eq!(
        fs::read_to_string(root.join("data/marker")).unwrap(),
        MARKER
    );
}

/// Moves `path` to the Trash and answers the item it became.
fn trashed(trash: &Trash, path: &Path) -> Item {
    let out = trash.trash(path, &Control::default());
    assert!(out.error.is_none(), "{:?}", out.error);
    let mut found = trash.list().items.into_iter();
    found.find(|item| item.original == path).unwrap()
}

fn purge(trash: &Trash, items: &[Item]) -> Purged {
    trash.purge_items(items, &Control::default())
}

fn all_gone(purged: &Purged, items: &[Item]) {
    assert!(purged.kept.is_empty(), "{:?}", purged.kept);
    assert!(purged.cancelled.is_empty(), "{:?}", purged.cancelled);
    assert!(purged.untidy.is_empty(), "{:?}", purged.untidy);
    assert_eq!(purged.gone.len(), items.len());
    for item in items {
        assert!(fs::symlink_metadata(&item.file).is_err(), "{item:?}");
        assert!(fs::symlink_metadata(&item.info).is_err(), "{item:?}");
    }
}

/// Still listed, with its info.
fn still_listed(trash: &Trash, item: &Item) {
    assert!(fs::symlink_metadata(&item.file).is_ok(), "{item:?}");
    assert!(item.info.is_file(), "{item:?}");
    assert!(trash.list().items.iter().any(|now| now.file == item.file));
}

fn kept(purged: &Purged, why: &str) {
    assert!(purged.gone.is_empty(), "{purged:?}");
    assert_eq!(purged.kept.len(), 1, "{purged:?}");
    assert!(purged.kept[0].1.contains(why), "{}", purged.kept[0].1);
}

/// A folder outside the Trash with files that must stay.
fn outside(root: &Path) -> PathBuf {
    let folder = root.join("outside");
    fs::create_dir_all(folder.join("deeper")).unwrap();
    fs::write(folder.join("a"), "a").unwrap();
    fs::write(folder.join("deeper/b"), "b").unwrap();
    folder
}

#[test]
fn purge_a_file() {
    let (_t, root, trash) = setup();
    fs::write(root.join("a.txt"), "12345").unwrap();
    let items = [trashed(&trash, &root.join("a.txt"))];
    let control = Control::default();
    let purged = trash.purge_items(&items, &control);
    all_gone(&purged, &items);
    assert_eq!(purged.bytes, 5);
    let progress = control.progress();
    assert_eq!((progress.items_done, progress.items_total), (1, 1));
    assert_eq!((progress.bytes_done, progress.bytes_total), (5, 5));
    intact(&root);
}

#[test]
fn purge_a_folder_tree() {
    let (_t, root, trash) = setup();
    fs::create_dir_all(root.join("d/one/two")).unwrap();
    fs::create_dir(root.join("d/empty")).unwrap();
    fs::write(root.join("d/a"), "aa").unwrap();
    fs::write(root.join("d/one/b"), "bbb").unwrap();
    fs::write(root.join("d/one/two/c"), "cccc").unwrap();
    let items = [trashed(&trash, &root.join("d"))];
    let control = Control::default();
    let purged = trash.purge_items(&items, &control);
    all_gone(&purged, &items);
    assert_eq!(purged.bytes, 9);
    let progress = control.progress();
    assert_eq!((progress.bytes_done, progress.bytes_total), (9, 9));
    intact(&root);
}

#[test]
fn purge_a_read_only_folder_inside() {
    let (_t, root, trash) = setup();
    for (name, mode) in [("read", 0o500), ("none", 0o000), ("blind", 0o600)] {
        fs::create_dir_all(root.join("d").join(name).join("empty")).unwrap();
        fs::write(root.join("d").join(name).join("f"), "f").unwrap();
        let folder = root.join("d").join(name);
        fs::set_permissions(folder, Permissions::from_mode(mode)).unwrap();
    }
    fs::create_dir(root.join("d/shut")).unwrap();
    fs::set_permissions(root.join("d/shut"), Permissions::from_mode(0o000)).unwrap();
    let items = [trashed(&trash, &root.join("d"))];
    // Only now: a folder without write permission cannot be moved.
    fs::set_permissions(&items[0].file, Permissions::from_mode(0o500)).unwrap();
    let beside = fs::metadata(root.join("data")).unwrap().mode();
    let files = items[0].file.parent().unwrap().to_path_buf();
    let before = fs::metadata(&files).unwrap().mode();
    all_gone(&purge(&trash, &items), &items);
    assert_eq!(fs::metadata(&files).unwrap().mode(), before);
    assert_eq!(fs::metadata(root.join("data")).unwrap().mode(), beside);
    intact(&root);
}

#[test]
fn purge_removes_links_and_never_their_targets() {
    let (_t, root, trash) = setup();
    let target = outside(&root);
    let before = tree(&target);
    symlink(target.join("a"), root.join("to-file")).unwrap();
    symlink(&target, root.join("to-folder")).unwrap();
    fs::create_dir(root.join("d")).unwrap();
    symlink(&target, root.join("d/in")).unwrap();
    symlink(root.join("data/marker"), root.join("d/marker")).unwrap();
    let items = ["to-file", "to-folder", "d"].map(|name| trashed(&trash, &root.join(name)));
    all_gone(&purge(&trash, &items), &items);
    assert_eq!(tree(&target), before);
    intact(&root);
}

#[test]
fn purge_leaves_a_folder_replaced_by_a_link_since_the_listing() {
    let (_t, root, trash) = setup();
    let target = outside(&root);
    let before = tree(&target);
    fs::create_dir(root.join("d")).unwrap();
    let items = [trashed(&trash, &root.join("d"))];
    fs::remove_dir(&items[0].file).unwrap();
    symlink(&target, &items[0].file).unwrap();
    kept(&purge(&trash, &items), "changed since");
    still_listed(&trash, &items[0]);
    assert_eq!(tree(&target), before);
    intact(&root);
}

#[test]
fn purge_does_not_follow_a_folder_swapped_for_a_link_meanwhile() {
    let (_t, root, trash) = setup();
    let target = outside(&root);
    let before = tree(&target);
    fs::create_dir_all(root.join("d/sub")).unwrap();
    fs::write(root.join("d/a"), "a").unwrap();
    fs::write(root.join("d/sub/x"), "x").unwrap();
    let items = [trashed(&trash, &root.join("d"))];
    let (sub, aside) = (items[0].file.join("sub"), root.join("aside"));
    let (to, moved) = (target.clone(), aside.clone());
    // Just before `a` goes, which is before `sub` is opened.
    let _guard = inject::set(move |op, path| {
        if op == Op::Unlink && path.ends_with("a") {
            fs::rename(&sub, &moved).unwrap();
            symlink(&to, &sub).unwrap();
        }
        None
    });
    all_gone(&purge(&trash, &items), &items);
    assert_eq!(tree(&target), before);
    assert_eq!(fs::read_to_string(aside.join("x")).unwrap(), "x");
    intact(&root);
}

#[test]
fn purge_leaves_an_item_changed_since_the_listing() {
    let (_t, root, trash) = setup();
    fs::write(root.join("f"), "old").unwrap();
    fs::create_dir(root.join("d")).unwrap();
    let file = trashed(&trash, &root.join("f"));
    let folder = trashed(&trash, &root.join("d"));
    fs::write(&file.file, "another").unwrap();
    fs::write(folder.file.join("new"), "new").unwrap();
    // A time that differs whatever the clock of the filesystem did.
    let past = std::time::SystemTime::UNIX_EPOCH;
    File::open(&folder.file)
        .unwrap()
        .set_modified(past)
        .unwrap();
    let purged = purge(&trash, &[file.clone(), folder.clone()]);
    assert!(purged.gone.is_empty(), "{purged:?}");
    assert_eq!(purged.kept.len(), 2, "{purged:?}");
    still_listed(&trash, &file);
    still_listed(&trash, &folder);
    assert_eq!(fs::read_to_string(folder.file.join("new")).unwrap(), "new");
    intact(&root);
}

#[test]
fn purge_refuses_a_path_outside_files() {
    let (_t, root, trash) = setup();
    fs::write(root.join("f"), "f").unwrap();
    let item = trashed(&trash, &root.join("f"));
    let files = item.file.parent().unwrap().to_path_buf();
    // The same file by identity, so only its place can refuse it.
    let other = root.join("data/other");
    fs::hard_link(&item.file, &other).unwrap();
    let tampered = |file: PathBuf| {
        let mut bad = item.clone();
        bad.file = file;
        bad
    };
    for file in [
        other.clone(),
        files.join("../../other"),
        files.join(".."),
        files.clone(),
        files.join("f/.."),
        root.join("data/marker"),
    ] {
        kept(&purge(&trash, &[tampered(file)]), "not in a Trash folder");
    }
    let mut bad = item.clone();
    bad.info = root.join("data/marker");
    kept(&purge(&trash, &[bad]), "not the one beside it");
    assert_eq!(fs::read_to_string(&other).unwrap(), "f");
    still_listed(&trash, &item);
    intact(&root);
}

#[test]
fn purge_leaves_an_item_that_arrived_later() {
    let (_t, root, trash) = setup();
    fs::write(root.join("first"), "1").unwrap();
    let items = [trashed(&trash, &root.join("first"))];
    fs::write(root.join("later"), "2").unwrap();
    let later = trashed(&trash, &root.join("later"));
    all_gone(&purge(&trash, &items), &items);
    still_listed(&trash, &later);
    intact(&root);
}

#[test]
fn purge_on_a_drive() {
    let (_t, root, trash) = setup();
    fs::write(root.join("drive/marker"), MARKER).unwrap();
    fs::create_dir(root.join("drive/d")).unwrap();
    fs::write(root.join("drive/d/f"), "f").unwrap();
    let items = [trashed(&trash, &root.join("drive/d"))];
    assert!(items[0].file.starts_with(root.join("drive")));
    all_gone(&purge(&trash, &items), &items);
    let marker = fs::read_to_string(root.join("drive/marker")).unwrap();
    assert_eq!(marker, MARKER);
    intact(&root);
}

#[test]
fn purge_a_failure_halfway_keeps_the_trashinfo() {
    let (_t, root, trash) = setup();
    fs::create_dir(root.join("d")).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(root.join("d").join(name), name).unwrap();
    }
    fs::write(root.join("other"), "o").unwrap();
    let folder = trashed(&trash, &root.join("d"));
    let other = trashed(&trash, &root.join("other"));
    let _guard =
        inject::set(|op, path| (op == Op::Unlink && path.ends_with("b")).then_some(Errno::IO));
    let purged = purge(&trash, &[folder.clone(), other.clone()]);
    assert_eq!(purged.kept.len(), 1, "{purged:?}");
    assert_eq!(purged.gone.len(), 1, "{purged:?}");
    assert_eq!(purged.gone[0].file, other.file);
    assert_eq!(purged.bytes, 3);
    still_listed(&trash, &folder);
    assert!(folder.file.join("b").is_file());
    assert!(!folder.file.join("a").exists());
    assert!(!folder.file.join("c").exists());
    intact(&root);
}

#[test]
fn purge_cancel_between_two_removals() {
    let (_t, root, trash) = setup();
    fs::create_dir(root.join("d")).unwrap();
    fs::write(root.join("d/a"), "a").unwrap();
    fs::write(root.join("d/b"), "b").unwrap();
    fs::write(root.join("other"), "o").unwrap();
    let folder = trashed(&trash, &root.join("d"));
    let other = trashed(&trash, &root.join("other"));
    let control = Arc::new(Control::default());
    let cancel = control.clone();
    let _guard = inject::set(move |op, _| {
        if op == Op::Unlink {
            cancel.cancel();
        }
        None
    });
    let purged = trash.purge_items(&[folder.clone(), other.clone()], &control);
    assert!(purged.gone.is_empty(), "{purged:?}");
    assert!(purged.kept.is_empty(), "{purged:?}");
    assert_eq!(purged.cancelled.len(), 2, "{purged:?}");
    assert!(!folder.file.join("a").exists());
    assert!(folder.file.join("b").is_file());
    still_listed(&trash, &folder);
    still_listed(&trash, &other);
    intact(&root);
}

#[test]
fn purge_a_very_deep_tree() {
    let (_t, root, trash) = setup();
    fs::create_dir(root.join("deep")).unwrap();
    // Longer than a path may be, and deeper than files may be open.
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut at = File::open(root.join("deep")).unwrap();
    for _ in 0..3000 {
        rustix::fs::mkdirat(&at, "d", Mode::RWXU).unwrap();
        at = rustix::fs::openat(&at, "d", flags, Mode::empty())
            .unwrap()
            .into();
    }
    drop(at);
    let items = [trashed(&trash, &root.join("deep"))];
    all_gone(&purge(&trash, &items), &items);
    intact(&root);
}

#[test]
fn purge_names_that_are_not_utf8() {
    let (_t, root, trash) = setup();
    let folder = root.join(OsStr::from_bytes(b"\xff\xfe"));
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join(OsStr::from_bytes(b"\x80\n")), "x").unwrap();
    let items = [trashed(&trash, &folder)];
    all_gone(&purge(&trash, &items), &items);
    intact(&root);
}

#[test]
fn purge_hard_links_keep_the_other_name() {
    let (_t, root, trash) = setup();
    let other = root.join("other");
    fs::write(&other, "shared").unwrap();
    fs::create_dir(root.join("d")).unwrap();
    fs::hard_link(&other, root.join("d/in")).unwrap();
    fs::hard_link(&other, root.join("f")).unwrap();
    let items = ["d", "f"].map(|name| trashed(&trash, &root.join(name)));
    let purged = purge(&trash, &items);
    all_gone(&purged, &items);
    assert_eq!(purged.bytes, 0);
    assert_eq!(fs::read_to_string(&other).unwrap(), "shared");
    intact(&root);
}
