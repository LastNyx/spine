//! The folder tabs: what each shows and its back and forward history. No GPUI types.
//!
//! Nothing here reads the disk. Every time a tab arrives somewhere it gets a new
//! visit number and asks for a read (`take_reads`); only batches carrying the
//! tab's current number are kept (`apply`), and leaving a place or closing the
//! tab stops its read.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::kept_tabs::Kept;
use crate::listing::{self, Key, Listing, Order, Row, Stat};
use crate::reader::{Ticket, Update};
use crate::selection::Selection;
use crate::watch::Change;

/// Height of one row of the list.
pub const ROW_HEIGHT: f32 = 32.0;

/// How the files lie in the list: so many beside each other, in rows so high.
/// A scroll position is counted in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pitch {
    pub columns: usize,
    pub height: f32,
}

impl Default for Pitch {
    fn default() -> Self {
        Pitch {
            columns: 1,
            height: ROW_HEIGHT,
        }
    }
}

impl Pitch {
    /// The first file of the row that is first on screen at `at`.
    fn first(self, at: f32) -> usize {
        (at / self.height) as usize * self.columns
    }

    /// How far down the row of file `ix` begins.
    fn top(self, ix: usize) -> f32 {
        (ix / self.columns) as f32 * self.height
    }

    /// The offset `at` of this pitch in that of `to`, the same file on top.
    fn moved(self, at: f32, to: Pitch) -> f32 {
        let below = at - self.top(self.first(at));
        to.top(self.first(at)) + below.min(to.height - 1.0)
    }
}

pub type Rows = Result<Listing, String>;

/// The rows on show and the names selected among them.
pub type Snapshot = (Arc<Vec<Row>>, Arc<HashSet<OsString>>);

/// What the selected rows add up to, without what is in folders. Kept by the
/// tab, so that no frame has to add it up.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tally {
    /// The sizes of the files that are known.
    pub bytes: u64,
    /// Files whose size is still to come.
    pub pending: usize,
    pub folders: usize,
}

impl Tally {
    fn add(&mut self, row: &Row) {
        match row.stat {
            _ if row.is_dir => self.folders += 1,
            Stat::Done => self.bytes += row.size,
            Stat::Pending => self.pending += 1,
            // A broken link or a vanished file has no size to wait for.
            Stat::Failed => {}
        }
    }

    /// Takes back what `add` added for a row that has not changed since.
    fn remove(&mut self, row: &Row) {
        match row.stat {
            _ if row.is_dir => self.folders -= 1,
            Stat::Done => self.bytes -= row.size,
            Stat::Pending => self.pending -= 1,
            Stat::Failed => {}
        }
    }
}

/// A folder as a tab showed it.
#[derive(Clone, Debug)]
struct Place {
    path: PathBuf,
    selection: Selection,
    /// `None` until the list has been looked at: show the selection.
    scroll: Option<f32>,
    /// What `scroll` is counted in: each folder may be laid out its own way.
    pitch: Pitch,
}

impl Place {
    fn new(path: PathBuf, selected: Option<OsString>) -> Self {
        let mut selection = Selection::default();
        if let Some(name) = selected {
            selection.only(name);
        }
        Place {
            path,
            selection,
            scroll: None,
            pitch: Pitch::default(),
        }
    }
}

pub struct Tab {
    place: Place,
    back: Vec<Place>,
    forward: Vec<Place>,
    visit: u64,
    /// `None` until the first batch.
    rows: Option<Rows>,
    /// Where the one file to show is in `rows`.
    selected: Option<usize>,
    /// Where the keyboard is.
    cursor: Option<usize>,
    /// How many of `rows` are selected.
    count: usize,
    tally: Tally,
    /// Goes up whenever the selected rows or what is known of them may have.
    revision: u64,
    ticket: Arc<Ticket>,
    /// A remembered scroll position waits until the whole list is back.
    hold: bool,
    /// Shown as Sizes, in every folder it goes to. Hidden files are listed
    /// then: they take room too.
    sizes: bool,
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.ticket.stop();
    }
}

impl Tab {
    fn new(place: Place) -> Tab {
        Tab {
            place,
            back: Vec::new(),
            forward: Vec::new(),
            visit: 0,
            rows: None,
            selected: None,
            cursor: None,
            count: 0,
            tally: Tally::default(),
            revision: 0,
            ticket: Arc::default(),
            hold: false,
            sizes: false,
        }
    }

    pub fn sizes(&self) -> bool {
        self.sizes
    }

    pub fn path(&self) -> &Path {
        &self.place.path
    }

    pub fn visit(&self) -> u64 {
        self.visit
    }

