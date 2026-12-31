//! "Extract here". The names in an archive come from strangers, so none is used
//! to write: `bsdtar` runs in the box of `sandbox` with one folder of ours, the
//! staging folder beside the archive, as all it can change. What it left there
//! is made harmless and renamed into place, replacing nothing.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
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
use crate::sandbox::{self, Cancel, Stop};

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
/// What `bsdtar` asks on a locked entry, again and again until it is right.
const PROMPT: &[u8] = b"Enter passphrase:";
/// The most bytes `bsdtar` reads of an answer.
const ANSWER: usize = 1023;
const WRONG: &str = "That password does not open it.";
const DAMAGED: &str = "That password does not open it, or the archive is damaged.";
/// The most that is read of the central directory of a ZIP, so that with its
/// end it stays below 64 MB.
const DIRECTORY: u64 = 63 << 20;

/// A password as typed. It has no `Debug`, `Display` or `Clone`, goes only to
/// the stdin of the unpacker, and is overwritten when dropped.
pub struct Secret(Vec<u8>);

impl Secret {
    /// `None` for one that cannot be handed over: with a line break or a NUL,
    /// or longer than `bsdtar` reads.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(typed: String) -> Option<Secret> {
        // The same buffer, not a copy of it.
        let secret = Secret(typed.into_bytes());
        let fits =
            secret.0.len() <= ANSWER && !secret.0.iter().any(|b| matches!(b, b'\n' | b'\r' | 0));
        fits.then_some(secret)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // What was typed and taken back again lies past the length.
        let room = self.0.capacity();
        self.0.resize(room, 0);
        self.0.fill(0);
        // So that the writes are not left out as never read.
        std::hint::black_box(self.0.as_slice());
    }
}

/// How an archive is locked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lock {
    /// A ZIP, which a password may open.
    Zip,
    SevenZip,
    Rar,
}

impl Lock {
    /// Why it cannot be opened at all, if it cannot.
    pub fn refusal(self) -> Option<&'static str> {
        match self {
            Lock::Zip => None,
            Lock::SevenZip => Some("Spine can't open locked 7z archives yet."),
            Lock::Rar => Some("Spine can't open locked RAR archives yet."),
        }
    }

    /// The kind of `archive` by how it starts, if it is one whose locked
    /// archives cannot be opened.
    pub fn foreign(archive: &Path) -> Option<Lock> {
        let mut start = [0; 6];
        File::open(archive)
            .and_then(|mut file| file.read_exact(&mut start))
            .ok()?;
        match &start {
            [b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c] => Some(Lock::SevenZip),
            [b'R', b'a', b'r', b'!', 0x1a, 0x07] => Some(Lock::Rar),
            _ => None,
        }
    }
}

/// Whether a complaint of `bsdtar` says that something is locked.
pub fn says_locked(complaint: &str) -> bool {
    let said = complaint.to_ascii_lowercase();
    [
        "incorrect passphrase",
        "passphrase required",
        "encrypted, but currently not supported",
        "encrypted data is not currently supported",
        "encryption support unavailable",
        "encryption is not supported",
    ]
    .iter()
    .any(|words| said.contains(words))
}

fn number<const N: usize>(bytes: &[u8], at: usize) -> u64 {
    let mut all = [0; 8];
    all[..N].copy_from_slice(&bytes[at..at + N]);
    u64::from_le_bytes(all)
}

/// `N` bytes at `at`, if they are there and start with `mark`.
fn marked<const N: usize>(file: &mut (impl Read + Seek), at: u64, mark: &[u8]) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    bytes.starts_with(mark).then_some(bytes)
}

