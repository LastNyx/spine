//! The tabs a window was closed with: the folder of each tab and which one is
//! in front, kept in `$XDG_STATE_HOME/spine/tabs`. No GPUI types.
//!
//! Only a plain start reads and keeps them. The first Spine to start holds a
//! lock on them; a second plain start, a start with a path or address, and a
//! measuring mode leave them alone.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rustix::fs::{FlockOperation, flock};

use crate::lock::Locked;

/// The most tabs that are kept.
const MOST: usize = 100;
/// The most that is read of the file: room for 100 long paths.
const LONGEST: u64 = 1 << 20;
/// What the file starts with, and the version it is in.
const HEAD: &str = "spine-tabs\t1\t";

/// The folder of each open tab, and which one is in front.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub tabs: Vec<PathBuf>,
    pub front: usize,
}

impl Kept {
    /// Reads the kept tabs at `path`. `None` when there are none, and, with a
    /// line in the log, when the file cannot be read or holds something else.
    pub fn load(path: &Path) -> Option<Kept> {
        let warn = |why: &dyn std::fmt::Display| log::warn!("{}: {why}", path.display());
        match fs::metadata(path) {
            Ok(found) if found.is_file() => {}
            Ok(_) => {
                warn(&"not a file");
                return None;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                warn(&error);
                return None;
            }
        }
        let mut bytes = Vec::new();
        let read = File::open(path).and_then(|file| file.take(LONGEST + 1).read_to_end(&mut bytes));
        if let Err(error) = read {
            warn(&error);
            return None;
        }
        if bytes.len() as u64 > LONGEST {
            warn(&"too long");
            return None;
        }
        match parse(&bytes) {
            Ok(kept) => Some(kept),
            Err(why) => {
                warn(&why);
                None
            }
        }
    }
}

/// `$XDG_STATE_HOME/spine/tabs` (`~/.local/state/spine/tabs`), beside the
/// theme.
pub fn file() -> Option<PathBuf> {
    Some(crate::log_file::folder()?.parent()?.join("tabs"))
}

/// The lock beside the kept tabs. It is never renamed, so the lock stays
/// with the one window that keeps them.
fn lock_of(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

/// The kept tabs a plain start owns, and the lock on them. The lock is free
/// again when every clone is dropped, and when the process ends however it
/// ends.
#[derive(Clone)]
pub struct Owner {
    inner: Arc<Held>,
}

struct Held {
    path: PathBuf,
    /// Held open for as long as this window keeps the tabs.
    _lock: Locked,
    /// The tabs read when the window began.
    kept: Option<Kept>,
    /// The number of the last write asked for.
    newest: AtomicU64,
    /// One write at a time, so that an older one cannot land after a newer.
    writing: Mutex<()>,
}

impl Owner {
    /// The tabs read when this window began, if any were kept.
    pub fn kept(&self) -> Option<&Kept> {
        self.inner.kept.as_ref()
    }

    /// The number of a write asked for now, for the tabs as they are now.
    /// Writes given out later win over earlier ones that have not landed yet.
    pub fn ask(&self) -> u64 {
        self.inner.newest.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Writes `kept`, the tabs asked for with `ask` from `ask()`. Safe from
    /// any thread: a write overtaken by a later one is dropped, and
    /// `Ok(false)` says so.
    pub fn store(&self, kept: &Kept, ask: u64) -> io::Result<bool> {
        let _one = self
            .inner
            .writing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.inner.newest.load(Ordering::SeqCst) != ask {
            return Ok(false);
        }
        store(&self.inner.path, kept).map(|()| true)
    }
}

/// Takes the kept tabs for a window: the lock on them and what was kept.
/// `None` when this start is not a plain one (a path or address was given, or
/// something is measured), when another Spine holds the kept tabs, and when
/// there is no state folder to keep them in.
pub fn take(path: Option<PathBuf>, plain: bool) -> Option<Owner> {
    if !plain {
        return None;
    }
    let path = path?;
    let folder = path.parent()?;
    if let Err(error) = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
    {
        log::warn!("{}: {error}", folder.display());
        return None;
    }
    let lock_at = lock_of(&path);
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_at);
    let lock = match lock {
        Ok(lock) => lock,
        Err(error) => {
            log::warn!("{}: {error}", lock_at.display());
            return None;
        }
    };
    // A second plain start, while the first holds them, has no kept tabs.
    if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        return None;
    }
    let kept = Kept::load(&path);
    Some(Owner {
        inner: Arc::new(Held {
            path,
            _lock: Locked::new(lock),
            kept,
            newest: AtomicU64::new(0),
            writing: Mutex::new(()),
        }),
    })
}

