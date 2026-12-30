//! "Rename 13 items": the names the panel works out for the picked items, why
//! one of them cannot be used, and what its foot says. The new names are a
//! plan: nothing on disk is looked at but the names already there, and the
//! identities of the items when the names were shown.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::ops::Range;
use std::path::Path;

use crate::listing;
use crate::naming;
use crate::ops::Identity;
use crate::ops::rename_many::Pair;
use crate::search::Line;

/// Said when the picked items are not all in one folder.
pub const NOT_ONE_FOLDER: &str = "These items are not all in one folder";

/// How the new names are made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// Some text replaced, and some added in front and at the end.
    Change,
    /// A name and a number that counts along the list.
    Number,
}

/// A field of the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Replace,
    With,
    Front,
    End,
    Name,
    First,
}

/// Every field, in one order for the lines of a form.
const ALL: [Field; 6] = [
    Field::Replace,
    Field::With,
    Field::Front,
    Field::End,
    Field::Name,
    Field::First,
];

impl Field {
    fn index(self) -> usize {
        ALL.iter().position(|&field| field == self).unwrap_or(0)
    }

    /// What stands before the field.
    pub fn label(self) -> &'static str {
        match self {
            Field::Replace => "Replace",
            Field::With => "With",
            Field::Front => "Add in front",
            Field::End => "Add at the end",
            Field::Name => "Name",
            Field::First => "First number",
        }
    }

    /// Said in the field while it is empty.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            Field::With => Some("Nothing, takes it out"),
            _ => None,
        }
    }

    /// Whether the field holds a number, which is shown narrow.
    pub fn short(self) -> bool {
        self == Field::First
    }
}

impl How {
    /// The fields of this way, in the order Tab goes.
    pub fn fields(self) -> &'static [Field] {
        match self {
            How::Change => &[Field::Replace, Field::With, Field::Front, Field::End],
            How::Number => &[Field::Name, Field::First],
        }
    }
}

/// Where the keyboard is in the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spot {
    How(How),
    Field(Field),
    Cancel,
    Go,
}

/// What Space or Enter presses there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    How(How),
    Cancel,
    Rename,
}

/// An item to rename: its name as the list shows it, and whether it is a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picked {
    pub name: OsString,
    pub is_dir: bool,
}

/// Why a new name cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    /// The name now is not text, so it cannot be worked out.
    NotText,
    /// Nothing would be left of the name before its ending.
    Empty,
    /// A name is no path.
    Slash,
    /// Another item of the folder has it already.
    Exists,
    /// Another item of this batch would get it, named here as it is now.
    Same(String),
    /// What the file system itself refuses, in its words.
    Refused(&'static str),
}

impl Why {
    /// What the table says under the name.
    pub fn said(&self) -> String {
        match self {
            Why::NotText => "This name is not UTF-8, so it is left as it is".into(),
            Why::Empty => "The name would be empty".into(),
            Why::Slash => "A name can't contain \"/\"".into(),
            Why::Exists => "Already exists here".into(),
            Why::Same(other) => format!("Same as the new name of {other}"),
            Why::Refused(why) => (*why).into(),
        }
    }
}

/// One line of the table: the name now and the name it would get.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The name now, as it can be shown.
    pub now: String,
    /// The name it would get, as it can be shown.
    pub new: String,
    /// The name it would get, as it is.
    pub to: String,
    /// Whether the new name is another than the name now.
    pub differs: bool,
    /// The parts of `new` that differ from the name now, in its bytes.
    pub marks: Vec<Range<usize>>,
    pub bad: Option<Why>,
}

impl Row {
    /// The new name in parts, each with whether it is one that differs.
    pub fn parts(&self) -> Vec<(&str, bool)> {
        let mut parts = Vec::new();
        let mut at = 0;
        for range in &self.marks {
            if at < range.start {
                parts.push((&self.new[at..range.start], false));
            }
            parts.push((&self.new[range.clone()], true));
            at = range.end;
        }
        if at < self.new.len() {
            parts.push((&self.new[at..], false));
        }
        parts
    }
}

