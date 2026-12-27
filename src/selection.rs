//! Which files are selected, and jumping to a name by typing it. Files are
//! known by their names, so the selection stays through streaming, sorting and
//! changes on disk. No GPUI types.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::listing::Row;

/// A pause this long starts the typed prefix again.
const TYPING: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default)]
pub struct Selection {
    /// Shared with whoever looks through the selection on another thread; it
    /// is never changed under them, so a new set tells of a new selection.
    picked: Arc<HashSet<OsString>>,
    /// Where the keyboard is; it need not be picked.
    cursor: Option<OsString>,
    /// Where a range starts.
    anchor: Option<OsString>,
}

impl Selection {
    /// Selects `name` and nothing else.
    pub fn only(&mut self, name: OsString) {
        self.picked = Arc::new(HashSet::from([name.clone()]));
        self.cursor = Some(name.clone());
        self.anchor = Some(name);
    }

    pub fn toggle(&mut self, name: OsString) {
        let picked = Arc::make_mut(&mut self.picked);
        if !picked.remove(&name) {
            picked.insert(name.clone());
        }
        self.cursor = Some(name.clone());
        self.anchor = Some(name);
    }

    /// Selects the rows from the anchor to row `to`, in the order they are in.
    pub fn extend(&mut self, rows: &[Row], to: usize) {
        let Some(end) = rows.get(to) else {
            return;
        };
        let start = self.anchor.as_ref().or(self.cursor.as_ref());
        let start = start.and_then(|name| rows.iter().position(|row| row.file_name() == name));
        let start = start.unwrap_or(to);
        self.anchor = Some(rows[start].file_name().to_os_string());
        self.cursor = Some(end.file_name().to_os_string());
        let range = &rows[start.min(to)..=start.max(to)];
        let range = range.iter().map(|row| row.file_name().to_os_string());
        self.picked = Arc::new(range.collect());
    }

    pub fn all(&mut self, rows: &[Row]) {
        let all = rows.iter().map(|row| row.file_name().to_os_string());
        self.picked = Arc::new(all.collect());
    }

    /// Selects nothing; the cursor stays.
    pub fn none(&mut self) {
        self.picked = Arc::default();
        self.anchor = None;
    }

    /// The selected names.
    pub fn names(&self) -> &Arc<HashSet<OsString>> {
        &self.picked
    }

    pub fn contains(&self, name: &OsStr) -> bool {
        self.picked.contains(name)
    }

    pub fn len(&self) -> usize {
        self.picked.len()
    }

    pub fn cursor(&self) -> Option<&OsStr> {
        self.cursor.as_deref()
    }

    /// The one file to show: the cursor's if it is picked, else the only one.
    pub fn lead(&self) -> Option<&OsStr> {
        match &self.cursor {
            Some(cursor) if self.picked.contains(cursor) => Some(cursor),
            _ if self.picked.len() == 1 => self.picked.iter().next().map(OsString::as_os_str),
            _ => None,
        }
    }

    /// Drops the files that are `gone`. A cursor among them moves to
    /// `neighbour`, which is picked if nothing else is left of a selection that
    /// held the cursor.
    pub fn vanish(&mut self, gone: &[OsString], neighbour: Option<OsString>) {
        let mut lost = false;
        for name in gone {
            // Only a set that holds it is made new.
            let picked = self.picked.contains(name) && Arc::make_mut(&mut self.picked).remove(name);
            if self.anchor.as_ref() == Some(name) {
                self.anchor = None;
            }
            if self.cursor.as_ref() == Some(name) {
                lost = picked;
                self.cursor.clone_from(&neighbour);
            }
        }
        if lost
            && self.picked.is_empty()
            && let Some(name) = neighbour
        {
            self.only(name);
        }
    }
}

/// The letters typed so far.
#[derive(Default)]
pub struct Typed {
    text: String,
    last: Option<Instant>,
}

impl Typed {
    /// Adds `key`, pressed at `now`, and returns what to look for.
    pub fn push(&mut self, key: &str, now: Instant) -> &str {
        if self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) > TYPING)
        {
            self.text.clear();
        }
        self.last = Some(now);
        self.text.push_str(&key.to_lowercase());
        &self.text
    }
}