    pub fn rows(&self) -> Option<&Rows> {
        self.rows.as_ref()
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn scroll(&self) -> Option<f32> {
        self.place.scroll
    }

    fn list(&self) -> &[Row] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    /// The selected name, whether or not it has arrived.
    pub fn selected_name(&self) -> Option<&OsStr> {
        self.place.selection.lead()
    }

    pub fn is_picked(&self, name: &OsStr) -> bool {
        self.place.selection.contains(name)
    }

    pub fn selection(&self) -> &Selection {
        &self.place.selection
    }

    /// Whether row `ix` is selected.
    pub fn is_picked_at(&self, ix: usize) -> bool {
        let row = self.list().get(ix);
        row.is_some_and(|row| self.is_picked(row.file_name()))
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    /// Whether more than one row is selected.
    pub fn several(&self) -> bool {
        self.count > 1
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// How many of the rows are selected.
    pub fn count(&self) -> usize {
        self.count
    }

    pub fn tally(&self) -> Tally {
        self.tally
    }

    /// The rows and the names selected among them, as they are now, to be
    /// looked through on another thread. `None` until there are rows.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let rows = self.rows.as_ref()?.as_ref().ok()?;
        Some((rows.shown.clone(), self.place.selection.names().clone()))
    }

    /// The selected rows, in the order shown.
    #[cfg(test)]
    pub fn picked(&self) -> impl Iterator<Item = &Row> {
        let selection = &self.place.selection;
        self.list()
            .iter()
            .filter(|row| selection.contains(row.file_name()))
    }

    pub fn index_of(&self, id: u32) -> Option<usize> {
        self.list().iter().position(|row| row.id == id)
    }

    /// Whether names are still arriving.
    pub fn reading(&self) -> bool {
        match &self.rows {
            None => true,
            Some(Ok(rows)) => !rows.listed,
            Some(Err(_)) => false,
        }
    }

    /// Whether the list is not yet to be put anywhere but the top: the
    /// remembered position, or the row to centre on, has not arrived.
    pub fn holding(&self) -> bool {
        self.hold
            || (self.place.scroll.is_none()
                && self.selected_name().is_some()
                && self.selected.is_none()
                && self.reading())
    }

    /// Finds the selection in the rows again.
    fn reselect(&mut self) {
        let selection = &self.place.selection;
        let (mut cursor, mut only, mut count) = (None, None, 0);
        let mut tally = Tally::default();
        if selection.cursor().is_some() || selection.len() > 0 {
            for (ix, row) in self.list().iter().enumerate() {
                let name = row.file_name();
                if selection.cursor() == Some(name) {
                    cursor = Some(ix);
                }
                if selection.contains(name) {
                    only = Some(ix);
                    count += 1;
                    tally.add(row);
                }
            }
        }
        let on_cursor = selection
            .cursor()
            .is_some_and(|name| selection.contains(name));
        self.selected = match count {
            _ if on_cursor && cursor.is_some() => cursor,
            1 => only,
            _ => None,
        };
        (self.cursor, self.count, self.tally) = (cursor, count, tally);
        self.revision += 1;
    }

    fn unselect(&mut self) {
        (self.selected, self.cursor, self.count) = (None, None, 0);
        self.tally = Tally::default();
        self.revision += 1;
    }

    /// Applies a change made on disk. A selected file that is `gone` passes the
    /// selection to the next one still there, else the one before. The first
    /// row on screen that neither went nor changed stays where it is.
    fn changed_on_disk(
        &mut self,
        gone: impl Fn(&Row) -> bool,
        changed: impl Fn(&Row) -> bool,
        change: impl FnOnce(&mut Listing),
    ) {
        let pitch = self.place.pitch;
        let list = self.list();
        let name = |row: &Row| row.file_name().to_os_string();
        let neighbour = self.cursor.filter(|&ix| list.get(ix).is_some_and(&gone));
        let neighbour = neighbour.and_then(|ix| {
            let mut others = list[ix + 1..].iter().chain(list[..ix].iter().rev());
            others.find(|row| !gone(row)).map(name)
        });
        let selection = &self.place.selection;
        let lost: Vec<OsString> = list
            .iter()
            .filter(|row| {
                let marked = selection.cursor() == Some(row.file_name())
                    || selection.contains(row.file_name());
                marked && gone(row)
            })
            .map(name)
            .collect();
        self.place.selection.vanish(&lost, neighbour);
        let anchor = self.place.scroll.filter(|&at| at > 0.0 && !self.hold);
        let anchor = anchor.and_then(|at| {
            let first = pitch.first(at);
            let mut rows = self.list().get(first..)?.iter();
            let past = rows.position(|row| !gone(row) && !changed(row))?;
            let row = &self.list()[first + past];
            // How far below the top of the list on screen it is.
            let below = pitch.top(first + past) - at;
            Some((row.file_name().to_os_string(), below))
        });
        if let Some(Ok(rows)) = &mut self.rows {
            change(rows);
        }
        if let Some((name, below)) = anchor
            && let Some(ix) = self.list().iter().position(|row| row.file_name() == name)
        {
            self.place.scroll = Some((pitch.top(ix) - below).max(0.0));
        }
        self.reselect();
    }

    /// Changes the list under a scrolled view so that the first row on screen
    /// stays where it is. A list at the top stays at the top.
    fn keeping_place(&mut self, change: impl FnOnce(&mut Listing), shows_hidden: bool) {
        let pitch = self.place.pitch;
        let anchor = self.place.scroll.filter(|&at| at > 0.0 && !self.hold);
        let anchor = anchor.and_then(|at| {
            let first = pitch.first(at);
            let row = self.list().get(first..)?;
            // The first from there on that stays on show.
            let row = row.iter().find(|row| shows_hidden || !row.is_hidden())?;
            Some((row.id, at - pitch.top(first)))
        });
        if let Some(Ok(rows)) = &mut self.rows {
            change(rows);
        }
        if let Some((id, below)) = anchor
            && let Some(ix) = self.index_of(id)
        {
            self.place.scroll = Some(pitch.top(ix) + below);
        }
        self.reselect();
    }

    /// Brings the list to the window's order and hidden setting. A new order
    /// leaves the scroll position alone.
    fn view(&mut self, order: Order, show_hidden: bool) {
        let Some(Ok(rows)) = &mut self.rows else {
            return;
        };
        if rows.order() != order {
            rows.set_view(order, show_hidden);
            self.reselect();
        } else if rows.show_hidden() != show_hidden {
            let change = |rows: &mut Listing| rows.set_view(order, show_hidden);
            self.keeping_place(change, show_hidden);
        }
    }

    /// The path of row `ix`, if it is a folder.
    fn folder(&self, ix: usize) -> Option<PathBuf> {
        let row = self.list().get(ix).filter(|row| row.is_dir)?;
        Some(self.place.path.join(row.file_name()))
    }
}

/// At least one tab, one of them active.
pub struct Tabs {
    tabs: Vec<Tab>,
    active: usize,
    visits: u64,
    reads: Vec<(u64, PathBuf)>,
    /// One sort and one hidden setting for the whole window.
    order: Order,
    show_hidden: bool,
    /// The list's, or the grid's: one view for the window.
    pitch: Pitch,
    /// Tabs closed this run, each with the index it had, the last closed last.
    closed: Vec<(usize, Tab)>,
}

/// How many closed tabs Ctrl+Shift+T can open again.
const REOPEN: usize = 20;

impl Tabs {
    pub fn new(path: PathBuf) -> Self {
        let mut tabs = Tabs::empty();
        tabs.insert(0, Place::new(path, None));
        tabs
    }

    fn empty() -> Self {
        Tabs {
            tabs: Vec::new(),
            active: 0,
            visits: 0,
            reads: Vec::new(),
            order: Order::default(),
            show_hidden: false,
            pitch: Pitch::default(),
            closed: Vec::new(),
        }
    }

    /// The tabs a window was closed with: their folders in order, with the
    /// same one in front. Only the tab in front is read at once; the others
    /// are read when they are first shown.
    pub fn from_kept(kept: &Kept) -> Self {
        assert!(!kept.tabs.is_empty(), "kept tabs are never empty");
        let mut tabs = Tabs::empty();
        for path in &kept.tabs {
            tabs.tabs.push(Tab::new(Place::new(path.clone(), None)));
        }
        tabs.active = kept.front.min(tabs.tabs.len() - 1);
        tabs.arrive(tabs.active);
        tabs
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The folder of every tab and which tab is in front: what the next plain
    /// start opens.
    pub fn kept(&self) -> Kept {
        Kept {
            tabs: self
                .tabs
                .iter()
                .map(|tab| tab.path().to_path_buf())
                .collect(),
            front: self.active,
        }
    }

    pub fn active(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn active_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// The reads asked for since the last call, each with its visit number.
    pub fn take_reads(&mut self) -> Vec<(u64, PathBuf)> {
        std::mem::take(&mut self.reads)
    }

    /// What the read of `visit` listens to.
    pub fn ticket(&self, visit: u64) -> Option<Arc<Ticket>> {
        let tab = self.tabs.iter().find(|tab| tab.visit == visit)?;
        Some(tab.ticket.clone())
    }

    /// Puts a batch in the tab that still waits for it. Returns false,
    /// dropping it, if that tab has moved on or closed.
    pub fn apply(&mut self, visit: u64, update: Result<Update, String>) -> bool {
        let (order, show_hidden) = (self.order, self.show_hidden);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.visit == visit) else {
            return false;
        };
        let show_hidden = show_hidden || tab.sizes;
        let update = match update {
            Ok(update) => update,
            Err(error) => {
                tab.rows = Some(Err(error));
                tab.unselect();
                tab.hold = false;
                return true;
            }
        };
        tab.rows
            .get_or_insert_with(|| Ok(Listing::new(order, show_hidden)));
        tab.view(order, show_hidden);
        let change = |rows: &mut Listing| {
            rows.add(update.rows);
            rows.apply(update.stats);
            rows.listed |= update.listed;
            rows.done |= update.done;
        };
        tab.keeping_place(change, show_hidden);
        // Sizes still to come would move rows sorted by size or date.
        if let Some(Ok(rows)) = &tab.rows
            && rows.listed
            && (order.key == Key::Name || rows.done)
        {
            tab.hold = false;
        }
        true
    }

    /// Applies what has changed on disk to the tab that watches for it.
    /// Returns false, dropping it, if that tab has moved on or closed.
    pub fn apply_change(&mut self, visit: u64, change: Change) -> bool {
        let (order, show_hidden) = (self.order, self.show_hidden);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.visit == visit) else {
            return false;
        };
        let show_hidden = show_hidden || tab.sizes;
        tab.view(order, show_hidden);
        match change {
            Change::Names { gone, put } => {
                let new: HashSet<OsString> = put
                    .iter()
                    .map(|row| row.file_name().to_os_string())
                    .collect();
                tab.changed_on_disk(
                    |row| gone.contains(row.file_name()),
                    |row| new.contains(row.file_name()),
                    |rows| rows.change(&gone, put),
                );
            }
            Change::Reread(Ok(mut rows)) => {
                // Ids go on from the old ones: a click on a row drawn before
                // must not find another.
                let next = match &tab.rows {
                    Some(Ok(old)) => old.next_id(),
                    _ => 0,
                };
                rows.iter_mut().for_each(|row| row.id += next);
                let mut listing = Listing::new(order, show_hidden);
                listing.add(rows);
                (listing.listed, listing.done) = (true, true);
                if let Some(Ok(_)) = tab.rows {
                    let there: HashSet<OsString> = listing
                        .iter()
                        .map(|row| row.file_name().to_os_string())
                        .collect();
                    tab.changed_on_disk(
                        |row| !there.contains(row.file_name()),
                        |_| false,
                        |rows| *rows = listing,
                    );
                } else {
                    tab.rows = Some(Ok(listing));
                    tab.reselect();
                }
            }
            Change::Reread(Err(error)) => {
                tab.rows = Some(Err(error));
                tab.unselect();
            }
        }
        true
    }

    /// Asks for the active tab's folder to be read again.
    pub fn reload(&mut self) {
        self.active().ticket.changes.reread();
    }

    /// A whole folder at once, with the rows exactly as given.
    #[cfg(test)]
    pub fn finish_read(&mut self, visit: u64, rows: Result<Vec<Row>, String>) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.visit == visit) else {
            return false;
        };
        tab.rows = Some(rows.map(|mut rows| {
            (0..).zip(&mut rows).for_each(|(id, row)| row.id = id);
            Listing::as_given(rows)
        }));
        tab.hold = false;
        tab.reselect();
        true
    }

