use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use rustix::io::Errno;

use super::fs::{self as ops, Op, inject, remove_moved_source};
use super::*;
use crate::lock::Locked;

/// A folder of the test's own, removed with it.
pub(super) struct Temp(PathBuf);

impl Temp {
    pub(super) fn under(base: &Path) -> Temp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("spine-ops-{}-{n}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Temp(dir)
    }

    pub(super) fn new() -> Temp {
        Temp::under(&std::env::temp_dir())
    }

    pub(super) fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

/// So that read-only folders can be removed again.
fn unlock(dir: &Path) {
    let _ = fs::set_permissions(dir, Permissions::from_mode(0o700));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            unlock(&entry.path());
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        unlock(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Every entry below `root` with what it holds.
pub(super) fn tree(root: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, String>) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        let name = path.strip_prefix(root).unwrap().to_path_buf();
        if meta.is_symlink() {
            out.insert(name, format!("link {:?}", fs::read_link(path).unwrap()));
        } else if meta.is_dir() {
            out.insert(name, format!("dir {:o}", meta.mode() & 0o7777));
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &entry.unwrap().path(), out);
            }
        } else {
            let data = fs::read(path).unwrap();
            out.insert(
                name,
                format!(
                    "file {:o} {}.{} {data:?}",
                    meta.mode() & 0o7777,
                    meta.mtime(),
                    meta.mtime_nsec()
                ),
            );
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn parts(dir: &Path) -> Vec<PathBuf> {
    tree(dir)
        .into_keys()
        .filter(|path| path.to_string_lossy().ends_with(".part"))
        .collect()
}

fn ok(outcome: Outcome) -> Outcome {
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome
}

fn has(outcome: &Outcome, path: &Path, wanted: impl Fn(&ProblemKind) -> bool) -> bool {
    outcome
        .problems
        .iter()
        .any(|p| p.path == path && wanted(&p.kind))
}

/// Answers `EXDEV` to the first rename, which makes a move take the long way.
fn other_filesystem() -> inject::Guard {
    let first = Cell::new(true);
    inject::set(move |op, _| (op == Op::Rename && first.replace(false)).then_some(Errno::XDEV))
}

fn old_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_789)
}

/// A small folder with every kind of entry that is copied.
fn sample(root: &Path) {
    fs::create_dir(root).unwrap();
    fs::write(root.join("a"), "alpha").unwrap();
    fs::set_permissions(root.join("a"), Permissions::from_mode(0o640)).unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/b"), vec![7u8; 10_000]).unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    symlink("a", root.join("link")).unwrap();
    File::options()
        .write(true)
        .open(root.join("a"))
        .unwrap()
        .set_modified(old_time())
        .unwrap();
}

#[test]
fn copies_a_tree_with_modes_times_and_attributes() {
    let t = Temp::new();
    sample(&t.at("src"));
    let tagged = rustix::fs::setxattr(
        t.at("src/a"),
        "user.spine",
        b"tag",
        rustix::fs::XattrFlags::empty(),
    )
    .is_ok();
    let control = Control::default();
    let out = ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(tree(&t.at("src")), tree(&t.at("dst")));
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert_eq!(out.changes.len(), 6);
    let progress = control.progress();
    assert_eq!(progress.items_done, progress.items_total);
    // A link counts the bytes of its path.
    assert_eq!(progress.bytes_done, 10_006);
    assert_eq!(progress.bytes_total, 10_006);
    assert_eq!(
        fs::metadata(t.at("dst/sub")).unwrap().modified().unwrap(),
        fs::metadata(t.at("src/sub")).unwrap().modified().unwrap()
    );
    if tagged {
        let mut value = [0u8; 8];
        let n = rustix::fs::getxattr(t.at("dst/a"), "user.spine", &mut value[..]).unwrap();
        assert_eq!(&value[..n], b"tag");
    }
}

#[test]
fn an_existing_target_is_never_replaced() {
    let t = Temp::new();
    fs::write(t.at("src"), "new").unwrap();
    fs::write(t.at("dst"), "old").unwrap();
    let control = Control::default();
    for out in [
        ops::copy_file(&t.at("src"), &t.at("dst"), &control),
        ops::copy_tree(&t.at("src"), &t.at("dst"), &control),
        ops::move_entry(&t.at("src"), &t.at("dst"), &control),
        ops::place_new(&t.at("dst"), &control, |_| Ok(())),
    ] {
        assert!(matches!(out.error, Some(Error::Exists(_))), "{out:?}");
        assert!(out.changes.is_empty());
    }
    assert_eq!(fs::read(t.at("dst")).unwrap(), b"old");
    assert_eq!(fs::read(t.at("src")).unwrap(), b"new");
    assert!(parts(&t.0).is_empty());
}