/// Where the central directory of a ZIP starts, and the bytes it claims. The
/// file is a stranger's: nothing in it is trusted.
fn directory(file: &mut (impl Read + Seek)) -> Option<(u64, u64)> {
    let length = file.seek(SeekFrom::End(0)).ok()?;
    // The end record, with the longest comment it can have.
    let mut tail = vec![0; length.min(22 + 0xffff) as usize];
    let before = length - tail.len() as u64;
    file.seek(SeekFrom::Start(before)).ok()?;
    file.read_exact(&mut tail).ok()?;
    let at = (0..=tail.len().checked_sub(22)?).rev().find(|&at| {
        tail[at..].starts_with(b"PK\x05\x06")
            && at + 22 + number::<2>(&tail, at + 20) as usize <= tail.len()
    })?;
    let mut end = before + at as u64;
    let entries = number::<2>(&tail, at + 10);
    let mut size = number::<4>(&tail, at + 12);
    let mut offset = number::<4>(&tail, at + 16);
    let large = entries == 0xffff || size == 0xffff_ffff || offset == 0xffff_ffff;
    if large
        && let Some(found) = end.checked_sub(20)
        && let Some(locator) = marked::<20>(file, found, b"PK\x06\x07")
    {
        end = number::<8>(&locator, 8);
        let record = marked::<56>(file, end, b"PK\x06\x06")?;
        size = number::<8>(&record, 40);
        offset = number::<8>(&record, 48);
    }
    // With something in front of the archive, only the distance from the end
    // still holds.
    let start = [Some(offset), end.checked_sub(size)]
        .into_iter()
        .flatten()
        .find(|&start| marked::<4>(file, start, b"PK\x01\x02").is_some())?;
    Some((start, size))
}

/// Whether an entry in the central directory of a ZIP has bit 0 of its flags,
/// which says that it is encrypted.
pub(super) fn zip_locked(file: &mut (impl Read + Seek)) -> bool {
    let Some((start, size)) = directory(file) else {
        return false;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut rest = file.take(size.min(DIRECTORY));
    let mut header = [0; 46];
    while rest.read_exact(&mut header).is_ok() && header.starts_with(b"PK\x01\x02") {
        if header[8] & 1 != 0 {
            return true;
        }
        // The name, the extra field and the comment.
        let skip = [28, 30, 32]
            .iter()
            .map(|&at| number::<2>(&header, at))
            .sum();
        if io::copy(&mut (&mut rest).take(skip), &mut io::sink()).is_err() {
            break;
        }
    }
    false
}

/// Whether `bsdtar` cannot read the first data of a 7z or RAR for a lock. It
/// is stopped as soon as it prints anything of it.
fn refuses(archive: &Path, cancel: &Cancel) -> bool {
    let args = ["LC_ALL=C.UTF-8", "bsdtar", "-xOf", sandbox::INPUT];
    let deadline = Instant::now() + LISTING;
    let mut said = Vec::new();
    let mut locked = false;
    // However it ends, what was heard by then is the answer.
    let _ = sandbox::run_long(
        "env",
        &args,
        archive,
        None,
        None,
        &mut |complaint, chunk| {
            if !complaint {
                return Err(());
            }
            said.extend_from_slice(&chunk[..chunk.len().min(LINE - said.len())]);
            locked = says_locked(&String::from_utf8_lossy(&said));
            if locked || said.len() >= LINE {
                return Err(());
            }
            Ok(())
        },
        &mut || {
            if cancel.is_cancelled() || Instant::now() > deadline {
                return Err(());
            }
            Ok(())
        },
    );
    locked
}

/// How `archive` is locked, as far as that is known before unpacking it: a
/// ZIP by its central directory, a 7z or RAR by its first data. Blocks: not
/// for the UI thread.
#[cfg_attr(not(test), allow(dead_code))]
pub fn lock_of(archive: &Path, cancel: &Cancel) -> Option<Lock> {
    // Opening a pipe would wait for its other end.
    if !fs::metadata(archive).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    if let Some(kind) = Lock::foreign(archive) {
        return refuses(archive, cancel).then_some(kind);
    }
    let mut file = BufReader::new(File::open(archive).ok()?);
    let named = archive
        .extension()
        .is_some_and(|ending| ending.eq_ignore_ascii_case("zip"));
    let mut start = [0; 2];
    // Another archive may end with a ZIP that it holds.
    if !named && (file.read_exact(&mut start).is_err() || &start != b"PK") {
        return None;
    }
    zip_locked(&mut file).then_some(Lock::Zip)
}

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
    /// There is a password to answer with.
    typed: bool,
    /// It was asked for, so something is locked.
    asked: bool,
    /// Told that it is not the one.
    wrong: bool,
}

