//! New versions: asking for the newest release, checking its signature,
//! putting it in the place of this program and going back to the one before.
//! No GPUI types. All of it blocks, so call it off the UI thread.
//!
//! Nothing is installed unless, in this order: the manifest is signed with the
//! built-in key, its version is greater than ours, the archive has the size and
//! SHA-256 it names, it holds only the expected files, and the new program says
//! the version of the manifest.

use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use minisign_verify::{PublicKey, Signature};

/// The address of the newest release: the manifest, its signature and the
/// archive are asked for below it. If it is empty, nothing is asked and nothing
/// is shown.
const FEED: &str = "https://github.com/LastNyx/spine/releases/latest/download";
/// The public half of the signing key, the second line of `minisign.pub`.
/// `release.yml` reads it from this line.
const PUBLIC_KEY: &str = "RWQCZvdvsXvY5eG66+nAFx4rLZ9JXo9lkPI0Fx1gcS+svtf3KCCTPksW";

const MANIFEST: &str = "spine-x86_64-linux.manifest";
/// What is in a release archive, as `packaging/pack.sh` makes it.
const MEMBERS: [&str; 6] = [
    "LICENSE",
    "OFL.txt",
    "install.sh",
    "spine",
    "spine.desktop",
    "spine.svg",
];
/// The most a manifest or a file of the state folder may have.
const SMALL: u64 = 4096;
/// The most a signature may have: one of minisign's new kind of key has about
/// 10,700 bytes, one of a classic key a few hundred.
const LARGEST_SIGNATURE: u64 = 16 << 10;
const LARGEST_ARCHIVE: u64 = 200 << 20;
const LARGEST_PROGRAM: u64 = 500 << 20;
/// The archive is given up when fewer bytes than this arrive in a second, for
/// `STALL` seconds.
const SLOWEST: u32 = 1024;
const STALL: u32 = 60;
/// The most seconds the whole archive may take.
const LONGEST: u32 = 6 * 60 * 60;
/// The newest release is asked for at most this often.
const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
const LATER: u64 = 7 * DAY;
/// How long the new program may take to say its version.
const ANSWER: Duration = Duration::from_secs(10);

/// Why something was not done: `plain` is for the user, `reason` for the log.
#[derive(Debug)]
pub struct Failure {
    pub plain: &'static str,
    reason: String,
}

impl Failure {
    fn new(plain: &'static str, reason: impl fmt::Display) -> Failure {
        Failure {
            plain,
            reason: reason.to_string(),
        }
    }

    /// Writes the reason to the program log and gives the plain message.
    pub fn logged(&self) -> &'static str {
        log::warn!("update: {}: {}", self.plain, self.reason);
        self.plain
    }
}

const NOT_ASKED: &str = "the new version could not be asked for";
const NOT_SIGNED: &str = "the signature is not right";
const NOT_DOWNLOADED: &str = "the download failed";
const NOT_AS_SIGNED: &str = "the download is not the signed one";
const NOT_UNPACKED: &str = "the download could not be unpacked";
const NOT_STARTED: &str = "the new program does not start";
const NOT_WRITTEN: &str = "the new program could not be written";
const CHANGED: &str = "Spine was already replaced; start it again";
const NONE_BEFORE: &str = "there is no version before this one";

/// Where releases are asked for, and how.
pub struct Source {
    feed: String,
    key: String,
    curl: PathBuf,
    /// The seconds the archive may stall; a test takes fewer.
    stall: u32,
    /// The bytes of the archive that have arrived.
    arrived: AtomicU64,
    /// The new program is written to `/dev/full`.
    #[cfg(test)]
    full_disk: bool,
}

impl Source {
    /// `None` without an address or a key.
    fn new(feed: &str, key: &str) -> Option<Source> {
        (!feed.is_empty() && !key.is_empty()).then(|| Source {
            feed: feed.trim_end_matches('/').to_string(),
            key: key.to_string(),
            curl: "/usr/bin/curl".into(),
            stall: STALL,
            arrived: AtomicU64::new(0),
            #[cfg(test)]
            full_disk: false,
        })
    }

    /// The source built into this program. A debug build takes another from
    /// `SPINE_UPDATE_FEED` and `SPINE_UPDATE_KEY`, to try an update from a
    /// server on this PC; a release build has no such way.
    pub fn built_in() -> Option<Source> {
        #[cfg(debug_assertions)]
        if let (Ok(feed), Ok(key)) = (
            std::env::var("SPINE_UPDATE_FEED"),
            std::env::var("SPINE_UPDATE_KEY"),
        ) {
            return Source::new(&feed, &key);
        }
        Source::new(FEED, PUBLIC_KEY)
    }

    /// Whether `curl` is there; without it nothing can be asked.
    pub fn can_ask(&self) -> bool {
        self.curl.is_file()
    }

    /// How much of the archive [`prepare`] has downloaded so far.
    pub fn arrived(&self) -> u64 {
        self.arrived.load(Ordering::Relaxed)
    }

    /// The page that says what is new in `version`.
    pub fn page(&self, version: Version) -> String {
        match self.feed.strip_suffix("/latest/download") {
            Some(releases) => format!("{releases}/tag/v{version}"),
            None => self.feed.clone(),
        }
    }

    /// Writes what is at `name` below the address to `out`, at most `limit`
    /// bytes of it, in at most `seconds`. With `stall` it is given up sooner
    /// if it stays below `SLOWEST` for that many seconds.
    fn fetch(
        &self,
        name: &str,
        limit: u64,
        seconds: u32,
        stall: Option<u32>,
        out: &mut impl Write,
    ) -> Result<(), Failure> {
        let url = format!("{}/{name}", self.feed);
        // Plain http is for a server on this PC, in test builds only. What a
        // redirect leads to must always be https.
        let local = cfg!(debug_assertions) && url.starts_with("http://127.0.0.1:");
        let mut command = Command::new(&self.curl);
        command
            // First, so that no `.curlrc` adds to what is sent.
            .arg("-q")
            .args(["--silent", "--show-error", "--fail", "--globoff"])
            .args(["--location", "--max-redirs", "5"])
            .args(["--proto", if local { "=https,http" } else { "=https" }])
            .args(["--proto-redir", "=https"])
            .args(["--connect-timeout", "30", "--max-time"])
            .arg(seconds.to_string())
            .arg("--max-filesize")
            .arg(limit.to_string());
        if let Some(stall) = stall {
            command
                .arg("--speed-limit")
                .arg(SLOWEST.to_string())
                .arg("--speed-time")
                .arg(stall.to_string());
        }
        if local {
            command.args(["--noproxy", "127.0.0.1"]);
        }
        let mut child = command
            .arg("--url")
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| Failure::new(NOT_DOWNLOADED, format!("curl: {error}")))?;
        let copied = match child.stdout.take() {
            Some(from) => copy(from, out, limit),
            None => Err(io::Error::other("no output")),
        };
        if let Err(error) = copied {
            stop(&mut child);
            return Err(Failure::new(NOT_DOWNLOADED, format!("{url}: {error}")));
        }
        let done = child
            .wait_with_output()
            .map_err(|error| Failure::new(NOT_DOWNLOADED, error))?;
        if done.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&done.stderr);
        Err(Failure::new(
            NOT_DOWNLOADED,
            format!("{url}: {}: {}", done.status, said.trim()),
        ))
    }
}