/// Writes `kept` at `path`: at most 100 tabs, readable by this user alone,
/// through a new file renamed into place. Not for the UI thread.
fn store(path: &Path, kept: &Kept) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let new = path.with_extension(format!("new-{}", std::process::id()));
    let _ = fs::remove_file(&new);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(&encode(kept))?;
    drop(file);
    fs::rename(&new, path)
}

/// The bytes of the file: the front tab, then each folder as its length and
/// its bytes, so that any name survives.
fn encode(kept: &Kept) -> Vec<u8> {
    let count = kept.tabs.len().min(MOST);
    let front = if kept.front < count { kept.front } else { 0 };
    let mut out = HEAD.as_bytes().to_vec();
    out.extend_from_slice(front.to_string().as_bytes());
    out.push(b'\n');
    for path in &kept.tabs[..count] {
        let bytes = path.as_os_str().as_bytes();
        out.extend_from_slice(bytes.len().to_string().as_bytes());
        out.push(b'\n');
        out.extend_from_slice(bytes);
        out.push(b'\n');
    }
    out
}

/// Reads the bytes of the file. An error says what is wrong with them.
fn parse(bytes: &[u8]) -> Result<Kept, String> {
    let mut at = 0;
    let head = next_line(bytes, &mut at)?;
    let mut fields = head.split(|&b| b == b'\t');
    let (name, version, front) = (fields.next(), fields.next(), fields.next());
    let known =
        fields.next().is_none() && name == Some(&b"spine-tabs"[..]) && version == Some(&b"1"[..]);
    if !known {
        return Err("not kept tabs".into());
    }
    let front = number(front.unwrap_or_default())?;
    let mut tabs = Vec::new();
    while at < bytes.len() {
        if tabs.len() >= MOST {
            return Err("more than 100 tabs".into());
        }
        let len = number(next_line(bytes, &mut at)?)?;
        let end = at.checked_add(len).ok_or("a path cut short")?;
        if end > bytes.len() {
            return Err("a path cut short".into());
        }
        let path = &bytes[at..end];
        if path.is_empty() || path.contains(&0) {
            return Err("not a path".into());
        }
        at = end;
        if bytes.get(at) != Some(&b'\n') {
            return Err("a path without its end".into());
        }
        at += 1;
        tabs.push(PathBuf::from(OsString::from_vec(path.to_vec())));
    }
    if tabs.is_empty() {
        return Err("no tabs".into());
    }
    if front >= tabs.len() {
        return Err("the front tab is not there".into());
    }
    Ok(Kept { tabs, front })
}

/// The next line of `bytes` up to its newline, from `at` on; `at` then points
/// past it.
pub(crate) fn next_line<'a>(bytes: &'a [u8], at: &mut usize) -> Result<&'a [u8], String> {
    let rest = &bytes[*at..];
    let end = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("a line without its end")?;
    *at += end + 1;
    Ok(&rest[..end])
}

