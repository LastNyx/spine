//! "Extract here". The names in an archive come from strangers, so none is used
//! to write: `bsdtar` runs in the box of `sandbox` with one folder of ours, the
//! staging folder beside the archive, as all it can change. What it left there
//! is made harmless and renamed into place, replacing nothing.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{CWD, FlockOperation, OFlags, RenameFlags};
use rustix::io::Errno;

use super::fs::{Op, errno, failed, gate, lstat, parent, plain, sync_dir, temporary_name};
use super::journal::Journal;
use super::plan::space;
use super::trash::{NAME_MAX, numbered};
use super::{Change, Control, Error, Identity, Outcome, Problem, ProblemKind};
use crate::archive;
use crate::lock::Locked;
use crate::sandbox::{self, Stop};

const BSDTAR: &str = "/usr/bin/bsdtar";
/// Free space below which nothing is unpacked, or 5% of the disk if less.
const FLOOR: u64 = 1 << 30;
/// How long the listing may take that tells the claimed sizes.
const LISTING: Duration = Duration::from_secs(20);
/// What is read of that listing.
const LISTED: usize = 16 << 20;
/// How often the bytes that have reached the staging folder are added up.
const PROGRESS: Duration = Duration::from_millis(100);
/// Reasons told of the entries left out.
const REASONS: usize = 3;
/// How `bsdtar` ends the line on an entry that points out of the folder.
const OUTSIDE: &str = ": Path contains '..'";
/// What is kept of a line the program complains.
const LINE: usize = 4 << 10;

fn refuse<T>(why: &str) -> Result<T, Error> {
    Err(Error::Unpack(why.into()))
}

fn no_space<T>() -> Result<T, Error> {
    refuse("not enough space")
}

fn password<T>() -> Result<T, Error> {
    refuse("encrypted: it needs a password")
}

fn unreadable<T>() -> Result<T, Error> {
    refuse("not a readable archive")
}

/// Refuses when the disk of `folder` is nearly full, or `claimed` more bytes
/// would make it so.
fn room(folder: &Path, claimed: u64) -> Result<(), Error> {
    let found = rustix::fs::statvfs(folder).map_err(failed("measure", folder))?;
    let total = found.f_blocks.saturating_mul(found.f_frsize.max(1));
    let (free, _) = space(folder)?;
    // A filesystem that does not say how large it is cannot be watched.
    if total > 0 && free < FLOOR.min(total / 20).saturating_add(claimed) {
        return no_space();
    }
    Ok(())
}

fn stopped(stop: Stop<Error>) -> Error {
    match stop {
        Stop::Asked(error) => error,
        Stop::Box(error) => Error::Unpack(error.to_string()),
    }
}

/// The bytes the listing of the archive claims, as far as it can be read.
fn claimed(archive: &Path, control: &Control) -> Result<u64, Error> {
    let args = ["LC_ALL=C.UTF-8", "bsdtar", "-tvf", sandbox::INPUT];
    let deadline = Instant::now() + LISTING;
    let mut said = Vec::new();
    let mut late = false;
    let ended = sandbox::run_long(
        "env",
        &args,
        archive,
        None,
        &mut |complaint, chunk| {
            if !complaint && said.len() < LISTED {
                said.extend_from_slice(chunk);
            }
            Ok(())
        },
        &mut || {
            if control.is_cancelled() {
                return Err(Error::Cancelled);
            }
            late = Instant::now() > deadline;
            if late {
                return Err(Error::Cancelled);
            }
            Ok(())
        },
    );
    match ended {
        Ok(_) => {}
        // A listing that takes too long claims what it did by then.
        Err(Stop::Asked(Error::Cancelled)) if late => {}
        Err(stop) => return Err(stopped(stop)),
    }
    Ok(archive::claimed(&said))
}