/// Copies all of `from`, or fails once it has more than `limit` bytes.
fn copy(from: impl Read, to: &mut impl Write, limit: u64) -> io::Result<()> {
    let copied = io::copy(&mut from.take(limit + 1), to)?;
    if copied > limit {
        return Err(io::Error::other(format!("more than {limit} bytes")));
    }
    to.flush()
}

/// Writes to `to` and counts what got there.
struct Counted<'a, W> {
    to: W,
    count: &'a AtomicU64,
}

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.to.write(bytes)?;
        self.count.fetch_add(written as u64, Ordering::Relaxed);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

fn stop(child: &mut Child) {
    // Either fails only if it has ended.
    let _ = child.kill();
    let _ = child.wait();
}

/// Three numbers, as in `Cargo.toml`. Anything else is no version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let version = Version(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// A newer release, as its signed manifest tells it.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub version: Version,
    file: String,
    size: u64,
    sha256: String,
}

impl Offer {
    /// What the notice says while `arrived` bytes of the archive are there.
    pub fn downloading(&self, arrived: u64) -> String {
        const MB: u64 = 1_000_000;
        format!(
            "Downloading Spine {}… {} of {} MB",
            self.version,
            arrived / MB,
            self.size.div_ceil(MB)
        )
    }

    fn parse(manifest: &str) -> Option<Offer> {
        let value = |key: &str| {
            manifest
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        };
        let version = Version::parse(value("version")?)?;
        let file = value("file")?;
        let size = value("size")?.parse().ok()?;
        let sha256 = value("sha256")?;
        // The name is part of an address and of a path.
        let named = file == format!("spine-{version}-x86_64-linux.tar.gz");
        let hex = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit());
        (named && hex && size <= LARGEST_ARCHIVE).then(|| Offer {
            version,
            file: file.to_string(),
            size,
            sha256: sha256.to_ascii_lowercase(),
        })
    }
}

/// What the manifest offers to version `ours`: nothing unless it is signed
/// and newer.
fn offered(
    key: &str,
    manifest: &[u8],
    signature: &[u8],
    ours: &str,
) -> Result<Option<Offer>, Failure> {
    let unsigned = |error: minisign_verify::Error| Failure::new(NOT_SIGNED, error);
    let key = PublicKey::from_base64(key).map_err(unsigned)?;
    let signature = std::str::from_utf8(signature)
        .map_err(|error| Failure::new(NOT_SIGNED, error))
        .and_then(|text| Signature::decode(text).map_err(unsigned))?;
    key.verify(manifest, &signature, false).map_err(unsigned)?;
    let offer = std::str::from_utf8(manifest)
        .ok()
        .and_then(Offer::parse)
        .ok_or_else(|| Failure::new(NOT_ASKED, "the signed manifest is not one"))?;
    let ours =
        Version::parse(ours).ok_or_else(|| Failure::new(NOT_ASKED, "our version is not one"))?;
    Ok((offer.version > ours).then_some(offer))
}

/// What is kept in the state folder between runs.
#[derive(Default, Debug, PartialEq)]
pub struct Kept {
    /// The look for new versions is switched off.
    pub off: bool,
    /// When the newest release was last asked for.
    checked: u64,
    /// The version put off, and until when.
    later: Option<(Version, u64)>,
}

fn kept_file(state: &Path) -> PathBuf {
    state.join("update")
}

impl Kept {
    pub fn load(state: &Path) -> Kept {
        let mut kept = Kept::default();
        let Some(text) = small_file(&kept_file(state), SMALL) else {
            return kept;
        };
        for line in String::from_utf8_lossy(&text).lines() {
            match line.split_once('=') {
                Some(("look", value)) => kept.off = value == "off",
                Some(("checked", value)) => kept.checked = value.parse().unwrap_or(0),
                Some(("later", value)) => {
                    kept.later = value.split_once(' ').and_then(|(version, until)| {
                        Some((Version::parse(version)?, until.parse().ok()?))
                    });
                }
                _ => {}
            }
        }
        kept
    }

    fn text(&self) -> String {
        let look = if self.off { "off" } else { "on" };
        let mut text = format!("look={look}\nchecked={}\n", self.checked);
        if let Some((version, until)) = self.later {
            text += &format!("later={version} {until}\n");
        }
        text
    }

    /// Changes what is kept, one change at a time.
    fn change(state: &Path, change: impl FnOnce(&mut Kept)) {
        static WRITING: Mutex<()> = Mutex::new(());
        let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
        let mut kept = Kept::load(state);
        change(&mut kept);
        if let Err(error) = write_state(state, "update", kept.text().as_bytes()) {
            log::warn!("update: {}: {error}", state.display());
        }
    }

    pub fn switch(state: &Path, off: bool) {
        Kept::change(state, |kept| kept.off = off);
    }

    pub fn put_off(state: &Path, version: Version, now: u64) {
        Kept::change(state, |kept| kept.later = Some((version, now + LATER)));
    }
}

/// `$XDG_STATE_HOME/spine`, beside the log.
pub fn state_folder() -> Option<PathBuf> {
    Some(crate::log_file::folder()?.parent()?.to_path_buf())
}

/// Opens the page of a release in the browser.
pub fn open_page(url: &str) -> Result<(), Failure> {
    let failed = |reason: String| Failure::new("the page could not be opened", reason);
    let status = Command::new("gio")
        .args(["open", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // In a group of its own, so that what stops Spine does not stop it.
        .process_group(0)
        .status()
        .map_err(|error| failed(format!("gio: {error}")))?;
    if status.success() {
        return Ok(());
    }
    Err(failed(format!("gio: {status}")))
}

/// The bytes of a regular file of at most `limit` bytes.
fn small_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    // Opening a pipe would wait for its other end.
    if !fs::metadata(path).is_ok_and(|found| found.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|file| copy(file, &mut bytes, limit));
    read.is_ok().then_some(bytes)
}

/// Writes a file of the state folder, which is never left half written.
fn write_state(state: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)?;
    let new = state.join(format!("{name}.new-{}", std::process::id()));
    fs::write(&new, bytes)?;
    fs::rename(&new, state.join(name))
}

/// Asks for the newest manifest and its signature, and keeps both if the
/// signature is right.
fn ask(source: &Source, state: &Path, ours: &str) -> Result<Option<Offer>, Failure> {
    // "Check now" and the timed look would write the same files.
    static WRITING: Mutex<()> = Mutex::new(());
    let signature_name = format!("{MANIFEST}.minisig");
    let (mut manifest, mut signature) = (Vec::new(), Vec::new());
    source.fetch(MANIFEST, SMALL, 60, None, &mut manifest)?;
    source.fetch(&signature_name, LARGEST_SIGNATURE, 60, None, &mut signature)?;
    let offer = offered(&source.key, &manifest, &signature, ours)?;
    let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    write_state(state, MANIFEST, &manifest)
        .and_then(|()| write_state(state, &signature_name, &signature))
        .map_err(|error| Failure::new(NOT_ASKED, error))?;
    Ok(offer)
}

/// "Check now": asks at once, whether the look is switched off or was
/// already made. A newer version that was put off is told of again.
pub fn check_now(
    source: &Source,
    state: &Path,
    ours: &str,
    now: u64,
) -> Result<Option<Offer>, Failure> {
    Kept::change(state, |kept| kept.checked = now);
    let offer = ask(source, state, ours)?;
    if offer.is_some() {
        Kept::change(state, |kept| kept.later = None);
    }
    Ok(offer)
}

