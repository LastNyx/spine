//! Every Trash here is inside the test's own folder.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use rustix::io::Errno;

use super::fs::{Op, inject};
use super::tests::{Temp, tree};
use super::trash::{Item, Trash};
use super::*;

fn uid() -> u32 {
    fs::metadata("/proc/self").unwrap().uid()
}

/// A Trash of its own: the temp folder is the home filesystem, and `drive`
/// below it counts as another.
fn setup() -> (Temp, PathBuf, Trash) {
    let t = Temp::new();
    let root = fs::canonicalize(t.at("")).unwrap();
    fs::create_dir(root.join("drive")).unwrap();
    let trash = Trash::new(
        root.join("data"),
        vec![root.clone(), root.join("drive")],
        uid(),
    );
    (t, root, trash)
}

fn put(trash: &Trash, path: &Path) -> Outcome {
    trash.trash(path, &Control::default())
}

fn put_ok(trash: &Trash, path: &Path) {
    let out = put(trash, path);
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert!(matches!(&out.changes[..], [Change::Trashed { from, .. }] if from == path));
}

fn back(trash: &Trash, item: &Item) -> PathBuf {
    let out = trash.restore(item, &Control::default());
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    match out.changes.last() {
        Some(Change::Moved { path, .. }) => path.clone(),
        other => panic!("{other:?}"),
    }
}

fn items(trash: &Trash) -> Vec<Item> {
    let listing = trash.list();
    assert!(listing.unreadable.is_empty(), "{:?}", listing.unreadable);
    listing.items
}

/// The names in a folder, none where there is no folder.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn unavailable(out: &Outcome) {
    assert!(
        matches!(out.error, Some(Error::TrashUnavailable { .. })),
        "{out:?}"
    );
    assert!(out.changes.is_empty(), "{out:?}");
}

#[test]
fn odd_names_go_to_the_trash_and_come_back() {
    let (_t, root, trash) = setup();
    let odd: [&[u8]; 4] = [b"two words", b"100% %41", b"line\nbreak", b"\xff\xfe.txt"];
    for name in odd {
        let path = root.join(OsStr::from_bytes(name));
        fs::write(&path, name).unwrap();
        put_ok(&trash, &path);
        assert!(!path.exists());
    }
    let listed = items(&trash);
    assert_eq!(listed.len(), 4);
    for item in &listed {
        let info = fs::read_to_string(&item.info).unwrap();
        let lines: Vec<&str> = info.lines().collect();
        assert_eq!(lines.len(), 3, "{info:?}");
        assert_eq!(lines[0], "[Trash Info]");
        let path = lines[1].strip_prefix("Path=/").unwrap();
        assert!(path.is_ascii() && !path.contains(' '), "{path}");
        let date = lines[2].strip_prefix("DeletionDate=").unwrap();
        let shape: String = date
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        assert_eq!(shape, "0000-00-00T00:00:00");
        assert_eq!(back(&trash, item), item.original);
        let name = item.original.file_name().unwrap().as_bytes();
        assert_eq!(fs::read(&item.original).unwrap(), name);
        assert!(!item.info.exists());
    }
    assert!(items(&trash).is_empty());
}

#[test]
fn the_same_name_twice_keeps_both() {
    let (_t, root, trash) = setup();
    let path = root.join("a.txt");
    for text in ["one", "two"] {
        fs::write(&path, text).unwrap();
        put_ok(&trash, &path);
    }
    let files = root.join("data/Trash/files");
    assert_eq!(names(&files), ["a.2.txt", "a.txt"]);
    let mut listed = items(&trash);
    listed.sort_by_key(|item| item.file.clone());
    assert!(listed.iter().all(|item| item.original == path));
    assert_eq!(back(&trash, &listed[1]), path);
    assert_eq!(back(&trash, &listed[0]), root.join("a (2).txt"));
    assert_eq!(fs::read(&path).unwrap(), b"one");
    assert_eq!(fs::read(root.join("a (2).txt")).unwrap(), b"two");
}

#[test]
fn an_orphan_in_files_is_never_replaced() {
    let (_t, root, trash) = setup();
    fs::create_dir_all(root.join("data/Trash/files")).unwrap();
    fs::write(root.join("data/Trash/files/a"), "theirs").unwrap();
    fs::write(root.join("a"), "new").unwrap();
    put_ok(&trash, &root.join("a"));
    assert_eq!(
        fs::read(root.join("data/Trash/files/a")).unwrap(),
        b"theirs"
    );
    assert_eq!(fs::read(root.join("data/Trash/files/a.2")).unwrap(), b"new");
}

