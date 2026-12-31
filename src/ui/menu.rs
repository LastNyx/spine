//! The right-click menu: what it lists where, where it opens, its keys, and
//! that an entry acts only on the files it was opened on.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gpui::{
    ClipboardItem, Context, DispatchPhase, FontWeight, MouseButton, MouseDownEvent, ScrollEvent,
    ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, Window, canvas, div, prelude::*,
    px, rgb, rgba,
};

use super::search_view::How;
use super::{Command, PLACES, Shell, item_count};
use crate::open::{self, Program, Programs, System};
use crate::ops::pack;
use crate::ops::plan::Mode;
use crate::ops::trash::Item as Trashed;
use crate::ops::unpack::{Lock, lock_of};
use crate::sandbox::Cancel;
use crate::shelf::Item as Held;
use crate::tabs::Tabs;
use crate::{archive, frame, listing, pins, theme};

const WIDTH: f32 = 250.0;
const ROW: f32 = 32.0;
const HEAD: f32 = 30.0;
/// The space above and below the line between groups.
const GAP: f32 = 6.0;
/// The space above the first and below the last row.
const PAD: f32 = 6.0;
/// How near the menu comes to the edge of the window.
const EDGE: f32 = 8.0;
const SIDE: f32 = 14.0;
/// A line of text that may take two.
const NOTE: f32 = 48.0;
/// The most programs in sight; more of them scroll.
const PROGRAMS: usize = 12;
const NO_PROGRAM: &str = "No program is installed for this kind of file";
const NOT_TEXT: &str = "This name cannot be copied as text";
/// The height of a row of the Trash.
const TRASH_ROW: f32 = 30.0;
/// From a row's left and top to where the keyboard opens the menu.
const AT: (f32, f32) = (60.0, 24.0);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Entry {
    Open,
    Copy,
    Cut,
    Rename,
    /// The same in the panel, for two or more picked.
    RenameMany,
    Trash,
    Extract,
    Compress,
    /// Of one folder, or of the folder on show.
    Duplicates,
    Properties,
    PutBack,
    /// In the Trash only, and it asks first.
    DeleteForGood,
    EmptyTrash,
    NewFolder,
    Paste,
    /// Turns the menu into the list of programs.
    OpenWith,
    /// The program at `ix` of that list.
    With {
        ix: usize,
        default: bool,
    },
    CopyPath,
    Terminal,
    Pin,
    Unpin,
    MoveUp,
    MoveDown,
}

impl Entry {
    /// What its key asks for; not all have a key.
    fn command(self) -> Option<Command> {
        Some(match self {
            Entry::Open => Command::Open,
            Entry::Copy => Command::Copy,
            Entry::Cut => Command::Cut,
            Entry::Rename => Command::Rename,
            Entry::RenameMany => Command::Rename,
            Entry::Trash => Command::Trash,
            Entry::Properties => Command::Properties,
            Entry::NewFolder => Command::NewFolder,
            Entry::Paste => Command::Paste,
            Entry::PutBack
            | Entry::DeleteForGood
            | Entry::EmptyTrash
            | Entry::OpenWith
            | Entry::With { .. }
            | Entry::CopyPath
            | Entry::Terminal
            | Entry::Extract
            | Entry::Compress
            | Entry::Duplicates
            | Entry::Pin
            | Entry::Unpin
            | Entry::MoveUp
            | Entry::MoveDown => return None,
        })
    }

    fn shortcut(self) -> &'static str {
        match self {
            Entry::Open => "Enter",
            Entry::Copy => "Ctrl C",
            Entry::Cut => "Ctrl X",
            Entry::Rename => "F2",
            Entry::RenameMany => "F2",
            Entry::Trash => "Delete",
            Entry::Properties => "Alt Enter",
            Entry::NewFolder => "Ctrl Shift N",
            Entry::Paste => "Ctrl V",
            Entry::With { default: true, .. } => "Default",
            Entry::DeleteForGood => "Delete",
            Entry::Extract
            | Entry::Compress
            | Entry::Duplicates
            | Entry::PutBack
            | Entry::EmptyTrash
            | Entry::OpenWith
            | Entry::With { .. }
            | Entry::CopyPath
            | Entry::Terminal
            | Entry::Pin
            | Entry::Unpin
            | Entry::MoveUp
            | Entry::MoveDown => "",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Entry::Open => "Open",
            Entry::Copy => "Copy",
            Entry::Cut => "Cut",
            Entry::Rename => "Rename",
            // Named by the count.
            Entry::RenameMany => "",
            Entry::Trash => "Move to Trash",
            Entry::Extract => "Extract here",
            Entry::Compress => "Compress…",
            Entry::Duplicates => "Find duplicates here…",
            Entry::Properties => "Properties",
            Entry::PutBack => "Put back",
            Entry::DeleteForGood => "Delete for good…",
            Entry::EmptyTrash => "Empty Trash…",
            Entry::NewFolder => "New folder",
            Entry::Paste => "Paste",
            Entry::OpenWith => "Open with...",
            // Named by the program.
            Entry::With { .. } => "",
            Entry::CopyPath => "Copy path",
            Entry::Terminal => "Open terminal here",
            Entry::Pin => "Pin to places",
            Entry::Unpin => "Unpin from places",
            Entry::MoveUp => "Move up",
            Entry::MoveDown => "Move down",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Item {
    /// How many are selected.
    Head(String),
    Line,
    /// Said in place of entries.
    Note(&'static str),
    Entry {
        entry: Entry,
        label: String,
        off: bool,
    },
}

/// Which list the menu is opened in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Folder,
    Trash,
    Results,
}

/// What is known of what there is to paste.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Pasted {
    Nothing,
    /// Something, or why not: the key says which.
    Unknown,
    Files(usize),
}

impl Pasted {
    /// What the shelf holds, of `held` items.
    pub(super) fn shelf(held: Option<usize>) -> Pasted {
        held.map_or(Pasted::Nothing, Pasted::Files)
    }
}

fn entry(entry: Entry) -> Item {
    Item::Entry {
        entry,
        label: entry.label().into(),
        off: false,
    }
}

fn paste_entry(pasted: Pasted) -> Item {
    let label = match pasted {
        Pasted::Files(count) => format!("Paste {}", item_count(count)),
        Pasted::Nothing | Pasted::Unknown => Entry::Paste.label().into(),
    };
    Item::Entry {
        entry: Entry::Paste,
        label,
        off: pasted == Pasted::Nothing,
    }
}

/// What the menu knows of the picks for "Extract here".
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Unpack {
    /// Every picked item is an archive.
    pub archives: bool,
    /// The folder they are in can be written to.
    pub writable: bool,
}

/// The "Extract here" entry: only when every pick is an archive, and off
/// when the folder cannot be written to.
fn unpack_entry(count: usize, unpack: Unpack) -> Option<Item> {
    if !unpack.archives {
        return None;
    }
    let label = match count {
        1 => "Extract here".into(),
        _ => format!("Extract {} archives here", listing::group(count)),
    };
    Some(Item::Entry {
        entry: Entry::Extract,
        label,
        off: !unpack.writable,
    })
}

/// Switches "Extract here" off, with the words of `refused` below it. True if
/// anything changed.
fn shut_extract(
    items: &mut Vec<Item>,
    cursor: &mut Option<usize>,
    writable: bool,
    refused: Option<&'static str>,
) -> bool {
    let shut = !writable || refused.is_some();
    let found = items.iter().position(|item| {
        matches!(
            item,
            Item::Entry {
                entry: Entry::Extract,
                ..
            }
        )
    });
    let Some(at) = found else {
        return false;
    };
    let Item::Entry { off, .. } = &mut items[at] else {
        return false;
    };
    let changed = *off != shut;
    *off = shut;
    if let Some(words) = refused {
        items.insert(at + 1, Item::Note(words));
        // The rows below it have moved down.
        *cursor = cursor.map(|ix| ix + usize::from(ix > at));
        return true;
    }
    changed
}

/// The refusal of the first of `paths` if not one of them can be opened. Not
/// for the UI thread.
fn all_refused(paths: &[PathBuf]) -> Option<&'static str> {
    let cancel = Cancel::default();
    let mut first = None;
    for path in paths {
        let refusal = lock_of(path, &cancel).and_then(Lock::refusal)?;
        first.get_or_insert(refusal);
    }
    first
}