/// The newer version to tell of, asking for it if an hour has passed.
pub fn check(source: &Source, state: &Path, ours: &str, now: u64) -> Option<Offer> {
    let kept = Kept::load(state);
    if kept.off {
        return None;
    }
    // A clock that went back does not put the next look off.
    if kept.checked > now || now - kept.checked >= HOUR {
        // Written first: a failure is not tried again within the hour.
        Kept::change(state, |kept| kept.checked = now);
        if let Err(failure) = ask(source, state, ours) {
            failure.logged();
        }
    }
    known(source, state, ours, now)
}

/// How long after `check` at `now` the next look is due: what is left of the
/// hour. An hour if the last look could not be noted or the clock went back.
pub fn next_look(state: &Path, now: u64) -> Duration {
    let passed = now.checked_sub(Kept::load(state).checked);
    let left = passed.and_then(|passed| HOUR.checked_sub(passed));
    Duration::from_secs(left.filter(|&left| left > 0).unwrap_or(HOUR))
}

/// The newer version to tell of, as last heard. Nothing is asked: what was
/// heard is kept, so that it is told again at the next start.
pub fn known(source: &Source, state: &Path, ours: &str, now: u64) -> Option<Offer> {
    if Kept::load(state).off {
        return None;
    }
    let manifest = small_file(&state.join(MANIFEST), SMALL)?;
    let signature = state.join(format!("{MANIFEST}.minisig"));
    let signature = small_file(&signature, LARGEST_SIGNATURE)?;
    let offer = match offered(&source.key, &manifest, &signature, ours) {
        Ok(offer) => offer?,
        Err(failure) => {
            failure.logged();
            return None;
        }
    };
    let kept = Kept::load(state);
    let put_off = kept
        .later
        .is_some_and(|(version, until)| version == offer.version && now < until);
    (!kept.off && !put_off).then_some(offer)
}

/// Which file is at a path.
fn identity(path: &Path) -> Option<(u64, u64)> {
    let found = fs::symlink_metadata(path).ok()?;
    found.is_file().then(|| (found.dev(), found.ino()))
}

/// A Spine that `install.sh` put there for this user, which can be replaced.
#[derive(Clone, Debug)]
pub struct Program {
    path: PathBuf,
    /// The file that is running.
    identity: (u64, u64),
}

impl Program {
    /// `None` for any other: under `/usr`, built in a `target` folder, not
    /// ours, or in a folder we cannot write.
    pub fn installed(path: &Path) -> Option<Program> {
        let folder = path.parent()?;
        let prefix = folder.parent()?;
        let target = Component::Normal("target".as_ref());
        if path.file_name()? != "spine"
            || folder.file_name()? != "bin"
            || path.starts_with("/usr")
            || path.components().any(|part| part == target)
            || !prefix.join("share/applications/spine.desktop").is_file()
            || fs::symlink_metadata(path).ok()?.uid() != rustix::process::geteuid().as_raw()
            || rustix::fs::access(folder, rustix::fs::Access::WRITE_OK).is_err()
        {
            return None;
        }
        Some(Program {
            path: path.to_path_buf(),
            identity: identity(path)?,
        })
    }

    fn previous(&self) -> PathBuf {
        self.path.with_file_name("spine.previous")
    }
}

/// A folder beside the program, removed when dropped.
#[derive(Debug)]
struct Staging(PathBuf);

impl Staging {
    const PREFIX: &str = ".spine-update-";

    fn new(beside: &Path) -> io::Result<Staging> {
        let folder = beside
            .parent()
            .ok_or_else(|| io::Error::other("no folder"))?;
        // What a run that was killed has left. Only the names made here: the
        // folder may hold anything else of the user's.
        for entry in fs::read_dir(folder)?.flatten() {
            let name = entry.file_name();
            let pid: Option<u32> = name
                .to_str()
                .and_then(|name| name.strip_prefix(Self::PREFIX)?.parse().ok());
            // Ours is from an earlier run that had the same number.
            let left = pid.is_some_and(|pid| {
                pid == std::process::id() || !Path::new("/proc").join(pid.to_string()).exists()
            });
            if left {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        let staging = folder.join(format!("{}{}", Self::PREFIX, std::process::id()));
        DirBuilder::new().mode(0o700).create(&staging)?;
        Ok(Staging(staging))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            log::warn!("update: {}: {error}", self.0.display());
        }
    }
}

/// A new program that was checked and is ready to take the old one's place.
#[derive(Debug)]
pub struct Staged {
    folder: Staging,
    program: Program,
}

/// Downloads, checks and unpacks what `offer` names, and starts it once.
pub fn prepare(source: &Source, offer: &Offer, program: &Program) -> Result<Staged, Failure> {
    let written = |error: io::Error| Failure::new(NOT_WRITTEN, error);
    let folder = Staging::new(&program.path).map_err(written)?;
    let archive = folder.0.join("archive");
    let mut file = File::create_new(&archive).map_err(written)?;
    source.arrived.store(0, Ordering::Relaxed);
    let counted = &mut Counted {
        to: &mut file,
        count: &source.arrived,
    };
    let stall = Some(source.stall);
    source.fetch(&offer.file, offer.size, LONGEST, stall, counted)?;
    file.sync_all().map_err(written)?;
    let size = file.metadata().map_err(written)?.len();
    if size != offer.size {
        let reason = format!("{size} bytes, not {}", offer.size);
        return Err(Failure::new(NOT_AS_SIGNED, reason));
    }
    let sum = sha256(&archive).map_err(|error| Failure::new(NOT_AS_SIGNED, error))?;
    if sum != offer.sha256 {
        let reason = format!("SHA-256 {sum}, not {}", offer.sha256);
        return Err(Failure::new(NOT_AS_SIGNED, reason));
    }
    let new = folder.0.join("spine");
    unpack(source, &archive, &new)?;
    starts(&new, offer.version)?;
    Ok(Staged {
        folder,
        program: program.clone(),
    })
}

fn sha256(path: &Path) -> io::Result<String> {
    let done = Command::new("/usr/bin/sha256sum")
        .stdin(File::open(path)?)
        .output()?;
    let text = String::from_utf8_lossy(&done.stdout);
    match text.split_whitespace().next() {
        Some(sum) if done.status.success() => Ok(sum.to_string()),
        _ => Err(io::Error::other(format!("sha256sum: {}", done.status))),
    }
}

fn tar(how: &str, archive: &Path) -> Command {
    let mut tar = Command::new("/usr/bin/tar");
    tar.env_clear()
        .envs([("LC_ALL", "C"), ("PATH", "/usr/bin")])
        .arg(how)
        .arg(archive)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    tar
}

/// The lines `tar` says about the archive.
fn listed(how: &str, archive: &Path) -> Result<Vec<String>, Failure> {
    let done = tar(how, archive)
        .output()
        .map_err(|error| Failure::new(NOT_UNPACKED, format!("tar: {error}")))?;
    if !done.status.success() {
        return Err(Failure::new(NOT_UNPACKED, format!("tar: {}", done.status)));
    }
    let text = String::from_utf8_lossy(&done.stdout);
    Ok(text.lines().map(str::to_string).collect())
}

/// Writes the program of the archive to `to`. The archive must hold plain
/// files with the expected names only; no path of it is ever written to.
fn unpack(source: &Source, archive: &Path, to: &Path) -> Result<(), Failure> {
    let refused = |what: String| Failure::new(NOT_UNPACKED, what);
    let names = listed("-tzf", archive)?;
    for (ix, name) in names.iter().enumerate() {
        if !MEMBERS.contains(&name.as_str()) || names[..ix].contains(name) {
            return Err(refused(format!("the archive holds {name:?}")));
        }
    }
    let kinds = listed("-tvzf", archive)?;
    if kinds.len() != names.len() || !kinds.iter().all(|line| line.starts_with('-')) {
        return Err(refused(
            "the archive holds something that is no file".into(),
        ));
    }
    if !names.iter().any(|name| name == "spine") {
        return Err(refused("the archive has no program".into()));
    }
    let written = |error: io::Error| Failure::new(NOT_WRITTEN, error);
    let mut file = new_program(source, to).map_err(written)?;
    let mut child = tar("-xOzf", archive)
        .args(["--", "spine"])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| refused(format!("tar: {error}")))?;
    let copied = match child.stdout.take() {
        Some(from) => copy(from, &mut file, LARGEST_PROGRAM),
        None => Err(io::Error::other("no output")),
    };
    if let Err(error) = copied {
        stop(&mut child);
        return Err(written(error));
    }
    let status = child.wait().map_err(written)?;
    if !status.success() {
        return Err(refused(format!("tar: {status}")));
    }
    file.set_permissions(fs::Permissions::from_mode(0o755))
        .and_then(|()| file.sync_all())
        .map_err(written)
}