/// What the panel reads off the disk before the names are trusted: the names
/// in the folder now, and what each picked item is.
#[derive(Debug, Default)]
pub struct Seen {
    /// Every name the folder holds.
    pub taken: HashSet<OsString>,
    /// What each picked item is, in the order of `Form::names`.
    pub ids: Vec<Identity>,
}

/// Reads the folder and what is in it. Never called on the UI thread.
pub fn look(folder: &Path, names: &[OsString]) -> Seen {
    let taken = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    let ids = names
        .iter()
        .map(|name| {
            fs::symlink_metadata(folder.join(name))
                .map(|meta| Identity::of(&meta))
                .unwrap_or_default()
        })
        .collect();
    Seen { taken, ids }
}

/// The form of the panel: what was typed, and the names it works out.
pub struct Form {
    picked: Vec<Picked>,
    how: How,
    lines: [Line; 6],
    focus: Field,
    spot: Spot,
    seen: Option<Seen>,
    rows: Vec<Row>,
}

impl Form {
    /// The form for `picked`, none of them in the Trash.
    pub fn new(picked: Vec<Picked>) -> Form {
        let mut lines: [Line; 6] = Default::default();
        lines[Field::First.index()].set("1");
        let mut form = Form {
            picked,
            how: How::Change,
            lines,
            focus: Field::Replace,
            spot: Spot::Field(Field::Replace),
            seen: None,
            rows: Vec::new(),
        };
        form.refresh();
        form
    }

    pub fn how(&self) -> How {
        self.how
    }