#[test]
fn a_very_long_name_fits() {
    let (_t, root, trash) = setup();
    let path = root.join("é".repeat(127));
    for _ in 0..2 {
        fs::write(&path, "x").unwrap();
        put_ok(&trash, &path);
    }
    fs::write(&path, "taken").unwrap();
    for item in items(&trash) {
        assert_eq!(item.original, path);
        assert_eq!(fs::read(back(&trash, &item)).unwrap(), b"x");
    }
    assert_eq!(fs::read(&path).unwrap(), b"taken");
}

#[test]
fn another_drive_has_its_own_trash_with_relative_paths() {
    let (_t, root, trash) = setup();
    let path = root.join("drive/some folder/f");
    fs::create_dir(root.join("drive/some folder")).unwrap();
    fs::write(&path, "x").unwrap();
    put_ok(&trash, &path);
    let own = root.join(format!("drive/.Trash-{}", uid()));
    assert_eq!(names(&own.join("files")), ["f"]);
    assert_eq!(fs::metadata(&own).unwrap().mode() & 0o777, 0o700);
    let info = fs::read_to_string(own.join("info/f.trashinfo")).unwrap();
    assert!(info.contains("\nPath=some%20folder/f\n"), "{info}");
    assert!(!root.join("data/Trash").exists());
    let listed = items(&trash);
    assert_eq!(listed[0].original, path);
    assert_eq!(back(&trash, &listed[0]), path);
}

#[test]
fn a_shared_trash_is_used_only_when_sticky_and_no_link() {
    for (sticky, linked) in [(true, false), (false, false), (true, true)] {
        let (_t, root, trash) = setup();
        let real = root.join(if linked { "drive/real" } else { "drive/.Trash" });
        fs::create_dir(&real).unwrap();
        let mode = if sticky { 0o1777 } else { 0o777 };
        fs::set_permissions(&real, Permissions::from_mode(mode)).unwrap();
        if linked {
            symlink(&real, root.join("drive/.Trash")).unwrap();
        }
        fs::write(root.join("drive/f"), "x").unwrap();
        put_ok(&trash, &root.join("drive/f"));
        let shared = real.join(uid().to_string());
        let own = root.join(format!("drive/.Trash-{}", uid()));
        if sticky && !linked {
            assert_eq!(names(&shared.join("files")), ["f"]);
            assert!(!own.exists());
        } else {
            assert_eq!(names(&own.join("files")), ["f"]);
            assert!(!shared.exists());
        }
        assert_eq!(back(&trash, &items(&trash)[0]), root.join("drive/f"));
    }
}

#[test]
fn with_no_trash_possible_the_file_stays() {
    // The name is taken by a file, by a link, or nothing can be made.
    for case in 0..3 {
        let (_t, root, trash) = setup();
        fs::create_dir(root.join("drive/sub")).unwrap();
        fs::write(root.join("drive/sub/f"), "x").unwrap();
        fs::create_dir(root.join("elsewhere")).unwrap();
        let own = root.join(format!("drive/.Trash-{}", uid()));
        match case {
            0 => fs::write(&own, "").unwrap(),
            1 => symlink(root.join("elsewhere"), &own).unwrap(),
            _ => fs::set_permissions(root.join("drive"), Permissions::from_mode(0o500)).unwrap(),
        }
        unavailable(&put(&trash, &root.join("drive/sub/f")));
        assert_eq!(fs::read(root.join("drive/sub/f")).unwrap(), b"x");
        assert!(names(&root.join("elsewhere")).is_empty());
    }
}

#[test]
fn a_rename_that_cannot_be_done_leaves_the_file_and_no_info() {
    // Another subvolume, or a filesystem without RENAME_NOREPLACE.
    for errno in [Errno::XDEV, Errno::INVAL, Errno::OPNOTSUPP] {
        let (_t, root, trash) = setup();
        fs::create_dir(root.join("big")).unwrap();
        fs::write(root.join("big/f"), "x").unwrap();
        let _hook = inject::set(move |op, _| (op == Op::Rename).then_some(errno));
        unavailable(&put(&trash, &root.join("big")));
        assert_eq!(fs::read(root.join("big/f")).unwrap(), b"x");
        assert!(names(&root.join("data/Trash/info")).is_empty());
        assert!(names(&root.join("data/Trash/files")).is_empty());
    }
}