/// What the menu knows of the folder for "Pin to places".
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Pinning {
    /// Not one folder, or in the Trash: no entry.
    None,
    /// One folder that is not pinned; `off` when there are `MOST` pins.
    Pin { off: bool },
    /// One folder that is pinned.
    Unpin,
}

/// The folder's "Pin to places" or "Unpin from places" entry.
fn pin_entry(pinning: Pinning) -> Option<Item> {
    Some(match pinning {
        Pinning::None => return None,
        Pinning::Pin { off } => Item::Entry {
            entry: Entry::Pin,
            label: Entry::Pin.label().into(),
            off,
        },
        Pinning::Unpin => entry(Entry::Unpin),
    })
}

/// The menu of the pin at `ix` of `count`: unpin it, or move it.
fn pin_items(ix: usize, count: usize) -> Vec<Item> {
    let move_item = |entry: Entry, off: bool| Item::Entry {
        entry,
        label: entry.label().into(),
        off,
    };
    vec![
        entry(Entry::Unpin),
        Item::Line,
        move_item(Entry::MoveUp, ix == 0),
        move_item(Entry::MoveDown, ix + 1 >= count),
    ]
}

/// The menu of `count` selected rows; `folder` if it is one folder.
fn row_items(
    place: Place,
    count: usize,
    folder: bool,
    unpack: Unpack,
    pinning: Pinning,
) -> Vec<Item> {
    if place == Place::Trash {
        return vec![
            entry(Entry::PutBack),
            entry(Entry::DeleteForGood),
            Item::Line,
            entry(Entry::Properties),
        ];
    }
    let mut items = if count == 1 {
        let second = if folder {
            Entry::Terminal
        } else {
            Entry::OpenWith
        };
        vec![entry(Entry::Open), entry(second)]
    } else {
        vec![Item::Head(format!("{count} selected"))]
    };
    let copy_path = Item::Entry {
        entry: Entry::CopyPath,
        label: if count == 1 {
            Entry::CopyPath.label().into()
        } else {
            "Copy paths".into()
        },
        off: false,
    };
    items.extend([
        Item::Line,
        entry(Entry::Copy),
        entry(Entry::Cut),
        copy_path,
        Item::Line,
    ]);
    items.push(if count > 1 {
        Item::Entry {
            entry: Entry::RenameMany,
            label: format!("Rename {}…", item_count(count)),
            off: false,
        }
    } else {
        entry(Entry::Rename)
    });
    items.extend([entry(Entry::Trash), Item::Line]);
    items.extend(unpack_entry(count, unpack));
    items.push(entry(Entry::Compress));
    items.extend(pin_entry(pinning));
    if place == Place::Folder && count == 1 && folder {
        items.extend([Item::Line, entry(Entry::Duplicates)]);
    }
    items.extend([Item::Line, entry(Entry::Properties)]);
    items
}

/// The menu of the Trash's empty space; `empty` if nothing is listed.
fn trash_space_items(empty: bool) -> Vec<Item> {
    vec![Item::Entry {
        entry: Entry::EmptyTrash,
        label: Entry::EmptyTrash.label().into(),
        off: empty,
    }]
}

/// The menu of the folder's empty space; none in the Trash or over results.
fn space_items(place: Place, pasted: Pasted, pinning: Pinning) -> Option<Vec<Item>> {
    (place == Place::Folder).then(|| {
        let mut items = vec![
            entry(Entry::NewFolder),
            paste_entry(pasted),
            Item::Line,
            entry(Entry::Terminal),
            entry(Entry::CopyPath),
        ];
        items.extend(pin_entry(pinning));
        items.extend([Item::Line, entry(Entry::Duplicates)]);
        items.extend([Item::Line, entry(Entry::Properties)]);
        items
    })
}

/// The list of programs for the file `name`; `None` while they are looked for.
fn program_items(name: &str, found: Option<&Programs>) -> Vec<Item> {
    let mut items = vec![Item::Head(format!("Open {name} with")), Item::Line];
    match found {
        None => items.push(Item::Note("Looking...")),
        Some(found) if found.list.is_empty() => items.push(Item::Note(NO_PROGRAM)),
        Some(found) => {
            let programs = found.list.iter().enumerate();
            items.extend(programs.map(|(ix, program)| Item::Entry {
                entry: Entry::With {
                    ix,
                    default: ix == 0 && found.default,
                },
                label: program.name.clone(),
                off: false,
            }));
        }
    }
    items
}

/// Where the programs of a list start among `items`.
fn first_program(items: &[Item]) -> Option<usize> {
    items.iter().position(|item| {
        matches!(
            item,
            Item::Entry {
                entry: Entry::With { .. },
                ..
            }
        )
    })
}

/// The row of `items` the cursor starts on in the list of `found`.
fn start_row(items: &[Item], found: &Programs) -> Option<usize> {
    Some(first_program(items)? + found.start?)
}

fn rows_height(items: &[Item]) -> f32 {
    let rows = items.iter().map(|item| match item {
        Item::Head(_) => HEAD,
        Item::Line => 2.0 * GAP + 1.0,
        Item::Note(_) => NOTE,
        Item::Entry { .. } => ROW,
    });
    rows.sum::<f32>()
}

/// How high the programs that start at `first` are shown in a window `room`
/// high.
fn list_height(items: &[Item], first: usize, room: f32) -> f32 {
    let shown = (items.len() - first).min(PROGRAMS) as f32 * ROW;
    let left = room - rows_height(&items[..first]) - 2.0 * (PAD + EDGE);
    shown.min(left).max(ROW)
}

fn height(items: &[Item], room: f32) -> f32 {
    let rows = match first_program(items) {
        Some(first) => rows_height(&items[..first]) + list_height(items, first, room),
        None => rows_height(items),
    };
    2.0 * PAD + rows
}

/// The paths as text, one to a line; `None` if one is not UTF-8.
fn path_text(paths: &[PathBuf]) -> Option<String> {
    let lines: Option<Vec<&str>> = paths.iter().map(|path| path.to_str()).collect();
    Some(lines?.join("\n"))
}

/// Where the top left corner goes: at the pointer, inside the window.
fn placed(at: (f32, f32), height: f32, window: (f32, f32)) -> (f32, f32) {
    let within = |at: f32, size: f32, room: f32| at.min(room - size - EDGE).max(EDGE);
    (
        within(at.0, WIDTH, window.0),
        within(at.1, height, window.1),
    )
}

fn enabled(item: &Item) -> bool {
    matches!(item, Item::Entry { off: false, .. })
}

/// The row the keyboard goes to from `cursor`; `None` for other keys.
fn step(items: &[Item], cursor: Option<usize>, key: &str) -> Option<usize> {
    let open: Vec<usize> = (0..items.len()).filter(|&ix| enabled(&items[ix])).collect();
    let (first, last) = (*open.first()?, *open.last()?);
    Some(match (key, cursor) {
        ("home", _) | ("down", None) => first,
        ("end", _) | ("up", None) => last,
        ("down", Some(at)) => open.iter().copied().find(|&ix| ix > at).unwrap_or(first),
        ("up", Some(at)) => open.iter().copied().rfind(|&ix| ix < at).unwrap_or(last),
        _ => return None,
    })
}

/// What the window shows. The menu closes when it is not what it opened on.
#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    visit: u64,
    place: Place,
    /// A clash, a rename, the full view or the question on closing.
    taken: bool,
}

impl View {
    fn keeps(self, now: View) -> bool {
        !now.taken && self == now
    }
}

/// Which file a path holds. Not its size or time of change, which a file that
/// is being written changes while staying itself.
type Mark = Option<(u64, u64, Option<SystemTime>)>;

/// Whether every pick is an archive: a file whose name says so, never a folder.
fn archive_picks(picks: &[Held]) -> bool {
    !picks.is_empty()
        && picks
            .iter()
            .all(|item| !item.is_dir && archive::is_archive(&item.path))
}