    /// The fields on show, in the order Tab goes.
    pub fn fields(&self) -> &'static [Field] {
        self.how.fields()
    }

    pub fn picked(&self) -> &[Picked] {
        &self.picked
    }

    /// The names of the picked items, in the order of the table.
    pub fn names(&self) -> Vec<OsString> {
        self.picked.iter().map(|item| item.name.clone()).collect()
    }

    pub fn line(&self, field: Field) -> &Line {
        &self.lines[field.index()]
    }

    /// The line that typing goes to.
    pub fn line_in_focus(&self) -> &Line {
        self.line(self.focus)
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// "Rename 13 items", as the panel is called.
    pub fn title(&self) -> String {
        format!("Rename {}", counted(self.picked.len(), "item"))
    }

    /// The way the names are made.
    pub fn set_how(&mut self, how: How) {
        if self.how == how {
            return;
        }
        self.how = how;
        if !how.fields().contains(&self.focus) {
            self.focus = how.fields()[0];
        }
        if matches!(self.spot, Spot::Field(_)) {
            self.spot = Spot::Field(self.focus);
        }
        self.refresh();
    }

    /// Puts the keyboard in `field`, if the form shows it.
    pub fn set_focus(&mut self, field: Field) {
        if self.how.fields().contains(&field) {
            self.focus = field;
            self.spot = Spot::Field(field);
        }
    }

    pub fn spot(&self) -> Spot {
        self.spot
    }

    /// Tab, or Shift+Tab with `by` -1: the two ways, the fields, "Cancel" and
    /// "Rename", round the end.
    pub fn tab(&mut self, by: isize) {
        let mut spots = vec![Spot::How(How::Change), Spot::How(How::Number)];
        spots.extend(self.how.fields().iter().map(|&field| Spot::Field(field)));
        spots.extend([Spot::Cancel, Spot::Go]);
        let at = spots.iter().position(|&spot| spot == self.spot);
        let next = (at.unwrap_or(0) as isize + by).rem_euclid(spots.len() as isize);
        self.spot = spots[next as usize];
        if let Spot::Field(field) = self.spot {
            self.focus = field;
        }
    }

    /// What `key` presses; `None` leaves it to be typed or ignored.
    pub fn press(&self, key: &str) -> Option<Press> {
        let what = match self.spot {
            // Enter in a field presses "Rename"; Space is typed.
            Spot::Field(_) => return (key == "enter").then_some(Press::Rename),
            Spot::How(how) => Press::How(how),
            Spot::Cancel => Press::Cancel,
            Spot::Go => Press::Rename,
        };
        matches!(key, "enter" | "space").then_some(what)
    }

    /// Types into the field in focus, and works the names out again. Nothing
    /// is typed while the keyboard is on a button.
    pub fn edit(&mut self, change: impl FnOnce(&mut Line)) {
        if !matches!(self.spot, Spot::Field(_)) {
            return;
        }
        change(&mut self.lines[self.focus.index()]);
        self.refresh();
    }

    /// Other items were picked: the names are worked out again, and what the
    /// folder holds is to be read again.
    pub fn pick(&mut self, picked: Vec<Picked>) {
        self.picked = picked;
        self.seen = None;
        self.refresh();
    }

    /// What the folder holds, as it was read.
    pub fn seen(&mut self, seen: Seen) {
        self.seen = Some(seen);
        self.refresh();
    }

    /// How many items would get another name.
    pub fn changed(&self) -> usize {
        self.rows.iter().filter(|row| row.differs).count()
    }

    /// How many names cannot be used.
    pub fn bad(&self) -> usize {
        self.rows.iter().filter(|row| row.bad.is_some()).count()
    }

    /// What the foot of the panel says, and its button.
    pub fn foot(&self) -> Foot {
        let (bad, changed) = (self.bad(), self.changed());
        if bad > 0 {
            return Foot {
                said: format!(
                    "{} can't be used. Nothing is renamed until every name works.",
                    counted(bad, "name")
                ),
                button: "Rename".into(),
                ready: false,
            };
        }
        if changed == 0 {
            return Foot {
                said: "Type above to see the new names.".into(),
                button: "Rename".into(),
                ready: false,
            };
        }
        Foot {
            said: "One undo brings all the old names back.".into(),
            button: format!("Rename {}", counted(changed, "item")),
            // Before the folder is read, a name that is taken would go unseen.
            ready: self.seen.is_some(),
        }
    }

    /// The pairs to rename, each with what its item was when the names were
    /// shown.
    pub fn pairs(&self) -> Vec<Pair> {
        let Some(seen) = &self.seen else {
            return Vec::new();
        };
        if seen.ids.len() != self.picked.len() {
            return Vec::new();
        }
        let mut pairs = Vec::new();
        for ((row, item), &id) in self.rows.iter().zip(&self.picked).zip(&seen.ids) {
            if row.bad.is_none() && row.differs {
                pairs.push(Pair {
                    from: item.name.clone(),
                    to: OsString::from(&row.to),
                    id,
                });
            }
        }
        pairs
    }

    fn refresh(&mut self) {
        let taken = self.seen.as_ref().map(|seen| &seen.taken);
        self.rows = plan(&self.picked, self.how, &self.typed(), taken);
    }

    /// What each field holds.
    fn typed(&self) -> [&str; 6] {
        ALL.map(|field| self.lines[field.index()].text())
    }
}

/// What the foot says, and the button it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foot {
    pub said: String,
    pub button: String,
    /// Whether the button takes a click.
    pub ready: bool,
}

/// A new name, and the parts of it that differ.
#[derive(Default)]
struct Parts {
    text: String,
    marks: Vec<Range<usize>>,
}

impl Parts {
    fn push(&mut self, text: &str, changed: bool) {
        let text = plain(text);
        if text.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(&text);
        let end = self.text.len();
        match (changed, self.marks.last_mut()) {
            (true, Some(last)) if last.end == start => last.end = end,
            (true, _) => self.marks.push(start..end),
            (false, _) => {}
        }
    }
}