/// What `bsdtar` complained: a line for each entry it did not write, and
/// lines of its own.
#[derive(Default)]
struct Complaints {
    line: Vec<u8>,
    entries: usize,
    /// What is told of the first entries, and whether it is a name that
    /// points outside the folder.
    reasons: Vec<(String, bool)>,
    /// Entries left out for such a name.
    outside: usize,
    own: Option<String>,
    full: bool,
    locked: bool,
    boxed: bool,
}

impl Complaints {
    fn hear(&mut self, chunk: &[u8]) -> Result<(), Error> {
        for &byte in chunk {
            if byte == b'\n' {
                self.end_line();
            } else if self.line.len() < LINE {
                self.line.push(byte);
                // It asks again and again, with no one there to answer.
                if byte == b':' && self.line.ends_with(b"Enter passphrase:") {
                    return password();
                }
            }
        }
        Ok(())
    }

    fn end_line(&mut self) {
        let line = String::from_utf8_lossy(&self.line).replace(char::is_control, " ");
        self.line.clear();
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        self.full |=
            line.contains("No space left on device") || line.contains("Disk quota exceeded");
        self.locked |= line.contains("incorrect passphrase")
            || line.contains("Incorrect passphrase")
            || line.contains("Passphrase required")
            || line.contains("is encrypted, but currently not supported");
        self.boxed |= line.starts_with("bwrap: ");
        // Its number for an error it has no number for says nothing.
        let line = line.strip_suffix(": Unknown error -1").unwrap_or(line);
        let cut = |text: &str| text.chars().take(200).collect::<String>();
        let short = || cut(line);
        if let Some(own) = line.strip_prefix("bsdtar: ") {
            // Neither says that something was left out.
            let note = own.starts_with("Removing leading") || own.starts_with("Error exit delayed");
            if !note {
                self.own.get_or_insert_with(short);
            }
            return;
        }
        self.entries += 1;
        let outside = line.strip_suffix(OUTSIDE);
        self.outside += usize::from(outside.is_some());
        if self.reasons.len() < REASONS {
            self.reasons.push(match outside {
                Some(name) => (cut(name), true),
                None => (short(), false),
            });
        }
    }

    /// What is told when part of the archive was unpacked.
    fn left_out(&self) -> Option<String> {
        // When that is why for all of them, it is said once for all.
        let all_outside = self.outside == self.entries;
        let reasons: Vec<String> = self
            .reasons
            .iter()
            .map(|(said, outside)| match outside {
                true if !all_outside => format!("{said}: its name points outside the folder"),
                _ => said.clone(),
            })
            .collect();
        let reasons = reasons.join("; ");
        match self.entries {
            0 => self
                .own
                .as_ref()
                .map(|why| format!("may not be whole: {why}")),
            1 if all_outside => Some(format!(
                "was extracted without 1 entry whose name points outside the folder: {reasons}"
            )),
            count if all_outside => Some(format!(
                "was extracted without {count} entries whose names point outside the folder: \
                 {reasons}"
            )),
            1 => Some(format!("was extracted without 1 entry: {reasons}")),
            count => Some(format!("was extracted without {count} entries: {reasons}")),
        }
    }
}

/// The bytes of regular files below `top`, as they are now.
fn staged(top: &Path) -> u64 {
    let mut sum = 0u64;
    let mut open = vec![top.to_path_buf()];
    while let Some(folder) = open.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                open.push(entry.path());
            } else if kind.is_file() {
                sum = sum.saturating_add(entry.metadata().map_or(0, |meta| meta.len()));
            }
        }
    }
    sum
}