impl Complaints {
    fn hear(&mut self, chunk: &[u8]) -> Result<(), Error> {
        for &byte in chunk {
            if byte == b'\n' {
                self.end_line();
            } else if self.line.len() < LINE {
                self.line.push(byte);
                // It asks again and again, with no one there to answer: once
                // is answered by the password, if there is one.
                if byte == b':' && self.line.ends_with(PROMPT) {
                    if !self.typed {
                        return password();
                    }
                    if self.asked {
                        return refuse(WRONG);
                    }
                    self.asked = true;
                    // It ends in no newline: what follows is a line of its own.
                    self.line.truncate(self.line.len() - PROMPT.len());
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
        self.locked |= says_locked(line);
        let lower = line.to_ascii_lowercase();
        self.wrong |=
            lower.contains("incorrect passphrase") || lower.contains("passphrase required");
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
/// `asked` is set when the archive asked for the `secret`.
fn extract(
    archive: &Path,
    staging: &Path,
    secret: Option<&Secret>,
    asked: &mut bool,
    control: &Control,
) -> Result<Option<String>, Error> {
    let args = ["LC_ALL=C.UTF-8", "bsdtar", "-xf", sandbox::INPUT];
    let mut heard = Complaints {
        typed: secret.is_some(),
        ..Complaints::default()
    };
    let mut told = 0u64;
    let mut looked = Instant::now();
    let ended = sandbox::run_long(
        "env",
        &args,
        archive,
        Some(staging),
        secret.map(|secret| secret.0.as_slice()),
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
    *asked = heard.asked;
    let code = ended.map_err(stopped)?;
    heard.end_line();
    // It may have filled the disk and ended between two looks.
    room(staging, 0)?;
    if heard.full {
        return no_space();
    }
    if heard.locked {
        if let Some(why) = Lock::foreign(archive).and_then(Lock::refusal) {
            return refuse(why);
        }
        if secret.is_some() && heard.wrong {
            return refuse(WRONG);
        }
        return password();
    }
    // Some wrong passwords pass the first check of ZipCrypto, and only what is
    // read with them shows it. So nothing is kept of an archive that asked,
    // unless all that was left out points outside.
    let spoiled = heard.entries != heard.outside || heard.own.is_some();
    match code {
        Some(1) if heard.boxed => {
            let said: Vec<&str> = heard.reasons.iter().map(|(said, _)| &said[..]).collect();
            refuse(&said.join("; "))
        }
        Some(0 | 1) if heard.asked && spoiled => refuse(DAMAGED),
        Some(0) => Ok(None),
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
    secret: Option<&Secret>,
    asked: &mut bool,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    let left_out = extract(archive, staging, secret, asked, control)?;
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

/// Unpacks `archive` beside itself, telling `out` of each entry made, and
/// `asked` whether the archive asked for the `secret`. Blocks, for as long as
/// the archive takes: not for the UI thread.
pub(super) fn unpack_into(
    archive: &Path,
    secret: Option<&Secret>,
    asked: &mut bool,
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
        fill(&archive, &staging, &held, secret, asked, control, out)
    });
    scrap(&staging, made, &mut out.problems);
    done
}

/// `unpack_into` as a step of its own, recorded in `journal`. Answers also
/// whether the `secret` was asked for.
pub fn unpack(
    archive: &Path,
    secret: Option<&Secret>,
    journal: Arc<Journal>,
    control: &Control,
) -> (Outcome, bool) {
    let mut out = Outcome {
        journal: Some(journal),
        ..Outcome::default()
    };
    let mut asked = false;
    out.begin("unpack", parent(archive));
    out.error = unpack_into(archive, secret, &mut asked, control, &mut out).err();
    out.close();
    (out, asked)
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