#[test]
fn a_failing_system_call_never_loses_a_trashed_file() {
    const OPS: [Op; 6] = [
        Op::Mkdir,
        Op::Create,
        Op::Write,
        Op::Sync,
        Op::Rename,
        Op::Unlink,
    ];
    for restoring in [false, true] {
        for op in OPS {
            for nth in 0.. {
                let (_t, root, trash) = setup();
                fs::create_dir(root.join("d")).unwrap();
                fs::write(root.join("d/f"), "x").unwrap();
                if restoring {
                    put_ok(&trash, &root.join("d/f"));
                    fs::remove_dir(root.join("d")).unwrap();
                }
                let item = trash.list().items.pop();
                let seen = Rc::new(Cell::new(0));
                let fired = Rc::new(Cell::new(false));
                let (count, hit) = (seen.clone(), fired.clone());
                let hook = inject::set(move |now, _| {
                    if now != op || count.replace(count.get() + 1) != nth {
                        return None;
                    }
                    hit.set(true);
                    Some(Errno::IO)
                });
                let out = match &item {
                    Some(item) => trash.restore(item, &Control::default()),
                    None => put(&trash, &root.join("d/f")),
                };
                drop(hook);
                if !fired.get() {
                    break;
                }
                let case = format!("restoring={restoring} {op:?} #{nth}: {out:?}");
                assert!(
                    out.error.is_some() || !out.problems.is_empty(),
                    "silent: {case}"
                );
                let there = fs::read(root.join("d/f")).is_ok();
                let listed = trash.list().items;
                assert!(there != (listed.len() == 1), "lost or twice: {case}");
                if there && !restoring {
                    assert!(names(&root.join("data/Trash/info")).is_empty(), "{case}");
                }
                if !there {
                    assert_eq!(fs::read(&listed[0].file).unwrap(), b"x", "{case}");
                }
            }
        }
    }
}

#[test]
fn restore_makes_deleted_folders_again_and_keeps_a_taken_name() {
    let (_t, root, trash) = setup();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::write(root.join("a/b/.hidden"), "old").unwrap();
    put_ok(&trash, &root.join("a/b/.hidden"));
    fs::remove_dir(root.join("a/b")).unwrap();
    fs::remove_dir(root.join("a")).unwrap();
    let item = items(&trash).remove(0);
    let out = trash.restore(&item, &Control::default());
    assert!(out.error.is_none(), "{:?}", out.error);
    let made: Vec<&Path> = out.changes.iter().map(Change::path).collect();
    assert_eq!(
        made,
        [root.join("a"), root.join("a/b"), root.join("a/b/.hidden")]
    );

    // A folder comes back beside one that took its name, not into it.
    fs::create_dir(root.join("v1.0")).unwrap();
    fs::write(root.join("v1.0/mine"), "old").unwrap();
    put_ok(&trash, &root.join("v1.0"));
    fs::create_dir(root.join("v1.0")).unwrap();
    fs::create_dir(root.join("v1.0 (2)")).unwrap();
    let item = items(&trash).remove(0);
    assert_eq!(back(&trash, &item), root.join("v1.0 (3)"));
    assert_eq!(fs::read(root.join("v1.0 (3)/mine")).unwrap(), b"old");
    assert!(names(&root.join("v1.0")).is_empty());
    assert!(names(&root.join("v1.0 (2)")).is_empty());
}

#[test]
fn an_item_that_is_no_longer_the_listed_one_is_left_alone() {
    let (_t, root, trash) = setup();
    fs::write(root.join("f"), "x").unwrap();
    put_ok(&trash, &root.join("f"));
    let item = items(&trash).remove(0);
    fs::write(&item.file, "another").unwrap();
    let out = trash.restore(&item, &Control::default());
    assert!(out.error.is_some() && out.changes.is_empty(), "{out:?}");
    assert!(item.info.exists() && item.file.exists() && !root.join("f").exists());
}

#[test]
fn a_drive_cannot_send_a_file_outside_itself() {
    let (_t, root, trash) = setup();
    let own = root.join(format!("drive/.Trash-{}", uid()));
    fs::create_dir_all(own.join("files")).unwrap();
    fs::create_dir(own.join("info")).unwrap();
    fs::create_dir(root.join("outside")).unwrap();
    symlink(root.join("outside"), root.join("drive/way-out")).unwrap();
    let outside = root.join("outside/x");
    let paths = [
        ("up", "../outside/x".to_string()),
        ("absolute", outside.display().to_string()),
        ("linked", "way-out/new/x".to_string()),
        ("nul", "a%00b".to_string()),
    ];
    for (name, path) in &paths {
        fs::write(own.join("files").join(name), "x").unwrap();
        let info = format!("[Trash Info]\nPath={path}\nDeletionDate=2026-01-01T00:00:00\n");
        fs::write(own.join(format!("info/{name}.trashinfo")), info).unwrap();
    }
    let listing = trash.list();
    for item in &listing.items {
        let out = trash.restore(item, &Control::default());
        assert!(out.error.is_some() && out.changes.is_empty(), "{out:?}");
    }
    // Only the link is not seen in the text.
    assert_eq!(listing.items.len(), 1);
    assert_eq!(listing.unreadable.len(), 3);
    assert!(names(&root.join("outside")).is_empty());
    assert_eq!(names(&own.join("files")).len(), 4);
}