    pub fn order(&self) -> Order {
        self.order
    }

    pub fn pitch(&self) -> Pitch {
        self.pitch
    }

    /// Whether the active tab's scroll position is counted in another layout
    /// than the one on show.
    pub fn stale(&self) -> bool {
        let place = &self.active().place;
        place.scroll.is_some() && place.pitch != self.pitch
    }

    /// The list is laid out anew: the active tab keeps the file it has on top,
    /// and its selection. Another tab, or a place in the history, does so when
    /// it is shown.
    pub fn set_pitch(&mut self, pitch: Pitch) {
        self.pitch = pitch;
        let place = &mut self.active_mut().place;
        let old = std::mem::replace(&mut place.pitch, pitch);
        place.scroll = place.scroll.map(|at| old.moved(at, pitch));
    }

    /// A click on the column header of `key`.
    pub fn sort_by(&mut self, key: Key) {
        self.order = self.order.click(key);
        self.view_active();
    }

    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.view_active();
    }

    /// Selects `name` once the active tab's folder is read. For a file Spine
    /// is started with.
    pub fn select_on_arrival(&mut self, name: OsString) {
        self.active_mut().place.selection.only(name);
    }

    /// The stored choice, at the start and when it is made.
    pub fn set_show_hidden(&mut self, show: bool) {
        self.show_hidden = show;
        self.view_active();
    }

    /// Other tabs catch up when they are shown.
    fn view_active(&mut self) {
        // A tab of a kept list that has not been shown yet is read now.
        if self.tabs[self.active].visit == 0 {
            self.arrive(self.active);
        }
        let (order, show_hidden) = (self.order, self.show_hidden);
        let tab = self.active_mut();
        tab.view(order, show_hidden || tab.sizes);
    }

    /// Sizes on or off, for the active tab alone.
    pub fn set_sizes(&mut self, sizes: bool) {
        if self.active().sizes != sizes {
            self.active_mut().sizes = sizes;
            self.view_active();
        }
    }

    fn arrive(&mut self, ix: usize) {
        self.visits += 1;
        let tab = &mut self.tabs[ix];
        tab.visit = self.visits;
        tab.ticket.stop();
        tab.ticket = Arc::default();
        tab.hold = tab.place.scroll.is_some();
        tab.rows = None;
        tab.unselect();
        self.reads.push((tab.visit, tab.place.path.clone()));
    }

    fn insert(&mut self, at: usize, place: Place) {
        self.tabs.insert(at, Tab::new(place));
        self.arrive(at);
    }

    fn go(&mut self, place: Place) {
        let tab = self.active_mut();
        tab.back.push(std::mem::replace(&mut tab.place, place));
        tab.forward.clear();
        self.arrive(self.active);
    }

    /// Shows `path` in the active tab.
    pub fn navigate(&mut self, path: PathBuf) {
        self.go(Place::new(path, None));
    }

    /// Shows a parent folder, with the folder on the way here selected.
    pub fn go_up_to(&mut self, ancestor: &Path) {
        let from = self.active().path().strip_prefix(ancestor).ok();
        let Some(child) = from.and_then(|rest| rest.components().next()) else {
            return;
        };
        let child = child.as_os_str().to_os_string();
        self.go(Place::new(ancestor.to_path_buf(), Some(child)));
    }

    pub fn up(&mut self) {
        if let Some(parent) = self.active().path().parent().map(Path::to_path_buf) {
            self.go_up_to(&parent);
        }
    }

    /// Returns false if there is nowhere to go back to.
    pub fn back(&mut self) -> bool {
        let tab = self.active_mut();
        let Some(place) = tab.back.pop() else {
            return false;
        };
        tab.forward.push(std::mem::replace(&mut tab.place, place));
        self.arrive(self.active);
        true
    }

    pub fn forward(&mut self) -> bool {
        let tab = self.active_mut();
        let Some(place) = tab.forward.pop() else {
            return false;
        };
        tab.back.push(std::mem::replace(&mut tab.place, place));
        self.arrive(self.active);
        true
    }

    /// Selects row `ix` and nothing else.
    pub fn select(&mut self, ix: usize) {
        let tab = self.active_mut();
        let Some(row) = tab.list().get(ix) else {
            return;
        };
        let name = row.file_name().to_os_string();
        // Known without looking through the rows.
        let mut tally = Tally::default();
        tally.add(row);
        tab.place.selection.only(name);
        (tab.selected, tab.cursor, tab.count) = (Some(ix), Some(ix), 1);
        tab.tally = tally;
        tab.revision += 1;
    }

    /// Selects the rows named and nothing else, and returns the first of them.
    /// `None`, and nothing changed, until every one that would be shown is.
    pub fn select_named(&mut self, names: &HashSet<OsString>) -> Option<usize> {
        let tab = self.active_mut();
        let Some(Ok(rows)) = &tab.rows else {
            return None;
        };
        let hidden =
            |name: &OsString| !rows.show_hidden() && name.as_encoded_bytes().starts_with(b".");
        let wanted = names.iter().filter(|name| !hidden(name)).count();
        let mut found = HashSet::new();
        let mut first = None;
        for (ix, row) in rows.shown.iter().enumerate() {
            if names.contains(row.file_name()) {
                first.get_or_insert((ix, row.file_name().to_os_string()));
                found.insert(row.file_name().to_os_string());
            }
        }
        let (ix, name) = first.filter(|_| found.len() >= wanted)?;
        tab.place.selection.these(found, name);
        tab.reselect();
        Some(ix)
    }

    /// Adds row `ix` to the selection, or takes it out.
    pub fn toggle(&mut self, ix: usize) {
        let tab = self.active_mut();
        let Some(row) = tab.list().get(ix) else {
            return;
        };
        let name = row.file_name().to_os_string();
        tab.place.selection.toggle(name);
        tab.reselect();
    }

    /// Selects from where the range started to row `ix`.
    pub fn extend_to(&mut self, ix: usize) {
        let tab = self.active_mut();
        if let Some(Ok(rows)) = &tab.rows {
            tab.place.selection.extend(rows, ix);
            tab.reselect();
        }
    }

    pub fn select_all(&mut self) {
        let tab = self.active_mut();
        if let Some(Ok(rows)) = &tab.rows {
            tab.place.selection.all(rows);
            tab.reselect();
        }
    }

    pub fn select_none(&mut self) {
        let tab = self.active_mut();
        tab.place.selection.none();
        tab.reselect();
    }

    /// Selects what `base` holds and the rows `came`, the cursor on row
    /// `lead` if there is one. It goes through every row.
    pub fn frame_set(&mut self, base: &Selection, came: &[usize], lead: Option<usize>) {
        let tab = self.active_mut();
        let mut selection = base.clone();
        if let Some(Ok(rows)) = &tab.rows {
            for row in came.iter().filter_map(|&ix| rows.get(ix)) {
                selection.put(row.file_name());
            }
            if let Some(row) = lead.and_then(|ix| rows.get(ix)) {
                selection.point(row.file_name());
            }
        }
        tab.place.selection = selection;
        tab.reselect();
    }

    /// A move of the frame: the rows that left it, unless `base` holds them,
    /// and those that came into it. Only these are looked at.
    pub fn frame_step(
        &mut self,
        base: &Selection,
        gone: &[usize],
        came: &[usize],
        lead: Option<usize>,
    ) {
        let tab = self.active_mut();
        let Some(Ok(rows)) = &tab.rows else {
            return;
        };
        let selection = &mut tab.place.selection;
        for row in gone.iter().filter_map(|&ix| rows.get(ix)) {
            let name = row.file_name();
            if !base.contains(name) && selection.take(name) {
                tab.count -= 1;
                tab.tally.remove(row);
            }
        }
        for row in came.iter().filter_map(|&ix| rows.get(ix)) {
            if selection.put(row.file_name()) {
                tab.count += 1;
                tab.tally.add(row);
            }
        }
        let cursor = match lead.and_then(|ix| Some((ix, rows.get(ix)?))) {
            Some((ix, row)) => {
                selection.point(row.file_name());
                Some(ix)
            }
            None => {
                selection.point_as(base);
                let name = base.cursor();
                name.and_then(|name| rows.iter().position(|row| row.file_name() == name))
            }
        };
        let on_cursor = selection
            .cursor()
            .is_some_and(|name| selection.contains(name));
        tab.selected = match tab.count {
            _ if on_cursor && cursor.is_some() => cursor,
            1 => rows
                .iter()
                .position(|row| selection.contains(row.file_name())),
            _ => None,
        };
        tab.cursor = cursor;
        tab.revision += 1;
    }

    /// Drops from `selection` the names the active tab no longer lists.
    pub fn drop_gone(&self, selection: &mut Selection) {
        if let Some(Ok(rows)) = self.active().rows() {
            selection.retain(&rows.iter().map(Row::file_name).collect());
        }
    }

    /// Selects `name` in `folder`, opening that folder first if it is not the
    /// one shown. Returns the row to bring into view, if it is already there.
    pub fn reveal(&mut self, folder: PathBuf, name: Option<OsString>) -> Option<usize> {
        if self.active().path() != folder {
            self.go(Place::new(folder, name));
            return None;
        }
        let name = name?;
        let mut rows = self.active().list().iter();
        let ix = rows.position(|row| row.file_name() == name)?;
        self.select(ix);
        Some(ix)
    }

    /// Moves the selection `delta` rows and returns where it is now.
    pub fn step(&mut self, delta: isize) -> Option<usize> {
        let tab = self.active();
        let ix = listing::step(tab.cursor, delta, tab.list().len())?;
        self.select(ix);
        Some(ix)
    }

    /// Moves `delta` rows, selecting all from where the range started.
    pub fn extend_step(&mut self, delta: isize) -> Option<usize> {
        let tab = self.active();
        let ix = listing::step(tab.cursor, delta, tab.list().len())?;
        self.extend_to(ix);
        Some(ix)
    }

    /// Goes to the first or the `last` row, `extend`ing the selection or not.
    pub fn go_end(&mut self, last: bool, extend: bool) -> Option<usize> {
        let end = self.active().list().len().checked_sub(1)?;
        let ix = if last { end } else { 0 };
        if extend {
            self.extend_to(ix);
        } else {
            self.select(ix);
        }
        Some(ix)
    }

    /// Asks the active tab's read for the sizes of the selected row and of the
    /// rows on screen first.
    pub fn want(&self, visible: std::ops::Range<usize>) {
        let tab = self.active();
        // By size or date a statted row moves away and an unstatted one takes
        // its place, over and over: then only the selected row goes first.
        let visible = if self.order.key == Key::Name {
            visible
        } else {
            0..0
        };
        let ids: Vec<u32> = (tab.selected.into_iter().chain(visible))
            .filter_map(|ix| tab.list().get(ix))
            .filter(|row| row.stat == Stat::Pending)
            .map(|row| row.id)
            .collect();
        if !ids.is_empty() {
            tab.ticket.want(ids);
        }
    }

    /// Records how far down the active tab's list is.
    pub fn set_scroll(&mut self, offset: f32) {
        let pitch = self.pitch;
        let tab = self.active_mut();
        tab.place.scroll = Some(offset);
        tab.place.pitch = pitch;
        tab.hold = false;
    }

    /// Enters the selected row, if it is a folder; a file's path is returned,
    /// to be opened.
    pub fn open_selected(&mut self) -> Option<PathBuf> {
        let tab = self.active();
        let ix = tab.selected?;
        if let Some(path) = tab.folder(ix) {
            self.navigate(path);
            return None;
        }
        let row = tab.list().get(ix)?;
        Some(tab.place.path.join(row.file_name()))
    }

    /// Opens the folder at row `ix` in a new last tab, staying on this one.
    pub fn open_in_background(&mut self, ix: usize) {
        if let Some(path) = self.active().folder(ix) {
            self.insert(self.tabs.len(), Place::new(path, None));
        }
    }

    /// Opens `path` in a new last tab, staying on this one.
    pub fn open_path_in_background(&mut self, path: PathBuf) {
        self.insert(self.tabs.len(), Place::new(path, None));
    }

    /// Opens `folder`, with `name` selected, in a new last tab.
    pub fn open_in_background_at(&mut self, folder: PathBuf, name: OsString) {
        self.insert(self.tabs.len(), Place::new(folder, Some(name)));
    }

    /// Opens the current folder again, in a new tab next to this one.
    pub fn duplicate(&mut self) {
        let place = self.active().place.clone();
        self.active += 1;
        self.insert(self.active, place);
    }

    pub fn switch(&mut self, ix: usize) {
        if ix < self.tabs.len() {
            self.active = ix;
            self.view_active();
        }
    }

    /// Switches `delta` tabs along, wrapping at the ends.
    pub fn cycle(&mut self, delta: isize) {
        let count = self.tabs.len() as isize;
        self.active = (self.active as isize + delta).rem_euclid(count) as usize;
        self.view_active();
    }

    /// Closes tab `ix`. Returns true for the last tab, which stays: the window
    /// is to be closed instead.
    pub fn close(&mut self, ix: usize) -> bool {
        if self.tabs.len() == 1 {
            return true;
        }
        if ix < self.tabs.len() {
            let tab = self.tabs.remove(ix);
            // Its read stops, and it waits to be opened again.
            tab.ticket.stop();
            if self.closed.len() == REOPEN {
                self.closed.remove(0);
            }
            self.closed.push((ix, tab));
            // The right neighbour takes a closed active tab's index.
            if ix < self.active || self.active == self.tabs.len() {
                self.active -= 1;
            }
            self.view_active();
        }
        false
    }

    /// Whether Ctrl+Shift+T has a tab to open again.
    pub fn can_reopen(&self) -> bool {
        !self.closed.is_empty()
    }

    /// Opens the tab closed last again, at the place it had, in front, as it
    /// was. False when there is none to open.
    pub fn reopen(&mut self) -> bool {
        let Some((ix, tab)) = self.closed.pop() else {
            return false;
        };
        let ix = ix.min(self.tabs.len());
        self.tabs.insert(ix, tab);
        self.active = ix;
        self.arrive(ix);
        self.view_active();
        true
    }
}