/// Unpacks into `staging` and answers what is to be told of entries left out.
fn extract(archive: &Path, staging: &Path, control: &Control) -> Result<Option<String>, Error> {
    let args = ["LC_ALL=C.UTF-8", "bsdtar", "-xf", sandbox::INPUT];
    let mut heard = Complaints::default();
    let mut told = 0u64;
    let mut looked = Instant::now();
    let ended = sandbox::run_long(
        "env",
        &args,
        archive,
        Some(staging),
        &mut |complaint, chunk| {
            if complaint {
                heard.hear(chunk)?;
            }
            Ok(())
        },
        // Pause does not reach the program: it runs on, or is cancelled.
        &mut || {
            room(staging, 0)?;
            if control.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if looked.elapsed() >= PROGRESS {
                let now = staged(staging);
                if now > told {
                    control.add_bytes(now - told);
                    told = now;
                }
                looked = Instant::now();
            }
            Ok(())
        },
    );
    let code = ended.map_err(stopped)?;
    heard.end_line();
    // It may have filled the disk and ended between two looks.
    room(staging, 0)?;
    if heard.full {
        return no_space();
    }
    if heard.locked {
        return password();
    }
    match code {
        Some(0) => Ok(None),
        Some(1) if heard.boxed => {
            let said: Vec<&str> = heard.reasons.iter().map(|(said, _)| &said[..]).collect();
            refuse(&said.join("; "))
        }
        Some(1) => Ok(heard.left_out()),
        _ => refuse("the unpacker stopped unexpectedly"),
    }
}

/// Makes what was unpacked harmless: only files, folders and links stay, none
/// with a set-id or sticky bit, and every folder open to its owner. Links are
/// never followed. Answers all below `top` and `top` itself, each folder
/// before what is in it, by their paths from `top`.
fn tame(
    top: &Path,
    control: &Control,
    removed: &mut Vec<PathBuf>,
) -> Result<Vec<(PathBuf, bool)>, Error> {
    let mut kept = Vec::new();
    // No recursion: an archive may nest deeper than a stack is.
    let mut open = vec![PathBuf::new()];
    while let Some(inner) = open.pop() {
        control.checkpoint()?;
        let path = below(top, &inner);
        let meta = lstat(&path)?;
        let kind = meta.file_type();
        let mode = meta.mode() & 0o7777;
        let wanted = if kind.is_dir() {
            mode & 0o777 | 0o700
        } else {
            mode & 0o777
        };
        if !(kind.is_dir() || kind.is_file() || kind.is_symlink()) {
            gate(Op::Unlink, &path)
                .and_then(|()| fs::remove_file(&path))
                .map_err(failed("remove", &path))?;
            removed.push(inner);
            continue;
        }
        if !kind.is_symlink() && wanted != mode {
            gate(Op::SetAttr, &path)
                .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(wanted)))
                .map_err(failed("set the permissions of", &path))?;
        }
        if kind.is_dir() {
            let mut names = fs::read_dir(&path)
                .and_then(|entries| {
                    entries
                        .map(|entry| Ok(entry?.file_name()))
                        .collect::<io::Result<Vec<_>>>()
                })
                .map_err(failed("read", &path))?;
            names.sort();
            open.extend(
                names
                    .iter()
                    .rev()
                    .map(|name| below(&inner, Path::new(name))),
            );
        }
        kept.push((inner, kind.is_dir()));
    }
    Ok(kept)
}

/// `join`, which would end the path with a slash for an empty `inner`.
fn below(top: &Path, inner: &Path) -> PathBuf {
    if inner.as_os_str().is_empty() {
        top.into()
    } else {
        top.join(inner)
    }
}

/// The mode a new folder gets from this program, by its umask.
fn folder_mode() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let umask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .and_then(|umask| u32::from_str_radix(umask.trim(), 8).ok())
        .unwrap_or(0o077);
    0o777 & !umask | 0o700
}