#[test]
fn an_info_without_its_file_is_not_listed() {
    let (_t, root, trash) = setup();
    fs::create_dir_all(root.join("data/Trash/info")).unwrap();
    fs::write(
        root.join("data/Trash/info/gone.trashinfo"),
        "[Trash Info]\nPath=/gone\nDeletionDate=2026-01-01T00:00:00\n",
    )
    .unwrap();
    assert!(items(&trash).is_empty());
}

#[test]
fn links_go_as_links() {
    let (_t, root, trash) = setup();
    fs::write(root.join("target"), "x").unwrap();
    symlink(root.join("target"), root.join("link")).unwrap();
    put_ok(&trash, &root.join("link"));
    assert!(root.join("target").exists());
    let item = items(&trash).remove(0);
    assert_eq!(item.original, root.join("link"));
    back(&trash, &item);
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        root.join("target")
    );
}

#[test]
fn the_trash_and_what_holds_it_or_a_mount_are_refused() {
    let (_t, root, trash) = setup();
    fs::write(root.join("f"), "x").unwrap();
    put_ok(&trash, &root.join("f"));
    fs::write(root.join("drive/g"), "x").unwrap();
    put_ok(&trash, &root.join("drive/g"));
    fs::create_dir(root.join("holder")).unwrap();
    let held = Trash::new(
        root.join("data"),
        vec![root.clone(), root.join("holder/mounted")],
        uid(),
    );
    let before = tree(&root);
    for path in [
        "data",
        "data/Trash",
        "data/Trash/files/f",
        "data/Trash/info",
    ] {
        let out = put(&trash, &root.join(path));
        assert!(out.error.is_some() && out.changes.is_empty(), "{out:?}");
    }
    let own = root.join(format!("drive/.Trash-{}", uid()));
    for path in [own.clone(), own.join("files/g"), root.join("drive")] {
        let out = put(&trash, &path);
        assert!(out.error.is_some() && out.changes.is_empty(), "{out:?}");
    }
    unavailable(&put(&held, &root.join("holder")));
    assert_eq!(tree(&root), before);
}

#[test]
fn a_cancelled_step_changes_nothing() {
    let (_t, root, trash) = setup();
    fs::write(root.join("f"), "x").unwrap();
    let control = Control::default();
    control.cancel();
    let out = trash.trash(&root.join("f"), &control);
    assert!(matches!(out.error, Some(Error::Cancelled)), "{out:?}");
    assert!(root.join("f").exists() && !root.join("data").exists());
}

/// `gio` with only the test's folders, and a bus of its own: the daemon on the
/// session bus would read the real Trash.
fn gio(root: &Path, args: &[&OsStr]) -> Option<std::process::Output> {
    let run = root.join("run");
    fs::create_dir_all(&run).unwrap();
    fs::set_permissions(&run, Permissions::from_mode(0o700)).unwrap();
    Command::new("dbus-run-session")
        .args(["--", "gio"])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", run)
        .env("GVFS_DISABLE_FUSE", "1")
        .output()
        .ok()
}

/// Needs no daemon: `gio` moves a file to the home Trash itself.
#[test]
fn what_gio_trashes_is_read_and_put_back() {
    let (_t, root, trash) = setup();
    let path = root.join("by gio 100%");
    fs::write(&path, "x").unwrap();
    let Some(out) = gio(&root, &["trash".as_ref(), path.as_os_str()]) else {
        eprintln!("skipped: no gio or dbus-run-session");
        return;
    };
    if !out.status.success() {
        eprintln!("skipped: {}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    let item = items(&trash).remove(0);
    assert_eq!(item.original, path);
    assert_eq!(back(&trash, &item), path);
    assert!(items(&trash).is_empty());
}

#[test]
fn gio_lists_and_restores_what_is_written() {
    let (_t, root, trash) = setup();
    let path = root.join("by spine 100%");
    fs::write(&path, "x").unwrap();
    put_ok(&trash, &path);
    let Some(out) = gio(&root, &["trash".as_ref(), "--list".as_ref()]) else {
        eprintln!("skipped: no gio or dbus-run-session");
        return;
    };
    // Listing is done by gvfs, which may not be installed.
    if !out.status.success() {
        eprintln!("skipped: {}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    let listed = String::from_utf8(out.stdout).unwrap();
    let wanted = path.to_str().unwrap();
    let uri = listed
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(_, original)| *original == wanted)
        .unwrap_or_else(|| panic!("not listed: {listed:?}"))
        .0;
    let out = gio(
        &root,
        &["trash".as_ref(), "--restore".as_ref(), uri.as_ref()],
    )
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(&path).unwrap(), b"x");
}