#[test]
fn a_target_that_appears_before_the_rename_is_untouched() {
    for cross in [false, true] {
        for moving in [false, true] {
            let t = Temp::new();
            fs::write(t.at("src"), "new").unwrap();
            let dst = t.at("dst");
            let first = Cell::new(cross && moving);
            let target = dst.clone();
            let _hook = inject::set(move |op, _| {
                if op != Op::Rename {
                    return None;
                }
                if first.replace(false) {
                    return Some(Errno::XDEV);
                }
                fs::write(&target, "theirs").unwrap();
                None
            });
            let control = Control::default();
            let out = if moving {
                ops::move_entry(&t.at("src"), &dst, &control)
            } else {
                ops::copy_file(&t.at("src"), &dst, &control)
            };
            assert!(matches!(out.error, Some(Error::Exists(_))), "{out:?}");
            assert_eq!(fs::read(&dst).unwrap(), b"theirs");
            assert_eq!(fs::read(t.at("src")).unwrap(), b"new");
            assert!(parts(&t.0).is_empty());
        }
    }
}

#[test]
fn without_rename_noreplace_a_link_places_the_file() {
    let t = Temp::new();
    fs::write(t.at("src"), "new").unwrap();
    let _hook = inject::set(|op, _| (op == Op::Rename).then_some(Errno::INVAL));
    let control = Control::default();
    ok(ops::copy_file(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(fs::read(t.at("dst")).unwrap(), b"new");
    assert_eq!(fs::metadata(t.at("dst")).unwrap().nlink(), 1);
    ok(ops::move_entry(&t.at("src"), &t.at("moved"), &control));
    assert_eq!(fs::read(t.at("moved")).unwrap(), b"new");
    assert!(!t.at("src").exists());
    assert!(parts(&t.0).is_empty());
}

#[test]
fn without_links_too_it_refuses() {
    let t = Temp::new();
    fs::write(t.at("src"), "new").unwrap();
    let _hook = inject::set(|op, _| match op {
        Op::Rename => Some(Errno::INVAL),
        Op::Link => Some(Errno::PERM),
        _ => None,
    });
    let control = Control::default();
    for out in [
        ops::copy_file(&t.at("src"), &t.at("dst"), &control),
        ops::move_entry(&t.at("src"), &t.at("dst"), &control),
    ] {
        assert!(
            matches!(out.error, Some(Error::NoAtomicPlace(_))),
            "{out:?}"
        );
    }
    assert!(!t.at("dst").exists());
    assert_eq!(fs::read(t.at("src")).unwrap(), b"new");
    assert!(parts(&t.0).is_empty());
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Copy,
    Move,
    MoveAcross,
}

/// Fails each system call in turn. Whatever fails, every file is complete in
/// the source or the target, a target is absent or complete, and a copy
/// leaves the source alone.
#[test]
fn a_failing_system_call_never_loses_or_halves_a_file() {
    const OPS: [Op; 13] = [
        Op::Create,
        Op::Reflink,
        Op::RangeCopy,
        Op::Read,
        Op::Write,
        Op::SetAttr,
        Op::Sync,
        Op::Rename,
        Op::Link,
        Op::Unlink,
        Op::Mkdir,
        Op::Rmdir,
        Op::Symlink,
    ];
    let mut failures = 0;
    for way in [Way::Copy, Way::Move, Way::MoveAcross] {
        // Without reflink and copy_file_range the bytes go through read and write.
        for plain in [false, true] {
            for op in OPS {
                for errno in [Errno::NOSPC, Errno::IO, Errno::ACCESS] {
                    for nth in 0.. {
                        // In memory where there is one: there are thousands
                        // of cases, and each syncs many times.
                        let t = if Path::new("/dev/shm").is_dir() {
                            Temp::under(Path::new("/dev/shm"))
                        } else {
                            Temp::new()
                        };
                        sample(&t.at("src"));
                        let before = tree(&t.at("src"));
                        let seen = Rc::new(Cell::new(0));
                        let fired = Rc::new(Cell::new(false));
                        let (count, hit) = (seen.clone(), fired.clone());
                        let first = Cell::new(way == Way::MoveAcross);
                        let hook = inject::set(move |now, _| {
                            if now == Op::Rename && first.replace(false) {
                                return Some(Errno::XDEV);
                            }
                            if now == op {
                                let n = count.replace(count.get() + 1);
                                if n == nth {
                                    hit.set(true);
                                    return Some(errno);
                                }
                            }
                            match now {
                                Op::Reflink if plain => Some(Errno::OPNOTSUPP),
                                Op::RangeCopy if plain => Some(Errno::NOSYS),
                                _ => None,
                            }
                        });
                        let control = Control::default();
                        let out = match way {
                            Way::Copy => ops::copy_tree(&t.at("src"), &t.at("dst"), &control),
                            _ => ops::move_entry(&t.at("src"), &t.at("dst"), &control),
                        };
                        drop(hook);
                        if !fired.get() {
                            ok(out);
                            break;
                        }
                        failures += 1;
                        let case = format!("{way:?} plain={plain} {op:?} {errno:?} #{nth}");
                        let (src, dst) = (tree(&t.at("src")), tree(&t.at("dst")));
                        for (name, holds) in &before {
                            if holds.starts_with("dir") {
                                continue;
                            }
                            let in_dst = dst.get(name);
                            // A mode or time that could not be set is told;
                            // the content must be whole all the same.
                            let told = out
                                .problems
                                .iter()
                                .any(|p| matches!(p.kind, ProblemKind::NotKept(_)));
                            let content = |text: &str| text.split_once('[').map(|c| c.1.to_owned());
                            assert!(
                                in_dst.is_none_or(|got| got == holds
                                    || (told
                                        && content(holds).is_some()
                                        && content(got) == content(holds))),
                                "half a file: {case} {name:?}"
                            );
                            let in_src = src.get(name) == Some(holds);
                            if way == Way::Copy {
                                assert!(in_src, "source changed: {case} {name:?}");
                            } else {
                                assert!(in_src || in_dst.is_some(), "lost: {case} {name:?}");
                            }
                        }
                        if op != Op::Unlink {
                            assert!(parts(&t.0).is_empty(), "left over: {case}");
                        }
                        // Reflink falls back; every other failure is told.
                        if op != Op::Reflink {
                            assert!(
                                out.error.is_some() || !out.problems.is_empty(),
                                "silent: {case}"
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(failures > 300, "{failures}");
}

#[test]
fn a_failure_halfway_returns_what_was_changed() {
    let t = Temp::new();
    sample(&t.at("src"));
    let _hook = inject::set(|op, path| {
        (op == Op::Create && path.parent().unwrap().ends_with("sub")).then_some(Errno::NOSPC)
    });
    let out = ops::copy_tree(&t.at("src"), &t.at("dst"), &Control::default());
    assert!(out.error.is_some());
    let made: Vec<&Path> = out.changes.iter().map(Change::path).collect();
    for name in tree(&t.at("dst")).keys() {
        let path = if name.as_os_str().is_empty() {
            t.at("dst")
        } else {
            t.at("dst").join(name)
        };
        assert!(made.contains(&path.as_path()), "{path:?} not told");
    }
}

#[test]
fn moves_a_tree_to_another_filesystem() {
    let here = Temp::new();
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() || fs::metadata(shm).unwrap().dev() == fs::metadata(&here.0).unwrap().dev() {
        eprintln!("skipped: the temp folder and /dev/shm are one filesystem");
        return;
    }
    let there = Temp::under(shm);
    for (from, to) in [(&here, &there), (&there, &here)] {
        sample(&from.at("tree"));
        let before = tree(&from.at("tree"));
        let control = Control::default();
        let out = ok(ops::move_entry(&from.at("tree"), &to.at("tree"), &control));
        assert_eq!(tree(&to.at("tree")), before);
        assert!(!from.at("tree").exists());
        assert!(out.problems.is_empty(), "{:?}", out.problems);
        let removed = out
            .changes
            .iter()
            .filter(|c| matches!(c, Change::RemovedSource { .. }))
            .count();
        assert_eq!(removed, 3);
        fs::remove_dir_all(to.at("tree")).unwrap();
    }
}

#[test]
fn links_are_copied_as_links() {
    let t = Temp::new();
    fs::create_dir(t.at("src")).unwrap();
    fs::create_dir(t.at("elsewhere")).unwrap();
    fs::write(t.at("elsewhere/big"), "x").unwrap();
    symlink(t.at("elsewhere"), t.at("src/folder")).unwrap();
    symlink("itself", t.at("src/itself")).unwrap();
    symlink("/nowhere-at-all", t.at("src/broken")).unwrap();
    let control = Control::default();
    ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(tree(&t.at("src")), tree(&t.at("dst")));
    ok(ops::copy_file(&t.at("src/itself"), &t.at("one"), &control));
    assert_eq!(fs::read_link(t.at("one")).unwrap(), Path::new("itself"));
    let _hook = other_filesystem();
    ok(ops::move_entry(
        &t.at("src/folder"),
        &t.at("moved"),
        &control,
    ));
    assert_eq!(fs::read_link(t.at("moved")).unwrap(), t.at("elsewhere"));
    assert_eq!(fs::read(t.at("elsewhere/big")).unwrap(), b"x");
}

#[test]
fn a_folder_never_goes_into_itself() {
    let t = Temp::new();
    sample(&t.at("src"));
    symlink(t.at("src/sub"), t.at("way-in")).unwrap();
    let before = tree(&t.0);
    let control = Control::default();
    for target in ["src/copy", "src/sub/copy", "way-in/copy"] {
        for out in [
            ops::copy_tree(&t.at("src"), &t.at(target), &control),
            ops::move_entry(&t.at("src"), &t.at(target), &control),
        ] {
            assert!(matches!(out.error, Some(Error::IntoItself(_))), "{out:?}");
        }
    }
    assert_eq!(tree(&t.0), before);
}

#[test]
fn hard_links_stay_together() {
    let t = Temp::new();
    fs::create_dir(t.at("src")).unwrap();
    fs::write(t.at("src/one"), "same").unwrap();
    fs::hard_link(t.at("src/one"), t.at("src/two")).unwrap();
    fs::write(t.at("outside"), "kept").unwrap();
    fs::hard_link(t.at("outside"), t.at("src/three")).unwrap();
    let ino = |path: &str| fs::metadata(t.at(path)).unwrap().ino();
    let control = Control::default();
    ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(ino("dst/one"), ino("dst/two"));
    assert_ne!(ino("dst/three"), ino("outside"));
    let _hook = other_filesystem();
    let out = ok(ops::move_entry(&t.at("src"), &t.at("moved"), &control));
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert_eq!(ino("moved/one"), ino("moved/two"));
    assert!(!t.at("src").exists());
    assert_eq!(fs::read(t.at("outside")).unwrap(), b"kept");
}

#[test]
fn sparse_files_stay_sparse() {
    for plain in [false, true] {
        let t = Temp::new();
        let file = File::create(t.at("src")).unwrap();
        file.set_len(64 << 20).unwrap();
        file.write_all_at(b"middle", 32 << 20).unwrap();
        file.sync_all().unwrap();
        let _hook = inject::set(move |op, _| match op {
            Op::Reflink => Some(Errno::OPNOTSUPP),
            Op::RangeCopy if plain => Some(Errno::NOSYS),
            _ => None,
        });
        let control = Control::default();
        ok(ops::copy_file(&t.at("src"), &t.at("dst"), &control));
        let meta = fs::metadata(t.at("dst")).unwrap();
        assert_eq!(meta.len(), 64 << 20);
        assert!(meta.blocks() * 512 < 8 << 20, "{}", meta.blocks());
        assert!(fs::read(t.at("dst")).unwrap() == fs::read(t.at("src")).unwrap());
        assert_eq!(control.progress().bytes_done, 64 << 20);
    }
}

#[test]
fn read_only_folders() {
    let t = Temp::new();
    fs::create_dir(t.at("src")).unwrap();
    fs::write(t.at("src/f"), "data").unwrap();
    fs::set_permissions(t.at("src"), Permissions::from_mode(0o555)).unwrap();
    let control = Control::default();
    ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(tree(&t.at("src")), tree(&t.at("dst")));
    // Nothing can be taken out of it: the file is then in both places.
    let _hook = other_filesystem();
    let out = ops::move_entry(&t.at("src/f"), &t.at("moved"), &control);
    assert!(out.error.is_some(), "{out:?}");
    assert_eq!(fs::read(t.at("src/f")).unwrap(), b"data");
    assert_eq!(fs::read(t.at("moved")).unwrap(), b"data");
    // And nothing goes into it.
    fs::write(t.at("new"), "x").unwrap();
    let out = ops::copy_file(&t.at("new"), &t.at("src/new"), &control);
    assert!(out.error.is_some() && !t.at("src/new").exists());
}

#[test]
fn names_that_are_not_utf8_and_an_empty_folder() {
    let t = Temp::new();
    let odd = OsStr::from_bytes(b"\xff\xfe odd\n%");
    fs::create_dir(t.at("src")).unwrap();
    fs::write(t.at("src").join(odd), "x").unwrap();
    fs::create_dir(t.at("src/empty")).unwrap();
    let control = Control::default();
    ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(tree(&t.at("src")), tree(&t.at("dst")));
    let _hook = other_filesystem();
    ok(ops::move_entry(
        &t.at("src/empty"),
        &t.at("moved"),
        &control,
    ));
    assert!(t.at("moved").is_dir() && !t.at("src/empty").exists());
}

#[test]
fn special_files_are_skipped_and_reported() {
    let t = Temp::new();
    fs::create_dir(t.at("src")).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        t.at("src/pipe"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(t.at("src/socket")).unwrap();
    fs::write(t.at("src/f"), "x").unwrap();
    let control = Control::default();
    let out = ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    for name in ["src/pipe", "src/socket"] {
        assert!(has(&out, &t.at(name), |k| *k == ProblemKind::Skipped));
    }
    assert!(!t.at("dst/pipe").exists());
    let _hook = other_filesystem();
    let out = ok(ops::move_entry(&t.at("src"), &t.at("moved"), &control));
    assert!(t.at("src/pipe").exists() && t.at("moved/f").exists());
    assert!(has(&out, &t.at("src"), |k| matches!(
        k,
        ProblemKind::SourceKept(_)
    )));
}

#[test]
fn a_source_that_changes_while_copied_is_reported() {
    for plain in [false, true] {
        for moving in [false, true] {
            let t = Temp::new();
            fs::write(t.at("src"), vec![1u8; 4096]).unwrap();
            let source = t.at("src");
            let first = Cell::new(moving);
            let _hook = inject::set(move |op, _| {
                if op == Op::Rename && first.replace(false) {
                    return Some(Errno::XDEV);
                }
                if op == Op::Sync || (plain && op == Op::Write) || (!plain && op == Op::Reflink) {
                    let mut file = File::options().append(true).open(&source).unwrap();
                    file.write_all(b"more").unwrap();
                }
                match op {
                    Op::Reflink if plain => Some(Errno::OPNOTSUPP),
                    Op::RangeCopy if plain => Some(Errno::NOSYS),
                    _ => None,
                }
            });
            let control = Control::default();
            let out = if moving {
                ops::move_entry(&t.at("src"), &t.at("dst"), &control)
            } else {
                ops::copy_file(&t.at("src"), &t.at("dst"), &control)
            };
            assert!(
                has(&out, &t.at("src"), |k| *k == ProblemKind::SourceChanged),
                "{out:?}"
            );
            assert!(t.at("src").exists() && !t.at("dst").exists());
            assert!(parts(&t.0).is_empty());
        }
    }
}

#[test]
fn the_one_unlink_wants_a_complete_copy_and_an_unchanged_source() {
    let t = Temp::new();
    fs::write(t.at("src"), "data").unwrap();
    let seen = fs::symlink_metadata(t.at("src")).unwrap();
    let refused = |copy: &str| {
        assert!(remove_moved_source(&t.at("src"), &seen, &t.at(copy)).is_err());
        assert!(t.at("src").exists());
    };
    refused("absent");
    fs::write(t.at("short"), "da").unwrap();
    refused("short");
    fs::create_dir(t.at("folder")).unwrap();
    refused("folder");
    symlink(t.at("src"), t.at("link")).unwrap();
    refused("link");
    // The source itself under another name is no copy.
    refused("src");
    fs::write(t.at("good"), "data").unwrap();
    fs::write(t.at("src"), "DATA").unwrap();
    File::options()
        .write(true)
        .open(t.at("src"))
        .unwrap()
        .set_modified(old_time())
        .unwrap();
    refused("good");
    let seen = fs::symlink_metadata(t.at("src")).unwrap();
    remove_moved_source(&t.at("src"), &seen, &t.at("good")).unwrap();
    assert!(!t.at("src").exists() && t.at("good").exists());
}

#[test]
fn cancel_stops_and_leaves_whole_files() {
    let t = Temp::new();
    sample(&t.at("src"));
    let control = Arc::new(Control::default());
    let cancel = control.clone();
    let _hook = inject::set(move |op, path| {
        if op == Op::Create && path.parent().unwrap().ends_with("sub") {
            cancel.cancel();
        }
        None
    });
    let out = ops::copy_tree(&t.at("src"), &t.at("dst"), &control);
    assert!(matches!(out.error, Some(Error::Cancelled)), "{out:?}");
    assert!(!out.changes.is_empty());
    assert!(!t.at("dst/sub/b").exists());
    assert!(parts(&t.0).is_empty());
}

#[test]
fn pause_holds_the_work_until_resumed_or_cancelled() {
    for resume in [true, false] {
        let t = Temp::new();
        fs::write(t.at("src"), "x").unwrap();
        let control = Control::default();
        control.pause();
        let (src, dst) = (t.at("src"), t.at("dst"));
        std::thread::scope(|scope| {
            let work = scope.spawn(|| ops::copy_file(&src, &dst, &control));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!work.is_finished() && !t.at("dst").exists());
            if resume {
                control.resume();
            } else {
                control.cancel();
            }
            let out = work.join().unwrap();
            assert_eq!(t.at("dst").exists(), resume, "{out:?}");
        });
    }
}

#[test]
fn leftovers_of_a_dead_process_are_listed_and_kept() {
    let t = Temp::new();
    fs::write(t.at(".spine-0123456789abcdef.part"), "half").unwrap();
    fs::write(t.at("other.part"), "theirs").unwrap();
    let held = t.at(".spine-fedcba9876543210.part");
    let file = Locked::new(File::create(&held).unwrap());
    rustix::fs::flock(&*file, rustix::fs::FlockOperation::LockExclusive).unwrap();
    assert_eq!(
        ops::leftovers(&t.0).unwrap(),
        [t.at(".spine-0123456789abcdef.part")]
    );
    drop(file);
    assert_eq!(ops::leftovers(&t.0).unwrap().len(), 2);
}

#[test]
fn lock_ends_of_a_copy_once_it_has_its_name() {
    let t = Temp::new();
    let (mut copy, mut held) = (None, false);
    let out = ops::place_new(&t.at("new"), &Control::default(), |file| {
        copy = Some(file.try_clone()?);
        held = ops::leftovers(&t.0)?.is_empty();
        Ok(())
    });
    assert!(out.error.is_none() && held, "{out:?}");
    let other = File::open(t.at("new")).unwrap();
    rustix::fs::flock(&other, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    drop(copy);
}

/// An access control list is an attribute too, and must arrive with the file.
#[test]
fn access_lists_are_kept_on_files_and_folders() {
    // user::, user:12345:, group::r-x, mask::, other::---
    let list = |all: u16| {
        let mut list = 2u32.to_le_bytes().to_vec();
        for (tag, rights, id) in [
            (1u16, all, u32::MAX),
            (2, all, 12345),
            (4, 5, u32::MAX),
            (0x10, all, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            list.extend(tag.to_le_bytes());
            list.extend(rights.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        list
    };
    const NAME: &str = "system.posix_acl_access";
    let t = Temp::new();
    fs::create_dir(t.at("src")).unwrap();
    fs::write(t.at("src/f"), "x").unwrap();
    let flags = rustix::fs::XattrFlags::empty();
    // The folder keeps its search bit, or nothing inside can be reached.
    for (path, all) in [("src", 7), ("src/f", 6)] {
        if let Err(error) = rustix::fs::setxattr(t.at(path), NAME, &list(all), flags) {
            eprintln!("skipped: no access control lists here: {error}");
            return;
        }
    }
    let read = |path: &str| {
        let mut value = [0u8; 128];
        let n = rustix::fs::getxattr(t.at(path), NAME, &mut value[..]).unwrap();
        value[..n].to_vec()
    };
    let control = Control::default();
    ok(ops::copy_tree(&t.at("src"), &t.at("dst"), &control));
    assert_eq!(read("dst"), read("src"));
    assert_eq!(read("dst/f"), read("src/f"));
}

/// Spec: `src/ops/` holds every call that changes files. That includes deleting
/// for good, in `ops/purge.rs`; nothing on the list below is allowed to.
#[test]
fn only_ops_the_caches_and_tests_change_files() {
    const CALLS: [&str; 24] = [
        "fs::rename",
        "renameat",
        "unlink",
        "remove_file",
        "remove_dir",
        "File::create",
        "File::options",
        "OpenOptions",
        "create_dir",
        "DirBuilder::",
        "fs::write",
        "fs::copy",
        "hard_link",
        "linkat",
        "fs::symlink(",
        "set_permissions",
        "set_len",
        "set_times",
        "ftruncate",
        "mkdirat",
        "mknodat",
        "chown",
        "chmod",
        "setxattr",
    ];
    // Spine's own files.
    const CACHES: [&str; 3] = ["preview_cache.rs", "index/store.rs", "log_file.rs"];
    const ALLOWED: [(&str, &str); 39] = [
        // Spine's own program, the one kept before it, the folder beside them
        // in which a new one is checked, and the updater's state files.
        ("update.rs", "DirBuilder::"),
        ("update.rs", "File::create"),
        ("update.rs", "File::options"),
        ("update.rs", "fs::copy"),
        ("update.rs", "fs::rename"),
        ("update.rs", "fs::write"),
        ("update.rs", "hard_link"),
        ("update.rs", "remove_dir"),
        ("update.rs", "set_permissions"),
        // Spine's own file that keeps the theme, in its state folder.
        ("theme.rs", "DirBuilder::"),
        ("theme.rs", "fs::write"),
        ("theme.rs", "fs::rename"),
        // Spine's own menu entry, written anew beside its place when asked to
        // be the default, and its note of the program folders opened in before.
        ("default_app.rs", "File::create"),
        ("default_app.rs", "fs::rename"),
        ("default_app.rs", "remove_file"),
        ("default_app.rs", "set_permissions"),
        // Spine's own file of the open tabs and its lock, in its state folder.
        ("kept_tabs.rs", "DirBuilder::"),
        ("kept_tabs.rs", "File::options"),
        ("kept_tabs.rs", "OpenOptions"),
        ("kept_tabs.rs", "fs::rename"),
        ("kept_tabs.rs", "remove_file"),
        // Spine's own file of the views of folders and its lock, there too.
        ("views.rs", "DirBuilder::"),
        ("views.rs", "File::options"),
        ("views.rs", "OpenOptions"),
        ("views.rs", "fs::rename"),
        ("views.rs", "remove_file"),
        // Spine's own file of the pinned folders and its lock, there too.
        ("pins.rs", "DirBuilder::"),
        ("pins.rs", "File::options"),
        ("pins.rs", "OpenOptions"),
        ("pins.rs", "fs::rename"),
        ("pins.rs", "remove_file"),
        // The sample folder of `--sample`, which it made itself.
        ("dnd.rs", "fs::write"),
        ("dnd.rs", "remove_dir"),
        ("dnd.rs", "DirBuilder::"),
        // A file in memory, never on a disk.
        ("open.rs", "ftruncate"),
        // Opened for reading only, which is checked below.
        ("open.rs", "OpenOptions"),
        ("preview.rs", "OpenOptions"),
        ("same.rs", "OpenOptions"),
        ("inside.rs", "OpenOptions"),
    ];
    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(files.len() > 15);
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(&root).unwrap().to_str().unwrap();
        if name.starts_with("ops/") || CACHES.contains(&name) {
            continue;
        }
        let text = fs::read_to_string(&file).unwrap();
        let code = text.split("#[cfg(test)]\nmod ").next().unwrap();
        let code = code.split("#[cfg(test)]\npub mod ").next().unwrap();
        for (number, line) in code.lines().enumerate() {
            let line = line.split("//").next().unwrap();
            let mut hit = CALLS
                .iter()
                .any(|&call| line.contains(call) && !ALLOWED.contains(&(name, call)));
            // `use std::fs::{rename, …}` would hide the path from the list.
            hit |= line.contains("fs::{")
                && ["rename", "write", "copy", "symlink"]
                    .iter()
                    .any(|word| line.contains(word));
            // Not the kept tabs, views or pins: each file and its lock are
            // written.
            if ALLOWED.contains(&(name, "OpenOptions"))
                && !["kept_tabs.rs", "views.rs", "pins.rs"].contains(&name)
            {
                hit |= [".write(", ".append(", ".create", ".truncate("]
                    .iter()
                    .any(|word| line.contains(word));
            }
            if hit {
                found.push(format!("{name}:{}: {line}", number + 1));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}
