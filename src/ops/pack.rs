//! "Compress…". `bsdtar` runs in the folder the picked items share and gets
//! their names on stdin, so that none is taken for an option or a pattern. It
//! writes to a temporary file of ours beside them, which is renamed into place,
//! replacing nothing. Also what the panel for it knows. No GPUI types.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

use rustix::fs::FlockOperation;

use super::fs::{Op, discard, failed, gate, parent, plain, put_in_place, sync_dir, temporary_name};
use super::journal::Journal;
use super::{Change, Control, Error, Identity, Outcome};
use crate::lock::Locked;
use crate::search::Line;
use crate::{listing, naming};

const BSDTAR: &str = "/usr/bin/bsdtar";
/// How often `bsdtar` is looked at while it runs.
const LOOK: Duration = Duration::from_millis(20);
/// What is kept of what it complains.
const SAID: u64 = 4 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Zip,
    TarZst,
}

impl Kind {
    pub fn ending(self) -> &'static str {
        match self {
            Kind::Zip => ".zip",
            Kind::TarZst => ".tar.zst",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Kind::Zip => "Opens on every system, Windows too.",
            Kind::TarZst => "Smaller and faster to make. Keeps Linux permissions and links.",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Kind::Zip => &["--format", "zip"],
            Kind::TarZst => &["--zstd", "--options", "zstd:threads=0"],
        }
    }
}

/// The folder all of `paths` are in, if it is one.
pub fn folder_of(paths: &[PathBuf]) -> Option<&Path> {
    let folder = paths.first()?.parent()?;
    paths
        .iter()
        .all(|path| path.parent() == Some(folder))
        .then_some(folder)
}

/// What the panel reads off the disk.
#[derive(Debug, Default)]
pub struct Seen {
    /// The bytes of each item, a folder with all in it.
    pub sizes: Vec<u64>,
    /// What the folder holds, for a name that is taken.
    pub taken: HashSet<OsString>,
}

/// The bytes of the regular files at and below `top`, as far as they can be
/// read. Links are not followed.
fn weigh(top: &Path, stop: &AtomicBool) -> u64 {
    let mut sum = 0u64;
    let mut open = vec![top.to_path_buf()];
    while let Some(path) = open.pop() {
        if stop.load(SeqCst) {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            sum = sum.saturating_add(meta.len());
        } else if meta.is_dir() {
            let entries = fs::read_dir(&path).into_iter().flatten().flatten();
            open.extend(entries.map(|entry| entry.path()));
        }
    }
    sum
}

/// Blocks: not for the UI thread.
pub fn look(paths: &[PathBuf], stop: &AtomicBool) -> Seen {
    let taken = folder_of(paths)
        .and_then(|folder| fs::read_dir(folder).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    Seen {
        sizes: paths.iter().map(|path| weigh(path, stop)).collect(),
        taken,
    }
}

/// Where the keyboard is in the "Compress" panel, in the order Tab goes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Spot {
    #[default]
    Name,
    Zip,
    TarZst,
    Cancel,
    Go,
}

const SPOTS: [Spot; 5] = [Spot::Name, Spot::Zip, Spot::TarZst, Spot::Cancel, Spot::Go];

/// What Space or Enter presses there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Press {
    Kind(Kind),
    Cancel,
    Compress,
}

/// The panel's form. The items are settled when it opens.
pub struct Form {
    pub paths: Vec<PathBuf>,
    pub line: Line,
    pub kind: Kind,
    /// Where the keyboard is.
    pub spot: Spot,
    /// `None` until read.
    pub seen: Option<Seen>,
}

impl Form {
    /// The form for `paths`, all in one folder; `is_dir` tells of a single
    /// one. The name is selected.
    pub fn new(paths: Vec<PathBuf>, is_dir: bool) -> Option<Form> {
        let folder = folder_of(&paths)?;
        let name = match paths.as_slice() {
            [path] => {
                let name = path.file_name()?.to_string_lossy().into_owned();
                name[..naming::stem(&name, is_dir)].to_string()
            }
            _ => folder.file_name().map_or_else(
                || "Files".into(),
                |name| name.to_string_lossy().into_owned(),
            ),
        };
        let mut line = Line::default();
        line.set(&name);
        line.select_all();
        Some(Form {
            paths,
            line,
            kind: Kind::Zip,
            spot: Spot::Name,
            seen: None,
        })
    }

