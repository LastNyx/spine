//! Reading a folder in batches, away from the UI thread. No GPUI types.
//!
//! Names and kinds come first, from `readdir` alone; sizes and dates follow in
//! a second pass, the rows on screen first. Each call of `Reader::next` blocks
//! for one batch.

use std::ffi::OsString;
use std::fs::{self, ReadDir};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::listing::{self, Meta, Order, Row};
use crate::watch::Inbox;

/// The first batch is sent after this many entries or this long.
const FIRST_ROWS: usize = 512;
const FIRST_TIME: Duration = Duration::from_millis(30);
/// Later batches are sent this often.
const BATCH_TIME: Duration = Duration::from_millis(100);

/// What a tab tells the read it asked for.
#[derive(Debug, Default)]
pub struct Ticket {
    stop: AtomicBool,
    /// Ids of the rows on screen that have no size yet.
    wanted: Mutex<Vec<u32>>,
    /// What has changed in the folder since.
    pub changes: Inbox,
}

impl Ticket {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.changes.close();
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn want(&self, ids: Vec<u32>) {
        *self.wanted.lock().unwrap_or_else(PoisonError::into_inner) = ids;
    }

    pub(crate) fn take_wanted(&self) -> Vec<u32> {
        std::mem::take(&mut self.wanted.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// What one batch adds.
#[derive(Debug, Default)]
pub struct Update {
    pub rows: Vec<Row>,
    pub stats: Vec<(u32, Option<Meta>)>,
    /// Every name has been sent.
    pub listed: bool,
    /// Nothing more follows.
    pub done: bool,
}

pub struct Reader {
    path: PathBuf,
    order: Order,
    ticket: Arc<Ticket>,
    /// `--rows`: this many made-up rows instead of the folder.
    generated: Option<usize>,
    entries: Option<ReadDir>,
    opened: bool,
    done: bool,
    /// By row id.
    names: Vec<OsString>,
    statted: Vec<bool>,
    /// Ids below this have all been statted.
    next_stat: usize,
    left: usize,
}

impl Reader {
    pub fn new(path: PathBuf, order: Order, ticket: Arc<Ticket>) -> Self {
        Reader {
            path,
            order,
            ticket,
            generated: None,
            entries: None,
            opened: false,
            done: false,
            names: Vec::new(),
            statted: Vec::new(),
            next_stat: 0,
            left: 0,
        }
    }

    pub fn generated(count: usize, order: Order, ticket: Arc<Ticket>) -> Self {
        Reader {
            generated: Some(count),
            ..Reader::new(PathBuf::new(), order, ticket)
        }
    }

    /// The next batch. `None` once all is sent or the tab has moved on; an
    /// error, as text to show in place of the list, ends the read too.
    pub fn next(&mut self) -> Option<Result<Update, String>> {
        if self.done || self.ticket.stopped() {
            return None;
        }
        let update = self.batch();
        self.done = update.as_ref().map_or(true, |update| update.done);
        (!self.ticket.stopped()).then_some(update)
    }

    fn batch(&mut self) -> Result<Update, String> {
        let mut update = Update::default();
        if let Some(count) = self.generated {
            update.rows = listing::generate(count);
            update.rows.sort_by(|a, b| self.order.compare(a, b));
            (update.listed, update.done) = (true, true);
            return Ok(update);
        }
        let path = self.path.clone();
        let error = |e: std::io::Error| format!("{}: {e}", path.display());
        if !self.opened {
            self.entries = Some(fs::read_dir(&path).map_err(error)?);
            self.opened = true;
        }
        // Rows on screen do not wait for the rest of the names.
        let wanted = self.ticket.take_wanted();
        self.stat(wanted, &mut update.stats);
        let start = Instant::now();
        if !update.stats.is_empty() {
            // Sent at once.
        } else if let Some(entries) = &mut self.entries {
            let (most, time) = if self.names.is_empty() {
                (FIRST_ROWS, FIRST_TIME)
            } else {
                (usize::MAX, BATCH_TIME)
            };
            while update.rows.len() < most && start.elapsed() < time && !self.ticket.stopped() {
                let Some(entry) = entries.next() else {
                    self.entries = None;
                    break;
                };
                let entry = entry.map_err(error)?;
                let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
                let id = self.names.len() as u32;
                let name = entry.file_name();
                self.names.push(name.clone());
                self.statted.push(false);
                self.left += 1;
                update.rows.push(Row::new(id, name, is_dir));
            }
            update.rows.sort_by(|a, b| self.order.compare(a, b));
        } else {
            while self.next_stat < self.names.len()
                && start.elapsed() < BATCH_TIME
                && !self.ticket.stopped()
            {
                let wanted = self.ticket.take_wanted();
                let before = update.stats.len();
                self.stat(wanted, &mut update.stats);
                if update.stats.len() > before {
                    break;
                }
                self.stat([self.next_stat as u32], &mut update.stats);
                self.next_stat += 1;
            }
        }
        update.listed = self.entries.is_none();
        update.done = update.listed && self.left == 0;
        Ok(update)
    }

    /// The second pass for those of `ids` that have not had it.
    fn stat(&mut self, ids: impl IntoIterator<Item = u32>, stats: &mut Vec<(u32, Option<Meta>)>) {
        for id in ids {
            let ix = id as usize;
            if self.statted.get(ix) != Some(&false) {
                continue;
            }
            self.statted[ix] = true;
            self.left -= 1;
            stats.push((id, meta(&self.path.join(&self.names[ix]))));
        }
    }
}

/// What the second pass finds out about `path`, following links.
pub(crate) fn meta(path: &Path) -> Option<Meta> {
    let meta = fs::metadata(path).ok()?;
    Some(Meta {
        size: meta.len(),
        modified: meta
            .modified()
            .ok()
            .map(|time| match time.duration_since(UNIX_EPOCH) {
                Ok(after) => after.as_secs() as i64,
                Err(before) => -(before.duration().as_secs() as i64),
            }),
        is_dir: meta.is_dir(),
    })
}

/// A whole folder at once, in name order with hidden files.
#[cfg(test)]
pub fn read_all(path: &std::path::Path) -> Result<Vec<Row>, String> {
    let mut listing = listing::Listing::new(Order::default(), true);
    let mut reader = Reader::new(path.to_path_buf(), Order::default(), Arc::default());
    while let Some(update) = reader.next() {
        let update = update?;
        listing.add(update.rows);
        listing.apply(update.stats);
    }
    Ok(listing.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::{Listing, Stat};
    use crate::tabs::Tabs;
    use std::os::unix::ffi::OsStrExt;

    /// A directory of this test's own, removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str, files: usize) -> Self {
            let dir =
                std::env::temp_dir().join(format!("spine-reader-{label}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            for i in 0..files {
                fs::write(dir.join(format!("f{i}")), "abc").unwrap();
            }
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn reader(path: &Path) -> (Reader, Arc<Ticket>) {
        let ticket = Arc::<Ticket>::default();
        let reader = Reader::new(path.to_path_buf(), Order::default(), ticket.clone());
        (reader, ticket)
    }

    /// Reads until every name has arrived.
    fn names_pass(reader: &mut Reader, listing: &mut Listing) {
        while !listing.listed {
            let update = reader.next().unwrap().unwrap();
            listing.listed = update.listed;
            listing.add(update.rows);
            listing.apply(update.stats);
        }
    }

    #[test]
    fn names_come_before_sizes() {
        let temp = Temp::new("passes", 3);
        let (mut reader, _) = reader(&temp.0);
        let first = reader.next().unwrap().unwrap();
        assert_eq!(first.rows.len(), 3);
        assert!(first.listed && !first.done && first.stats.is_empty());
        assert!(first.rows.iter().all(|row| row.stat == Stat::Pending));
        let second = reader.next().unwrap().unwrap();
        assert!(second.done);
        assert_eq!(second.stats.len(), 3);
        assert!(reader.next().is_none());
    }

    #[test]
    fn rows_on_screen_are_statted_first() {
        let temp = Temp::new("visible", 20);
        let (mut reader, ticket) = reader(&temp.0);
        names_pass(&mut reader, &mut Listing::default());
        ticket.want(vec![17, 4, 99]);
        let update = reader.next().unwrap().unwrap();
        let ids: Vec<_> = update.stats.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [17, 4]);
        assert!(!update.done);
    }

    #[test]
    fn a_file_deleted_between_the_passes_stays_without_a_size() {
        let temp = Temp::new("deleted", 2);
        let (mut reader, _) = reader(&temp.0);
        let mut listing = Listing::default();
        names_pass(&mut reader, &mut listing);
        fs::remove_file(temp.0.join("f0")).unwrap();
        while let Some(update) = reader.next() {
            listing.apply(update.unwrap().stats);
        }
        let stats: Vec<_> = listing.iter().map(|row| (&*row.name, row.stat)).collect();
        assert_eq!(stats, [("f0", Stat::Failed), ("f1", Stat::Done)]);
    }

    #[test]
    fn a_name_that_is_not_utf8_is_listed_and_statted() {
        let temp = Temp::new("bytes", 0);
        let name = std::ffi::OsStr::from_bytes(b".bad\xff");
        fs::write(temp.0.join(name), "abcd").unwrap();
        let rows = read_all(&temp.0).unwrap();
        assert_eq!(rows[0].file_name(), name);
        assert!(rows[0].is_hidden());
        assert_eq!((rows[0].stat, rows[0].size), (Stat::Done, 4));
    }

    #[test]
    fn a_link_to_a_folder_turns_into_one() {
        let temp = Temp::new("link", 1);
        std::os::unix::fs::symlink(&temp.0, temp.0.join("z-link")).unwrap();
        let rows = read_all(&temp.0).unwrap();
        assert_eq!(rows[0].name, "z-link");
        assert!(rows[0].is_dir);
    }

    #[test]
    fn a_closed_tabs_reader_stops_early() {
        let temp = Temp::new("closed", 5_000);
        let mut tabs = Tabs::new("/".into());
        tabs.duplicate();
        tabs.navigate(temp.0.clone());
        let (visit, path) = tabs.take_reads().pop().unwrap();
        let mut reader = Reader::new(path, Order::default(), tabs.ticket(visit).unwrap());
        assert!(tabs.apply(visit, reader.next().unwrap()));
        tabs.close(1);
        assert!(reader.next().is_none());
        let read = reader.names.len();
        assert!(read > 0 && read <= FIRST_ROWS, "{read}");
    }

    #[test]
    fn a_tab_that_moves_on_stops_its_reader() {
        let temp = Temp::new("moved", 1);
        let mut tabs = Tabs::new(temp.0.clone());
        let (visit, path) = tabs.take_reads().pop().unwrap();
        let mut reader = Reader::new(path, Order::default(), tabs.ticket(visit).unwrap());
        tabs.navigate("/".into());
        assert!(reader.next().is_none());
        assert!(reader.names.is_empty());
    }
}