/// The rows of `picked`, in their order. `taken` is every name the folder
/// holds, or `None` while it has not been read.
fn plan(
    picked: &[Picked],
    how: How,
    text: &[&str; 6],
    taken: Option<&HashSet<OsString>>,
) -> Vec<Row> {
    let typed = |field: Field| text[field.index()];
    let (find, put) = (typed(Field::Replace), typed(Field::With));
    let (front, end) = (typed(Field::Front), typed(Field::End));
    let base = typed(Field::Name).trim();
    let first = first_number(typed(Field::First));
    let last = first.saturating_add(picked.len().saturating_sub(1) as u64);
    let width = last.to_string().len();
    // The names of the batch are being renamed, so they are free for another.
    let batch: HashSet<&OsStr> = picked.iter().map(|item| item.name.as_os_str()).collect();
    let mut rows: Vec<Row> = Vec::with_capacity(picked.len());
    for (ix, item) in picked.iter().enumerate() {
        let Some(old) = item.name.to_str() else {
            let shown = plain(&item.name.to_string_lossy());
            rows.push(Row {
                now: shown.clone(),
                new: shown,
                to: item.name.to_string_lossy().into_owned(),
                differs: false,
                marks: Vec::new(),
                bad: Some(Why::NotText),
            });
            continue;
        };
        let at = naming::stem(old, item.is_dir);
        let (stem, ext) = (&old[..at], &old[at..]);
        let stem = match how {
            How::Change => changed_stem(stem, find, put, front, end),
            How::Number => numbered_stem(stem, base, first, ix as u64, width),
        };
        let to = format!("{}{ext}", stem.text);
        let bad = refused(&stem.text, &to, taken, &batch);
        rows.push(Row {
            now: plain(old),
            new: plain(&to),
            differs: to != old,
            marks: stem.marks,
            to,
            bad,
        });
    }
    // Names that two of them would get, said of the other one.
    let twice = {
        let mut claimed: HashMap<&str, usize> = HashMap::new();
        let mut twice: Vec<(usize, usize)> = Vec::new();
        for (ix, row) in rows.iter().enumerate() {
            if row.bad.is_some() {
                continue;
            }
            match claimed.get(row.to.as_str()) {
                Some(&first) => {
                    twice.push((ix, first));
                    twice.push((first, ix));
                }
                None => {
                    claimed.insert(&row.to, ix);
                }
            }
        }
        twice
    };
    for (ix, other) in twice {
        if rows[ix].bad.is_none() {
            let name = plain(&picked[other].name.to_string_lossy());
            rows[ix].bad = Some(Why::Same(name));
        }
    }
    rows
}

/// `stem` with every place of `find` replaced, and `front` and `end` added.
/// An empty `find` replaces nothing.
fn changed_stem(stem: &str, find: &str, put: &str, front: &str, end: &str) -> Parts {
    let mut parts = Parts::default();
    parts.push(front, true);
    if find.is_empty() {
        parts.push(stem, false);
    } else {
        let mut at = 0;
        while let Some(found) = stem[at..].find(find) {
            let start = at + found;
            parts.push(&stem[at..start], false);
            parts.push(put, put != find);
            at = start + find.len();
        }
        parts.push(&stem[at..], false);
    }
    parts.push(end, true);
    parts
}

/// `stem` as `base` and the number of the item, with as many digits as the
/// last number has. Without a name the stem stays.
fn numbered_stem(stem: &str, base: &str, first: u64, ix: u64, width: usize) -> Parts {
    let mut parts = Parts::default();
    if base.is_empty() {
        parts.push(stem, false);
    } else {
        let number = first.saturating_add(ix);
        let to = format!("{base}-{number:0width$}");
        parts.push(&to, plain(&to) != plain(stem));
    }
    parts
}

/// What stops the name `to`, made of `stem` and its ending, from being used.
fn refused(
    stem: &str,
    to: &str,
    taken: Option<&HashSet<OsString>>,
    batch: &HashSet<&OsStr>,
) -> Option<Why> {
    if stem.trim().is_empty() {
        return Some(Why::Empty);
    }
    if to.contains('/') {
        return Some(Why::Slash);
    }
    if let Some(taken) = taken
        && taken.contains(OsStr::new(to))
        && !batch.contains(OsStr::new(to))
    {
        return Some(Why::Exists);
    }
    naming::check(to, |_| false).err().map(Why::Refused)
}