    /// Tab, or Shift+Tab with `by` -1: round the end.
    pub fn tab(&mut self, by: isize) {
        let at = SPOTS.iter().position(|&spot| spot == self.spot);
        let next = (at.unwrap_or(0) as isize + by).rem_euclid(SPOTS.len() as isize);
        self.spot = SPOTS[next as usize];
    }

    /// What `key` presses; `None` leaves it to be typed or ignored.
    pub fn press(&self, key: &str) -> Option<Press> {
        let what = match self.spot {
            // Enter in the field presses "Compress"; Space is typed.
            Spot::Name => return (key == "enter").then_some(Press::Compress),
            Spot::Zip => Press::Kind(Kind::Zip),
            Spot::TarZst => Press::Kind(Kind::TarZst),
            Spot::Cancel => Press::Cancel,
            Spot::Go => Press::Compress,
        };
        matches!(key, "enter" | "space").then_some(what)
    }

    pub fn title(&self) -> String {
        match self.paths.as_slice() {
            [path] => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                let name = name.to_string_lossy().replace(char::is_control, " ");
                format!("Compress {name}")
            }
            paths => format!("Compress {} items", listing::group(paths.len())),
        }
    }

    fn file_name(&self) -> String {
        format!("{}{}", self.line.text(), self.kind.ending())
    }

    /// Where the archive is to be made.
    pub fn archive(&self) -> Option<PathBuf> {
        Some(folder_of(&self.paths)?.join(self.file_name()))
    }

    /// The message line, and whether "Compress" can be pressed.
    pub fn message(&self) -> (String, bool) {
        let name = self.file_name();
        // With its ending an empty name would pass.
        let checked = match self.line.text() {
            "" => "",
            _ => &name,
        };
        if let Err(why) = naming::check(checked, |_| false) {
            return (why.into(), false);
        }
        let Some(seen) = &self.seen else {
            return (format!("Makes {name} here. The files stay."), true);
        };
        if seen.taken.contains(OsStr::new(&name)) {
            return (format!("{name} already exists here."), false);
        }
        let bytes = seen.sizes.iter().fold(0u64, |a, &b| a.saturating_add(b));
        let size = listing::format_size(bytes);
        (
            format!("Makes {name} here from {size}. The files stay."),
            true,
        )
    }
}

fn refuse<T>(why: impl Into<String>) -> Result<T, Error> {
    Err(Error::Pack(why.into()))
}

fn shown(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().replace(char::is_control, " ")
}

/// Everything that is to be packed, as it is now, and the bytes of its files.
/// Pipes, sockets and devices are refused: `bsdtar` would leave them out and
/// report success.
fn survey(
    sources: &[PathBuf],
    control: &Control,
) -> Result<(Vec<(PathBuf, Identity)>, u64), Error> {
    let mut found = Vec::new();
    let mut bytes = 0u64;
    let mut open = sources.to_vec();
    while let Some(path) = open.pop() {
        control.checkpoint()?;
        let meta = fs::symlink_metadata(&path).map_err(failed("look at", &path))?;
        if meta.is_dir() {
            let mut inside = fs::read_dir(&path)
                .and_then(|entries| {
                    entries
                        .map(|entry| Ok(entry?.path()))
                        .collect::<std::io::Result<Vec<_>>>()
                })
                .map_err(failed("read", &path))?;
            inside.sort();
            open.extend(inside);
        } else if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
        } else if !meta.is_symlink() {
            return refuse(format!("{} is no file and cannot be packed", shown(&path)));
        }
        found.push((path, Identity::of(&meta)));
    }
    Ok((found, bytes))
}

/// The bytes the process has read so far.
fn read_by(process: u32) -> u64 {
    fs::read_to_string(format!("/proc/{process}/io"))
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("rchar: ")?.parse().ok())
        .unwrap_or(0)
}