/// The first row whose name starts with the lower-case `prefix`, in any case.
pub fn starting_with(rows: &[Row], prefix: &str) -> Option<usize> {
    rows.iter().position(|row| {
        let mut name = row.name.chars().flat_map(char::to_lowercase);
        prefix.chars().all(|c| name.next() == Some(c))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::{Key, Listing, Order};

    fn rows(names: &[&str]) -> Vec<Row> {
        (0..)
            .zip(names)
            .map(|(id, name)| Row::new(id, name.into(), false))
            .collect()
    }

    fn picked<'a>(selection: &Selection, rows: &'a [Row]) -> Vec<&'a str> {
        rows.iter()
            .filter(|row| selection.contains(row.file_name()))
            .map(|row| row.name.as_str())
            .collect()
    }

    #[test]
    fn a_click_picks_one_and_ctrl_click_toggles() {
        let rows = rows(&["a", "b", "c"]);
        let mut selection = Selection::default();
        assert_eq!(selection.lead(), None);
        selection.only("a".into());
        selection.toggle("c".into());
        assert_eq!(picked(&selection, &rows), ["a", "c"]);
        assert_eq!(selection.lead(), Some("c".as_ref()));
        selection.toggle("c".into());
        // The cursor stays on "c", but the one still picked is shown.
        assert_eq!(selection.cursor(), Some("c".as_ref()));
        assert_eq!(selection.lead(), Some("a".as_ref()));
        selection.only("b".into());
        assert_eq!(picked(&selection, &rows), ["b"]);
    }

    #[test]
    fn a_range_runs_from_the_anchor_either_way() {
        let rows = rows(&["a", "b", "c", "d", "e"]);
        let mut selection = Selection::default();
        selection.only("c".into());
        selection.extend(&rows, 4);
        assert_eq!(picked(&selection, &rows), ["c", "d", "e"]);
        selection.extend(&rows, 1);
        assert_eq!(picked(&selection, &rows), ["b", "c"]);
        assert_eq!(selection.cursor(), Some("b".as_ref()));
        selection.all(&rows);
        assert_eq!(selection.len(), 5);
        selection.none();
        assert_eq!((selection.len(), selection.lead()), (0, None));
        // Without an anchor the range starts at the cursor.
        selection.extend(&rows, 3);
        assert_eq!(picked(&selection, &rows), ["b", "c", "d"]);
    }

    #[test]
    fn a_range_after_a_sort_change_follows_the_new_order() {
        let mut listing = Listing::new(Order::default(), false);
        listing.add(rows(&["a", "b", "c", "d"]));
        let mut selection = Selection::default();
        selection.only("b".into());
        listing.set_view(Order::default().click(Key::Name), false);
        // Now d c b a.
        selection.extend(&listing, 0);
        assert_eq!(picked(&selection, &listing), ["d", "c", "b"]);
    }

    #[test]
    fn a_picked_file_that_disappears_is_dropped() {
        let rows = rows(&["a", "b", "c", "d"]);
        let mut selection = Selection::default();
        selection.only("a".into());
        selection.toggle("c".into());
        selection.vanish(&["c".into()], Some("d".into()));
        // Others are still picked: the neighbour only gets the cursor.
        assert_eq!(picked(&selection, &rows), ["a"]);
        assert_eq!(selection.cursor(), Some("d".as_ref()));
        selection.only("b".into());
        selection.vanish(&["b".into()], Some("c".into()));
        assert_eq!(picked(&selection, &rows), ["c"]);
        selection.vanish(&["c".into()], None);
        assert_eq!((selection.len(), selection.cursor()), (0, None));
    }

    #[test]
    fn typing_grows_a_prefix_until_a_second_has_passed() {
        let start = Instant::now();
        let mut typed = Typed::default();
        assert_eq!(typed.push("B", start), "b");
        assert_eq!(typed.push("e", start + Duration::from_millis(900)), "be");
        assert_eq!(typed.push("n", start + Duration::from_millis(1800)), "ben");
        assert_eq!(typed.push("x", start + Duration::from_millis(2900)), "x");
    }

    #[test]
    fn typing_finds_the_first_name_that_starts_with_it() {
        let rows = rows(&["abc", "Berta", "bern", "Éclair"]);
        assert_eq!(starting_with(&rows, "be"), Some(1));
        assert_eq!(starting_with(&rows, "bern"), Some(2));
        assert_eq!(starting_with(&rows, "é"), Some(3));
        assert_eq!(starting_with(&rows, "c"), None);
    }
}