fn new_program(source: &Source, path: &Path) -> io::Result<File> {
    #[cfg(test)]
    if source.full_disk {
        return File::options().write(true).open("/dev/full");
    }
    let _ = source;
    File::create_new(path)
}

/// Starts the new program with `--version` and compares what it says.
fn starts(program: &Path, version: Version) -> Result<(), Failure> {
    let failed = |reason: String| Failure::new(NOT_STARTED, reason);
    let answer = program.with_file_name("answer");
    let mut tries = 0;
    let mut child = loop {
        let out = File::create(&answer).map_err(|error| failed(error.to_string()))?;
        let spawned = Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        match spawned {
            Ok(child) => break child,
            // A process being started elsewhere can hold our write handle
            // for a moment.
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(failed(error.to_string())),
        }
    };
    let since = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if since.elapsed() < ANSWER => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                stop(&mut child);
                return Err(failed("no answer".into()));
            }
            Err(error) => return Err(failed(error.to_string())),
        }
    };
    let said = small_file(&answer, SMALL).unwrap_or_default();
    let said = String::from_utf8_lossy(&said);
    if status.success() && said.trim() == format!("spine {version}") {
        return Ok(());
    }
    Err(failed(format!("{status}, said {said:?}")))
}

impl Staged {
    /// Keeps the old program as `spine.previous` and renames the new one over
    /// it. `idle` says that no step is running; while one is, the download is
    /// handed back to be swapped in later.
    pub fn swap(self, idle: bool) -> Result<Option<Staged>, Failure> {
        if !idle {
            return Ok(Some(self));
        }
        let Staged { folder, program } = self;
        if identity(&program.path) != Some(program.identity) {
            return Err(Failure::new(CHANGED, "not the file that was started"));
        }
        let written = |error: io::Error| Failure::new(NOT_WRITTEN, error);
        let old = folder.0.join("old");
        keep(&program.path, &old).map_err(written)?;
        fs::rename(&old, program.previous()).map_err(written)?;
        fs::rename(folder.0.join("spine"), &program.path).map_err(written)?;
        sync_folder(&program.path);
        Ok(None)
    }
}

/// A second name for the file at `from`, or a copy where there are none.
fn keep(from: &Path, to: &Path) -> io::Result<()> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)?;
    File::open(to)?.sync_all()
}

/// The new program is in place by now, so a failure is only logged.
fn sync_folder(program: &Path) {
    let synced = program
        .parent()
        .map(|folder| File::open(folder).and_then(|folder| folder.sync_all()));
    if let Some(Err(error)) = synced {
        log::warn!("update: {}: {error}", program.display());
    }
}

