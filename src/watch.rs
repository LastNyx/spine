//! Watching the folders of the open tabs with inotify. No GPUI types.
//!
//! The watcher's thread only notes, in each tab's `Inbox`, which names have
//! changed. The window collects them for `WINDOW` and then has `Follow` look at
//! those names, or read the whole folder again, away from the UI thread.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use notify::event::{ModifyKind, RenameMode};
use notify::{Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};

use crate::listing::{Order, Row};
use crate::mosaic::Touched;
use crate::reader::{self, Reader, Ticket};

/// How long events are collected before they are applied.
pub const WINDOW: Duration = Duration::from_millis(100);
/// More events than this in one window: the folder is read again.
const MOST_EVENTS: usize = 2000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What has happened to one tab's folder and is not applied yet.
#[derive(Debug, Default)]
pub struct Inbox(Mutex<Pending>);

#[derive(Debug, Default)]
struct Pending {
    names: HashSet<OsString>,
    /// Those that came or went, not only had their contents or dates changed:
    /// all the name index needs.
    moved: HashSet<OsString>,
    events: usize,
    reread: bool,
    /// What happened is not known, so neither is what came or went.
    lost: bool,
    closed: bool,
    waker: Option<Waker>,
}

impl Pending {
    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl Inbox {
    fn event(&self, name: &OsStr, moved: bool) {
        let mut pending = lock(&self.0);
        if moved {
            pending.moved.insert(name.to_os_string());
        }
        pending.events += 1;
        if pending.events > MOST_EVENTS {
            pending.reread = true;
            pending.names.clear();
        } else if !pending.reread {
            pending.names.insert(name.to_os_string());
        }
        pending.wake();
    }

    /// Asks for the whole folder again.
    pub fn reread(&self) {
        let mut pending = lock(&self.0);
        pending.reread = true;
        pending.lost = true;
        pending.names.clear();
        pending.wake();
    }

    /// The tab has moved on or closed.
    pub fn close(&self) {
        let mut pending = lock(&self.0);
        pending.closed = true;
        pending.wake();
    }

    /// Waits until there is something to collect, or the inbox is closed.
    pub async fn ready(&self) {
        std::future::poll_fn(|context| {
            let mut pending = lock(&self.0);
            if pending.closed || pending.reread || !pending.names.is_empty() {
                Poll::Ready(())
            } else {
                pending.waker = Some(context.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    /// What has happened since the last call. `None` once closed.
    fn take(&self) -> Option<Taken> {
        let mut pending = lock(&self.0);
        if pending.closed {
            return None;
        }
        pending.events = 0;
        let moved = std::mem::take(&mut pending.moved);
        Some(Taken {
            names: std::mem::take(&mut pending.names),
            reread: std::mem::take(&mut pending.reread),
            moved: (!std::mem::take(&mut pending.lost)).then_some(moved),
        })
    }
}

struct Taken {
    /// The changed names, unless everything is to be read again.
    names: HashSet<OsString>,
    reread: bool,
    /// The names that came or went, `None` if any may have.
    moved: Option<HashSet<OsString>>,
}

/// What has to change in a tab's list.
#[derive(Debug)]
pub enum Change {
    /// Names that are no longer there, and rows that are new or different.
    Names {
        gone: HashSet<OsString>,
        put: Vec<Row>,
    },
    /// The whole folder afresh, or why it cannot be read.
    Reread(Result<Vec<Row>, String>),
}

impl Change {
    /// What it changed in `folder`.
    pub fn touched(&self, folder: &Path) -> Touched {
        match self {
            Change::Names { gone, put } => {
                let names = gone.iter().map(OsString::as_os_str);
                let names = names.chain(put.iter().map(Row::file_name));
                Touched::of(names.map(|name| folder.join(name)))
            }
            Change::Reread(_) => Touched::of([folder]),
        }
    }
}

type Folders = Arc<Mutex<HashMap<PathBuf, Vec<Arc<Ticket>>>>>;

/// Told of a folder and the names that changed in it, `None` for any of them.
type Listener = Box<dyn Fn(PathBuf, Option<HashSet<OsString>>) + Send + Sync>;

/// One inotify watcher for every tab; tabs on one folder share its watch.
pub struct Watches {
    folders: Folders,
    /// `None` if inotify is not to be had. Never locked by the watcher's own
    /// thread: its calls wait for that thread.
    watcher: Mutex<Option<RecommendedWatcher>>,
    /// The name index, which takes in what the tabs see.
    listener: OnceLock<Listener>,
}

impl Watches {
    pub fn new() -> Self {
        let folders = Folders::default();
        let seen = folders.clone();
        // Without `CORE` our own reads would be reported too.
        let config = Config::default().with_event_kinds(EventKindMask::CORE);
        let watcher = RecommendedWatcher::new(move |event| deliver(&seen, event), config);
        if let Err(error) = &watcher {
            log::error!("folders will not update by themselves: {error}");
        }
        Watches {
            folders,
            watcher: Mutex::new(watcher.ok()),
            listener: OnceLock::new(),
        }
    }

    /// As where no watch can be set.
    #[cfg(test)]
    fn none() -> Self {
        Watches {
            folders: Folders::default(),
            watcher: Mutex::new(None),
            listener: OnceLock::new(),
        }
    }

    /// Has `listener` told of every change collected from now on. It runs on
    /// the collecting thread and must not block. Only the first one is kept.
    pub fn listen(
        &self,
        listener: impl Fn(PathBuf, Option<HashSet<OsString>>) + Send + Sync + 'static,
    ) {
        let _ = self.listener.set(Box::new(listener));
    }

    fn tell(&self, path: &Path, names: Option<&HashSet<OsString>>) {
        if let Some(listener) = self.listener.get()
            && names.is_none_or(|names| !names.is_empty())
        {
            listener(path.to_path_buf(), names.cloned());
        }
    }

    /// A watch that cannot be set (the limit is reached, the file system has
    /// none) is done without: F5 reads such a folder again.
    fn set(watcher: &mut Option<RecommendedWatcher>, path: &Path) {
        if let Some(watcher) = watcher
            && let Err(error) = watcher.watch(path, RecursiveMode::NonRecursive)
        {
            log::warn!("{}: not watched: {error}", path.display());
        }
    }

    fn add(&self, path: &Path, ticket: Arc<Ticket>) {
        let mut watcher = lock(&self.watcher);
        // Listed first, so that no event of the new watch is lost.
        lock(&self.folders)
            .entry(path.to_path_buf())
            .or_default()
            .push(ticket);
        Self::set(&mut watcher, path);
    }

    /// The path may name another folder than when it was first watched.
    fn renew(&self, path: &Path) {
        if path.is_dir() {
            Self::set(&mut lock(&self.watcher), path);
        }
    }

    fn remove(&self, path: &Path, ticket: &Arc<Ticket>) {
        let mut watcher = lock(&self.watcher);
        let last = {
            let mut folders = lock(&self.folders);
            let Some(tickets) = folders.get_mut(path) else {
                return;
            };
            tickets.retain(|other| !Arc::ptr_eq(other, ticket));
            let last = tickets.is_empty();
            if last {
                folders.remove(path);
            }
            last
        };
        if last && let Some(watcher) = watcher.as_mut() {
            // Fails when the folder is gone and its watch with it.
            let _ = watcher.unwatch(path);
        }
    }
}

/// Notes one event in the inboxes it concerns. Runs on the watcher's thread.
fn deliver(folders: &Folders, event: notify::Result<Event>) {
    let Ok(event) = event else {
        return;
    };
    let folders = lock(folders);
    // The kernel's queue overflowed: anything may have happened.
    if event.need_rescan() {
        for ticket in folders.values().flatten() {
            ticket.changes.reread();
        }
        return;
    }
    // `Both` only repeats the two halves of a rename.
    if matches!(
        event.kind,
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Name(RenameMode::Both))
    ) {
        return;
    }
    let left = matches!(
        event.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    );
    let moved = !matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
    );
    for path in &event.paths {
        // The folder itself: reading it again tells what became of it.
        if left && let Some(tickets) = folders.get(path) {
            tickets.iter().for_each(|ticket| ticket.changes.reread());
        }
        if let Some((parent, name)) = path.parent().zip(path.file_name())
            && let Some(tickets) = folders.get(parent)
        {
            tickets
                .iter()
                .for_each(|ticket| ticket.changes.event(name, moved));
        }
    }
}

/// One visit's watch, dropped with it. All of it blocks: keep it off the UI
/// thread, the drop too.
pub struct Follow {
    watches: Arc<Watches>,
    path: PathBuf,
    ticket: Arc<Ticket>,
}

impl Follow {
    /// Call before the folder is read, so that no change falls between.
    pub fn new(watches: Arc<Watches>, path: PathBuf, ticket: Arc<Ticket>) -> Self {
        // A mount that hangs does so here, before the shared watcher is held.
        let _ = fs::metadata(&path);
        watches.add(&path, ticket.clone());
        Follow {
            watches,
            path,
            ticket,
        }
    }

    /// What has changed since the last call. `None` once the tab has moved on.
    /// Call it only when the first read is over.
    pub fn collect(&self) -> Option<Change> {
        let Taken {
            names,
            reread,
            moved,
        } = self.ticket.changes.take()?;
        // A folder held open elsewhere reports its removal late.
        let gone = !self.path.is_dir();
        if reread || gone {
            self.watches.renew(&self.path);
            let moved = moved.filter(|_| !gone);
            self.watches.tell(&self.path, moved.as_ref());
            let rows = self.read();
            return (!self.ticket.stopped()).then_some(Change::Reread(rows));
        }
        self.watches.tell(&self.path, moved.as_ref());
        let (mut gone, mut put) = (HashSet::new(), Vec::new());
        for name in names {
            let path = self.path.join(&name);
            // Of the entry itself: a broken link is still listed.
            match fs::symlink_metadata(&path) {
                Ok(entry) => {
                    let mut row = Row::new(0, name, entry.is_dir());
                    row.set_meta(reader::meta(&path));
                    put.push(row);
                }
                Err(_) => {
                    gone.insert(name);
                }
            }
        }
        Some(Change::Names { gone, put })
    }

    fn read(&self) -> Result<Vec<Row>, String> {
        let mut reader = Reader::new(self.path.clone(), Order::default(), self.ticket.clone());
        let (mut rows, mut stats) = (Vec::new(), HashMap::new());
        while let Some(update) = reader.next() {
            let update = update?;
            rows.extend(update.rows);
            stats.extend(update.stats);
        }
        // Sizes come apart from the names; the ids join them.
        for row in &mut rows {
            if let Some(meta) = stats.get(&row.id) {
                row.set_meta(*meta);
            }
        }
        Ok(rows)
    }
}

impl Drop for Follow {
    fn drop(&mut self) {
        self.watches.remove(&self.path, &self.ticket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::Stat;
    use crate::reader::read_all;
    use crate::tabs::Tabs;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake};
    use std::time::Instant;

    /// A directory of this test's own, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("spine-watch-{label}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Reads the tab's newest visit and follows it, as the window does.
    fn open(tabs: &mut Tabs, watches: &Arc<Watches>) -> (u64, Follow) {
        let (visit, path) = tabs.take_reads().pop().unwrap();
        let ticket = tabs.ticket(visit).unwrap();
        let follow = Follow::new(watches.clone(), path.clone(), ticket.clone());
        let mut reader = Reader::new(path, Order::default(), ticket);
        while let Some(update) = reader.next() {
            tabs.apply(visit, update);
        }
        (visit, follow)
    }

    /// A tab showing all of `path`.
    fn watched(path: &Path, watches: Watches) -> (Tabs, u64, Follow, Arc<Watches>) {
        let watches = Arc::new(watches);
        let mut tabs = Tabs::new(path.to_path_buf());
        tabs.toggle_hidden();
        let (visit, follow) = open(&mut tabs, &watches);
        (tabs, visit, follow, watches)
    }

    type Shown = Vec<(OsString, bool, u64, Option<i64>, Stat)>;

    fn shown<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Shown {
        rows.into_iter()
            .map(|row| {
                let name = row.file_name().to_os_string();
                (name, row.is_dir, row.size, row.modified, row.stat)
            })
            .collect()
    }

    fn listed(tabs: &Tabs) -> Shown {
        shown(tabs.active().rows().unwrap().as_ref().unwrap().iter())
    }

    /// Applies what arrives until `done`, for five seconds at most.
    fn settle(tabs: &mut Tabs, visit: u64, follow: &Follow, done: impl Fn(&Tabs) -> bool) {
        let start = Instant::now();
        while !done(tabs) {
            assert!(start.elapsed() < Duration::from_secs(5), "never settled");
            std::thread::sleep(WINDOW);
            if let Some(change) = follow.collect() {
                tabs.apply_change(visit, change);
            }
        }
    }

    fn matches_a_fresh_read(tabs: &mut Tabs, visit: u64, follow: &Follow, path: &Path) {
        let fresh = shown(&read_all(path).unwrap());
        settle(tabs, visit, follow, |tabs| listed(tabs) == fresh);
    }

    #[test]
    fn create_delete_rename_and_append_reach_the_rows() {
        let temp = Temp::new("changes");
        for name in ["gone", "old", "grows", "stays"] {
            fs::write(temp.0.join(name), "abc").unwrap();
        }
        let (mut tabs, visit, follow, _) = watched(&temp.0, Watches::new());

        fs::write(temp.0.join("new"), "hello").unwrap();
        fs::write(temp.0.join(".dot"), "").unwrap();
        fs::create_dir(temp.0.join("folder")).unwrap();
        std::os::unix::fs::symlink("/nowhere-at-all", temp.0.join("broken")).unwrap();
        matches_a_fresh_read(&mut tabs, visit, &follow, &temp.0);

        fs::remove_file(temp.0.join("gone")).unwrap();
        fs::rename(temp.0.join("old"), temp.0.join("renamed")).unwrap();
        let mut file = fs::File::options()
            .append(true)
            .open(temp.0.join("grows"))
            .unwrap();
        file.write_all(b"more").unwrap();
        drop(file);
        matches_a_fresh_read(&mut tabs, visit, &follow, &temp.0);
        assert_eq!(listed(&tabs).len(), 7);
    }

    #[test]
    fn five_thousand_files_at_once_end_in_one_correct_list() {
        let temp = Temp::new("many");
        let (mut tabs, visit, follow, _) = watched(&temp.0, Watches::new());
        for i in 0..5_000 {
            fs::write(temp.0.join(format!("f{i}")), "abc").unwrap();
        }
        matches_a_fresh_read(&mut tabs, visit, &follow, &temp.0);
        assert_eq!(listed(&tabs).len(), 5_000);
    }

    #[test]
    fn more_than_2000_events_read_the_folder_again() {
        let inbox = Inbox::default();
        for _ in 0..MOST_EVENTS {
            inbox.event("a".as_ref(), true);
        }
        let Taken { names, reread, .. } = inbox.take().unwrap();
        assert_eq!((names.len(), reread), (1, false));
        for _ in 0..=MOST_EVENTS {
            inbox.event("a".as_ref(), true);
        }
        let Taken { names, reread, .. } = inbox.take().unwrap();
        assert_eq!((names.len(), reread), (0, true));
    }

    #[test]
    fn a_queue_overflow_reads_every_folder_again() {
        let folders = Folders::default();
        let ticket = Arc::<Ticket>::default();
        lock(&folders).insert("/a".into(), vec![ticket.clone()]);
        let overflow = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        deliver(&folders, Ok(overflow));
        assert!(ticket.changes.take().unwrap().reread);
    }

    #[test]
    fn the_listener_hears_what_is_collected() {
        let temp = Temp::new("listener");
        let (mut tabs, visit, follow, watches) = watched(&temp.0, Watches::new());
        let heard = Arc::new(Mutex::new(Vec::new()));
        let into = heard.clone();
        watches.listen(move |path, names| lock(&into).push((path, names)));
        fs::write(temp.0.join("new"), "").unwrap();
        matches_a_fresh_read(&mut tabs, visit, &follow, &temp.0);
        let new = Some(HashSet::from([OsString::from("new")]));
        assert_eq!(lock(&heard)[0], (temp.0.clone(), new));
        lock(&heard).clear();
        follow.ticket.changes.reread();
        follow.collect();
        assert_eq!(*lock(&heard), [(temp.0.clone(), None)]);
    }

    #[test]
    fn writes_to_a_file_are_not_told_to_the_listener() {
        use notify::event::{CreateKind, DataChange, MetadataKind};
        let temp = Temp::new("writes");
        fs::write(temp.0.join("log"), "").unwrap();
        let (_tabs, _, follow, watches) = watched(&temp.0, Watches::none());
        let heard = Arc::new(Mutex::new(Vec::new()));
        let into = heard.clone();
        watches.listen(move |path, names| lock(&into).push((path, names)));
        let send = |kind| {
            let event = Event::new(kind).add_path(temp.0.join("log"));
            deliver(&watches.folders, Ok(event));
        };

        for at in 0..1000 {
            send(EventKind::Modify(if at % 2 == 0 {
                ModifyKind::Data(DataChange::Any)
            } else {
                ModifyKind::Metadata(MetadataKind::Any)
            }));
            if at % 10 == 0 {
                follow.collect();
            }
        }
        follow.collect();
        assert_eq!(*lock(&heard), []);

        // More at once than the tab takes one by one.
        for _ in 0..=MOST_EVENTS {
            send(EventKind::Modify(ModifyKind::Data(DataChange::Any)));
        }
        follow.collect();
        assert_eq!(*lock(&heard), []);

        send(EventKind::Create(CreateKind::File));
        follow.collect();
        let log = Some(HashSet::from([OsString::from("log")]));
        assert_eq!(*lock(&heard), [(temp.0.clone(), log)]);
    }

    #[test]
    fn closing_a_tab_drops_its_watch() {
        let temp = Temp::new("closing");
        let (mut tabs, _, first, watches) = watched(&temp.0, Watches::new());
        tabs.duplicate();
        let (_, second) = open(&mut tabs, &watches);
        let listeners = |watches: &Watches| lock(&watches.folders).get(&temp.0).map(Vec::len);
        assert_eq!(listeners(&watches), Some(2));

        tabs.close(1);
        assert!(second.collect().is_none());
        drop(second);
        assert_eq!(listeners(&watches), Some(1));
        // The other tab on the same folder still hears of changes.
        fs::write(temp.0.join("new"), "").unwrap();
        let visit = tabs.active().visit();
        matches_a_fresh_read(&mut tabs, visit, &first, &temp.0);

        tabs.navigate("/".into());
        assert!(first.collect().is_none());
        let ticket = first.ticket.clone();
        drop(first);
        assert_eq!(listeners(&watches), None);
        fs::write(temp.0.join("later"), "").unwrap();
        std::thread::sleep(WINDOW);
        assert!(lock(&ticket.changes.0).names.is_empty());
    }

    struct Woken(AtomicUsize);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn an_event_and_a_closed_tab_wake_the_waiting_window() {
        for act in [
            |ticket: &Ticket| ticket.changes.event("a".as_ref(), true),
            Ticket::stop,
        ] {
            let ticket = Ticket::default();
            let woken = Arc::new(Woken(AtomicUsize::new(0)));
            let waker = Waker::from(woken.clone());
            let mut ready = std::pin::pin!(ticket.changes.ready());
            let mut context = Context::from_waker(&waker);
            assert!(ready.as_mut().poll(&mut context).is_pending());
            act(&ticket);
            assert_eq!(woken.0.load(Ordering::Relaxed), 1);
            assert!(ready.as_mut().poll(&mut context).is_ready());
        }
    }

    #[test]
    fn a_folder_that_disappears_shows_why_and_history_still_works() {
        for rename in [false, true] {
            let temp = Temp::new(if rename { "moved-away" } else { "removed" });
            let folder = temp.0.join("inner");
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("a"), "").unwrap();
            let watches = Arc::new(Watches::new());
            let mut tabs = Tabs::new(temp.0.clone());
            tabs.take_reads();
            tabs.navigate(folder.clone());
            let (visit, follow) = open(&mut tabs, &watches);
            if rename {
                fs::rename(&folder, temp.0.join("elsewhere")).unwrap();
            } else {
                fs::remove_dir_all(&folder).unwrap();
            }
            settle(
                &mut tabs,
                visit,
                &follow,
                |tabs| matches!(tabs.active().rows(), Some(Err(error)) if error.contains("inner")),
            );
            assert_eq!(tabs.active().selected(), None);
            tabs.up();
            assert_eq!(tabs.active().path(), temp.0);
            assert!(tabs.back());
            assert_eq!(tabs.active().path(), folder);
        }
    }

    #[test]
    fn without_a_watch_the_folder_opens_and_f5_reads_it_again() {
        let temp = Temp::new("unwatched");
        fs::write(temp.0.join("a"), "").unwrap();
        let (mut tabs, visit, follow, _) = watched(&temp.0, Watches::none());
        assert_eq!(listed(&tabs).len(), 1);
        fs::write(temp.0.join("b"), "").unwrap();
        std::thread::sleep(WINDOW);
        assert!(lock(&follow.ticket.changes.0).names.is_empty());
        tabs.reload();
        matches_a_fresh_read(&mut tabs, visit, &follow, &temp.0);

        // F5 brings back a folder that went and came again.
        fs::remove_dir_all(&temp.0).unwrap();
        tabs.reload();
        tabs.apply_change(visit, follow.collect().unwrap());
        assert!(tabs.active().rows().unwrap().is_err());
        fs::create_dir(&temp.0).unwrap();
        tabs.reload();
        tabs.apply_change(visit, follow.collect().unwrap());
        assert!(listed(&tabs).is_empty());
    }

    #[test]
    fn stale_a_change_in_a_watched_folder_touches_its_names_alone() {
        let change = Change::Names {
            gone: HashSet::from(["old".into()]),
            put: vec![Row::new(0, "new".into(), false)],
        };
        let touched = change.touched(Path::new("/h/docs"));
        assert!(touched.near(Path::new("/h/docs/old")) && touched.near(Path::new("/h/docs/new")));
        assert!(touched.near(Path::new("/h")) && !touched.near(Path::new("/h/docs/same")));
    }
}