/// Renames `from`, with all of `kept` in it, to the first free name made of
/// `wanted`, and records each as made.
fn place(
    from: &Path,
    folder: &Path,
    wanted: &OsStr,
    kept: &[(PathBuf, bool)],
    out: &mut Outcome,
) -> Result<PathBuf, Error> {
    for number in 1u32.. {
        let target = match number {
            1 => folder.join(wanted),
            _ => {
                let is_folder = kept.first().is_some_and(|top| top.1);
                let mark = format!(" ({number})");
                folder.join(numbered(wanted, is_folder, &mark, NAME_MAX))
            }
        };
        match fs::symlink_metadata(&target) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed("look at", &target)(error)),
        }
        let mut changes = Vec::with_capacity(kept.len());
        for (inner, is_folder) in kept {
            let id = Identity::of(&lstat(&below(from, inner))?);
            let path = below(&target, inner);
            changes.push(if *is_folder {
                Change::CreatedDir { path, id }
            } else {
                Change::Created {
                    from: None,
                    path,
                    id,
                }
            });
        }
        out.intend_all(&changes)?;
        let renamed = gate(Op::Rename, &target).and_then(|()| {
            Ok(rustix::fs::renameat_with(
                CWD,
                from,
                CWD,
                &target,
                RenameFlags::NOREPLACE,
            )?)
        });
        match renamed {
            Ok(()) => {
                out.done_all(changes)?;
                return Ok(target);
            }
            Err(error) => match errno(&error) {
                Some(Errno::EXIST) => {}
                Some(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
                    return Err(Error::NoAtomicPlace(target));
                }
                _ => return Err(failed("rename to", &target)(error)),
            },
        }
    }
    unreachable!("a free name is found or an error returned")
}

/// Removes the staging folder, if it is still where it was made.
fn scrap(staging: &Path, made: (u64, u64), problems: &mut Vec<Problem>) {
    let there = fs::symlink_metadata(staging)
        .is_ok_and(|meta| meta.is_dir() && (meta.dev(), meta.ino()) == made);
    if !there {
        return;
    }
    // Folders the archive shut must open again to be emptied.
    let mut open = vec![staging.to_path_buf()];
    while let Some(folder) = open.pop() {
        let _ = fs::set_permissions(&folder, fs::Permissions::from_mode(0o700));
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                open.push(entry.path());
            }
        }
    }
    if fs::remove_dir_all(staging).is_err() {
        problems.push(Problem {
            path: staging.into(),
            kind: ProblemKind::Leftover,
        });
    }
}

/// From the staging folder to the new entry beside the archive.
fn fill(
    archive: &Path,
    staging: &Path,
    held: &File,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    let left_out = extract(archive, staging, control)?;
    // The archive may have had a say about the staging folder itself.
    fs::set_permissions(staging, fs::Permissions::from_mode(0o700))
        .map_err(failed("set the permissions of", staging))?;
    let mut removed = Vec::new();
    let mut kept = tame(staging, control, &mut removed)?;
    // The first is staging; the tops are the others with one part.
    let mut tops = kept
        .iter()
        .filter(|(inner, _)| inner.components().count() == 1);
    let (first, second) = (tops.next().cloned(), tops.next().is_some());
    let Some((first, _)) = first else {
        return unreadable();
    };
    // One hidden thing is the archive's own: `.profile` from `x.tar` is not
    // what was packed but a hidden file in the folder, so it goes into `x`.
    let hidden = first.as_os_str().as_bytes().starts_with(b".");
    let into_folder = second || hidden;
    let (from, wanted) = if into_folder {
        (staging.to_path_buf(), archive::stem(archive))
    } else {
        kept.remove(0);
        for (inner, _) in &mut kept {
            *inner = inner.strip_prefix(&first).unwrap_or(inner).into();
        }
        (staging.join(&first), first.clone().into_os_string())
    };
    gate(Op::Sync, staging)
        .and_then(|()| Ok(rustix::fs::syncfs(held)?))
        .map_err(failed("sync", staging))?;
    control.checkpoint()?;
    let folder = parent(archive);
    let target = place(&from, folder, &wanted, &kept, out)?;
    if into_folder {
        // Ours alone until it was in place.
        let mode = fs::Permissions::from_mode(folder_mode());
        fs::set_permissions(&target, mode).map_err(failed("set the permissions of", &target))?;
    }
    // Where each is now: what was in staging has lost the name of its top.
    for inner in removed {
        let inner = if into_folder {
            &inner
        } else {
            inner.strip_prefix(&first).unwrap_or(&inner)
        };
        out.problems.push(Problem {
            path: below(&target, inner),
            kind: ProblemKind::Skipped,
        });
    }
    if let Some(what) = left_out {
        out.problems.push(Problem {
            path: archive.into(),
            kind: ProblemKind::LeftOut(what),
        });
    }
    sync_dir(folder)
}