/// Whether the folder `path` is in can be written to. Not for the UI thread.
fn parent_writable(path: &Path) -> bool {
    path.parent()
        .is_some_and(|folder| rustix::fs::access(folder, rustix::fs::Access::WRITE_OK).is_ok())
}

/// Not for the UI thread.
fn marks(paths: &[PathBuf]) -> Vec<Mark> {
    let mark = |path: &PathBuf| {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some((meta.dev(), meta.ino(), meta.created().ok()))
    };
    paths.iter().map(mark).collect()
}

/// Whether every path still holds the file it held.
fn still(seen: &[Mark], now: &[Mark]) -> bool {
    seen == now && seen.iter().all(Option::is_some)
}

fn gone(count: usize) -> &'static str {
    if count == 1 {
        "That item is gone: nothing was done"
    } else {
        "Some of those items are gone: nothing was done"
    }
}

/// A right click on row `ix`: unless it is selected, it alone becomes so.
fn take_row(tabs: &mut Tabs, ix: usize) {
    if !tabs.active().is_picked_at(ix) {
        tabs.select(ix);
    }
}

/// The same in the Trash.
pub(super) fn take_trashed(picked: &mut HashSet<usize>, cursor: &mut usize, ix: usize) {
    if !picked.contains(&ix) {
        *picked = HashSet::from([ix]);
        *cursor = ix;
    }
}

/// Selects the rows `names` again, if all are listed, and returns one of them.
fn take_again(tabs: &mut Tabs, names: &HashSet<OsString>) -> Option<usize> {
    let tab = tabs.active();
    let rows = tab.rows()?.as_ref().ok()?;
    let listed: Vec<usize> = (0..rows.shown.len())
        .filter(|&ix| names.contains(rows.shown[ix].file_name()))
        .collect();
    let first = *listed.first()?;
    if listed.len() != names.len() {
        return None;
    }
    if names.len() == 1 {
        tabs.select(first);
        return Some(first);
    }
    let kept = tab.count() == names.len() && names.iter().all(|name| tab.is_picked(name));
    if kept {
        return Some(tab.cursor().unwrap_or(first));
    }
    tabs.select_named(names)
}

/// Where each of `wanted` is in `all`; `None` if one is not.
pub(super) fn positions<T>(
    all: &[T],
    wanted: &[T],
    same: impl Fn(&T, &T) -> bool,
) -> Option<Vec<usize>> {
    wanted
        .iter()
        .map(|one| all.iter().position(|other| same(one, other)))
        .collect()
}

/// What the entries act on.
enum Target {
    /// The open folder, with nothing selected.
    Folder,
    /// The files selected when the menu opened, and which they were.
    Files {
        paths: Vec<PathBuf>,
        seen: Task<Vec<Mark>>,
    },
    Trashed(Vec<Trashed>),
    /// The pin of that folder.
    Pin(PathBuf),
}

/// The open menu.
pub(super) struct Menu {
    /// The pointer it was opened at.
    at: (f32, f32),
    items: Vec<Item>,
    cursor: Option<usize>,
    view: View,
    target: Target,
    /// The entries to go back to from the list of programs.
    back: Option<(Vec<Item>, Option<usize>)>,
    /// The programs of that list.
    programs: Vec<Program>,
    /// Looking for them; dropped with the list.
    _asking: Option<Task<()>>,
    scroll: ScrollHandle,
}

/// Where the keyboard opens the menu of row `ix`, which is brought into view.
fn row_point(handle: &UniformListScrollHandle, ix: usize, row: f32) -> (f32, f32) {
    handle.scroll_to_item(ix, ScrollStrategy::Nearest);
    let state = handle.0.borrow();
    let bounds = state.base_handle.bounds();
    let offset = f32::from(state.base_handle.offset().y);
    let (top, bottom) = (f32::from(bounds.top()), f32::from(bounds.bottom()));
    // A row out of sight comes to the edge it was beyond.
    let at = (top + ix as f32 * row + offset).min(bottom - row).max(top);
    (f32::from(bounds.left()) + AT.0, at + AT.1)
}

/// Where it opens for the folder.
fn folder_point() -> (f32, f32) {
    (PLACES + AT.0, frame::HEIGHT + 100.0 + AT.1)
}

impl Shell {
    fn menu_view_now(&self) -> View {
        let place = if self.in_trash() {
            Place::Trash
        } else if self.showing_results() {
            Place::Results
        } else {
            Place::Folder
        };
        View {
            visit: self.tabs.active().visit(),
            place,
            taken: self.choosing()
                || self.files.rename.is_some()
                || self.renaming()
                || self.wide.on()
                || self.asking_to_close(),
        }
    }

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// Before a frame: closes a menu the view has moved away from.
    pub(super) fn sync_menu(&mut self) {
        let now = self.menu_view_now();
        if self.menu.as_ref().is_some_and(|menu| !menu.view.keeps(now)) {
            self.menu = None;
        }
    }

    fn open_menu(
        &mut self,
        at: (f32, f32),
        items: Vec<Item>,
        target: Target,
        cx: &mut Context<Self>,
    ) {
        let view = self.menu_view_now();
        if view.taken {
            return;
        }
        // Another panel: the question on deleting is kept.
        self.drop_question(cx);
        let cursor = step(&items, None, "home");
        self.menu = Some(Menu {
            at,
            items,
            cursor,
            view,
            target,
            back: None,
            programs: Vec::new(),
            _asking: None,
            scroll: ScrollHandle::new(),
        });
        cx.notify();
    }

    /// The menu of the picked `files`; the folder is written to while the
    /// answer is on its way.
    fn open_files_menu(&mut self, at: (f32, f32), files: Vec<Held>, cx: &mut Context<Self>) {
        if files.is_empty() {
            return;
        }
        let count = files.len();
        let folder = count == 1 && files[0].is_dir;
        let archives = archive_picks(&files);
        let paths: Vec<PathBuf> = files.into_iter().map(|item| item.path).collect();
        let unpack = Unpack {
            archives,
            writable: true,
        };
        let pinning = if folder && !self.in_trash() {
            if self.pins.has(&paths[0]) {
                Pinning::Unpin
            } else {
                Pinning::Pin {
                    off: self.pins.paths().len() >= pins::MOST,
                }
            }
        } else {
            Pinning::None
        };
        let mut items = row_items(self.menu_view_now().place, count, folder, unpack, pinning);
        // One archive is made in one folder, of items that are all in it.
        if pack::folder_of(&paths).is_none() {
            for item in &mut items {
                if let Item::Entry {
                    entry: Entry::Compress,
                    off,
                    ..
                } = item
                {
                    *off = true;
                }
            }
        }
        let asked = paths.clone();
        let seen = cx.background_spawn(async move { marks(&asked) });
        let check = archives.then(|| {
            let checked = paths.clone();
            cx.background_spawn(async move {
                let writable = checked.iter().all(|path| parent_writable(path));
                (writable, all_refused(&checked))
            })
        });
        self.open_menu(
            at,
            items,
            Target::Files {
                paths: paths.clone(),
                seen,
            },
            cx,
        );
        if let Some(check) = check {
            cx.spawn(async move |this, cx| {
                let (writable, refused) = check.await;
                this.update(cx, |this, cx| {
                    this.menu_unpackable(&paths, writable, refused, cx)
                })
                .ok();
            })
            .detach();
        }
    }

    fn selected_menu(&mut self, at: (f32, f32), cx: &mut Context<Self>) {
        let files = self.selected_files();
        self.open_files_menu(at, files, cx);
    }

    /// A right click on row `ix` of the folder.
    pub(super) fn menu_on_row(&mut self, ix: usize, at: (f32, f32), cx: &mut Context<Self>) {
        if self.menu_view_now().taken {
            return;
        }
        // Used where it is: do not move it later.
        self.shown = Some(self.tabs.active().visit());
        take_row(&mut self.tabs, ix);
        self.selected_menu(at, cx);
        cx.notify();
    }