/// Widest and narrowest a tab of the top row gets.
const TAB_MAX: f32 = 200.0;
const TAB_MIN: f32 = 110.0;

/// How the tab row is laid out and how far it is scrolled.
#[derive(Debug, Default)]
pub struct Strip {
    offset: f32,
    /// The count, active tab and room of the last layout.
    seen: Option<(usize, usize, f32)>,
}

impl Strip {
    /// The width of every tab and the scroll offset, for `count` tabs in `room`
    /// pixels. Scrolls to the active tab when it, the count or the room has
    /// changed; otherwise the wheel's offset stands.
    pub fn layout(&mut self, count: usize, active: usize, room: f32) -> (f32, f32) {
        let width = (room / count as f32).clamp(TAB_MIN, TAB_MAX);
        let seen = Some((count, active, room));
        if self.seen != seen {
            self.seen = seen;
            let left = active as f32 * width;
            self.offset = self.offset.max(left + width - room).min(left);
        }
        self.offset = self.offset.min(count as f32 * width - room).max(0.0);
        (width, self.offset)
    }

    /// Scrolls by the wheel: a negative `delta` shows later tabs.
    pub fn wheel(&mut self, delta: f32) {
        self.offset -= delta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::Meta;
    use std::fs;

    /// Room beside the window buttons and the drag gap at 1440 and 700 px.
    const WIDE: f32 = 1440.0 - 186.0;
    const NARROW: f32 = 700.0 - 186.0;

    fn shows(active: usize, (width, offset): (f32, f32), room: f32) -> bool {
        let left = active as f32 * width - offset;
        left >= -0.01 && left + width <= room + 0.01
    }

    #[test]
    fn one_and_three_tabs_do_not_scroll() {
        for room in [WIDE, NARROW] {
            assert_eq!(Strip::default().layout(1, 0, room), (200.0, 0.0));
        }
        assert_eq!(Strip::default().layout(3, 2, WIDE), (200.0, 0.0));
        assert_eq!(Strip::default().layout(3, 2, NARROW), (NARROW / 3.0, 0.0));
    }

    #[test]
    fn thirty_tabs_scroll_to_the_active_one() {
        for room in [WIDE, NARROW] {
            for active in [0, 1, 15, 29] {
                let laid = Strip::default().layout(30, active, room);
                assert_eq!(laid.0, 110.0);
                assert!(shows(active, laid, room), "{active} {laid:?}");
            }
            let (_, end) = Strip::default().layout(30, 29, room);
            assert_eq!(end, 30.0 * 110.0 - room);
        }
    }

    #[test]
    fn the_wheel_scrolls_within_the_ends_until_the_active_tab_changes() {
        let mut strip = Strip::default();
        assert_eq!(strip.layout(30, 0, NARROW).1, 0.0);
        strip.wheel(-300.0);
        assert_eq!(strip.layout(30, 0, NARROW).1, 300.0);
        strip.wheel(-1e6);
        assert_eq!(strip.layout(30, 0, NARROW).1, 3300.0 - NARROW);
        strip.wheel(1e6);
        assert_eq!(strip.layout(30, 0, NARROW).1, 0.0);
        strip.wheel(-1000.0);
        let laid = strip.layout(30, 2, NARROW);
        assert_eq!(laid.1, 220.0);
        // A narrower window keeps the active tab in view too.
        let laid = strip.layout(30, 20, WIDE);
        assert!(shows(20, laid, WIDE));
        let laid = strip.layout(30, 20, NARROW);
        assert!(shows(20, laid, NARROW));
    }

    fn row(name: &str, is_dir: bool) -> Row {
        Row::new(0, name.into(), is_dir)
    }

    /// Answers every outstanding read with the same rows. Superseded ones are
    /// dropped, but the latest must be wanted.
    fn load(tabs: &mut Tabs, names: &[&str]) {
        let mut kept = false;
        for (visit, _) in tabs.take_reads() {
            let rows = names.iter().map(|name| row(name, true)).collect();
            kept = tabs.finish_read(visit, Ok(rows));
        }
        assert!(kept);
    }

    fn path(tabs: &Tabs) -> &Path {
        tabs.active().path()
    }

    #[test]
    fn revealing_selects_here_or_opens_the_folder_first() {
        let mut tabs = Tabs::new("/a".into());
        load(&mut tabs, &["one", "two"]);
        assert_eq!(tabs.reveal("/a".into(), Some("two".into())), Some(1));
        assert_eq!(tabs.active().selected(), Some(1));
        assert_eq!(tabs.reveal("/a".into(), None), None);
        assert_eq!(path(&tabs), Path::new("/a"));

        assert_eq!(tabs.reveal("/a/two".into(), Some("in".into())), None);
        assert_eq!(path(&tabs), Path::new("/a/two"));
        load(&mut tabs, &["at", "in"]);
        assert_eq!(tabs.active().selected(), Some(1));
        assert!(tabs.back());
        assert_eq!(path(&tabs), Path::new("/a"));
    }

    #[test]
    fn a_path_opens_in_a_background_tab() {
        let mut tabs = Tabs::new("/a".into());
        tabs.open_path_in_background("/mnt/data".into());
        assert_eq!(tabs.len(), 2);
        assert_eq!(path(&tabs), Path::new("/a"));
        assert_eq!(tabs.tabs()[1].path(), Path::new("/mnt/data"));
    }

    #[test]
    fn back_returns_to_the_previous_place_not_the_parent() {
        let mut tabs = Tabs::new("/a/b".into());
        assert!(!tabs.back());
        tabs.navigate("/x/y".into());
        assert!(tabs.back());
        assert_eq!(path(&tabs), Path::new("/a/b"));
        assert!(tabs.forward());
        assert_eq!(path(&tabs), Path::new("/x/y"));
        assert!(!tabs.forward());
    }

    #[test]
    fn a_new_navigation_clears_forward() {
        let mut tabs = Tabs::new("/a".into());
        tabs.navigate("/b".into());
        tabs.back();
        tabs.navigate("/c".into());
        assert!(!tabs.forward());
        assert!(tabs.back());
        assert_eq!(path(&tabs), Path::new("/a"));
    }

    #[test]
    fn two_tabs_keep_separate_histories() {
        let mut tabs = Tabs::new("/a".into());
        tabs.navigate("/a/one".into());
        tabs.duplicate();
        assert_eq!(tabs.active_index(), 1);
        assert_eq!(path(&tabs), Path::new("/a/one"));
        assert!(!tabs.back(), "a duplicate starts with no history");
        tabs.navigate("/two".into());
        tabs.switch(0);
        assert!(tabs.back());
        assert_eq!(path(&tabs), Path::new("/a"));
        tabs.switch(1);
        assert_eq!(path(&tabs), Path::new("/two"));
        assert!(tabs.back());
        assert_eq!(path(&tabs), Path::new("/a/one"));
    }

    #[test]
    fn back_restores_selection_and_scroll_offset() {
        let mut tabs = Tabs::new("/a".into());
        load(&mut tabs, &["one", "two", "three"]);
        tabs.select(2);
        tabs.set_scroll(96.0);
        tabs.navigate("/x".into());
        assert_eq!(tabs.active().selected(), None);
        assert_eq!(tabs.active().scroll(), None);
        load(&mut tabs, &["other"]);
        tabs.select(0);
        tabs.set_scroll(5.0);
        tabs.back();
        assert_eq!(tabs.active().scroll(), Some(96.0));
        // Found by name, wherever it now sorts.
        load(&mut tabs, &["three", "one"]);
        assert_eq!(tabs.active().selected(), Some(0));
        tabs.forward();
        load(&mut tabs, &["other"]);
        assert_eq!(tabs.active().selected(), Some(0));
        assert_eq!(tabs.active().scroll(), Some(5.0));
    }

    #[test]
    fn going_up_selects_the_folder_it_came_from_and_is_undone_by_back() {
        let mut tabs = Tabs::new("/a/b/c".into());
        tabs.go_up_to(Path::new("/a"));
        load(&mut tabs, &["aa", "b"]);
        assert_eq!(path(&tabs), Path::new("/a"));
        assert_eq!(tabs.active().selected(), Some(1));
        tabs.back();
        assert_eq!(path(&tabs), Path::new("/a/b/c"));
        tabs.up();
        assert_eq!(path(&tabs), Path::new("/a/b"));
        load(&mut tabs, &["c"]);
        assert_eq!(tabs.active().selected(), Some(0));
    }

    #[test]
    fn a_root_has_no_parent() {
        let mut tabs = Tabs::new("/".into());
        tabs.up();
        assert_eq!(path(&tabs), Path::new("/"));
        assert!(!tabs.back());
    }

    #[test]
    fn enter_opens_a_selected_folder_only() {
        let mut tabs = Tabs::new("/a".into());
        let (visit, _) = tabs.take_reads().remove(0);
        tabs.finish_read(visit, Ok(vec![row("dir", true), row("file", false)]));
        tabs.open_selected();
        tabs.select(1);
        tabs.open_selected();
        assert_eq!(path(&tabs), Path::new("/a"));
        tabs.open_in_background(1);
        assert_eq!(tabs.len(), 1);
        tabs.select(0);
        tabs.open_selected();
        assert_eq!(path(&tabs), Path::new("/a/dir"));
    }

    #[test]
    fn a_folder_opens_in_a_background_tab() {
        let mut tabs = Tabs::new("/a".into());
        load(&mut tabs, &["dir"]);
        tabs.open_in_background(0);
        assert_eq!((tabs.len(), tabs.active_index()), (2, 0));
        assert_eq!(tabs.tabs()[1].path(), Path::new("/a/dir"));
        load(&mut tabs, &["inside"]);
        assert!(tabs.tabs()[1].rows().is_some());
    }

    #[test]
    fn selection_steps_through_the_rows() {
        let mut tabs = Tabs::new("/a".into());
        load(&mut tabs, &["one", "two"]);
        assert_eq!(tabs.step(1), Some(0));
        assert_eq!(tabs.step(1), Some(1));
        assert_eq!(tabs.step(1), Some(1));
    }

    #[test]
    fn closing_the_active_tab_activates_its_neighbour() {
        let mut tabs = Tabs::new("/1".into());
        for path in ["/2", "/3"] {
            tabs.duplicate();
            tabs.navigate(path.into());
        }
        tabs.switch(1);
        assert!(!tabs.close(1));
        assert_eq!(path(&tabs), Path::new("/3"));
        assert!(!tabs.close(1));
        assert_eq!(path(&tabs), Path::new("/1"));
    }

    #[test]
    fn closing_another_tab_keeps_the_active_one() {
        let mut tabs = Tabs::new("/1".into());
        tabs.duplicate();
        tabs.navigate("/2".into());
        assert!(!tabs.close(0));
        assert_eq!((tabs.len(), path(&tabs)), (1, Path::new("/2")));
    }

    #[test]
    fn closing_the_last_tab_closes_the_window() {
        let mut tabs = Tabs::new("/1".into());
        assert!(tabs.close(0));
    }

    #[test]
    fn tabs_cycle_both_ways() {
        let mut tabs = Tabs::new("/1".into());
        tabs.duplicate();
        tabs.duplicate();
        tabs.cycle(1);
        assert_eq!(tabs.active_index(), 0);
        tabs.cycle(-1);
        assert_eq!(tabs.active_index(), 2);
    }

    #[test]
    fn a_late_read_is_dropped() {
        let mut tabs = Tabs::new("/slow".into());
        let (slow, _) = tabs.take_reads().remove(0);
        tabs.navigate("/fast".into());
        load(&mut tabs, &["fast"]);
        assert!(!tabs.finish_read(slow, Ok(vec![row("slow", true)])));
        assert_eq!(
            tabs.active().rows().unwrap().as_ref().unwrap()[0].name,
            "fast"
        );

        // Coming back to the same folder is a new visit: the old read stays dead.
        tabs.back();
        assert!(!tabs.finish_read(slow, Ok(Vec::new())));
        assert!(tabs.active().rows().is_none());
    }

    #[test]
    fn a_read_lands_in_the_tab_that_asked() {
        let mut tabs = Tabs::new("/1".into());
        let (first, _) = tabs.take_reads().remove(0);
        tabs.duplicate();
        tabs.navigate("/2".into());
        assert!(tabs.finish_read(first, Ok(vec![row("in one", true)])));
        assert!(tabs.active().rows().is_none());
        assert!(tabs.tabs()[0].rows().is_some());

        let (second, _) = tabs.take_reads().pop().unwrap();
        tabs.close(1);
        assert!(!tabs.finish_read(second, Ok(Vec::new())));
    }

    #[test]
    fn a_vanished_folder_shows_its_error_and_history_still_works() {
        let dir = std::env::temp_dir().join(format!("spine-vanished-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut tabs = Tabs::new(dir.clone());
        tabs.navigate("/elsewhere".into());
        fs::remove_dir(&dir).unwrap();
        tabs.take_reads();
        tabs.back();
        let (visit, asked) = tabs.take_reads().remove(0);
        assert!(tabs.finish_read(visit, crate::reader::read_all(&asked)));
        let error = tabs.active().rows().unwrap().as_ref().unwrap_err();
        assert!(error.contains("spine-vanished"), "{error}");
        assert_eq!(tabs.step(1), None);
        assert!(tabs.forward());
        assert_eq!(path(&tabs), Path::new("/elsewhere"));
        assert!(tabs.back());
        assert_eq!(path(&tabs), dir);
    }

    /// A batch of folders, each with the next id from `first`.
    fn batch(first: u32, names: &[&str]) -> Result<Update, String> {
        Ok(Update {
            rows: (first..)
                .zip(names)
                .map(|(id, name)| Row::new(id, name.into(), true))
                .collect(),
            ..Update::default()
        })
    }

    fn listed(tabs: &Tabs) -> Vec<&str> {
        let rows = tabs.active().rows().unwrap().as_ref().unwrap();
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn grid_switching_and_resizing_keep_the_selection_and_the_top_file() {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["a", "b", "c", "d", "e", "f", "g"]));
        tabs.select(5);
        tabs.set_scroll(4.0 * ROW_HEIGHT);
        let pitch = |columns, height| Pitch { columns, height };
        tabs.set_pitch(pitch(3, 200.0));
        assert_eq!(tabs.active().selected(), Some(5));
        // "e" is in the second row of tiles.
        assert_eq!(tabs.active().scroll(), Some(200.0));
        tabs.set_pitch(pitch(2, 250.0));
        assert_eq!(tabs.active().selected(), Some(5));
        // "d", which was first in that row, is in the second.
        assert_eq!(tabs.active().scroll(), Some(250.0));
        tabs.set_pitch(Pitch::default());
        assert_eq!(tabs.active().scroll(), Some(2.0 * ROW_HEIGHT));
        assert_eq!(tabs.active().cursor(), Some(5));
    }

    #[test]
    fn views_a_place_in_the_history_is_counted_in_its_own_layout() {
        let mut tabs = Tabs::new("/a".into());
        tabs.set_scroll(4.0 * ROW_HEIGHT);
        tabs.navigate("/a/b".into());
        let grid = Pitch {
            columns: 2,
            height: 200.0,
        };
        tabs.set_pitch(grid);
        assert!(tabs.back());
        // The list's offset is still counted in rows.
        assert!(tabs.stale());
        tabs.set_pitch(grid);
        assert!(!tabs.stale());
        assert_eq!(tabs.active().scroll(), Some(400.0));
    }

    #[test]
    fn grid_first_tiles_on_screen_survive_an_insert_above() {
        let mut tabs = Tabs::new("/a".into());
        tabs.set_pitch(Pitch {
            columns: 2,
            height: 200.0,
        });
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["m", "n", "o", "p"]));
        // "o" is first on screen, 5 px of its row scrolled off.
        tabs.set_scroll(205.0);
        tabs.apply(visit, batch(4, &["a", "b"]));
        assert_eq!(tabs.active().scroll(), Some(405.0));
    }