/// Unpacks `archive` beside itself, telling `out` of each entry made. Blocks,
/// for as long as the archive takes: not for the UI thread.
pub(super) fn unpack_into(
    archive: &Path,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    control.checkpoint()?;
    let archive = std::path::absolute(plain(archive)).map_err(failed("open", archive))?;
    if !fs::metadata(&archive)
        .map_err(failed("open", &archive))?
        .is_file()
    {
        return unreadable();
    }
    if !Path::new(BSDTAR).exists() {
        return refuse("bsdtar is not installed");
    }
    if !Path::new(sandbox::BWRAP).exists() {
        return refuse("bwrap is not installed");
    }
    let folder = parent(&archive);
    let asked = claimed(&archive, control)?;
    // The total is what the listing claims; a listing that claims nothing
    // leaves the step open-ended.
    control.expect(0, asked);
    room(folder, asked)?;
    let staging = temporary_name(folder);
    gate(Op::Mkdir, &staging)
        .and_then(|()| fs::DirBuilder::new().mode(0o700).create(&staging))
        .map_err(failed("create a folder in", folder))?;
    let made = lstat(&staging)?;
    let made = (made.dev(), made.ino());
    // Nothing from here on may return before `scrap`.
    let flags = (OFlags::NOFOLLOW | OFlags::DIRECTORY).bits() as i32;
    let held = File::options()
        .read(true)
        .custom_flags(flags)
        .open(&staging)
        .map(Locked::new)
        .map_err(failed("open", &staging));
    let done = held.and_then(|held| {
        // Held while we live, so that `leftovers` passes over it. Some
        // filesystems have no locks, and the folder is as good without.
        let _ = rustix::fs::flock(&*held, FlockOperation::NonBlockingLockExclusive);
        fill(&archive, &staging, &held, control, out)
    });
    scrap(&staging, made, &mut out.problems);
    done
}

/// `unpack_into` as a step of its own, recorded in `journal`.
pub fn unpack(archive: &Path, journal: Arc<Journal>, control: &Control) -> Outcome {
    let mut out = Outcome {
        journal: Some(journal),
        ..Outcome::default()
    };
    out.begin("unpack", parent(archive));
    out.error = unpack_into(archive, control, &mut out).err();
    out.close();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(said: &[u8]) -> String {
        let mut heard = Complaints::default();
        heard.hear(said).unwrap();
        heard.left_out().unwrap()
    }

    #[test]
    fn unpack_says_plainly_that_a_name_points_outside() {
        assert_eq!(
            told(b"../../keep/marker: Path contains '..': Unknown error -1\n"),
            "was extracted without 1 entry whose name points outside the folder: \
             ../../keep/marker"
        );
        assert_eq!(
            told(
                b"../a: Path contains '..': Unknown error -1\n\
                  ../b: Path contains '..': Unknown error -1\n"
            ),
            "was extracted without 2 entries whose names point outside the folder: ../a; ../b"
        );
    }

    #[test]
    fn unpack_keeps_bsdtars_words_for_other_reasons() {
        assert_eq!(
            told(b"out/mark: Cannot extract through symlink: Unknown error -1\n"),
            "was extracted without 1 entry: out/mark: Cannot extract through symlink"
        );
        assert_eq!(
            told(
                b"../x: Path contains '..': Unknown error -1\n\
                  hard: Can't create: No such file or directory\n"
            ),
            "was extracted without 2 entries: ../x: its name points outside the folder; \
             hard: Can't create: No such file or directory"
        );
    }
}