    /// A right click on the empty space of the list.
    pub(super) fn menu_on_space(&mut self, at: (f32, f32), cx: &mut Context<Self>) {
        let view = self.menu_view_now();
        if view.taken || view.place == Place::Results {
            return;
        }
        if view.place == Place::Trash {
            let items = trash_space_items(self.trash_empty());
            self.unpick_trashed();
            self.open_menu(at, items, Target::Folder, cx);
            return cx.notify();
        }
        self.tabs.select_none();
        let pasted = self.paste_known(cx);
        let open = self.tabs.active().path().to_path_buf();
        let pinning = if self.pins.has(&open) {
            Pinning::Unpin
        } else {
            Pinning::Pin {
                off: self.pins.paths().len() >= pins::MOST,
            }
        };
        if let Some(items) = space_items(view.place, pasted, pinning) {
            self.open_menu(at, items, Target::Folder, cx);
        }
        cx.notify();
    }

    /// A right click on the pin `path`.
    pub(super) fn menu_on_pin(&mut self, path: &Path, at: (f32, f32), cx: &mut Context<Self>) {
        let Some(ix) = self.pins.index_of(path) else {
            return;
        };
        let items = pin_items(ix, self.pins.paths().len());
        self.open_menu(at, items, Target::Pin(path.to_path_buf()), cx);
        cx.notify();
    }

    /// A right click on the result at `path`.
    pub(super) fn menu_on_result(&mut self, path: &Path, at: (f32, f32), cx: &mut Context<Self>) {
        let hits = self.search.hits();
        let Some(ix) = hits.iter().position(|hit| hit.path == path) else {
            return;
        };
        let is_dir = hits[ix].row.is_dir;
        self.search.cursor = ix;
        self.moved = true;
        let held = Held {
            path: path.to_path_buf(),
            is_dir,
        };
        self.open_files_menu(at, vec![held], cx);
        cx.notify();
    }

    /// The menu of what is selected in the Trash.
    pub(super) fn menu_on_trash(&mut self, at: (f32, f32), cx: &mut Context<Self>) {
        let items = self.trash_picked();
        if items.is_empty() {
            return;
        }
        let entries = row_items(
            Place::Trash,
            items.len(),
            false,
            Unpack {
                archives: false,
                writable: true,
            },
            Pinning::None,
        );
        self.open_menu(at, entries, Target::Trashed(items), cx);
    }

    /// The Menu key and Shift+F10: at the selected row, else for the folder.
    pub(super) fn menu_from_keys(&mut self, cx: &mut Context<Self>) {
        let view = self.menu_view_now();
        if view.taken {
            return;
        }
        match view.place {
            Place::Trash => {
                if let Some((ix, handle)) = self.trash_at() {
                    let at = row_point(&handle, ix, TRASH_ROW);
                    self.menu_on_trash(at, cx);
                } else {
                    self.menu_on_space(folder_point(), cx);
                }
            }
            Place::Results => {
                let Some(path) = self.search.selected().map(|hit| hit.path.clone()) else {
                    return;
                };
                let at = row_point(
                    &self.search_scroll,
                    self.search.cursor,
                    self.result_height(),
                );
                self.menu_on_result(&path, at, cx);
            }
            Place::Folder => {
                let tab = self.tabs.active();
                if tab.count() == 0 {
                    return self.menu_on_space(folder_point(), cx);
                }
                let picked = tab.cursor().filter(|&ix| tab.is_picked_at(ix)).or_else(|| {
                    let rows = tab.rows()?.as_ref().ok()?;
                    (0..rows.shown.len()).find(|&ix| tab.is_picked_at(ix))
                });
                if let Some(ix) = picked {
                    self.shown = self.handle_of;
                    let pitch = self.tabs.pitch();
                    let mut at = row_point(&self.scroll, ix / pitch.columns, pitch.height);
                    // In the grid, at the tile's column.
                    let tile = self.grid.layout.tile + crate::grid::GAP_X;
                    at.0 += (ix % pitch.columns) as f32 * tile;
                    if self.mapped() {
                        at = self.map_point(ix);
                    }
                    self.selected_menu(at, cx);
                }
            }
        }
    }

    /// What the clipboard turned out to hold, for the Paste entry.
    pub(super) fn menu_pasted(&mut self, pasted: Pasted, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        for item in &mut menu.items {
            if matches!(
                item,
                Item::Entry {
                    entry: Entry::Paste,
                    ..
                }
            ) {
                *item = paste_entry(pasted);
            }
        }
        if !menu.cursor.is_some_and(|ix| enabled(&menu.items[ix])) {
            menu.cursor = step(&menu.items, None, "home");
        }
        cx.notify();
    }

    /// Whether the folder of `paths` can be written to, and why none of them
    /// can be opened if so, for the Extract entry of their menu.
    pub(super) fn menu_unpackable(
        &mut self,
        paths: &[PathBuf],
        writable: bool,
        refused: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        match &menu.target {
            Target::Files { paths: shown, .. } if shown.as_slice() == paths => {}
            _ => return,
        }
        if !shut_extract(&mut menu.items, &mut menu.cursor, writable, refused) {
            return;
        }
        if !menu.cursor.is_some_and(|ix| enabled(&menu.items[ix])) {
            menu.cursor = step(&menu.items, None, "home");
        }
        cx.notify();
    }

    /// A key while the menu is open. None reaches the list.
    pub(super) fn menu_key(
        &mut self,
        key: &str,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        match key {
            // From the list of programs back to the menu, then out.
            "escape" => match menu.back.take() {
                Some((items, cursor)) => {
                    menu.items = items;
                    menu.cursor = cursor;
                    menu.programs.clear();
                    menu._asking = None;
                    cx.notify();
                }
                None => self.close_menu(cx),
            },
            "enter" => {
                if let Some(ix) = menu.cursor.filter(|_| !repeated) {
                    self.activate(ix, window, cx);
                }
            }
            _ => {
                if let Some(ix) = step(&menu.items, menu.cursor, key) {
                    menu.cursor = Some(ix);
                    if let Some(first) = first_program(&menu.items) {
                        menu.scroll.scroll_to_item(ix.saturating_sub(first));
                    }
                    cx.notify();
                }
            }
        }
    }