/// Runs `bsdtar` in `folder` over `names`, each ending in a NUL, into `into`.
/// Progress is told of the `total` bytes it reads.
fn run(
    folder: &Path,
    names: &[u8],
    into: &Path,
    kind: Kind,
    total: u64,
    control: &Control,
) -> Result<(), Error> {
    let mut child = Command::new(BSDTAR)
        .arg("-c")
        .args(kind.args())
        .arg("-f")
        .arg(into)
        // Links keep their targets as they are.
        .args(["--null", "-T", "-", "-s", r"|^\./||S"])
        .current_dir(folder)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed("run", Path::new(BSDTAR)))?;
    let stdin = child.stdin.take();
    let stderr = child.stderr.take();
    std::thread::scope(|scope| {
        // Both on their own, so that neither pipe can stall the program.
        scope.spawn(move || {
            if let Some(mut stdin) = stdin {
                // A program that left early says why itself.
                let _ = stdin.write_all(names);
            }
        });
        let complaint = scope.spawn(move || {
            let mut said = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = (&mut stderr).take(SAID).read_to_end(&mut said);
                let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            }
            said
        });
        let mut told = 0u64;
        let status = loop {
            if control.is_cancelled() {
                break Err(Error::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(error) => break Err(failed("follow", Path::new(BSDTAR))(error)),
            }
            let now = read_by(child.id()).min(total);
            if now > told {
                control.add_bytes(now - told);
                told = now;
            }
            std::thread::sleep(LOOK);
        };
        if status.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let said = complaint.join().unwrap_or_default();
        if status?.success() {
            control.add_bytes(total - told);
            return Ok(());
        }
        let said = String::from_utf8_lossy(&said);
        let why = said.lines().next().unwrap_or("it stopped unexpectedly");
        let why = why.strip_prefix("bsdtar: ").unwrap_or(why);
        refuse(why.replace(char::is_control, " "))
    })
}

/// Writes the archive to `temp` and renames it to `archive`.
fn fill(
    sources: &[PathBuf],
    temp: &Path,
    held: &File,
    archive: &Path,
    kind: Kind,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    let folder = parent(archive);
    let (before, total) = survey(sources, control)?;
    control.expect(0, total);
    let mut names = Vec::new();
    for source in sources {
        names.extend_from_slice(b"./");
        names.extend_from_slice(source.file_name().unwrap_or_default().as_bytes());
        names.push(0);
    }
    run(folder, &names, temp, kind, total, control)?;
    // `bsdtar` does not say that a file changed while it was read.
    let (after, _) = survey(sources, control)?;
    if before != after {
        return refuse("the files changed while they were packed");
    }
    gate(Op::Sync, temp)
        .and_then(|()| held.sync_all())
        .map_err(failed("sync", temp))?;
    control.checkpoint()?;
    let meta = held.metadata().map_err(failed("look at", temp))?;
    let change = Change::Created {
        from: None,
        path: archive.into(),
        id: Identity::of(&meta),
    };
    out.intend(&change)?;
    put_in_place(temp, archive, &mut out.problems)?;
    out.done(change)?;
    sync_dir(folder)
}

/// Packs `sources`, all in the folder of `archive`, into it, telling `out`.
/// Blocks, for as long as the files take: not for the UI thread.
pub(super) fn pack_into(
    sources: &[PathBuf],
    archive: &Path,
    kind: Kind,
    control: &Control,
    out: &mut Outcome,
) -> Result<(), Error> {
    control.checkpoint()?;
    let absolute = |path: &Path| std::path::absolute(plain(path)).map_err(failed("open", path));
    let archive = absolute(archive)?;
    let sources = sources
        .iter()
        .map(|source| absolute(source))
        .collect::<Result<Vec<_>, _>>()?;
    let folder = parent(&archive);
    if folder_of(&sources) != Some(folder) || sources.iter().any(|s| s.file_name().is_none()) {
        return refuse("the items are not all in one folder");
    }
    if !Path::new(BSDTAR).exists() {
        return refuse("bsdtar is not installed");
    }
    // Said before the work; the rename makes sure of it.
    match fs::symlink_metadata(&archive) {
        Ok(_) => return Err(Error::Exists(archive)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed("look at", &archive)(error)),
    }
    let temp = temporary_name(folder);
    let held = gate(Op::Create, &temp)
        .and_then(|()| File::options().write(true).create_new(true).open(&temp))
        .map(Locked::new)
        .map_err(failed("create a file in", folder))?;
    // Held while we live, so that `leftovers` passes over it. Some
    // filesystems have no locks, and the file is as good without.
    let _ = rustix::fs::flock(&*held, FlockOperation::NonBlockingLockExclusive);
    let done = fill(&sources, &temp, &held, &archive, kind, control, out);
    if done.is_err() {
        discard(&temp, &mut out.problems);
    }
    done
}

/// `pack_into` as a step of its own, recorded in `journal`.
pub fn pack(
    sources: &[PathBuf],
    archive: &Path,
    kind: Kind,
    journal: Arc<Journal>,
    control: &Control,
) -> Outcome {
    let mut out = Outcome {
        journal: Some(journal),
        ..Outcome::default()
    };
    out.begin("pack", parent(archive));
    out.error = pack_into(sources, archive, kind, control, &mut out).err();
    out.close();
    out
}