/// `spine --previous`: puts the one before back, and keeps this one as the one
/// before. `running` may be `spine.previous` itself, for when the new one does
/// not start.
pub fn go_back(running: &Path) -> Result<(), Failure> {
    let binary = match running.file_name() {
        Some(name) if name == "spine.previous" => running.with_file_name("spine"),
        _ => running.to_path_buf(),
    };
    let program = Program::installed(&binary).ok_or_else(|| {
        let reason = format!("{} was not installed by install.sh", binary.display());
        Failure::new("this Spine was not installed by install.sh", reason)
    })?;
    let previous = program.previous();
    if identity(&previous).is_none() {
        return Err(Failure::new(NONE_BEFORE, previous.display()));
    }
    let written = |error: io::Error| Failure::new(NOT_WRITTEN, error);
    let folder = Staging::new(&program.path).map_err(written)?;
    let newer = folder.0.join("newer");
    keep(&program.path, &newer).map_err(written)?;
    fs::rename(&previous, &program.path).map_err(written)?;
    fs::rename(&newer, &previous).map_err(written)?;
    sync_folder(&program.path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::os::unix::fs::symlink;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::log_file::tests::Temp;

    const OLD: &str = "#!/bin/sh\necho spine 0.1.0\n";
    const NEW: &str = "#!/bin/sh\necho spine 0.2.0\n";
    const ARCHIVE: &str = "spine-0.2.0-x86_64-linux.tar.gz";
    const NOW: u64 = 1_800_000_000;

    fn run(program: &str, args: &[&str], folder: &Path) -> Vec<u8> {
        let done = Command::new(program)
            .args(args)
            .current_dir(folder)
            .output()
            .unwrap_or_else(|error| panic!("{program}: {error}"));
        assert!(done.status.success(), "{program} {args:?}: {done:?}");
        done.stdout
    }

    fn base64(folder: &Path, bytes: &[u8]) -> String {
        fs::write(folder.join("plain"), bytes).unwrap();
        String::from_utf8(run("base64", &["-w0", "plain"], folder)).unwrap()
    }

    /// A signing key made for one test, in the format of minisign.
    struct Key(PathBuf);

    impl Key {
        const ID: &[u8] = b"testkey1";

        fn new(folder: &Path) -> Key {
            fs::create_dir_all(folder).unwrap();
            run(
                "openssl",
                &["genpkey", "-algorithm", "ed25519", "-out", "key.pem"],
                folder,
            );
            Key(folder.to_path_buf())
        }

        fn public(&self) -> String {
            let args = ["pkey", "-in", "key.pem", "-pubout", "-outform", "DER"];
            let der = run("openssl", &args, &self.0);
            let key = [b"Ed", Self::ID, &der[der.len() - 32..]].concat();
            base64(&self.0, &key)
        }

        fn raw(&self, bytes: &[u8]) -> Vec<u8> {
            fs::write(self.0.join("signed"), bytes).unwrap();
            let args = [
                "pkeyutl", "-sign", "-rawin", "-inkey", "key.pem", "-in", "signed",
            ];
            run("openssl", &args, &self.0)
        }

        /// What `minisign -S -H` writes.
        fn sign(&self, bytes: &[u8]) -> Vec<u8> {
            fs::write(self.0.join("hashed"), bytes).unwrap();
            let hex = run("b2sum", &["hashed"], &self.0);
            let hash: Vec<u8> = (0..64)
                .map(|ix| {
                    let pair = std::str::from_utf8(&hex[ix * 2..ix * 2 + 2]).unwrap();
                    u8::from_str_radix(pair, 16).unwrap()
                })
                .collect();
            let signature = self.raw(&hash);
            let global = self.raw(&[&signature[..], b"test"].concat());
            let line = [b"ED", Self::ID, &signature].concat();
            format!(
                "untrusted comment: test\n{}\ntrusted comment: test\n{}\n",
                base64(&self.0, &line),
                base64(&self.0, &global)
            )
            .into_bytes()
        }
    }

    type Answers = Arc<Mutex<HashMap<String, Vec<u8>>>>;

    /// How an answer that is not sent at once goes out.
    #[derive(Clone, Copy)]
    enum Pace {
        /// 400 bytes every 100 ms, about 4,000 a second.
        Trickle,
        /// All but the last 100 bytes, then nothing.
        Stall,
    }

    type Paces = Arc<Mutex<HashMap<String, Pace>>>;

    /// A server on this PC that says what it is told, and notes what it hears.
    struct Server {
        address: String,
        answers: Answers,
        paces: Paces,
        heard: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        fn new() -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let answers = Answers::default();
            let paces = Paces::default();
            let heard = Arc::new(Mutex::new(Vec::new()));
            let (told, noted) = (answers.clone(), heard.clone());
            let paced = paces.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let lines: Vec<String> = BufReader::new(&stream)
                        .lines()
                        .map_while(Result::ok)
                        .take_while(|line| !line.is_empty())
                        .collect();
                    let Some(path) = lines.first().and_then(|line| line.split(' ').nth(1)) else {
                        continue;
                    };
                    noted.lock().unwrap().extend(lines.iter().cloned());
                    let answer = told.lock().unwrap().get(path).cloned();
                    let answer =
                        answer.unwrap_or_else(|| b"HTTP/1.1 404 Not Found\r\n\r\n".to_vec());
                    // The client may have hung up.
                    let pace = paced.lock().unwrap().get(path).copied();
                    match pace {
                        None => {
                            let _ = stream.write_all(&answer);
                        }
                        Some(Pace::Trickle) => {
                            for part in answer.chunks(400) {
                                if stream.write_all(part).is_err() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                        Some(Pace::Stall) => {
                            let _ = stream.write_all(&answer[..answer.len() - 100]);
                            std::thread::sleep(Duration::from_secs(30));
                        }
                    }
                }
            });
            Server {
                address,
                answers,
                paces,
                heard,
            }
        }

        fn answer(&self, name: &str, raw: Vec<u8>) {
            self.answers.lock().unwrap().insert(format!("/{name}"), raw);
        }

        fn serve(&self, name: &str, body: &[u8]) {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            self.answer(name, [head.as_bytes(), body].concat());
        }

        fn pace(&self, name: &str, pace: Pace) {
            self.paces.lock().unwrap().insert(format!("/{name}"), pace);
        }

        fn heard(&self) -> Vec<String> {
            self.heard.lock().unwrap().clone()
        }
    }

    /// An installed Spine 0.1.0 and a server offering 0.2.0.
    struct World {
        temp: Temp,
        key: Key,
        server: Server,
        source: Source,
        program: PathBuf,
        state: PathBuf,
    }

    impl World {
        fn new() -> World {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let label = format!("update-{}", COUNT.fetch_add(1, Ordering::Relaxed));
            let temp = Temp::new(&label);
            let root = temp.0.clone();
            let program = root.join("prefix/bin/spine");
            fs::create_dir_all(root.join("prefix/bin")).unwrap();
            fs::create_dir_all(root.join("prefix/share/applications")).unwrap();
            fs::write(root.join("prefix/share/applications/spine.desktop"), "").unwrap();
            fs::write(&program, OLD).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let key = Key::new(&root.join("key"));
            let server = Server::new();
            let source = Source::new(&server.address, &key.public()).unwrap();
            let world = World {
                state: root.join("state"),
                temp,
                key,
                server,
                source,
                program,
            };
            world.release("0.2.0", &world.archive(NEW));
            world
        }

        /// A release archive with `program` in it, as `pack.sh` makes it.
        fn archive(&self, program: &str) -> Vec<u8> {
            let folder = self.stage(program);
            run(
                "tar",
                &[&["-czf", "../a.tar.gz"][..], &MEMBERS].concat(),
                &folder,
            );
            fs::read(folder.join("../a.tar.gz")).unwrap()
        }

        fn stage(&self, program: &str) -> PathBuf {
            let folder = self.temp.0.join("pack");
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir(&folder).unwrap();
            for name in MEMBERS {
                fs::write(folder.join(name), name).unwrap();
            }
            fs::write(folder.join("spine"), program).unwrap();
            folder
        }

        fn manifest(version: &str, archive: &[u8], folder: &Path) -> String {
            fs::write(folder.join("sum"), archive).unwrap();
            let sum = sha256(&folder.join("sum")).unwrap();
            format!(
                "version={version}\nfile=spine-{version}-x86_64-linux.tar.gz\nsize={}\nsha256={sum}\n",
                archive.len()
            )
        }

        fn publish(&self, manifest: &str) {
            self.server.serve(MANIFEST, manifest.as_bytes());
            let signature = self.key.sign(manifest.as_bytes());
            self.server
                .serve(&format!("{MANIFEST}.minisig"), &signature);
        }

        fn release(&self, version: &str, archive: &[u8]) {
            self.publish(&Self::manifest(version, archive, &self.temp.0));
            self.server
                .serve(&format!("spine-{version}-x86_64-linux.tar.gz"), archive);
        }

        fn check(&self) -> Option<Offer> {
            check(&self.source, &self.state, "0.1.0", NOW)
        }

        fn install(&self) -> Result<(), Failure> {
            let offer = self.check().expect("an offer");
            let program = Program::installed(&self.program).expect("installed");
            prepare(&self.source, &offer, &program)?
                .swap(true)
                .map(drop)
        }

        /// The names beside the program.
        fn beside(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.program.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }

        fn untouched(&self) {
            assert_eq!(fs::read(&self.program).unwrap(), OLD.as_bytes());
            assert_eq!(self.beside(), ["spine"]);
        }

        /// The install fails with `plain` and changes nothing.
        fn refused(&self, plain: &str) -> Failure {
            let failure = self.install().expect_err(plain);
            assert_eq!(failure.plain, plain, "{failure:?}");
            self.untouched();
            failure
        }
    }

    #[test]
    fn update_good_release_replaces_the_program_and_keeps_the_old_one() {
        let world = World::new();
        assert_eq!(world.check().unwrap().version, Version(0, 2, 0));
        world.install().unwrap();
        assert_eq!(fs::read_to_string(&world.program).unwrap(), NEW);
        let previous = world.program.with_file_name("spine.previous");
        assert_eq!(fs::read_to_string(previous).unwrap(), OLD);
        assert_eq!(world.beside(), ["spine", "spine.previous"]);
        let mode = fs::metadata(&world.program).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn update_sends_nothing_but_the_requests() {
        let world = World::new();
        world.install().unwrap();
        let heard = world.server.heard();
        let asked: Vec<&String> = heard.iter().filter(|l| l.starts_with("GET ")).collect();
        assert_eq!(
            asked,
            [
                &format!("GET /{MANIFEST} HTTP/1.1"),
                &format!("GET /{MANIFEST}.minisig HTTP/1.1"),
                &format!("GET /{ARCHIVE} HTTP/1.1"),
            ]
        );
        let known = ["GET ", "Host: ", "User-Agent: curl/", "Accept: "];
        for line in &heard {
            assert!(known.iter().any(|k| line.starts_with(k)), "{line}");
        }
    }

    #[test]
    fn update_wrong_signature_offers_nothing() {
        let world = World::new();
        let other = Key::new(&world.temp.0.join("other"));
        let manifest = released(&world);
        let name = format!("{MANIFEST}.minisig");
        world.server.serve(&name, &other.sign(manifest.as_bytes()));
        assert_eq!(world.check(), None);
        let failure = ask(&world.source, &world.state, "0.1.0").unwrap_err();
        assert_eq!(failure.plain, NOT_SIGNED, "{failure:?}");
        world.untouched();
        // A changed byte of the signed manifest is as bad.
        let world = World::new();
        let manifest = released(&world);
        let changed = manifest.replace("size=", "size=1");
        world.server.serve(MANIFEST, changed.as_bytes());
        assert_eq!(world.check(), None);
        let failure = ask(&world.source, &world.state, "0.1.0").unwrap_err();
        assert_eq!(failure.plain, NOT_SIGNED);
        world.untouched();
    }

    /// `signature` made `length` bytes long by its first line, which nothing
    /// signs. A signature of minisign's new kind of key has about 10,700.
    fn padded(signature: &[u8], length: usize) -> Vec<u8> {
        let first = signature.iter().position(|&byte| byte == b'\n').unwrap();
        let padding = vec![b'x'; length - signature.len()];
        [&signature[..first], &padding, &signature[first..]].concat()
    }

    /// Releases 0.2.0 anew and gives the manifest now served, to be signed
    /// another way. An archive made twice need not have the same bytes.
    fn released(world: &World) -> String {
        let archive = world.archive(NEW);
        world.release("0.2.0", &archive);
        World::manifest("0.2.0", &archive, &world.temp.0)
    }

    #[test]
    fn update_signature_of_10700_bytes_is_judged_by_its_signature() {
        let world = World::new();
        let manifest = released(&world);
        let name = format!("{MANIFEST}.minisig");
        let signature = padded(&world.key.sign(manifest.as_bytes()), 10_700);
        world.server.serve(&name, &signature);
        assert_eq!(world.check().unwrap().version, Version(0, 2, 0));
        // Told again from the copy kept in the state folder.
        assert!(world.check().is_some());
        world.install().unwrap();
        // As long, but made with another key.
        let world = World::new();
        let other = Key::new(&world.temp.0.join("other"));
        let manifest = released(&world);
        let signature = padded(&other.sign(manifest.as_bytes()), 10_700);
        world.server.serve(&name, &signature);
        let failure = ask(&world.source, &world.state, "0.1.0").unwrap_err();
        assert_eq!(failure.plain, NOT_SIGNED, "{failure:?}");
        assert_eq!(world.check(), None);
    }

    #[test]
    fn update_signature_over_16_kb_is_refused() {
        let world = World::new();
        let manifest = released(&world);
        let name = format!("{MANIFEST}.minisig");
        let signature = world.key.sign(manifest.as_bytes());
        world
            .server
            .serve(&name, &padded(&signature, 16 * 1024 + 1));
        let failure = ask(&world.source, &world.state, "0.1.0").unwrap_err();
        assert_eq!(failure.plain, NOT_DOWNLOADED, "{failure:?}");
        assert_eq!(world.check(), None);
        world.server.serve(&name, &padded(&signature, 16 * 1024));
        ask(&world.source, &world.state, "0.1.0").unwrap();
    }

    #[test]
    fn update_signature_limit_leaves_the_manifest_at_4096() {
        let world = World::new();
        // Rightly signed, so only its size is against it.
        let manifest = World::manifest("0.2.0", &world.archive(NEW), &world.temp.0);
        world.publish(&format!("{manifest}{}", "\n".repeat(4097 - manifest.len())));
        let failure = ask(&world.source, &world.state, "0.1.0").unwrap_err();
        assert_eq!(failure.plain, NOT_DOWNLOADED, "{failure:?}");
        assert_eq!(world.check(), None);
    }

    #[test]
    fn update_changed_archive_is_refused() {
        let world = World::new();
        // The very archive the manifest names, so only its SHA-256 differs.
        let mut archive = world.archive(NEW);
        world.release("0.2.0", &archive);
        let last = archive.len() - 1;
        archive[last] ^= 1;
        world.server.serve(ARCHIVE, &archive);
        let failure = world.refused(NOT_AS_SIGNED);
        // The size is the signed one.
        assert!(failure.reason.starts_with("SHA-256 "), "{failure:?}");
    }

    #[test]
    fn update_older_or_same_version_is_never_offered() {
        for version in ["0.0.9", "0.1.0"] {
            let world = World::new();
            world.release(version, &world.archive(NEW));
            assert_eq!(world.check(), None, "{version}");
            world.untouched();
        }
        // Nor one that was kept from before this Spine was updated.
        let world = World::new();
        assert!(world.check().is_some());
        assert_eq!(check(&world.source, &world.state, "0.2.0", NOW), None);
    }

    #[test]
    fn update_too_large_download_is_refused() {
        let world = World::new();
        let longer = [&world.archive(NEW)[..], &[0; 100]].concat();
        // No length told, so only counting the bytes can stop it.
        let head = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        world.server.answer(ARCHIVE, [&head[..], &longer].concat());
        world.refused(NOT_DOWNLOADED);
        // A manifest that names more than any release has.
        let huge = format!(
            "version=0.2.0\nfile={ARCHIVE}\nsize={}\nsha256={}\n",
            LARGEST_ARCHIVE + 1,
            "0".repeat(64)
        );
        assert_eq!(Offer::parse(&huge), None);
    }

    #[test]
    fn update_cut_off_download_is_refused() {
        let world = World::new();
        let archive = world.archive(NEW);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            archive.len()
        );
        let half = &archive[..archive.len() / 2];
        world
            .server
            .answer(ARCHIVE, [head.as_bytes(), half].concat());
        world.refused(NOT_DOWNLOADED);
    }

    /// A program whose archive takes a few seconds to trickle in: the
    /// comment after it does not pack well.
    fn long_program() -> String {
        let mut program = format!("{NEW}exit 0\n");
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..2048 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            program.push_str(&format!("#{x:016x}\n"));
        }
        program
    }

    #[test]
    fn update_slow_but_steady_download_goes_through() {
        let mut world = World::new();
        let program = long_program();
        let archive = world.archive(&program);
        // At 4,000 bytes a second this is more than the stall time.
        assert!(archive.len() > 12_000, "{}", archive.len());
        world.release("0.2.0", &archive);
        world.server.pace(ARCHIVE, Pace::Trickle);
        world.source.stall = 2;
        world.install().unwrap();
        assert_eq!(fs::read_to_string(&world.program).unwrap(), program);
        assert_eq!(world.source.arrived(), archive.len() as u64);
    }

    #[test]
    fn update_slow_download_that_stalls_is_given_up() {
        let mut world = World::new();
        world.server.pace(ARCHIVE, Pace::Stall);
        world.source.stall = 2;
        let failure = world.refused(NOT_DOWNLOADED);
        // curl's "operation too slow", not the server hanging up.
        assert!(failure.reason.contains("(28)"), "{failure:?}");
    }

    #[test]
    fn update_slow_download_is_kept_while_a_step_runs() {
        let mut world = World::new();
        let program = long_program();
        world.release("0.2.0", &world.archive(&program));
        world.server.pace(ARCHIVE, Pace::Trickle);
        world.source.stall = 2;
        let offer = world.check().unwrap();
        let installed = Program::installed(&world.program).unwrap();
        let staged = prepare(&world.source, &offer, &installed).unwrap();
        // A step runs: nothing is installed, and nothing is thrown away.
        let kept = staged.swap(false).unwrap().expect("kept");
        assert_eq!(fs::read_to_string(&world.program).unwrap(), OLD);
        let requests = world.server.heard().len();
        // The last step ends.
        assert!(kept.swap(true).unwrap().is_none());
        assert_eq!(fs::read_to_string(&world.program).unwrap(), program);
        assert_eq!(world.server.heard().len(), requests);
    }

    #[test]
    fn update_redirect_to_http_is_refused() {
        let world = World::new();
        world.server.serve("elsewhere", &world.archive(NEW));
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: {}/elsewhere\r\nContent-Length: 0\r\n\r\n",
            world.server.address
        );
        world.server.answer(ARCHIVE, redirect.into_bytes());
        world.refused(NOT_DOWNLOADED);
        let followed = world.server.heard();
        assert!(!followed.iter().any(|line| line.contains("/elsewhere")));
    }

    #[test]
    fn update_archive_with_a_path_or_a_link_is_refused() {
        type Spoil = fn(&Path) -> Vec<&'static str>;
        let cases: [Spoil; 4] = [
            |_| {
                vec![
                    "-P",
                    "--transform=s,^LICENSE$,../LICENSE,",
                    "LICENSE",
                    "spine",
                ]
            },
            |folder| {
                fs::remove_file(folder.join("LICENSE")).unwrap();
                symlink("/etc/passwd", folder.join("LICENSE")).unwrap();
                vec!["LICENSE", "spine"]
            },
            |folder| {
                fs::remove_file(folder.join("LICENSE")).unwrap();
                fs::hard_link(folder.join("spine"), folder.join("LICENSE")).unwrap();
                vec!["spine", "LICENSE"]
            },
            |folder| {
                fs::write(folder.join("extra"), "").unwrap();
                vec!["spine", "extra"]
            },
        ];
        for spoil in cases {
            let world = World::new();
            let folder = world.stage(NEW);
            let members = spoil(&folder);
            run(
                "tar",
                &[&["-czf", "../a.tar.gz"][..], &members].concat(),
                &folder,
            );
            let archive = fs::read(folder.join("../a.tar.gz")).unwrap();
            world.release("0.2.0", &archive);
            world.refused(NOT_UNPACKED);
        }
    }

    #[test]
    fn update_new_program_that_does_not_start_is_refused() {
        for program in [
            "#!/bin/sh\nexit 1\n",
            "not a program",
            "#!/bin/sh\necho spine 0.1.0\n",
        ] {
            let world = World::new();
            world.release("0.2.0", &world.archive(program));
            world.refused(NOT_STARTED);
        }
    }

    #[test]
    fn update_full_disk_leaves_the_old_program() {
        let mut world = World::new();
        world.source.full_disk = true;
        world.refused(NOT_WRITTEN);
    }

    #[test]
    fn update_not_writable_or_not_ours_to_replace() {
        let world = World::new();
        let folder = world.program.parent().unwrap().to_path_buf();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        let program = Program::installed(&world.program);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(program.is_none());
        world.untouched();
        // A link is not the program, and without its menu entry it was not
        // installed by install.sh.
        let link = world.temp.0.join("prefix/bin/link");
        symlink(&world.program, &link).unwrap();
        assert!(Program::installed(&link).is_none());
        fs::remove_file(link).unwrap();
        let entry = "prefix/share/applications/spine.desktop";
        fs::remove_file(world.temp.0.join(entry)).unwrap();
        assert!(Program::installed(&world.program).is_none());
        assert!(Program::installed(Path::new("/usr/bin/spine")).is_none());
    }

    #[test]
    fn update_run_from_target_only_gets_the_notice() {
        let world = World::new();
        let prefix = world.temp.0.join("target/release");
        let built = prefix.join("bin/spine");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("share/applications")).unwrap();
        fs::write(prefix.join("share/applications/spine.desktop"), "").unwrap();
        fs::write(&built, OLD).unwrap();
        assert!(Program::installed(&built).is_none());
        assert!(world.check().is_some());
    }

    #[test]
    fn update_switched_off_asks_nothing() {
        let world = World::new();
        Kept::switch(&world.state, true);
        assert_eq!(world.check(), None);
        assert!(world.server.heard().is_empty());
        Kept::switch(&world.state, false);
        assert!(world.check().is_some());
    }

    #[test]
    fn update_empty_address_or_key_means_no_source() {
        assert!(Source::new("", "RWkey").is_none());
        assert!(Source::new("https://example.org", "").is_none());
    }

    #[test]
    fn update_built_in_address_and_key_make_a_source() {
        // Only built, never asked: no test asks GitHub for anything.
        let source = Source::new(FEED, PUBLIC_KEY).expect("an address and a key");
        assert_eq!(
            source.page(Version(0, 2, 0)),
            "https://github.com/LastNyx/spine/releases/tag/v0.2.0"
        );
        assert!(PublicKey::from_base64(PUBLIC_KEY).is_ok());
    }

    #[test]
    fn update_no_release_yet_is_quiet_until_the_next_hour() {
        let world = World::new();
        world.server.answers.lock().unwrap().clear();
        let at = |now| check(&world.source, &world.state, "0.1.0", now);
        let requests = || {
            let heard = world.server.heard();
            heard.iter().filter(|l| l.starts_with("GET ")).count()
        };
        assert_eq!(at(NOW), None);
        assert_eq!(at(NOW + HOUR - 1), None);
        // The manifest only: without one there is no signature to ask for.
        assert_eq!(requests(), 1);
        assert_eq!(at(NOW + HOUR), None);
        assert_eq!(requests(), 2);
        assert!(!world.state.join(MANIFEST).exists());
        // What `check` writes to the log, one line for each look.
        let failure = ask(&world.source, &world.state, "0.1.0").unwrap_err();
        assert_eq!(failure.plain, NOT_DOWNLOADED);
        assert!(failure.reason.contains("404"), "{failure:?}");
    }

    #[test]
    fn update_without_curl_nothing_can_be_asked() {
        let mut world = World::new();
        assert!(world.source.can_ask());
        world.source.curl = world.temp.0.join("no-curl");
        assert!(!world.source.can_ask());
    }

    #[test]
    fn update_waits_while_a_step_is_running() {
        let world = World::new();
        let offer = world.check().unwrap();
        let program = Program::installed(&world.program).unwrap();
        let staged = prepare(&world.source, &offer, &program).unwrap();
        let kept = staged.swap(false).unwrap();
        assert!(kept.is_some());
        // Closing Spine before the steps end: nothing is installed or left.
        drop(kept);
        world.untouched();
    }

    #[test]
    fn update_is_refused_if_the_program_was_replaced_meanwhile() {
        let world = World::new();
        let offer = world.check().unwrap();
        let program = Program::installed(&world.program).unwrap();
        let other = world.temp.0.join("other-spine");
        fs::write(&other, OLD).unwrap();
        fs::rename(&other, &world.program).unwrap();
        let staged = prepare(&world.source, &offer, &program).unwrap();
        assert_eq!(staged.swap(true).unwrap_err().plain, CHANGED);
        world.untouched();
    }

    #[test]
    fn update_is_asked_for_once_an_hour_and_later_hides_it_for_a_week() {
        let world = World::new();
        let requests = || {
            world
                .server
                .heard()
                .iter()
                .filter(|l| l.starts_with("GET "))
                .count()
        };
        let at = |now| check(&world.source, &world.state, "0.1.0", now);
        let offer = at(NOW).unwrap();
        assert!(at(NOW + HOUR - 1).is_some());
        assert_eq!(requests(), 2);
        assert!(at(NOW + HOUR).is_some());
        assert_eq!(requests(), 4);
        Kept::put_off(&world.state, offer.version, NOW + HOUR);
        assert_eq!(at(NOW + HOUR + LATER - 1), None);
        assert!(at(NOW + HOUR + LATER).is_some());
        // Only that version is put off.
        world.release("0.3.0", &world.archive(NEW));
        Kept::put_off(&world.state, offer.version, NOW + 10 * DAY);
        assert_eq!(at(NOW + 10 * DAY).unwrap().version, Version(0, 3, 0));
    }

    fn requests(world: &World) -> usize {
        let heard = world.server.heard();
        heard.iter().filter(|l| l.starts_with("GET ")).count()
    }

    #[test]
    fn update_quick_known_version_is_told_of_without_a_request() {
        let world = World::new();
        let known = |now| known(&world.source, &world.state, "0.1.0", now);
        assert_eq!(known(NOW), None);
        assert_eq!(requests(&world), 0);
        world.check().unwrap();
        assert_eq!(known(NOW).unwrap().version, Version(0, 2, 0));
        assert!(known(NOW + 10 * DAY).is_some());
        assert_eq!(requests(&world), 2);
    }

    #[test]
    fn update_quick_put_off_or_switched_off_is_not_told_of() {
        let world = World::new();
        let known = || known(&world.source, &world.state, "0.1.0", NOW);
        let offer = world.check().unwrap();
        Kept::put_off(&world.state, offer.version, NOW);
        assert_eq!(known(), None);
        Kept::change(&world.state, |kept| kept.later = None);
        Kept::switch(&world.state, true);
        assert_eq!(known(), None);
        Kept::switch(&world.state, false);
        assert!(known().is_some());
        assert_eq!(requests(&world), 2);
    }

    #[test]
    fn update_quick_second_start_within_the_hour_asks_nothing() {
        let world = World::new();
        let at = |now| check(&world.source, &world.state, "0.1.0", now);
        assert!(at(NOW).is_some());
        assert!(at(NOW + 3).is_some());
        assert_eq!(requests(&world), 2);
        assert!(at(NOW + HOUR).is_some());
        assert_eq!(requests(&world), 4);
    }

    #[test]
    fn update_quick_failed_look_keeps_the_known_version() {
        let world = World::new();
        let at = |now| check(&world.source, &world.state, "0.1.0", now);
        let offer = at(NOW).unwrap();
        world.server.answers.lock().unwrap().clear();
        assert_eq!(at(NOW + HOUR), Some(offer));
        assert_eq!(requests(&world), 3);
    }

    #[test]
    fn update_quick_clock_that_went_back_looks_again() {
        let world = World::new();
        let at = |now| check(&world.source, &world.state, "0.1.0", now);
        assert!(at(NOW).is_some());
        assert!(at(NOW - DAY).is_some());
        assert_eq!(requests(&world), 4);
    }

    #[test]
    fn update_quick_next_look_is_when_the_hour_has_passed() {
        let world = World::new();
        let next = |now| next_look(&world.state, now).as_secs();
        world.check().unwrap();
        assert_eq!(next(NOW), HOUR);
        assert_eq!(next(NOW + 1), HOUR - 1);
        assert_eq!(next(NOW + HOUR - 1), 1);
        // A look that could not be noted, and a clock that went back.
        assert_eq!(next(NOW + HOUR), HOUR);
        assert_eq!(next(NOW - 1), HOUR);
    }

    #[test]
    fn settings_check_now_works_with_the_look_off() {
        let world = World::new();
        Kept::switch(&world.state, true);
        assert!(Kept::load(&world.state).off);
        assert_eq!(world.check(), None);
        let found = check_now(&world.source, &world.state, "0.1.0", NOW).unwrap();
        assert_eq!(found.unwrap().version, Version(0, 2, 0));
        // The switch is still off.
        assert!(Kept::load(&world.state).off);
    }

    #[test]
    fn settings_check_now_asks_again_and_ends_a_later() {
        let world = World::new();
        let offer = world.check().unwrap();
        Kept::put_off(&world.state, offer.version, NOW);
        assert_eq!(world.check(), None);
        world.release("0.3.0", &world.archive(NEW));
        // Within the hour, and the newest there is.
        let found = check_now(&world.source, &world.state, "0.1.0", NOW).unwrap();
        assert_eq!(found.unwrap().version, Version(0, 3, 0));
        assert_eq!(Kept::load(&world.state).later, None);
        let newest = check_now(&world.source, &world.state, "0.3.0", NOW).unwrap();
        assert_eq!(newest, None);
    }

    #[test]
    fn settings_check_now_says_why_it_failed() {
        let world = World::new();
        world.server.serve(&format!("{MANIFEST}.minisig"), b"junk");
        let failure = check_now(&world.source, &world.state, "0.1.0", NOW).unwrap_err();
        assert_eq!(failure.plain, NOT_SIGNED);
    }

    #[test]
    fn update_previous_puts_the_one_before_back() {
        let world = World::new();
        assert_eq!(go_back(&world.program).unwrap_err().plain, NONE_BEFORE);
        world.install().unwrap();
        let previous = world.program.with_file_name("spine.previous");
        go_back(&world.program).unwrap();
        assert_eq!(fs::read_to_string(&world.program).unwrap(), OLD);
        assert_eq!(fs::read_to_string(&previous).unwrap(), NEW);
        // Started as `spine.previous`, for a new one that does not run.
        go_back(&previous).unwrap();
        assert_eq!(fs::read_to_string(&world.program).unwrap(), NEW);
        assert_eq!(world.beside(), ["spine", "spine.previous"]);
    }

    #[test]
    fn update_clears_only_the_folders_a_killed_run_left() {
        let world = World::new();
        let folder = world.program.parent().unwrap().to_path_buf();
        // No process has so high a number.
        let left = folder.join(".spine-update-4294967295");
        let own = folder.join(format!(".spine-update-{}", std::process::id()));
        let kept = folder.join(".spine-update-notes");
        for path in [&left, &own, &kept] {
            fs::create_dir(path).unwrap();
        }
        world.install().unwrap();
        assert_eq!(
            world.beside(),
            [".spine-update-notes", "spine", "spine.previous"]
        );
    }

    #[test]
    fn update_versions_and_the_release_page() {
        assert!(Version::parse("0.10.0") > Version::parse("0.9.9"));
        for text in ["1.2", "1.2.3.4", "1.2.x", "1.2.3-rc1", "+1.2.3", ""] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
        let feed = "https://example.org/o/r/releases/latest/download";
        let source = Source::new(feed, "k").unwrap();
        assert_eq!(
            source.page(Version(0, 2, 0)),
            "https://example.org/o/r/releases/tag/v0.2.0"
        );
    }
}