    /// Turns the menu of a file into the list of programs for it.
    fn open_programs(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        let Target::Files { paths, .. } = &menu.target else {
            return;
        };
        let Some(path) = paths.first().cloned() else {
            return;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .replace(char::is_control, " ");
        let items = program_items(&name, None);
        menu.back = Some((
            std::mem::replace(&mut menu.items, items),
            menu.cursor.take(),
        ));
        menu._asking = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { open::programs(&System::here(), &path) })
                .await;
            this.update(cx, |this, cx| this.menu_programs(&name, found, cx))
                .ok();
        }));
        cx.notify();
    }

    fn menu_programs(
        &mut self,
        name: &str,
        found: Result<Programs, String>,
        cx: &mut Context<Self>,
    ) {
        match found {
            Ok(found) => {
                if let Some(menu) = &mut self.menu {
                    menu.items = program_items(name, Some(&found));
                    menu.cursor = start_row(&menu.items, &found);
                    if let Some(ix) = found.start {
                        menu.scroll.scroll_to_item(ix);
                    }
                    menu.programs = found.list;
                }
            }
            Err(reason) => {
                self.menu = None;
                self.say(&reason, cx);
            }
        }
        cx.notify();
    }

    /// Starts something off the UI thread, and says why if it does not start.
    fn start_outside(
        &mut self,
        run: impl FnOnce() -> Result<(), String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let run = cx.background_spawn(async move { run() });
        cx.spawn(async move |this, cx| {
            if let Err(reason) = run.await {
                this.update(cx, |this, cx| this.say(&reason, cx)).ok();
            }
        })
        .detach();
    }

    fn open_terminal(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.start_outside(move || open::terminal(&System::here(), &folder), cx);
    }

    /// Puts the paths on the clipboard as text. Files that were picked up are
    /// given up, as when another program takes the clipboard.
    fn copy_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let Some(text) = path_text(paths) else {
            return self.say(NOT_TEXT, cx);
        };
        self.files.shelf.lose();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        cx.notify();
    }

    fn show_properties(&mut self, cx: &mut Context<Self>) {
        // The entry never closes a panel that is open.
        if !self.properties_open() {
            self.switch_properties(cx);
        }
    }

    /// Runs the entry of row `ix`.
    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let item = self.menu.as_ref().and_then(|menu| menu.items.get(ix));
        let Some(&Item::Entry {
            entry, off: false, ..
        }) = item
        else {
            return;
        };
        // The menu stays, as the list.
        if entry == Entry::OpenWith {
            return self.open_programs(cx);
        }
        let Some(menu) = self.menu.take() else {
            return;
        };
        let program = match entry {
            Entry::With { ix, .. } => menu.programs.get(ix).cloned(),
            _ => None,
        };
        cx.notify();
        let view = menu.view;
        if !view.keeps(self.menu_view_now()) {
            return;
        }
        match menu.target {
            Target::Folder => {
                if entry == Entry::EmptyTrash {
                    self.ask_empty_trash(cx);
                } else if entry == Entry::Properties {
                    self.tabs.select_none();
                    self.show_properties(cx);
                } else if entry == Entry::Duplicates {
                    let folder = self.tabs.active().path().to_path_buf();
                    self.open_duplicates(folder, window, cx);
                } else if entry == Entry::Terminal {
                    self.open_terminal(self.tabs.active().path().to_path_buf(), cx);
                } else if entry == Entry::CopyPath {
                    let folder = self.tabs.active().path().to_path_buf();
                    self.copy_paths(&[folder], cx);
                } else if entry == Entry::Pin {
                    let folder = self.tabs.active().path().to_path_buf();
                    self.set_pin(folder, true, cx);
                } else if entry == Entry::Unpin {
                    let folder = self.tabs.active().path().to_path_buf();
                    self.set_pin(folder, false, cx);
                } else if let Some(command) = entry.command() {
                    self.run(command, window, cx);
                }
            }
            Target::Trashed(items) => {
                if !self.pick_trashed(&items) {
                    self.say(gone(items.len()), cx);
                } else if entry == Entry::PutBack {
                    self.put_back_picked(window, cx);
                } else if entry == Entry::DeleteForGood {
                    self.ask_delete_picked(cx);
                } else {
                    self.show_properties(cx);
                }
            }
            Target::Pin(path) => match entry {
                Entry::Unpin => self.set_pin(path, false, cx),
                Entry::MoveUp => self.move_pin(&path, true, cx),
                Entry::MoveDown => self.move_pin(&path, false, cx),
                _ => {}
            },
            Target::Files { paths, seen } => {
                cx.spawn_in(window, async move |this, cx| {
                    let seen = seen.await;
                    let asked = paths.clone();
                    let now = cx.background_spawn(async move { marks(&asked) }).await;
                    this.update_in(cx, |this, window, cx| {
                        // The view has moved on.
                        if !view.keeps(this.menu_view_now()) {
                            return;
                        }
                        if !still(&seen, &now) {
                            return this.say(gone(paths.len()), cx);
                        }
                        // These need no row, only the path.
                        match (entry, paths.first().cloned()) {
                            (Entry::With { .. }, Some(path)) => {
                                if let Some(program) = program {
                                    this.start_outside(
                                        move || {
                                            let system = System::here();
                                            open::launch(&system, &program.desktop, &path)
                                        },
                                        cx,
                                    );
                                }
                            }
                            (Entry::Terminal, Some(path)) => this.open_terminal(path, cx),
                            (Entry::CopyPath, _) => this.copy_paths(&paths, cx),
                            (Entry::Extract, _) => this.extract_picks(paths, window, cx),
                            (Entry::Compress, _) => this.open_pack(window, cx),
                            (Entry::Duplicates, Some(path)) => {
                                this.open_duplicates(path, window, cx)
                            }
                            (Entry::Pin, Some(path)) => this.set_pin(path, true, cx),
                            (Entry::Unpin, Some(path)) => this.set_pin(path, false, cx),
                            _ if view.place == Place::Results => {
                                this.run_on_result(entry, &paths, window, cx)
                            }
                            _ => this.run_on_files(entry, &paths, window, cx),
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    fn run_on_files(
        &mut self,
        entry: Entry,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder = self.tabs.active().path();
        let names: HashSet<OsString> = paths
            .iter()
            .filter(|path| path.parent() == Some(folder))
            .filter_map(|path| Some(path.file_name()?.to_os_string()))
            .collect();
        if names.len() != paths.len() || take_again(&mut self.tabs, &names).is_none() {
            return self.say(gone(paths.len()), cx);
        }
        cx.notify();
        if entry == Entry::Properties {
            self.show_properties(cx);
        } else if let Some(command) = entry.command() {
            self.run(command, window, cx);
        }
    }

    /// The same steps for a result, which is not a row of the open folder.
    fn run_on_result(
        &mut self,
        entry: Entry,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let found = paths.first().and_then(|path| {
            let hits = self.search.hits();
            let ix = hits.iter().position(|hit| hit.path == *path)?;
            let is_dir = hits[ix].row.is_dir;
            Some((ix, path.clone(), is_dir))
        });
        let Some((ix, path, is_dir)) = found else {
            return self.say(gone(1), cx);
        };
        self.search.cursor = ix;
        self.moved = true;
        let held = || {
            vec![Held {
                path: path.clone(),
                is_dir,
            }]
        };
        match entry {
            Entry::Open => self.act(How::Open, window, cx),
            Entry::Copy => self.hold(held(), Mode::Copy, cx),
            Entry::Cut => self.hold(held(), Mode::Move, cx),
            Entry::Trash => self.trash_paths(vec![path], window, cx),
            Entry::Properties => self.show_properties(cx),
            // The field is in the folder's list.
            Entry::Rename => {
                if let Some((folder, name)) = path.parent().zip(path.file_name()) {
                    self.reveal(folder.to_path_buf(), Some(name.into()), window, cx);
                    self.rename_once_listed(path.clone());
                }
            }
            // The panel asks for items of one folder, and says so when not.
            Entry::RenameMany => self.open_rename_many(window, cx),
            // Not of a result, or done before this.
            Entry::PutBack
            | Entry::DeleteForGood
            | Entry::EmptyTrash
            | Entry::NewFolder
            | Entry::Paste
            | Entry::OpenWith
            | Entry::With { .. }
            | Entry::CopyPath
            | Entry::Terminal
            | Entry::Extract
            | Entry::Compress
            | Entry::Duplicates
            | Entry::Pin
            | Entry::Unpin
            | Entry::MoveUp
            | Entry::MoveDown => {}
        }
        cx.notify();
    }

    /// The menu, over everything.
    pub(super) fn menu_view(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let menu = self.menu.as_ref()?;
        let size = window.viewport_size();
        let size = (f32::from(size.width), f32::from(size.height));
        let tall = height(&menu.items, size.1);
        let (left, top) = placed(menu.at, tall, size);
        let listed = first_program(&menu.items);
        // Light on dark, and dark on light.
        let (paper, ink) = (theme::now().text, theme::now().background);
        let entity = cx.entity();
        // An entry at an end takes the padding there, so its highlight
        // reaches the edge of the menu.
        let entry_at = |item: Option<&Item>| matches!(item, Some(Item::Entry { .. }));
        let above = entry_at(menu.items.first());
        let below = entry_at(menu.items.last());
        let rows = menu.items.iter().enumerate().map(|(ix, item)| match item {
            Item::Head(text) => div()
                .h(px(HEAD))
                .px(px(SIDE))
                .flex()
                .items_center()
                .font_weight(FontWeight::BOLD)
                .child(div().truncate().child(text.clone()))
                .into_any_element(),
            Item::Line => div()
                .h(px(1.))
                .my(px(GAP))
                .bg(rgba((ink << 8) | 0x38))
                .into_any_element(),
            Item::Note(text) => div()
                .h(px(NOTE))
                .px(px(SIDE))
                .flex()
                .items_center()
                .child(*text)
                .into_any_element(),
            Item::Entry { entry, label, off } => {
                let off = *off;
                let top = if ix == 0 { PAD } else { 0.0 };
                let bottom = if ix + 1 == menu.items.len() { PAD } else { 0.0 };
                div()
                    .id(("menu-entry", ix))
                    .h(px(ROW + top + bottom))
                    .pt(px(top))
                    .pb(px(bottom))
                    .flex_shrink_0()
                    .px(px(SIDE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .when(off, |d| d.opacity(0.5))
                    .when(menu.cursor == Some(ix), |d| {
                        d.bg(rgb(theme::now().accent))
                            .text_color(rgb(theme::now().on_accent))
                    })
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if let Some(menu) = this.menu.as_mut().filter(|_| *hovered && !off) {
                            menu.cursor = Some(ix);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate(ix, window, cx);
                    }))
                    .child(div().min_w_0().truncate().child(label.clone()))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(13.))
                            .child(entry.shortcut()),
                    )
                    .into_any_element()
            }
        });
        // Collected here: the rows borrow `cx`.
        let mut rows: Vec<gpui::AnyElement> = rows.collect();
        // The programs are a list of their own, which scrolls.
        let programs = listed.map(|first| {
            div()
                .id("menu-programs")
                // Its last row is the menu's, and has the padding below.
                .max_h(px(list_height(&menu.items, first, size.1) + PAD))
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(&menu.scroll)
                .children(rows.split_off(first))
        });
        // A scroll anywhere closes it, and scrolls all the same; one over a
        // list of programs scrolls that.
        let own = listed.map(|_| (left..left + WIDTH, top..top + tall));
        let scrolled = canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                    let (x, y) = (event.position.x, event.position.y);
                    let inside = own.as_ref().is_some_and(|(across, down)| {
                        across.contains(&f32::from(x)) && down.contains(&f32::from(y))
                    });
                    if phase == DispatchPhase::Capture && !inside {
                        entity.update(cx, |this, cx| this.close_menu(cx));
                    }
                });
            },
        )
        .absolute()
        .size_0();
        Some(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(WIDTH))
                .when(!above, |d| d.pt(px(PAD)))
                .when(!below, |d| d.pb(px(PAD)))
                .flex()
                .flex_col()
                .bg(rgb(paper))
                .text_color(rgb(ink))
                // Nothing below is clicked or hovered through it.
                .occlude()
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                // A click that only closes it does nothing else; a right
                // click goes on, to open it there.
                .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.close_menu(cx);
                    if event.button != MouseButton::Right {
                        cx.stop_propagation();
                    }
                }))
                .children(rows)
                .children(programs)
                .child(scrolled),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::command;
    use super::*;
    use crate::listing::Row;

    fn entries(items: &[Item]) -> Vec<Entry> {
        let entries = items.iter().filter_map(|item| match item {
            Item::Entry { entry, .. } => Some(*entry),
            _ => None,
        });
        entries.collect()
    }

    fn lines(items: &[Item]) -> usize {
        items.iter().filter(|item| **item == Item::Line).count()
    }

    fn listed(names: &[&str]) -> Tabs {
        let mut tabs = Tabs::new("/menu".into());
        let rows = names.iter().enumerate();
        let rows = rows.map(|(id, name)| Row::new(id as u32, name.into(), false));
        let visit = tabs.active().visit();
        assert!(tabs.finish_read(visit, Ok(rows.collect())));
        tabs
    }

    fn picked(tabs: &Tabs) -> Vec<&str> {
        tabs.active()
            .picked()
            .map(|row| row.name.as_str())
            .collect()
    }

    fn names(all: &[&str]) -> HashSet<OsString> {
        all.iter().map(OsString::from).collect()
    }

    const NOT_ARCHIVES: Unpack = Unpack {
        archives: false,
        writable: true,
    };

    fn extract_of(items: &[Item]) -> Option<(String, bool)> {
        items.iter().find_map(|item| match item {
            Item::Entry {
                entry: Entry::Extract,
                label,
                off,
            } => Some((label.clone(), *off)),
            _ => None,
        })
    }

    /// The "Rename N items…" entry, its label and whether it is off.
    fn rename_of(items: &[Item]) -> Option<(String, bool)> {
        items.iter().find_map(|item| match item {
            Item::Entry {
                entry: Entry::RenameMany,
                label,
                off,
            } => Some((label.clone(), *off)),
            _ => None,
        })
    }

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("spine-menu-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    #[test]
    fn menu_of_one_row_and_of_several() {
        use Entry::*;
        for place in [Place::Folder, Place::Results] {
            let one = row_items(place, 1, false, NOT_ARCHIVES, Pinning::None);
            let file = [
                Open, OpenWith, Copy, Cut, CopyPath, Rename, Trash, Compress, Properties,
            ];
            assert_eq!(entries(&one), file);
            assert_eq!(lines(&one), 4);
        }
        let folder = row_items(Place::Folder, 1, true, NOT_ARCHIVES, Pinning::None);
        assert_eq!(entries(&folder)[..2], [Open, Terminal]);
        assert!(!entries(&folder).contains(&OpenWith));
        let several = row_items(Place::Folder, 3, false, NOT_ARCHIVES, Pinning::None);
        assert_eq!(several[0], Item::Head("3 selected".into()));
        assert_eq!(
            entries(&several),
            [Copy, Cut, CopyPath, RenameMany, Trash, Compress, Properties]
        );
        assert_eq!(lines(&several), 4);
        let label = |count| {
            rename_of(&row_items(
                Place::Folder,
                count,
                false,
                NOT_ARCHIVES,
                Pinning::None,
            ))
        };
        assert_eq!(label(13), Some(("Rename 13 items…".into(), false)));
        assert_eq!(label(1200), Some(("Rename 1,200 items…".into(), false)));
    }

    #[test]
    fn password_menu_says_why_a_locked_7z_stays_shut() {
        let unpack = Unpack {
            archives: true,
            writable: true,
        };
        let mut items = row_items(Place::Folder, 1, false, unpack, Pinning::None);
        let words = Lock::SevenZip.refusal().unwrap();
        assert!(shut_extract(&mut items, &mut None, true, Some(words)));
        assert_eq!(extract_of(&items), Some(("Extract here".into(), true)));
        assert!(items.contains(&Item::Note(words)));
    }

    #[test]
    fn unpack_menu_only_when_every_pick_is_an_archive() {
        use Entry::*;
        let pick = |name: &str, is_dir: bool| Held {
            path: PathBuf::from("/a").join(name),
            is_dir,
        };
        assert!(archive_picks(&[pick("fonts.zip", false)]));
        assert!(archive_picks(&[
            pick("a.tar.gz", false),
            pick("b.iso", false)
        ]));
        assert!(!archive_picks(&[pick("notes.txt", false)]));
        assert!(!archive_picks(&[
            pick("a.zip", false),
            pick("notes.txt", false)
        ]));
        assert!(!archive_picks(&[pick("a.zip", true)]));
        assert!(!archive_picks(&[]));
        let unpack = Unpack {
            archives: true,
            writable: true,
        };
        for place in [Place::Folder, Place::Results] {
            let items = row_items(place, 2, false, unpack, Pinning::None);
            assert_eq!(
                entries(&items),
                [
                    Copy, Cut, CopyPath, RenameMany, Trash, Extract, Compress, Properties
                ]
            );
            assert_eq!(lines(&items), 4);
            // One row of an archive offers it too.
            let one = row_items(place, 1, false, unpack, Pinning::None);
            assert_eq!(
                entries(&one),
                [
                    Open, OpenWith, Copy, Cut, CopyPath, Rename, Trash, Extract, Compress,
                    Properties
                ]
            );
            assert_eq!(lines(&one), 4);
        }
        // A folder named like one is still a folder, and a mixed pick has none.
        let folder = row_items(Place::Folder, 1, true, NOT_ARCHIVES, Pinning::None);
        assert_eq!(extract_of(&folder), None);
        let mixed = row_items(Place::Folder, 2, false, NOT_ARCHIVES, Pinning::None);
        assert_eq!(extract_of(&mixed), None);
    }

    #[test]
    fn unpack_menu_says_how_many_archives() {
        let label = |count| {
            let unpack = Unpack {
                archives: true,
                writable: true,
            };
            extract_of(&row_items(
                Place::Folder,
                count,
                false,
                unpack,
                Pinning::None,
            ))
        };
        assert_eq!(label(1), Some(("Extract here".into(), false)));
        assert_eq!(label(3), Some(("Extract 3 archives here".into(), false)));
        assert_eq!(
            label(1200),
            Some(("Extract 1,200 archives here".into(), false))
        );
    }

    #[test]
    fn unpack_menu_not_in_the_trash() {
        let unpack = Unpack {
            archives: true,
            writable: true,
        };
        let items = row_items(Place::Trash, 2, false, unpack, Pinning::None);
        assert_eq!(extract_of(&items), None);
        assert_eq!(
            entries(&items),
            [Entry::PutBack, Entry::DeleteForGood, Entry::Properties]
        );
    }

    #[test]
    fn unpack_menu_off_in_a_read_only_folder() {
        let unpack = |writable| Unpack {
            archives: true,
            writable,
        };
        let open = row_items(Place::Folder, 1, false, unpack(true), Pinning::None);
        assert_eq!(extract_of(&open), Some(("Extract here".into(), false)));
        let shut = row_items(Place::Folder, 2, false, unpack(false), Pinning::None);
        assert_eq!(
            extract_of(&shut),
            Some(("Extract 2 archives here".into(), true))
        );
        // A folder without write permission reads as read-only.
        let dir = dir("read-only");
        let file = dir.0.join("a.zip");
        std::fs::write(&file, b"").unwrap();
        assert!(parent_writable(&file));
        use std::os::unix::fs::PermissionsExt;
        let mode = |bits| std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(bits));
        mode(0o500).unwrap();
        assert!(!parent_writable(&file));
        mode(0o700).unwrap();
    }

    #[test]
    fn menu_of_the_empty_space_is_only_the_folders() {
        use Entry::*;
        let items = space_items(Place::Folder, Pasted::Files(3), Pinning::None).unwrap();
        let all = [NewFolder, Paste, Terminal, CopyPath, Duplicates, Properties];
        assert_eq!(entries(&items), all);
        assert_eq!(lines(&items), 3);
        assert_eq!(
            space_items(Place::Trash, Pasted::Files(3), Pinning::None),
            None
        );
        assert_eq!(
            space_items(Place::Results, Pasted::Files(3), Pinning::None),
            None
        );
    }

    #[test]
    fn menu_in_the_trash_puts_back() {
        let items = row_items(Place::Trash, 2, false, NOT_ARCHIVES, Pinning::None);
        let all = [Entry::PutBack, Entry::DeleteForGood, Entry::Properties];
        assert_eq!(entries(&items), all);
    }

    #[test]
    fn empty_trash_is_in_the_menu_of_the_empty_space() {
        let items = trash_space_items(false);
        assert_eq!(entries(&items), [Entry::EmptyTrash]);
        assert!(enabled(&items[0]));
        assert!(!enabled(&trash_space_items(true)[0]));
    }

    #[test]
    fn menu_paste_is_counted_or_greyed() {
        let of = |pasted| match paste_entry(pasted) {
            Item::Entry { label, off, .. } => (label, off),
            _ => unreachable!(),
        };
        assert_eq!(of(Pasted::Files(3)), ("Paste 3 items".into(), false));
        assert_eq!(of(Pasted::Unknown), ("Paste".into(), false));
        assert_eq!(of(Pasted::shelf(None)), ("Paste".into(), true));
    }

    #[test]
    fn menu_entries_run_the_command_of_their_key() {
        let keys = [
            (Entry::Open, "enter", false, false, false),
            (Entry::Copy, "c", true, false, false),
            (Entry::Cut, "x", true, false, false),
            (Entry::Rename, "f2", false, false, false),
            (Entry::RenameMany, "f2", false, false, false),
            (Entry::Trash, "delete", false, false, false),
            (Entry::Properties, "enter", false, true, false),
            (Entry::NewFolder, "n", true, false, true),
            (Entry::Paste, "v", true, false, false),
        ];
        for (entry, key, control, alt, shift) in keys {
            assert_eq!(entry.command(), command(key, control, alt, shift));
        }
        assert_eq!(Entry::PutBack.command(), None);
    }

    #[test]
    fn menu_opens_by_the_menu_key_and_shift_f10() {
        assert_eq!(command("menu", false, false, false), Some(Command::Menu));
        assert_eq!(command("f10", false, false, true), Some(Command::Menu));
        assert_eq!(command("f10", false, false, false), None);
    }

    #[test]
    fn menu_keys_step_over_what_cannot_be_chosen() {
        let items = space_items(Place::Folder, Pasted::Nothing, Pinning::None).unwrap();
        // New folder, the greyed Paste, a line, terminal, path, a line,
        // duplicates, a line, Properties.
        assert_eq!(step(&items, None, "home"), Some(0));
        assert_eq!(step(&items, Some(0), "down"), Some(3));
        assert_eq!(step(&items, Some(8), "down"), Some(0));
        assert_eq!(step(&items, Some(0), "up"), Some(8));
        assert_eq!(step(&items, Some(0), "end"), Some(8));
        assert_eq!(step(&items, Some(0), "a"), None);
    }

    #[test]
    fn menu_stays_inside_the_window_at_every_edge() {
        let window = (800.0, 600.0);
        assert_eq!(placed((100.0, 100.0), 200.0, window), (100.0, 100.0));
        assert_eq!(placed((0.0, 100.0), 200.0, window), (EDGE, 100.0));
        assert_eq!(placed((100.0, 0.0), 200.0, window), (100.0, EDGE));
        assert_eq!(placed((799.0, 100.0), 200.0, window), (542.0, 100.0));
        assert_eq!(placed((100.0, 599.0), 200.0, window), (100.0, 392.0));
        // Lower than the menu: its top stays in sight.
        assert_eq!(placed((100.0, 100.0), 200.0, (800.0, 150.0)).1, EDGE);
    }

    #[test]
    fn menu_height_adds_up_its_rows() {
        let items = row_items(Place::Trash, 1, false, NOT_ARCHIVES, Pinning::None);
        let want = 2.0 * PAD + 3.0 * ROW + 2.0 * GAP + 1.0;
        assert_eq!(height(&items, 600.0), want);
    }

    fn found(count: usize, default: bool) -> Programs {
        let program = |ix: usize| Program {
            name: format!("p{ix}"),
            desktop: format!("/p{ix}.desktop").into(),
        };
        Programs {
            list: (0..count).map(program).collect(),
            default,
            start: (count > 0).then_some(0),
        }
    }

    #[test]
    fn open_with_script_cursor_is_where_the_list_says() {
        let mut found = found(3, true);
        let items = program_items("a.py", Some(&found));
        found.start = Some(2);
        assert_eq!(start_row(&items, &found), Some(4));
        // With none, Enter has no row until an arrow key picks one.
        found.start = None;
        assert_eq!(start_row(&items, &found), None);
        assert_eq!(step(&items, None, "down"), Some(2));
    }

    #[test]
    fn open_with_list_has_a_heading_and_marks_the_default() {
        let items = program_items("a.png", Some(&found(2, true)));
        assert_eq!(
            items[..2],
            [Item::Head("Open a.png with".into()), Item::Line]
        );
        let marks: Vec<_> = entries(&items).iter().map(|e| e.shortcut()).collect();
        assert_eq!(marks, ["Default", ""]);
        let items = program_items("a.png", Some(&found(2, false)));
        assert!(entries(&items).iter().all(|e| e.shortcut().is_empty()));
        let none = program_items("a.png", Some(&found(0, false)));
        assert_eq!(none[2], Item::Note(NO_PROGRAM));
        assert_eq!(step(&none, None, "home"), None);
    }

    #[test]
    fn open_with_list_scrolls_after_twelve() {
        let height_of = |count, room| height(&program_items("a", Some(&found(count, true))), room);
        assert_eq!(height_of(13, 900.0), height_of(12, 900.0));
        assert_eq!(height_of(40, 900.0), height_of(12, 900.0));
        assert_eq!(height_of(12, 900.0) - height_of(11, 900.0), ROW);
        // A low window keeps all of it inside.
        assert!(height_of(40, 200.0) <= 200.0 - 2.0 * EDGE);
    }

    #[test]
    fn open_with_copy_path_for_one_several_and_no_text() {
        use std::os::unix::ffi::OsStringExt;
        let one = PathBuf::from("/a/b c");
        let two = PathBuf::from("/a/-d");
        assert_eq!(path_text(std::slice::from_ref(&one)).unwrap(), "/a/b c");
        assert_eq!(path_text(&[one.clone(), two]).unwrap(), "/a/b c\n/a/-d");
        let odd = PathBuf::from(OsString::from_vec(b"/a/\xff".to_vec()));
        assert_eq!(path_text(&[one, odd]), None);
        let label = |count| {
            let items = row_items(Place::Folder, count, false, NOT_ARCHIVES, Pinning::None);
            items.into_iter().find_map(|item| match item {
                Item::Entry {
                    entry: Entry::CopyPath,
                    label,
                    ..
                } => Some(label),
                _ => None,
            })
        };
        assert_eq!(label(1).as_deref(), Some("Copy path"));
        assert_eq!(label(2).as_deref(), Some("Copy paths"));
    }

    #[test]
    fn menu_click_on_an_unselected_row_selects_it_alone() {
        let mut tabs = listed(&["a", "b", "c"]);
        tabs.select(0);
        tabs.toggle(1);
        take_row(&mut tabs, 1);
        assert_eq!(picked(&tabs), ["a", "b"]);
        take_row(&mut tabs, 2);
        assert_eq!(picked(&tabs), ["c"]);
    }

    #[test]
    fn menu_click_in_the_trash_selects_the_same_way() {
        let (mut picked, mut cursor) = (HashSet::from([0, 1]), 0);
        take_trashed(&mut picked, &mut cursor, 1);
        assert_eq!((picked.len(), cursor), (2, 0));
        take_trashed(&mut picked, &mut cursor, 3);
        assert_eq!((picked, cursor), (HashSet::from([3]), 3));
    }

    #[test]
    fn menu_entry_acts_on_what_was_selected_when_it_opened() {
        let mut tabs = listed(&["a", "b", "c"]);
        tabs.select(2);
        assert_eq!(take_again(&mut tabs, &names(&["a", "b"])), Some(0));
        assert_eq!(picked(&tabs), ["a", "b"]);
        assert_eq!(take_again(&mut tabs, &names(&["c"])), Some(2));
        assert_eq!(picked(&tabs), ["c"]);
        assert_eq!(take_again(&mut tabs, &names(&["a", "gone"])), None);
        assert_eq!(picked(&tabs), ["c"]);
    }

    #[test]
    fn menu_trash_items_that_left_are_not_replaced_by_others() {
        let same = |a: &char, b: &char| a == b;
        assert_eq!(
            positions(&['x', 'a', 'b'], &['b', 'a'], same),
            Some(vec![2, 1])
        );
        assert_eq!(positions(&['x', 'a'], &['b'], same), None);
    }

    #[test]
    fn menu_refuses_a_file_replaced_while_open() {
        let dir = dir("replaced");
        let (file, other) = (dir.0.join("a"), dir.0.join("b"));
        std::fs::write(&file, "old").unwrap();
        let paths = [file.clone()];
        let seen = marks(&paths);
        // Written on, it is the same file.
        std::fs::write(&file, "old and more").unwrap();
        assert!(still(&seen, &marks(&paths)));
        std::fs::write(&other, "new").unwrap();
        std::fs::rename(&other, &file).unwrap();
        assert!(!still(&seen, &marks(&paths)));
        std::fs::remove_file(&file).unwrap();
        assert!(!still(&seen, &marks(&paths)));
        assert!(!still(&marks(&paths), &marks(&paths)));
    }

    #[test]
    fn menu_closes_when_the_view_changes() {
        let view = View {
            visit: 1,
            place: Place::Folder,
            taken: false,
        };
        assert!(view.keeps(view));
        // Another tab or folder, the Trash or results, a clash or a rename.
        assert!(!view.keeps(View { visit: 2, ..view }));
        let place = Place::Trash;
        assert!(!view.keeps(View { place, ..view }));
        assert!(!view.keeps(View {
            taken: true,
            ..view
        }));
    }

    fn pin_of(items: &[Item]) -> Option<(String, bool)> {
        items.iter().find_map(|item| match item {
            Item::Entry {
                entry: Entry::Pin | Entry::Unpin,
                label,
                off,
            } => Some((label.clone(), *off)),
            _ => None,
        })
    }

    #[test]
    fn pins_menu_pins_one_folder_and_unpins_it_again() {
        use Entry::*;
        let pin = Pinning::Pin { off: false };
        for place in [Place::Folder, Place::Results] {
            let items = row_items(place, 1, true, NOT_ARCHIVES, pin);
            assert_eq!(pin_of(&items), Some(("Pin to places".into(), false)));
            // Duplicates are not looked for from a result.
            let mut all = vec![
                Open, Terminal, Copy, Cut, CopyPath, Rename, Trash, Compress, Pin,
            ];
            if place == Place::Folder {
                all.push(Duplicates);
            }
            all.push(Properties);
            assert_eq!(entries(&items), all);
            assert_eq!(lines(&items), if place == Place::Folder { 5 } else { 4 });
            let unpin = row_items(place, 1, true, NOT_ARCHIVES, Pinning::Unpin);
            assert_eq!(pin_of(&unpin), Some(("Unpin from places".into(), false)));
        }
        // Not for a file, several picks or the Trash.
        let file = row_items(Place::Folder, 1, false, NOT_ARCHIVES, Pinning::None);
        assert_eq!(pin_of(&file), None);
        let several = row_items(Place::Folder, 2, true, NOT_ARCHIVES, Pinning::None);
        assert_eq!(pin_of(&several), None);
        let trash = row_items(Place::Trash, 1, true, NOT_ARCHIVES, pin);
        assert_eq!(pin_of(&trash), None);
        // Off when there are already as many pins as may be.
        let full = row_items(
            Place::Folder,
            1,
            true,
            NOT_ARCHIVES,
            Pinning::Pin { off: true },
        );
        assert_eq!(pin_of(&full), Some(("Pin to places".into(), true)));
        assert_eq!(Pin.command(), None);
        assert_eq!(Pin.shortcut(), "");
        assert_eq!(Unpin.label(), "Unpin from places");
    }

    #[test]
    fn pins_menu_of_the_empty_space_pins_the_folder_on_show() {
        use Entry::*;
        let items =
            space_items(Place::Folder, Pasted::Nothing, Pinning::Pin { off: false }).unwrap();
        assert_eq!(
            entries(&items),
            [
                NewFolder, Paste, Terminal, CopyPath, Pin, Duplicates, Properties
            ]
        );
        assert_eq!(lines(&items), 3);
        let unpin = space_items(Place::Folder, Pasted::Nothing, Pinning::Unpin).unwrap();
        assert_eq!(pin_of(&unpin), Some(("Unpin from places".into(), false)));
        // Not in the Trash or over results.
        assert_eq!(
            space_items(Place::Trash, Pasted::Nothing, Pinning::Unpin),
            None
        );
        assert_eq!(
            space_items(Place::Results, Pasted::Nothing, Pinning::Unpin),
            None
        );
    }

    #[test]
    fn pins_menu_of_a_pin_unpins_and_moves_it() {
        use Entry::*;
        let off = |items: &[Item], entry: Entry| {
            items
                .iter()
                .any(|item| matches!(item, Item::Entry { entry: e, off: true, .. } if *e == entry))
        };
        let first = pin_items(0, 3);
        assert_eq!(entries(&first), [Unpin, MoveUp, MoveDown]);
        assert_eq!(lines(&first), 1);
        assert!(off(&first, MoveUp));
        assert!(!off(&first, MoveDown));
        let middle = pin_items(1, 3);
        assert!(!off(&middle, MoveUp));
        assert!(!off(&middle, MoveDown));
        let last = pin_items(2, 3);
        assert!(!off(&last, MoveUp));
        assert!(off(&last, MoveDown));
        // A single pin moves neither way.
        let alone = pin_items(0, 1);
        assert!(off(&alone, MoveUp));
        assert!(off(&alone, MoveDown));
        assert_eq!(MoveUp.label(), "Move up");
        assert_eq!(MoveDown.label(), "Move down");
    }
}