    #[test]
    fn selection_and_first_visible_row_survive_an_insert_above() {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["m", "n", "o", "p"]));
        tabs.select(2);
        // "n" is first on screen, 5 px of it scrolled off.
        tabs.set_scroll(ROW_HEIGHT + 5.0);
        tabs.apply(visit, batch(4, &["a", "b", "q"]));
        assert_eq!(listed(&tabs), ["a", "b", "m", "n", "o", "p", "q"]);
        assert_eq!(tabs.active().selected(), Some(4));
        assert_eq!(tabs.active().scroll(), Some(3.0 * ROW_HEIGHT + 5.0));
    }

    #[test]
    fn rows_on_screen_jump_the_queue_only_when_sorted_by_name() {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["a", "b", "c"]));
        tabs.select(2);
        let ticket = tabs.ticket(visit).unwrap();
        tabs.want(0..2);
        assert_eq!(ticket.take_wanted(), [2, 0, 1]);
        // By size a statted row moves away and another unstatted one takes
        // its place, over and over.
        tabs.sort_by(Key::Size);
        tabs.want(0..2);
        assert_eq!(ticket.take_wanted(), [2]);
    }

    /// A change that removes `gone` and puts files called `put`.
    fn change(gone: &[&str], put: &[&str]) -> Change {
        Change::Names {
            gone: gone.iter().map(OsString::from).collect(),
            put: put.iter().map(|name| row(name, false)).collect(),
        }
    }

    /// A read tab of "a" to "e" with `selected` selected.
    fn five(selected: usize) -> (Tabs, u64) {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["a", "b", "c", "d", "e"]));
        tabs.select(selected);
        (tabs, visit)
    }

    #[test]
    fn a_change_keeps_the_selection_and_the_first_row_on_screen() {
        let (mut tabs, visit) = five(3);
        tabs.set_scroll(2.0 * ROW_HEIGHT + 5.0);
        assert!(tabs.apply_change(visit, change(&["a"], &["bb", "0"])));
        // Files sort after the folders of the batch.
        assert_eq!(listed(&tabs), ["b", "c", "d", "e", "0", "bb"]);
        assert_eq!(tabs.active().selected(), Some(2));
        assert_eq!(tabs.active().scroll(), Some(ROW_HEIGHT + 5.0));
    }

    #[test]
    fn a_vanished_selection_passes_to_its_neighbour() {
        let (mut tabs, visit) = five(2);
        tabs.apply_change(visit, change(&["c", "d"], &[]));
        assert_eq!(tabs.active().selected_name(), Some("e".as_ref()));
        tabs.apply_change(visit, change(&["e"], &[]));
        assert_eq!(tabs.active().selected_name(), Some("b".as_ref()));
        tabs.apply_change(visit, change(&["a", "b"], &[]));
        assert_eq!(tabs.active().selected(), None);
    }

    #[test]
    fn paste_here_copies_are_selected_once_all_are_listed() {
        let (mut tabs, visit) = five(2);
        let names: HashSet<OsString> = ["b (2)", "d (2)", ".h (2)"].map(OsString::from).into();
        tabs.apply_change(visit, change(&[], &["d (2)"]));
        assert_eq!(tabs.select_named(&names), None);
        assert_eq!(tabs.active().selected_name(), Some("c".as_ref()));
        tabs.apply_change(visit, change(&[], &["b (2)"]));
        // The hidden one is not waited for while hidden files are not shown.
        let first = tabs.select_named(&names).unwrap();
        let picked: Vec<_> = tabs.active().picked().map(Row::file_name).collect();
        assert_eq!(picked, ["b (2)", "d (2)"]);
        assert_eq!(tabs.active().count(), 2);
        assert_eq!(tabs.active().cursor(), Some(first));
    }

    #[test]
    fn a_reread_keeps_selection_scroll_and_sort_with_new_ids() {
        let (mut tabs, visit) = five(2);
        tabs.sort_by(Key::Name);
        tabs.select(2);
        tabs.set_scroll(ROW_HEIGHT);
        let old = tabs.active().rows().unwrap().as_ref().unwrap()[1].id;
        let rows = batch(0, &["a", "b", "d", "e", "f"]).unwrap().rows;
        assert!(tabs.apply_change(visit, Change::Reread(Ok(rows))));
        assert_eq!(listed(&tabs), ["f", "e", "d", "b", "a"]);
        // "c" is gone: "b" came after it.
        assert_eq!(tabs.active().selected_name(), Some("b".as_ref()));
        // "d" was first on screen and still is.
        assert_eq!(tabs.active().scroll(), Some(2.0 * ROW_HEIGHT));
        assert_eq!(tabs.active().index_of(old), None, "a stale id");
    }

    #[test]
    fn a_change_for_a_tab_that_moved_on_is_dropped() {
        let (mut tabs, visit) = five(0);
        tabs.navigate("/b".into());
        assert!(!tabs.apply_change(visit, change(&["a"], &[])));
    }

    #[test]
    fn a_list_at_the_top_stays_at_the_top() {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["m"]));
        tabs.set_scroll(0.0);
        tabs.apply(visit, batch(1, &["a"]));
        assert_eq!(tabs.active().scroll(), Some(0.0));
    }

    #[test]
    fn a_remembered_position_waits_for_the_whole_list() {
        let mut tabs = Tabs::new("/a".into());
        load(&mut tabs, &["m", "n"]);
        tabs.set_scroll(ROW_HEIGHT);
        tabs.navigate("/b".into());
        tabs.back();
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["n"]));
        assert!(tabs.active().holding());
        tabs.apply(visit, batch(1, &["m"]));
        assert_eq!(tabs.active().scroll(), Some(ROW_HEIGHT));
        let listed = Update {
            listed: true,
            ..Update::default()
        };
        tabs.apply(visit, Ok(listed));
        assert!(!tabs.active().holding());
        assert_eq!(tabs.active().scroll(), Some(ROW_HEIGHT));
    }

    fn picked(tabs: &Tabs) -> Vec<&str> {
        tabs.active()
            .picked()
            .map(|row| row.name.as_str())
            .collect()
    }

    #[test]
    fn a_selection_survives_streaming_sorting_and_a_vanished_file() {
        let (mut tabs, visit) = five(1);
        tabs.toggle(3);
        tabs.apply(visit, batch(5, &["a0", "c0"]));
        assert_eq!(picked(&tabs), ["b", "d"]);
        assert!(tabs.active().several());
        tabs.sort_by(Key::Name);
        assert_eq!(picked(&tabs), ["d", "b"]);
        // From "d", toggled last, up to the top of the new order: e d.
        tabs.extend_to(0);
        assert_eq!(picked(&tabs), ["e", "d"]);
        tabs.apply_change(visit, change(&["e"], &[]));
        assert_eq!(picked(&tabs), ["d"]);
        assert!(!tabs.active().several());
        assert_eq!(tabs.active().selected_name(), Some("d".as_ref()));
    }

    fn sized(name: &str, is_dir: bool, size: u64) -> Row {
        let mut row = row(name, is_dir);
        row.set_meta(Some(Meta {
            size,
            modified: None,
            is_dir,
        }));
        row
    }

    /// The running total, which must be what adding up every picked row gives.
    fn total(tabs: &Tabs) -> Tally {
        let mut full = Tally::default();
        for row in tabs.active().picked() {
            match (row.is_dir, row.stat) {
                (true, _) => full.folders += 1,
                (false, Stat::Done) => full.bytes += row.size,
                (false, Stat::Pending) => full.pending += 1,
                (false, Stat::Failed) => {}
            }
        }
        assert_eq!(tabs.active().tally(), full);
        assert_eq!(tabs.active().count(), tabs.active().picked().count());
        full
    }

    #[test]
    fn the_running_total_matches_a_full_sum() {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        let mut broken = row("broken", false);
        broken.set_meta(None);
        let mut rows = vec![
            sized("dir", true, 4096),
            sized("a", false, 1),
            sized("b", false, 20),
            sized("c", false, 300),
            row("later", false),
            broken,
        ];
        (0..).zip(&mut rows).for_each(|(id, row)| row.id = id);
        let update = Update {
            rows,
            listed: true,
            ..Update::default()
        };
        tabs.apply(visit, Ok(update));
        let at = |tabs: &Tabs, name: &str| listed(tabs).iter().position(|&n| n == name).unwrap();
        let sum = |bytes, pending, folders| Tally {
            bytes,
            pending,
            folders,
        };

        assert_eq!(total(&tabs), sum(0, 0, 0));
        tabs.select(at(&tabs, "b"));
        assert_eq!(total(&tabs), sum(20, 0, 0));
        tabs.toggle(at(&tabs, "dir"));
        assert_eq!(total(&tabs), sum(20, 0, 1));
        tabs.toggle(at(&tabs, "b"));
        assert_eq!(total(&tabs), sum(0, 0, 1));
        tabs.select(at(&tabs, "a"));
        tabs.extend_to(at(&tabs, "c"));
        assert_eq!(total(&tabs), sum(321, 0, 0));
        tabs.select_all();
        assert_eq!(total(&tabs), sum(321, 1, 1));
        // A size that arrives later.
        let meta = Meta {
            size: 4000,
            modified: None,
            is_dir: false,
        };
        let update = Update {
            stats: vec![(4, Some(meta))],
            ..Update::default()
        };
        tabs.apply(visit, Ok(update));
        assert_eq!(total(&tabs), sum(4321, 0, 1));
        tabs.apply_change(visit, change(&["b", "dir"], &[]));
        assert_eq!(total(&tabs), sum(4301, 0, 0));
        tabs.select_none();
        assert_eq!(total(&tabs), sum(0, 0, 0));
        tabs.select_all();
        tabs.navigate("/b".into());
        assert_eq!(total(&tabs), sum(0, 0, 0));
    }

    #[test]
    fn keys_move_and_stretch_the_selection() {
        let (mut tabs, _) = five(2);
        assert_eq!(tabs.extend_step(1), Some(3));
        assert_eq!(tabs.extend_step(1), Some(4));
        assert_eq!(picked(&tabs), ["c", "d", "e"]);
        assert_eq!(tabs.go_end(false, true), Some(0));
        assert_eq!(picked(&tabs), ["a", "b", "c"]);
        assert_eq!(tabs.step(3), Some(3));
        assert_eq!(picked(&tabs), ["d"]);
        assert_eq!(tabs.go_end(true, false), Some(4));
        tabs.select_all();
        assert_eq!(picked(&tabs).len(), 5);
        tabs.select_none();
        assert!(picked(&tabs).is_empty());
        assert_eq!(tabs.active().selected(), None);
        // The cursor is still on the last row.
        assert_eq!(tabs.step(-1), Some(3));
    }

    #[test]
    fn enter_on_a_file_hands_back_its_path() {
        let mut tabs = Tabs::new("/a".into());
        let (visit, _) = tabs.take_reads().remove(0);
        tabs.finish_read(visit, Ok(vec![row("file", false)]));
        assert_eq!(tabs.open_selected(), None);
        tabs.select(0);
        assert_eq!(tabs.open_selected(), Some("/a/file".into()));
    }

    #[test]
    fn hidden_and_sort_settings_belong_to_the_window() {
        let mut tabs = Tabs::new("/a".into());
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &[".dot", "a", "b"]));
        assert_eq!(listed(&tabs), ["a", "b"]);
        tabs.select(1);
        tabs.set_scroll(ROW_HEIGHT);
        tabs.toggle_hidden();
        assert_eq!(listed(&tabs), [".dot", "a", "b"]);
        assert_eq!(tabs.active().selected(), Some(2));
        assert_eq!(tabs.active().scroll(), Some(2.0 * ROW_HEIGHT));

        tabs.duplicate();
        let visit = tabs.active().visit();
        tabs.apply(visit, batch(0, &["x", ".y"]));
        assert_eq!(listed(&tabs), [".y", "x"]);
        tabs.sort_by(Key::Name);
        assert_eq!(listed(&tabs), ["x", ".y"]);
        tabs.switch(0);
        assert_eq!(listed(&tabs), ["b", "a", ".dot"]);
        assert_eq!(tabs.active().selected(), Some(0));
    }
}