/// The number the count starts at. No number counts from nought.
fn first_number(text: &str) -> u64 {
    text.trim().parse().unwrap_or(0)
}

/// `count` of a thing, with the comma between thousands.
fn counted(count: usize, word: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{} {word}{plural}", listing::group(count))
}

/// A name as it can be shown: its control characters are spaces.
fn plain(name: &str) -> String {
    name.replace(char::is_control, " ")
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;
    use std::time::{Duration, Instant};

    use super::*;

    fn picked(names: &[&str]) -> Vec<Picked> {
        names
            .iter()
            .map(|name| Picked {
                name: OsString::from(*name),
                is_dir: false,
            })
            .collect()
    }

    /// A form over `names`, with `typed` put in each field it names.
    fn planned(names: &[&str], how: How, typed: &[(Field, &str)]) -> Form {
        let mut form = Form::new(picked(names));
        form.set_how(how);
        for &(field, text) in typed {
            form.set_focus(field);
            form.edit(|line| line.set(text));
        }
        form
    }

    fn names_of(form: &Form) -> Vec<&str> {
        form.rows().iter().map(|row| row.to.as_str()).collect()
    }

    #[test]
    fn rename_names_replace_every_place_and_add_to_the_ends() {
        let photos = ["photo-1.jpg", "photo-2.jpg"];
        let form = planned(
            &photos,
            How::Change,
            &[
                (Field::Replace, "photo"),
                (Field::With, "beach"),
                (Field::Front, "2026-"),
                (Field::End, " (small)"),
            ],
        );
        assert_eq!(
            names_of(&form),
            ["2026-beach-1 (small).jpg", "2026-beach-2 (small).jpg"]
        );
        assert_eq!(form.changed(), 2);
        assert_eq!(form.bad(), 0);
        // Every place in the name, and the capitals count.
        let form = planned(
            &["a-a.txt", "A-a.txt"],
            How::Change,
            &[(Field::Replace, "a"), (Field::With, "b")],
        );
        assert_eq!(names_of(&form), ["b-b.txt", "A-b.txt"]);
    }

    #[test]
    fn rename_names_replace_nothing_when_the_field_is_empty() {
        let form = planned(
            &["photo-1.jpg"],
            How::Change,
            &[(Field::With, "beach"), (Field::Front, "x-")],
        );
        assert_eq!(names_of(&form), ["x-photo-1.jpg"]);
        // A replacement with nothing in its place takes the text out.
        let form = planned(
            &["photo-1.jpg"],
            How::Change,
            &[(Field::Replace, "photo-"), (Field::With, "")],
        );
        assert_eq!(names_of(&form), ["1.jpg"]);
        assert_eq!(form.changed(), 1);
        // Nothing of the new name is marked: the change took text out.
        assert_eq!(form.rows()[0].parts(), [("1.jpg", false)]);
    }

    #[test]
    fn rename_names_count_along_the_list() {
        let names: Vec<String> = (1..=13).map(|ix| format!("IMG_{ix:04}.jpg")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let form = planned(&names, How::Number, &[(Field::Name, "beach")]);
        let tos = names_of(&form);
        assert_eq!(tos.first(), Some(&"beach-01.jpg"));
        assert_eq!(tos.last(), Some(&"beach-13.jpg"));
        assert_eq!(form.changed(), 13);
        // Numbering from where it is told to.
        let form = planned(
            &["a.jpg", "b.jpg", "c.jpg"],
            How::Number,
            &[(Field::Name, "beach"), (Field::First, "9")],
        );
        assert_eq!(
            names_of(&form),
            ["beach-09.jpg", "beach-10.jpg", "beach-11.jpg"]
        );
        // The name is trimmed, and without one nothing changes.
        let form = planned(&["a.jpg"], How::Number, &[(Field::Name, "  beach  ")]);
        assert_eq!(names_of(&form), ["beach-1.jpg"]);
        let form = planned(&["a.jpg"], How::Number, &[]);
        assert_eq!(names_of(&form), ["a.jpg"]);
        assert_eq!(form.changed(), 0);
        assert!(!form.foot().ready);
    }

    #[test]
    fn rename_names_have_as_many_digits_as_the_last_number() {
        let names =
            |count: usize| -> Vec<String> { (0..count).map(|ix| format!("p{ix}.jpg")).collect() };
        let list = |count: usize| -> Vec<String> { names(count) };
        for (count, first) in [(9, "p-1.jpg"), (10, "p-01.jpg"), (100, "p-001.jpg")] {
            let made = list(count);
            let made: Vec<&str> = made.iter().map(String::as_str).collect();
            let form = planned(&made, How::Number, &[(Field::Name, "p")]);
            assert_eq!(names_of(&form)[0], first, "{count} items");
        }
        let made = list(100);
        let made: Vec<&str> = made.iter().map(String::as_str).collect();
        let form = planned(&made, How::Number, &[(Field::Name, "p")]);
        assert_eq!(names_of(&form)[99], "p-100.jpg");
    }

    #[test]
    fn rename_names_keep_the_ending_and_a_dotfile_has_none() {
        // Two endings are one ending, so only the name keeps the change.
        let form = planned(
            &["a.tar.gz"],
            How::Change,
            &[(Field::Replace, "a"), (Field::With, "b")],
        );
        assert_eq!(names_of(&form), ["b.tar.gz"]);
        // A dotfile's whole name is its stem.
        let form = planned(&[".bashrc"], How::Change, &[(Field::Front, "x")]);
        assert_eq!(names_of(&form), ["x.bashrc"]);
        // A folder's dot is part of its name, so only a file's ending stays.
        let mut form = Form::new(vec![
            Picked {
                name: OsString::from("v1.2"),
                is_dir: true,
            },
            Picked {
                name: OsString::from("v1.2"),
                is_dir: false,
            },
        ]);
        form.set_focus(Field::Replace);
        form.edit(|line| line.set(".2"));
        form.set_focus(Field::With);
        form.edit(|line| line.set("Z"));
        assert_eq!(names_of(&form), ["v1Z", "v1.2"]);
        assert_eq!(form.bad(), 0);
    }

    #[test]
    fn rename_names_say_why_a_name_cannot_be_used() {
        let said = |form: &Form, ix: usize| -> String {
            let row = &form.rows()[ix];
            row.bad.clone().expect("a reason").said()
        };
        // The name would be empty.
        let form = planned(
            &["photo.jpg"],
            How::Change,
            &[(Field::Replace, "photo"), (Field::With, "")],
        );
        assert_eq!(said(&form, 0), "The name would be empty");
        // A name is no path.
        let form = planned(&["photo.jpg"], How::Change, &[(Field::Front, "a/")]);
        assert_eq!(said(&form, 0), "A name can't contain \"/\"");
        // A name the folder already has.
        let mut form = planned(
            &["a.jpg", "b.jpg"],
            How::Change,
            &[(Field::Replace, "a"), (Field::With, "taken")],
        );
        form.seen(Seen {
            taken: ["taken.jpg".into(), "a.jpg".into(), "b.jpg".into()]
                .into_iter()
                .collect(),
            ids: vec![Identity::default(); 2],
        });
        assert_eq!(said(&form, 0), "Already exists here");
        // The batch's own names are free, being renamed.
        assert_eq!(form.rows()[1].bad, None);
        // Two of them wanting one name: each says of the other.
        let form = planned(
            &["a-x.txt", "a-y.txt"],
            How::Change,
            &[(Field::Replace, "x"), (Field::With, "y")],
        );
        assert_eq!(said(&form, 0), "Same as the new name of a-y.txt");
        assert_eq!(said(&form, 1), "Same as the new name of a-x.txt");
        // A name no file system takes is refused in its words.
        let form = planned(
            &[".bashrc"],
            How::Change,
            &[(Field::Replace, ".bashrc"), (Field::With, "..")],
        );
        assert_eq!(said(&form, 0), naming::check("..", |_| false).unwrap_err());
    }

    #[test]
    fn rename_names_leave_out_names_that_are_not_utf8() {
        let odd = OsString::from_vec(b"a\xff.txt".to_vec());
        let mut form = Form::new(vec![
            Picked {
                name: odd.clone(),
                is_dir: false,
            },
            Picked {
                name: OsString::from("photo.jpg"),
                is_dir: false,
            },
        ]);
        form.set_focus(Field::Front);
        form.edit(|line| line.set("x-"));
        let rows = form.rows();
        assert_eq!(rows[0].bad, Some(Why::NotText));
        assert_eq!(
            rows[0].bad.as_ref().map(Why::said),
            Some("This name is not UTF-8, so it is left as it is".to_string())
        );
        assert!(!rows[0].differs);
        assert!(rows[0].marks.is_empty());
        assert_eq!(rows[1].bad, None);
        assert_eq!(rows[1].to, "x-photo.jpg");
        // Nothing is renamed while one name cannot be used.
        form.seen(Seen {
            taken: HashSet::new(),
            ids: vec![Identity::default(); 2],
        });
        assert_eq!(form.bad(), 1);
        assert!(!form.foot().ready);
    }

    #[test]
    fn rename_names_mark_what_differs() {
        let form = planned(
            &["photo-1.jpg"],
            How::Change,
            &[
                (Field::Replace, "photo"),
                (Field::With, "beach"),
                (Field::End, "!"),
            ],
        );
        let row = &form.rows()[0];
        assert_eq!(
            row.parts(),
            [("beach", true), ("-1", false), ("!", true), (".jpg", false)]
        );
        // Two places of one name, each marked.
        let form = planned(
            &["a-a.txt"],
            How::Change,
            &[(Field::Replace, "a"), (Field::With, "b")],
        );
        assert_eq!(
            form.rows()[0].parts(),
            [("b", true), ("-", false), ("b", true), (".txt", false)]
        );
        // A name that stays as it is has nothing marked.
        let form = planned(
            &["a.jpg"],
            How::Change,
            &[(Field::Replace, "a"), (Field::With, "a")],
        );
        assert!(form.rows()[0].marks.is_empty());
        assert_eq!(form.changed(), 0);
        // A number marks all that was typed.
        let form = planned(&["IMG_0001.jpg"], How::Number, &[(Field::Name, "beach")]);
        assert_eq!(form.rows()[0].parts(), [("beach-1", true), (".jpg", false)]);
    }

    #[test]
    fn rename_names_say_what_the_foot_tells() {
        let form = planned(&["a.jpg", "b.jpg"], How::Change, &[]);
        assert_eq!(form.foot().said, "Type above to see the new names.");
        assert_eq!(form.foot().button, "Rename");
        let form = planned(&["a.jpg", "b.jpg"], How::Change, &[(Field::Front, "x-")]);
        assert_eq!(form.foot().said, "One undo brings all the old names back.");
        assert_eq!(form.foot().button, "Rename 2 items");
        // It waits for the folder to be read, so a name taken goes unseen.
        assert!(!form.foot().ready);
        assert!(form.pairs().is_empty());
        let mut form = form;
        let ids = vec![
            Identity {
                device: 1,
                inode: 2,
                size: 3,
                mtime: (4, 5),
            };
            2
        ];
        form.seen(Seen {
            taken: HashSet::new(),
            ids: ids.clone(),
        });
        assert!(form.foot().ready);
        let pairs = form.pairs();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].from, OsString::from("a.jpg"));
        assert_eq!(pairs[0].to, OsString::from("x-a.jpg"));
        assert_eq!(pairs[0].id, ids[0]);
        // One name that cannot be used switches the button off.
        let form = planned(&["a.jpg"], How::Change, &[(Field::Front, "a/")]);
        assert_eq!(
            form.foot().said,
            "1 name can't be used. Nothing is renamed until every name works."
        );
        assert_eq!(form.foot().button, "Rename");
        assert!(!form.foot().ready);
        let form = planned(
            &["a.jpg", "b.jpg"],
            How::Change,
            &[
                (Field::Replace, ""),
                (Field::With, "x"),
                (Field::Front, "a/"),
            ],
        );
        assert!(
            form.foot()
                .said
                .starts_with("2 names can't be used. Nothing is renamed")
        );
    }

    #[test]
    fn rename_names_of_ten_thousand_stay_fast() {
        let names: Vec<String> = (0..10_000)
            .map(|ix| format!("sample-photo-{ix}.jpg"))
            .collect();
        let picked: Vec<Picked> = names
            .iter()
            .map(|name| Picked {
                name: OsString::from(name),
                is_dir: false,
            })
            .collect();
        let mut form = Form::new(picked);
        form.seen(Seen {
            taken: names.iter().map(OsString::from).collect(),
            ids: vec![Identity::default(); names.len()],
        });
        form.set_how(How::Number);
        let start = Instant::now();
        form.set_focus(Field::Name);
        form.edit(|line| line.set("beach"));
        let took = start.elapsed();
        println!("10,000 new names took {took:?}");
        assert_eq!(form.rows().len(), 10_000);
        assert_eq!(form.rows()[0].to, "beach-00001.jpg");
        assert_eq!(form.changed(), 10_000);
        assert!(took < Duration::from_secs(3), "took {took:?}");
        // Typing again, with the replace and the three other fields.
        form.set_how(How::Change);
        let start = Instant::now();
        form.set_focus(Field::Replace);
        form.edit(|line| line.set("IMG"));
        form.set_focus(Field::With);
        form.edit(|line| line.set("photo"));
        form.set_focus(Field::End);
        form.edit(|line| line.set("-x"));
        let took = start.elapsed();
        println!("10,000 names replaced took {took:?}");
        assert_eq!(form.changed(), 10_000);
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }

    #[test]
    fn rename_names_tab_reaches_every_control() {
        let mut form = Form::new(Vec::new());
        let mut seen = Vec::new();
        for _ in 0..8 {
            seen.push(form.spot());
            form.tab(1);
        }
        assert_eq!(
            seen,
            [
                Spot::Field(Field::Replace),
                Spot::Field(Field::With),
                Spot::Field(Field::Front),
                Spot::Field(Field::End),
                Spot::Cancel,
                Spot::Go,
                Spot::How(How::Change),
                Spot::How(How::Number),
            ]
        );
        form.tab(-1);
        assert_eq!(form.spot(), Spot::How(How::Number));
    }

    #[test]
    fn rename_names_space_and_enter_press_what_tab_reached() {
        let mut form = Form::new(Vec::new());
        assert_eq!(form.press("space"), None);
        assert_eq!(form.press("enter"), Some(Press::Rename));
        // Back from the first field to "New name and number".
        form.tab(-1);
        assert_eq!(form.press("space"), Some(Press::How(How::Number)));
        // Nothing is typed into a field while the keyboard is on a button.
        form.edit(|line| line.insert("x"));
        assert_eq!(form.line(Field::Replace).text(), "");
        form.set_how(How::Number);
        assert_eq!(form.spot(), Spot::How(How::Number));
        form.tab(1);
        assert_eq!(form.spot(), Spot::Field(Field::Name));
        form.tab(2);
        assert_eq!(form.press("enter"), Some(Press::Cancel));
        form.tab(1);
        assert_eq!(form.press("space"), Some(Press::Rename));
    }
}