/// A number of the file: digits only, and not too many for a `usize`.
pub(crate) fn number(bytes: &[u8]) -> Result<usize, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "a number expected".to_string())?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err("a number expected".into());
    }
    text.parse::<usize>()
        .map_err(|_| "a number expected".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;
    use crate::tabs::Tabs;
    use std::os::unix::fs::PermissionsExt;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    fn kept(names: &[&str], front: usize) -> Kept {
        Kept {
            tabs: paths(names),
            front,
        }
    }

    fn folders(tabs: &Tabs) -> Vec<PathBuf> {
        tabs.tabs()
            .iter()
            .map(|tab| tab.path().to_path_buf())
            .collect()
    }

    /// Writes `written` the way the window does: asked for, then stored.
    fn save(owner: &Owner, written: &Kept) -> io::Result<bool> {
        owner.store(written, owner.ask())
    }

    #[test]
    fn lock_ends_with_the_last_clone_of_the_kept_tabs() {
        let temp = Temp::new("kept-lock");
        let path = temp.0.join("spine/tabs");
        let owner = take(Some(path.clone()), true).unwrap();
        let copy = owner.inner._lock.try_clone().unwrap();
        let other = owner.clone();
        drop(owner);
        assert!(take(Some(path.clone()), true).is_none());
        drop(other);
        assert!(take(Some(path), true).is_some());
        drop(copy);
    }

    #[test]
    fn kept_tabs_are_stored_and_read_back_in_order_with_the_front_one() {
        let temp = Temp::new("kept-order");
        let path = temp.0.join("spine/tabs");
        assert_eq!(Kept::load(&path), None);
        let first = kept(&["/a", "/b", "/c"], 2);
        store(&path, &first).unwrap();
        assert_eq!(Kept::load(&path), Some(first));
        // The owner writes the same file, through a new one renamed in.
        let owner = take(Some(path.clone()), true).unwrap();
        let second = kept(&["/b", "/a"], 0);
        assert!(save(&owner, &second).unwrap());
        assert_eq!(Kept::load(&path), Some(second));
        // Readable by this user alone, and nothing half written is left.
        let mode = |at: &Path| fs::metadata(at).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let mut names: Vec<OsString> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|found| found.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![OsString::from("tabs"), OsString::from("tabs.lock")]
        );
    }

    #[test]
    fn kept_tabs_names_that_are_not_utf8_or_hold_a_newline_survive() {
        let temp = Temp::new("kept-names");
        let path = temp.0.join("spine/tabs");
        let folders = [
            temp.0.join("plain"),
            temp.0.join(OsString::from_vec(b"not-\xff-utf8".to_vec())),
            temp.0.join("two\nlines"),
            temp.0.join("a\tb"),
        ];
        for folder in &folders {
            fs::create_dir(folder).unwrap();
        }
        let written = Kept {
            tabs: folders.to_vec(),
            front: 1,
        };
        store(&path, &written).unwrap();
        assert_eq!(Kept::load(&path), Some(written));
        // The bytes are there as they are, not escaped.
        let bytes = fs::read(&path).unwrap();
        let odd = folders[1].as_os_str().as_bytes();
        assert!(bytes.windows(odd.len()).any(|part| part == odd));
    }

    #[test]
    fn kept_tabs_missing_is_none() {
        let temp = Temp::new("kept-missing");
        let path = temp.0.join("spine/tabs");
        assert_eq!(Kept::load(&path), None);
        // The folder is there, the file is not.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(Kept::load(&path), None);
    }

    #[test]
    fn kept_tabs_junk_is_none() {
        let temp = Temp::new("kept-junk");
        let path = temp.0.join("tabs");
        assert_eq!(parse(b"spine-tabs\t1\t0\n2\n/a\n"), Ok(kept(&["/a"], 0)));
        let mut cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"spine-tabs\n".to_vec(),
            b"spine-tabs\t1\n".to_vec(),
            b"spine-tabs\t1\tone\n".to_vec(),
            // Another version.
            b"spine-tabs\t2\t0\n2\n/a\n".to_vec(),
            // No tabs at all.
            b"spine-tabs\t1\t0\n".to_vec(),
            // The front tab is not among them.
            b"spine-tabs\t1\t1\n2\n/a\n".to_vec(),
            // A path cut short.
            b"spine-tabs\t1\t0\n9\n/a\n".to_vec(),
            // A length that is not a number.
            b"spine-tabs\t1\t0\nx\n/a\n".to_vec(),
            // Bytes after the last path.
            b"spine-tabs\t1\t0\n2\n/a\nextra".to_vec(),
            // A path without its end.
            b"spine-tabs\t1\t0\n2\n/aX".to_vec(),
            // A path that cannot be one.
            b"spine-tabs\t1\t0\n0\n\n".to_vec(),
            b"spine-tabs\t1\t0\n3\n/a\0\n".to_vec(),
        ];
        let mut many = b"spine-tabs\t1\t0\n".to_vec();
        for _ in 0..101 {
            many.extend_from_slice(b"2\n/a\n");
        }
        cases.push(many);
        for junk in cases {
            fs::write(&path, &junk).unwrap();
            assert_eq!(Kept::load(&path), None, "{junk:?}");
        }
        // A folder in its place.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(Kept::load(&path), None);
    }

    #[test]
    fn kept_tabs_over_100_are_cut_to_the_first_100() {
        let temp = Temp::new("kept-many");
        let path = temp.0.join("spine/tabs");
        let all: Vec<PathBuf> = (0..120)
            .map(|n| PathBuf::from(format!("/folder{n}")))
            .collect();
        let many = Kept {
            tabs: all.clone(),
            front: 119,
        };
        store(&path, &many).unwrap();
        let read = Kept::load(&path).unwrap();
        assert_eq!(read.tabs.as_slice(), &all[..100]);
        // The front tab was not kept: the first of the 100 is in front.
        assert_eq!(read.front, 0);
        let many = Kept {
            tabs: all,
            front: 50,
        };
        store(&path, &many).unwrap();
        let read = Kept::load(&path).unwrap();
        assert_eq!(read.tabs.len(), 100);
        assert_eq!(read.front, 50);
        // A file that claims more than 100 tabs is not trusted.
        let mut bytes = b"spine-tabs\t1\t0\n".to_vec();
        for _ in 0..101 {
            bytes.extend_from_slice(b"2\n/a\n");
        }
        fs::write(&path, &bytes).unwrap();
        assert_eq!(Kept::load(&path), None);
    }

    #[test]
    fn kept_tabs_a_start_with_a_path_neither_reads_nor_changes_them() {
        let temp = Temp::new("kept-path-start");
        let path = temp.0.join("spine/tabs");
        let before = kept(&["/a", "/b"], 1);
        store(&path, &before).unwrap();
        let bytes = fs::read(&path).unwrap();
        // Not a plain start: nothing is read and the file is left alone.
        assert!(take(Some(path.clone()), false).is_none());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        // And no lock is taken: a plain start still takes them.
        let owner = take(Some(path.clone()), true).unwrap();
        assert_eq!(owner.kept(), Some(&before));
        let after = kept(&["/c"], 0);
        assert!(save(&owner, &after).unwrap());
        assert_eq!(Kept::load(&path), Some(after));
    }

    #[test]
    fn kept_tabs_a_second_window_gets_none_while_the_first_holds_them() {
        let temp = Temp::new("kept-second");
        let path = temp.0.join("spine/tabs");
        let first = take(Some(path.clone()), true).unwrap();
        assert!(take(Some(path.clone()), true).is_none());
        // The first keeps writing them.
        let written = kept(&["/one"], 0);
        assert!(save(&first, &written).unwrap());
        assert_eq!(Kept::load(&path), Some(written.clone()));
        // A clone holds the lock too.
        let again = first.clone();
        drop(first);
        assert!(take(Some(path.clone()), true).is_none());
        // The lock is free again once the holder ends.
        drop(again);
        let second = take(Some(path.clone()), true).unwrap();
        assert_eq!(second.kept(), Some(&written));
        // No state folder at all: nothing kept.
        assert!(take(None, true).is_none());
    }

    #[test]
    fn kept_tabs_only_the_front_tab_asks_for_a_read_at_start() {
        for front in 0..3usize {
            let mut tabs = Tabs::from_kept(&kept(&["/a", "/b", "/c"], front));
            assert_eq!(tabs.len(), 3);
            assert_eq!(tabs.active_index(), front);
            assert_eq!(folders(&tabs), paths(&["/a", "/b", "/c"]));
            let reads = tabs.take_reads();
            assert_eq!(reads.len(), 1, "front {front}");
            assert_eq!(reads[0].1, PathBuf::from(["/a", "/b", "/c"][front]));
            assert_eq!(reads[0].0, tabs.active().visit());
        }
        let mut tabs = Tabs::from_kept(&kept(&["/a", "/b", "/c"], 0));
        tabs.take_reads();
        // A kept tab is read when it is first shown, and once.
        tabs.switch(1);
        let reads = tabs.take_reads();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].1, PathBuf::from("/b"));
        tabs.switch(0);
        assert!(tabs.take_reads().is_empty());
        tabs.switch(1);
        assert!(tabs.take_reads().is_empty());
        // A kept tab that comes to the front by a close is read then.
        assert!(!tabs.close(1));
        let reads = tabs.take_reads();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].1, PathBuf::from("/c"));
        assert_eq!(tabs.active_index(), 1);
        assert_eq!(tabs.active().path(), Path::new("/c"));
    }

    #[test]
    fn kept_tabs_a_folder_that_is_gone_keeps_its_tab() {
        let temp = Temp::new("kept-gone");
        let path = temp.0.join("spine/tabs");
        let gone = temp.0.join("gone");
        fs::create_dir(&gone).unwrap();
        let tabs = Tabs::new(gone.clone());
        store(&path, &tabs.kept()).unwrap();
        fs::remove_dir(&gone).unwrap();
        // The tab is still there, on the folder that is no longer.
        let read = Kept::load(&path).unwrap();
        assert_eq!(read.tabs, vec![gone.clone()]);
        let mut restored = Tabs::from_kept(&read);
        assert_eq!(restored.active().path(), gone.as_path());
        let (visit, asked) = restored.take_reads().remove(0);
        assert_eq!(asked, gone);
        // Its read gives the message a missing folder has always shown.
        assert!(restored.finish_read(visit, crate::reader::read_all(&asked)));
        let error = restored.active().rows().unwrap().as_ref().unwrap_err();
        assert!(error.contains("gone"), "{error}");
    }

    #[test]
    fn kept_tabs_closing_the_last_tab_leaves_that_one_kept() {
        let temp = Temp::new("kept-last");
        let path = temp.0.join("spine/tabs");
        let mut tabs = Tabs::new("/one".into());
        tabs.open_path_in_background("/two".into());
        assert!(!tabs.close(0));
        let saved = tabs.kept();
        assert_eq!(saved, kept(&["/two"], 0));
        // Closing the last tab closes Spine, and it is the one kept.
        assert!(tabs.close(0));
        assert_eq!(tabs.kept(), saved);
        assert_eq!(folders(&tabs), paths(&["/two"]));
        // A window with one tab closes with that tab kept, nothing to reopen.
        let mut single = Tabs::from_kept(&saved);
        assert!(single.close(0));
        assert_eq!(single.kept(), saved);
        assert!(!single.can_reopen());
        store(&path, &single.kept()).unwrap();
        let read = Kept::load(&path).unwrap();
        assert_eq!(read, saved);
        assert_eq!(Tabs::from_kept(&read).active().path(), Path::new("/two"));
    }

    #[test]
    fn kept_tabs_closed_tabs_open_again_in_order_at_their_place() {
        let mut tabs = Tabs::new("/a".into());
        for path in ["/b", "/c", "/d"] {
            tabs.open_path_in_background(path.into());
        }
        assert!(!tabs.close(2));
        assert!(!tabs.close(0));
        assert_eq!(folders(&tabs), paths(&["/b", "/d"]));
        tabs.take_reads();
        // The tab closed last comes back first, at its place, in front.
        assert!(tabs.reopen());
        let reads = tabs.take_reads();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].1, PathBuf::from("/a"));
        assert_eq!(tabs.active_index(), 0);
        assert_eq!(folders(&tabs), paths(&["/a", "/b", "/d"]));
        assert!(tabs.reopen());
        assert_eq!(tabs.active_index(), 2);
        assert_eq!(folders(&tabs), paths(&["/a", "/b", "/c", "/d"]));
        // Nothing left to open: nothing happens.
        assert!(!tabs.can_reopen());
        assert!(!tabs.reopen());
        assert_eq!(tabs.active_index(), 2);
        assert_eq!(folders(&tabs), paths(&["/a", "/b", "/c", "/d"]));
        // A reopened tab is the tab it was, with its history.
        let mut tabs = Tabs::new("/x".into());
        tabs.navigate("/x/in".into());
        tabs.open_path_in_background("/y".into());
        assert!(!tabs.close(0));
        assert_eq!(tabs.active().path(), Path::new("/y"));
        assert!(tabs.reopen());
        assert_eq!(tabs.active().path(), Path::new("/x/in"));
        assert!(tabs.back());
        assert_eq!(tabs.active().path(), Path::new("/x"));
    }

    #[test]
    fn kept_tabs_at_most_20_closed_tabs_open_again() {
        let mut tabs = Tabs::new("/t0".into());
        for n in 1..=25 {
            tabs.open_path_in_background(PathBuf::from(format!("/t{n}")));
        }
        for _ in 1..=25 {
            assert!(!tabs.close(1));
        }
        assert_eq!(tabs.tabs().len(), 1);
        let mut back = 0;
        while tabs.reopen() {
            back += 1;
            if back > 25 {
                break;
            }
        }
        assert_eq!(back, 20);
        let expected: Vec<PathBuf> = std::iter::once(PathBuf::from("/t0"))
            .chain((6..=25).map(|n| PathBuf::from(format!("/t{n}"))))
            .collect();
        assert_eq!(folders(&tabs), expected);
    }
}
