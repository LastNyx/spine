//! The window's side of changing files: the shelf, the rename field, drag and
//! drop, the running steps and the question on closing. What a step does is in
//! `jobs`; nothing here reads or writes a disk on the UI thread.

use std::cell::OnceCell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    ClickEvent, ClipboardItem, Context, DragMoveEvent, ExternalPaths, Modifiers, MouseButton,
    MouseMoveEvent, Pixels, PlatformInput, Point, SharedString, Stateful, WeakEntity, Window, div,
    point, prelude::*, px, rgb,
};

use super::menu::Pasted;
use super::{DragName, Mini, ROW_GAP, ROW_LEFT, ROW_RIGHT, Shell, folder_name, item_count};
use crate::clash::Answers;
use crate::clipboard::{Clipboard, Content as Found, Event};
use crate::doomed;
use crate::history::Strip;
use crate::jobs::{self, Done, How, Jobs};
use crate::listing::{self, Row};
use crate::mosaic::Content;
use crate::ops::Control;
use crate::ops::journal::Journal;
use crate::ops::plan::Mode;
use crate::ops::trash::Trash;
use crate::ops::undo::History;
use crate::search::Line;
use crate::shelf::{Held, Item, Paste, Shelf};
use crate::theme;
use crate::{dnd, naming, places};

/// How often running steps are looked at.
const TICK: Duration = Duration::from_millis(100);
/// How long a step runs before it is shown.
const SHOWN_AFTER: Duration = Duration::from_secs(1);
/// Miniatures the shelf shows.
pub(super) const FAN: usize = 5;
const NOTHING: &str = "Nothing picked up yet. Ctrl C or Ctrl X picks files up";

/// What a finished step brings back.
struct Finished {
    done: Done,
    /// The shelf a move was made from.
    cut: Option<Held>,
    /// The visit that asked.
    visit: u64,
    /// When a folder was asked for, to be named if it comes at once.
    name_it: Option<Instant>,
    /// The names selected when it was asked for.
    picked: Picked,
}

type Picked = Option<Arc<HashSet<OsString>>>;

/// Pasted copies to select once they are listed, unless other files were
/// selected meanwhile.
struct Copies {
    visit: u64,
    names: HashSet<OsString>,
    picked: Picked,
}

/// The name being typed over a row.
pub(super) struct Rename {
    visit: u64,
    dir: PathBuf,
    pub(super) old: OsString,
    /// The field's first text: not the name itself if that cannot be shown.
    shown: String,
    pub(super) line: Line,
}

/// A file to select once it is listed, in the visit that asked for it.
struct Select {
    visit: u64,
    path: PathBuf,
    rename: bool,
}

/// What a row drags. Which files is settled when the drag starts.
pub(super) struct RowDrag {
    pub(super) path: PathBuf,
    pub(super) name: SharedString,
    pub(super) is_dir: bool,
    /// The row is part of the selection, which then goes as a whole.
    pub(super) picked: bool,
    pub(super) dragged: Rc<OnceCell<Dragged>>,
}

/// The files of a drag, each with whether it is a folder, and their paths.
pub(super) struct Dragged {
    pub(super) files: Vec<(PathBuf, bool)>,
    paths: Rc<[PathBuf]>,
}

#[derive(Clone, Copy, PartialEq)]
enum Closing {
    No,
    Asked,
    /// To close once the steps are over, if all goes as asked.
    Waiting,
    /// To close once the cancelled steps have stopped.
    Cancelling,
}

pub(super) struct Files {
    pub(super) shelf: Shelf,
    /// Files to and from other programs.
    clipboard: Option<Clipboard>,
    /// The visit and folder of a paste that waits for the clipboard.
    pasting: Option<(u64, PathBuf)>,
    jobs: Jobs<Finished>,
    history: Option<Arc<Mutex<History>>>,
    /// The mount points, to tell the line under a drag which drive is which.
    pub(super) mounts: Vec<PathBuf>,
    pub(super) rename: Option<Rename>,
    select: Option<Select>,
    copies: Option<Copies>,
    /// The folder under a drag, and whether the drag is from outside.
    over: Option<(PathBuf, Rc<[PathBuf]>, bool)>,
    /// The same for the list's empty space, which the folder wins over.
    over_list: Option<(Rc<[PathBuf]>, bool)>,
    pointer: Point<Pixels>,
    /// The name at the pointer of Spine's drag, until the desktop has the drag.
    /// It lives as long as the drag does.
    pub(super) dragging: Option<WeakEntity<DragName>>,
    closing: Closing,
    polling: bool,
}

impl Default for Files {
    fn default() -> Self {
        Files {
            shelf: Shelf::default(),
            clipboard: None,
            pasting: None,
            jobs: Jobs::default(),
            history: Journal::folder()
                .ok()
                .map(|folder| Arc::new(Mutex::new(History::new(folder)))),
            mounts: Vec::new(),
            rename: None,
            select: None,
            copies: None,
            over: None,
            over_list: None,
            pointer: Point::default(),
            dragging: None,
            closing: Closing::No,
            polling: false,
        }
    }
}

impl Files {
    /// The steps as the strip shows them; `None` while a step holds them.
    pub(super) fn strip(&self) -> Option<Strip> {
        let history = self.history.as_ref()?;
        match history.try_lock() {
            Ok(history) => Some(Strip::of(&history)),
            Err(std::sync::TryLockError::Poisoned(held)) => Some(Strip::of(&held.into_inner())),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// No step runs, waits or is still to be told.
    pub(super) fn idle(&self) -> bool {
        self.jobs.idle()
    }

    pub(super) fn mounts(&self) -> &[PathBuf] {
        &self.mounts
    }
}

/// The mount points. Not for the UI thread.
fn mounts() -> Vec<PathBuf> {
    let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    places::mounts(&table)
        .into_iter()
        .map(|(point, _)| point)
        .collect()
}

fn count_of(paths: &[PathBuf]) -> String {
    match paths {
        [path] => folder_name(path).replace(char::is_control, " "),
        _ => item_count(paths.len()),
    }
}

fn refusal(refusal: dnd::Refusal) -> &'static str {
    match refusal {
        dnd::Refusal::Itself => "Cannot go into itself",
        dnd::Refusal::OwnChild => "Cannot go into a folder inside itself",
        dnd::Refusal::AlreadyThere => "Already in this folder",
    }
}

/// A typed line with its selection and caret.
pub(super) fn line_field(line: &Line) -> gpui::Div {
    let (text, selection) = (line.text(), line.selection());
    let caret = || {
        div()
            .w(px(1.))
            .h(px(18.))
            .flex_shrink_0()
            .bg(rgb(theme::now().accent))
    };
    let part = |text: &str| div().flex_shrink_0().child(text.to_string());
    let at_start = line.cursor() == selection.start;
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .flex()
        .items_center()
        .px(px(3.))
        .bg(rgb(theme::now().background))
        .text_color(rgb(theme::now().text))
        // A long name keeps the caret in sight.
        .when(line.cursor() > 40, |d| d.justify_end())
        .child(part(&text[..selection.start]))
        .when(at_start, |d| d.child(caret()))
        .child(part(&text[selection.clone()]).bg(rgb(theme::now().selected)))
        .when(!at_start, |d| d.child(caret()))
        .child(part(&text[selection.end..]))
}

pub(super) fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on: bool,
) -> Stateful<gpui::Div> {
    let label: SharedString = label.into();
    div()
        .id(gpui::ElementId::Name(id.into()))
        .flex_shrink_0()
        .px(px(10.))
        .py(px(4.))
        .text_size(px(13.))
        .font_weight(gpui::FontWeight::BOLD)
        .bg(rgb(if on {
            theme::now().accent
        } else {
            theme::now().frame
        }))
        .text_color(rgb(if on {
            theme::now().on_accent
        } else {
            theme::now().text
        }))
        .hover(|d| d.opacity(0.85))
        .child(label)
}

impl Shell {
    /// Whether the list shows real files of one folder.
    fn may_edit(&self) -> bool {
        !self.searching && self.generated.is_none() && !self.in_trash() && !self.choosing()
    }

    /// The selected files, in the order shown.
    pub(super) fn selected_files(&self) -> Vec<Item> {
        let tab = self.tabs.active();
        let Some(Ok(rows)) = tab.rows() else {
            return Vec::new();
        };
        rows.shown
            .iter()
            .filter(|row| tab.is_picked(row.file_name()))
            .map(|row| Item {
                path: tab.path().join(row.file_name()),
                is_dir: row.is_dir,
            })
            .collect()
    }

    pub(super) fn pick_up(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if !self.may_edit() {
            return;
        }
        let items = self.selected_files();
        self.hold(items, mode, cx);
    }

    /// Picks `items` up to be copied or moved.
    pub(super) fn hold(&mut self, items: Vec<Item>, mode: Mode, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        match self.files.shelf.hold(items, mode) {
            Some(list) => {
                let ours = self.files.clipboard.as_mut().filter(|it| it.on());
                // Without data control, text is all GPUI 0.3.0 can put there.
                if !ours.is_some_and(|clipboard| clipboard.put(&paths, mode)) {
                    cx.write_to_clipboard(ClipboardItem::new_string(list));
                }
            }
            None => self.say("Select files or folders first", cx),
        }
        cx.notify();
    }

    /// Connects to the clipboard and hears what it says.
    pub(super) fn follow_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = Clipboard::start() else {
            return;
        };
        let events = clipboard.events();
        self.files.clipboard = Some(clipboard);
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let event = events.next().await;
                let last = event == Event::Off;
                let told = this.update_in(cx, |this, window, cx| {
                    this.heard(event, window, cx);
                });
                if last || told.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// What a paste would find, as far as is known now. Another program's
    /// files on the clipboard are asked for, and told to the menu later.
    pub(super) fn paste_known(&mut self, cx: &mut Context<Self>) -> Pasted {
        let held = self.files.shelf.held().map(|held| held.items.len());
        let clipboard = self.files.clipboard.as_ref().filter(|it| it.on());
        if clipboard.is_some_and(|clipboard| clipboard.read()) {
            return Pasted::shelf(held);
        }
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        match self.files.shelf.paste(text.as_deref()) {
            None => Pasted::Nothing,
            Some(Paste::Foreign(paths)) => Pasted::Files(paths.len()),
            Some(Paste::Shelf(held)) => Pasted::Files(held.items.len()),
        }
    }

    /// Selects `path` and opens the rename field on it, once it is listed.
    pub(super) fn rename_once_listed(&mut self, path: PathBuf) {
        self.files.select = Some(Select {
            visit: self.tabs.active().visit(),
            path,
            rename: true,
        });
    }

    fn heard(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Taken { after } => {
                let clipboard = self.files.clipboard.as_ref();
                if clipboard.is_some_and(|clipboard| clipboard.newest(after)) {
                    self.files.shelf.lose();
                    cx.notify();
                }
            }
            Event::Read(found) => {
                let pasted = match &found {
                    Found::Shelf => {
                        Pasted::shelf(self.files.shelf.held().map(|held| held.items.len()))
                    }
                    Found::Files { paths, .. } => Pasted::Files(paths.len()),
                    Found::Refused(_) | Found::Late => Pasted::Unknown,
                };
                self.menu_pasted(pasted, cx);
                // Dropped if the view has moved on.
                let visit = self.tabs.active().visit();
                if let Some((asked, folder)) = self.files.pasting.take()
                    && asked == visit
                    && self.may_edit()
                {
                    self.paste_found(found, folder, window, cx);
                }
            }
            Event::Off => self.files.pasting = None,
        }
    }

    pub(super) fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_edit() {
            return;
        }
        let folder = self.tabs.active().path().to_path_buf();
        if let Some(clipboard) = self.files.clipboard.as_ref().filter(|it| it.on()) {
            // One paste at a time: it is answered within seconds.
            if self.files.pasting.is_some() {
                return;
            }
            if clipboard.read() {
                self.files.pasting = Some((self.tabs.active().visit(), folder));
                return;
            }
        }
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        match self.files.shelf.paste(text.as_deref()) {
            None => self.say(NOTHING, cx),
            Some(Paste::Foreign(paths)) => self.paste_copies(paths, folder, window, cx),
            Some(Paste::Shelf(held)) => self.paste_held(held, folder, window, cx),
        }
        cx.notify();
    }

    fn paste_found(
        &mut self,
        found: Found,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match found {
            Found::Shelf => match self.files.shelf.held().cloned() {
                Some(held) => self.paste_held(held, folder, window, cx),
                None => self.say(NOTHING, cx),
            },
            Found::Files {
                paths,
                mode: Mode::Copy,
                ..
            } => self.paste_copies(paths, folder, window, cx),
            Found::Files {
                paths,
                mode: Mode::Move,
                id,
            } => match dnd::paste_rule(&paths, &folder, true) {
                Ok(how) => match self.files.shelf.foreign_move(id, &paths) {
                    Some(cut) => {
                        self.transfer(paths, folder, how, Some(cut), Answers::new(), window, cx);
                    }
                    None => self.say("These files are already being moved", cx),
                },
                Err(why) => self.say(refusal(why), cx),
            },
            Found::Refused(refused) => self.say(refused.message(), cx),
            Found::Late => self.say("The other program did not give its files", cx),
        }
        cx.notify();
    }

    fn paste_copies(
        &mut self,
        paths: Vec<PathBuf>,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match dnd::paste_rule(&paths, &folder, false) {
            Ok(how) => self.transfer(paths, folder, how, None, Answers::new(), window, cx),
            Err(why) => self.say(refusal(why), cx),
        }
    }

    fn paste_held(
        &mut self,
        held: Held,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let moving = held.mode == Mode::Move;
        let paths: Vec<PathBuf> = held.items.iter().map(|item| item.path.clone()).collect();
        match dnd::paste_rule(&paths, &folder, moving) {
            Ok(how) => {
                // Not to be moved twice while the first move runs.
                let cut = moving.then(|| {
                    self.files.shelf.taken();
                    held
                });
                self.transfer(paths, folder, how, cut, Answers::new(), window, cx);
            }
            Err(why) => self.say(refusal(why), cx),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn transfer(
        &mut self,
        sources: Vec<PathBuf>,
        folder: PathBuf,
        how: How,
        cut: Option<Held>,
        answers: Answers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let verb = match how {
            How::Copy | How::Paste => "Copying",
            How::Move => "Moving",
            How::Drag => "Bringing",
        };
        let name = format!("{verb} {}", count_of(&sources));
        let lane = jobs::drive_of(&folder, &self.files.mounts);
        self.queue(
            lane,
            name,
            cut,
            false,
            window,
            cx,
            move |history, control| match Trash::from_env() {
                Ok(trash) => {
                    let mounts = mounts();
                    jobs::transfer(
                        history, &sources, &folder, how, &mounts, &answers, &trash, control,
                    )
                }
                Err(error) => Done {
                    said: Some(format!("The Trash is not there: {error}")),
                    left: sources,
                    ..Done::default()
                },
            },
        );
    }

    /// Does `work` off the UI thread, after the steps before it on `lane`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn queue(
        &mut self,
        lane: PathBuf,
        name: String,
        cut: Option<Held>,
        rename: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Mutex<History>, &Control) -> Done + Send + 'static,
    ) {
        let Some(history) = self.files.history.clone() else {
            if let Some(held) = cut {
                self.files.shelf.give_back(held);
            }
            self.say("There is no place to record steps, so none is made", cx);
            return;
        };
        let visit = self.tabs.active().visit();
        let name_it = rename.then(Instant::now);
        let picked = self.picked_names();
        self.files.jobs.add(lane, name, move |control| Finished {
            done: work(&history, control),
            cut,
            visit,
            name_it,
            picked,
        });
        if !std::mem::replace(&mut self.files.polling, true) {
            self.poll(window, cx);
        }
        cx.notify();
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let going = this.update_in(cx, |this, window, cx| {
                    let finished = this.files.jobs.take_done();
                    let changed = !finished.is_empty();
                    for step in finished {
                        this.finished(step, window, cx);
                    }
                    if changed {
                        this.panels.stale = true;
                        this.panels.properties_stale();
                        this.read_trash(cx);
                    }
                    this.sync_strip();
                    let slow = this.files.jobs.running();
                    if changed || slow.iter().any(|step| step.running >= SHOWN_AFTER) {
                        cx.notify();
                    }
                    let going = !this.files.jobs.idle();
                    this.files.polling = going;
                    if !going {
                        match this.files.closing {
                            Closing::No => this.install_waiting(cx),
                            // Not answered: there is nothing left to ask about,
                            // and what the steps said is still to be read.
                            Closing::Asked => {
                                this.stay_open(cx);
                                this.install_waiting(cx);
                            }
                            Closing::Waiting | Closing::Cancelling => {
                                this.flush_kept();
                                window.remove_window();
                            }
                        }
                    }
                    going
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn finished(&mut self, step: Finished, window: &mut Window, cx: &mut Context<Self>) {
        let Finished {
            done,
            cut,
            visit,
            name_it,
            picked,
        } = step;
        self.files.shelf.gone(&done.gone);
        self.forget(&done.touched, window, cx);
        self.say_freed(&done.gone, cx);
        // A move that waits for answers keeps the shelf until it has them.
        let cut = match (cut, done.ask.is_some()) {
            (Some(held), false) if held.from.is_some() => {
                let id = self.files.shelf.foreign_over(&held, !done.gone.is_empty());
                if let (Some(id), Some(clipboard)) = (id, &self.files.clipboard) {
                    clipboard.clear(id);
                }
                None
            }
            (Some(mut held), false) => {
                held.items.retain(|item| done.left.contains(&item.path));
                self.files.shelf.give_back(held);
                None
            }
            (cut, _) => cut,
        };
        if let Some(path) = done.made {
            self.files.select = Some(Select {
                visit,
                path,
                // Typing must not be taken by a field that opens late.
                rename: name_it.is_some_and(|asked| asked.elapsed() < SHOWN_AFTER),
            });
        }
        let here = self.tabs.active().path();
        let names: HashSet<OsString> = done
            .copies
            .iter()
            .filter(|path| path.parent() == Some(here))
            .filter_map(|path| Some(path.file_name()?.to_os_string()))
            .collect();
        if !names.is_empty() {
            self.files.copies = Some(Copies {
                visit,
                names,
                picked,
            });
        }
        // Who waited to close must still be told what went wrong.
        let open = done.said.is_some() || done.ask.is_some();
        if open && self.files.closing == Closing::Waiting {
            self.files.closing = Closing::No;
        }
        if let Some(purged) = &done.purged
            && !purged.gone.is_empty()
        {
            self.say(&doomed::done_line(purged.gone.len(), purged.bytes), cx);
        }
        // Stays until dismissed: never only a message that fades.
        self.panels.reports.extend(done.said);
        if let Some(ask) = done.ask {
            self.ask(ask, cut, window, cx);
        }
        cx.notify();
    }

    /// Before a frame: forgets what the view has left behind and selects what
    /// a step made, once it is listed.
    pub(super) fn sync_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visit = self.tabs.active().visit();
        let tab = self.tabs.active();
        let rows = tab.rows().and_then(|rows| rows.as_ref().ok());
        let lost = self.files.rename.as_ref().is_some_and(|rename| {
            let listed = rows.filter(|_| !tab.reading());
            rename.visit != visit
                || self.searching
                || listed
                    .is_some_and(|rows| !rows.shown.iter().any(|row| row.file_name() == rename.old))
        });
        if lost {
            self.files.rename = None;
            window.notify_text_input_changed(&self.focus);
        }
        if !cx.has_active_drag() {
            self.files.over = None;
            self.files.over_list = None;
        }
        self.select_copies(cx);
        let Some(select) = &self.files.select else {
            return;
        };
        if select.visit != visit || select.path.parent() != Some(self.tabs.active().path()) {
            self.files.select = None;
            return;
        }
        let rows = self.tabs.active().rows();
        let ix = rows.and_then(|rows| rows.as_ref().ok()).and_then(|rows| {
            rows.shown
                .iter()
                .position(|row| Some(row.file_name()) == select.path.file_name())
        });
        if let Some(ix) = ix {
            let rename = select.rename;
            self.files.select = None;
            self.tabs.select(ix);
            self.show_row(ix, cx);
            if rename {
                self.start_rename(window, cx);
            }
        }
    }

    fn picked_names(&self) -> Picked {
        self.tabs.active().snapshot().map(|(_, names)| names)
    }

    fn select_copies(&mut self, cx: &mut Context<Self>) {
        let Some(copies) = self.files.copies.take() else {
            return;
        };
        if copies.visit != self.tabs.active().visit() || copies.picked != self.picked_names() {
            return;
        }
        match self.tabs.select_named(&copies.names) {
            Some(ix) => self.show_row(ix, cx),
            None => self.files.copies = Some(copies),
        }
    }

    /// F2: the panel for several picked items, or the name of the row the
    /// keyboard is on, without its extension selected.
    pub(super) fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_edit() {
            return;
        }
        if self.tabs.active().several() {
            return self.open_rename_many(window, cx);
        }
        let tab = self.tabs.active();
        let row: Option<&Row> = tab.cursor().and_then(|ix| {
            let rows = tab.rows()?.as_ref().ok()?;
            rows.shown.get(ix)
        });
        let Some(row) = row.filter(|row| tab.is_picked(row.file_name())) else {
            return;
        };
        let (old, is_dir) = (row.file_name().to_os_string(), row.is_dir);
        // No field is typed into that is not on screen.
        if self.mapped() && !self.has_tile(&old) {
            return self.say("Too small to draw here: rename it in the list", cx);
        }
        self.close_pack(cx);
        self.close_rename_many(cx);
        // The field is in the list.
        self.leave_wide(cx);
        let tab = self.tabs.active();
        let text = old.to_string_lossy();
        let mut line = Line::default();
        line.set(&text);
        let stem = naming::stem(line.text(), is_dir);
        line.select(line.to_utf16(0..stem));
        self.files.rename = Some(Rename {
            visit: tab.visit(),
            dir: tab.path().to_path_buf(),
            old,
            shown: line.text().to_string(),
            line,
        });
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    pub(super) fn end_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.files.rename.take().is_some() {
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = &self.files.rename else {
            return;
        };
        let name = rename.line.text().to_string();
        // Unchanged, also for a name that is no UTF-8 or holds a newline.
        if name == rename.shown {
            return self.end_rename(window, cx);
        }
        let rows = self.tabs.active().rows();
        let rows = rows.and_then(|rows| rows.as_ref().ok());
        let taken = |name: &std::ffi::OsStr| {
            rows.is_some_and(|rows| rows.shown.iter().any(|row| row.file_name() == name))
        };
        if let Err(why) = naming::check(&name, taken) {
            return self.say(why, cx);
        }
        let from = rename.dir.join(&rename.old);
        self.end_rename(window, cx);
        let lane = jobs::drive_of(&from, &self.files.mounts);
        let title = format!("Renaming {}", folder_name(&from));
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| jobs::rename(history, &from, &name, control),
        );
    }

    /// A key while a name is typed. Returns false for plain typing.
    pub(super) fn rename_key(
        &mut self,
        key: &str,
        held: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if held.alt || held.platform {
            return false;
        }
        let (word, extend) = (held.control, held.shift);
        match (held.control, key) {
            (false, "escape") => self.end_rename(window, cx),
            (false, "enter") => self.commit_rename(window, cx),
            (_, "left") => self.edit_name(window, cx, |line| line.left(word, extend)),
            (_, "right") => self.edit_name(window, cx, |line| line.right(word, extend)),
            (false, "home") => self.edit_name(window, cx, |line| line.home(extend)),
            (false, "end") => self.edit_name(window, cx, |line| line.end(extend)),
            (_, "backspace") => self.edit_name(window, cx, |line| line.backspace(word)),
            (_, "delete") => self.edit_name(window, cx, |line| line.delete(word)),
            (true, "a") => self.edit_name(window, cx, Line::select_all),
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.edit_name(window, cx, |line| line.insert(&text));
                }
            }
            (true, "c" | "x") => {
                let Some(rename) = &self.files.rename else {
                    return true;
                };
                let selected = rename.line.selection();
                if !selected.is_empty() {
                    let text = rename.line.text()[selected].to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if key == "x" {
                        self.edit_name(window, cx, |line| line.insert(""));
                    }
                }
            }
            // Any other command waits until the name is settled.
            _ => return super::command(key, held.control, held.alt, held.shift).is_some(),
        }
        true
    }

    pub(super) fn edit_name(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Line),
    ) {
        if let Some(rename) = &mut self.files.rename {
            change(&mut rename.line);
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    /// The field over the name of the row being renamed, if `name` is it.
    pub(super) fn rename_field(&self, name: &std::ffi::OsStr) -> Option<gpui::Div> {
        let rename = self
            .files
            .rename
            .as_ref()
            .filter(|rename| rename.old == name && rename.dir == self.tabs.active().path())?;
        Some(line_field(&rename.line))
    }

    /// Ctrl+Shift+N: a folder, then its name.
    pub(super) fn make_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_edit() {
            return;
        }
        self.leave_wide(cx);
        let folder = self.tabs.active().path().to_path_buf();
        let lane = jobs::drive_of(&folder, &self.files.mounts);
        let title = "Making a folder".to_string();
        self.queue(
            lane,
            title,
            None,
            true,
            window,
            cx,
            move |history, control| jobs::new_folder(history, &folder, control),
        );
    }

    /// Delete: the selection to the Trash. Nothing is deleted for good.
    pub(super) fn trash_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_edit() {
            return;
        }
        let paths: Vec<PathBuf> = self
            .selected_files()
            .into_iter()
            .map(|item| item.path)
            .collect();
        self.trash_paths(paths, window, cx);
    }

    pub(super) fn trash_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(first) = paths.first() else {
            return;
        };
        self.note_trashing(&paths);
        let lane = jobs::drive_of(first, &self.files.mounts);
        let title = format!("Moving {} to the Trash", count_of(&paths));
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| match Trash::from_env() {
                Ok(trash) => jobs::trash(history, &paths, &trash, control),
                Err(error) => Done {
                    said: Some(format!("The Trash is not there: {error}")),
                    ..Done::default()
                },
            },
        );
    }

    /// Extracts `paths` beside themselves, each archive a step of its own so
    /// that each can be undone on its own.
    pub(super) fn unpack_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(first) = paths.first() else {
            return;
        };
        let lane = jobs::drive_of(first, &self.files.mounts);
        for path in paths {
            let title = format!(
                "Extracting {}",
                folder_name(path).replace(char::is_control, " ")
            );
            self.queue(lane.clone(), title, None, false, window, cx, {
                let path = path.clone();
                move |history, control| jobs::unpack(history, &path, control)
            });
        }
    }

    /// Extracts the archive on the stage beside itself.
    pub(super) fn extract_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.archive_button_shown() {
            return;
        }
        let Some(path) = self.stage.archived().map(|(file, _)| file.path.clone()) else {
            return;
        };
        self.unpack_paths(&[path], window, cx);
    }

    /// Reads the mount table, off the UI thread.
    pub(super) fn read_mounts(&self, cx: &mut Context<Self>) {
        let read = cx.background_spawn(async { mounts() });
        cx.spawn(async move |this, cx| {
            let mounts = read.await;
            this.update(cx, |this, _| this.files.mounts = mounts).ok();
        })
        .detach();
    }

    /// The files a drag of `drag`'s row takes along.
    pub(super) fn dragged(&self, drag: &RowDrag) -> Dragged {
        let selected = if drag.picked {
            self.selected_files()
        } else {
            Vec::new()
        };
        let files: Vec<_> = if selected.iter().any(|item| item.path == drag.path) {
            selected
                .into_iter()
                .map(|item| (item.path, item.is_dir))
                .collect()
        } else {
            vec![(drag.path.clone(), drag.is_dir)]
        };
        let paths = files.iter().map(|file| file.0.clone()).collect();
        Dragged { files, paths }
    }

    fn dropped_on(
        &mut self,
        sources: Vec<PathBuf>,
        folder: PathBuf,
        outside: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.files.over = None;
        self.files.over_list = None;
        let onto_hidden =
            (self.in_trash() || self.choosing()) && folder == self.tabs.active().path();
        if self.generated.is_some() || onto_hidden || sources.is_empty() {
            return;
        }
        let keys = window.modifiers();
        match dnd::rule(&sources, &folder, outside, keys.control, keys.shift) {
            Ok(how) => {
                self.transfer(sources, folder, how, None, Answers::new(), window, cx);
            }
            // Let go where it was picked up: nothing to tell.
            Err(dnd::Refusal::AlreadyThere | dnd::Refusal::Itself) => {}
            Err(why) => self.say(refusal(why), cx),
        }
        cx.notify();
    }

    /// A drag of `sources` is at `pointer`, over `folder` or not. `list` marks
    /// the list's own space.
    #[allow(clippy::too_many_arguments)]
    fn drag_at(
        &mut self,
        folder: &Path,
        inside: bool,
        pointer: Point<Pixels>,
        sources: Rc<[PathBuf]>,
        outside: bool,
        list: bool,
        cx: &mut Context<Self>,
    ) {
        // Every target hears each move, in no set order: the first one
        // forgets what was there, so none is left from a target now gone.
        if pointer != self.files.pointer {
            self.files.pointer = pointer;
            self.files.over = None;
            self.files.over_list = None;
            cx.notify();
        }
        if !inside {
            return;
        }
        if list {
            self.files.over_list = Some((sources, outside));
        } else {
            self.files.over = Some((folder.into(), sources, outside));
        }
        cx.notify();
    }

    /// Makes `element` a place to drop files into `folder`. With `list` it is
    /// the open folder's own space, not marked as a whole.
    pub(super) fn drop_target(
        &self,
        element: Stateful<gpui::Div>,
        folder: PathBuf,
        list: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let (rows_to, outside_to) = (folder.clone(), folder.clone());
        let (rows_at, outside_at) = (folder.clone(), folder);
        element
            .when(!list, |d| {
                d.drag_over::<RowDrag>(|style, _, _, _| style.bg(rgb(theme::now().selected)))
                    .drag_over::<ExternalPaths>(|style, _, _, _| {
                        style.bg(rgb(theme::now().selected))
                    })
            })
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<RowDrag>, _, cx| {
                    let at = event.event.position;
                    let inside = event.bounds.contains(&at);
                    let sources = match event.drag(cx).dragged.get() {
                        Some(dragged) => dragged.paths.clone(),
                        None => Rc::default(),
                    };
                    this.drag_at(&rows_at, inside, at, sources, false, list, cx);
                }),
            )
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    let at = event.event.position;
                    let inside = event.bounds.contains(&at);
                    let sources = if inside {
                        event.drag(cx).paths().into()
                    } else {
                        Rc::default()
                    };
                    this.drag_at(&outside_at, inside, at, sources, true, list, cx);
                }),
            )
            .on_drop(cx.listener(move |this, drag: &RowDrag, window, cx| {
                let dragged = drag.dragged.get();
                let sources = dragged.map_or_else(Vec::new, |dragged| dragged.paths.to_vec());
                this.dropped_on(sources, rows_to.clone(), false, window, cx);
            }))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                let sources = paths.paths().to_vec();
                this.dropped_on(sources, outside_to.clone(), true, window, cx);
            }))
    }

    /// Hands a drag of Spine's files to the desktop when the window is left,
    /// as by Alt+Tab. GPUI does that only for a move outside the window, so it
    /// is told of one.
    pub(super) fn window_left(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = |name: &WeakEntity<DragName>| cx.has_active_drag() && name.upgrade().is_some();
        if !dnd::drag_leaves(&mut self.files.dragging, on) {
            return;
        }
        // Not now: the drag's own listeners update this view.
        window.defer(cx, |window, cx| {
            let outside = MouseMoveEvent {
                position: point(px(-1.), window.mouse_position().y),
                pressed_button: Some(MouseButton::Left),
                modifiers: window.modifiers(),
            };
            window.dispatch_event(PlatformInput::MouseMove(outside), cx);
        });
    }

    /// The line under the pointer that says what a drop would do.
    pub(super) fn drag_line(&self, window: &Window) -> Option<gpui::Div> {
        let (folder, sources, outside) = match (&self.files.over, &self.files.over_list) {
            (Some((folder, sources, outside)), _) => (folder.as_path(), sources, *outside),
            (None, Some((sources, outside))) => (self.tabs.active().path(), sources, *outside),
            (None, None) => return None,
        };
        if sources.is_empty() {
            return None;
        }
        let keys = window.modifiers();
        let text = match dnd::rule(sources, folder, outside, keys.control, keys.shift) {
            Ok(how) => {
                let mounts = &self.files.mounts;
                let into = jobs::drive_of(folder, mounts);
                // Those dragged from the list share a folder.
                let same = sources.first().is_some_and(|source| {
                    jobs::drive_of(source.parent().unwrap_or(source), mounts) == into
                });
                let verb = match how {
                    How::Move => "Move",
                    How::Drag if same => "Move",
                    How::Copy | How::Drag | How::Paste => "Copy",
                };
                let to = folder_name(folder).replace(char::is_control, " ");
                format!("{verb} {} to {to}", count_of(sources))
            }
            Err(why) => refusal(why).into(),
        };
        let at = self.files.pointer;
        Some(
            div()
                .absolute()
                .left(at.x + px(12.))
                .top(at.y + px(28.))
                .px(px(10.))
                .py(px(4.))
                .bg(rgb(theme::now().text))
                .text_color(rgb(theme::now().background))
                .font_weight(gpui::FontWeight::BOLD)
                .whitespace_nowrap()
                .child(text),
        )
    }

    /// What Ctrl+C or Ctrl+X picked up, at the bottom of the file column.
    pub(super) fn shelf_view(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let held = self.files.shelf.held()?;
        let minis = held.items.iter().take(FAN).map(|item| {
            let name = item.path.file_name().unwrap_or_default().to_os_string();
            let kind = Mini::of(&Row::new(0, name, item.is_dir));
            let picture = match self.row_previews.get(&item.path) {
                Some(Content::Picture(picture)) => Some(picture),
                _ => None,
            };
            kind.view(picture, false)
        });
        let moving = held.mode == Mode::Move;
        let folder = self.tabs.active().path();
        let can = self.may_edit() && dnd::rule(&held.items, folder, false, !moving, moving).is_ok();
        let count = match held.items.as_slice() {
            [item] => count_of(std::slice::from_ref(&item.path)),
            items => item_count(items.len()),
        };
        let label = if moving { "Move here" } else { "Copy here" };
        Some(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .pl(px(ROW_LEFT))
                .pr(px(ROW_RIGHT))
                .py(px(10.))
                .bg(rgb(theme::now().raised))
                .child(div().flex().flex_shrink_0().gap(px(2.)).children(minis))
                .child(div().flex_1().min_w_0().truncate().child(count))
                .child(button("put-back", "Put back", false).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.files.shelf.put_back();
                        cx.notify();
                    },
                )))
                .child(
                    button("drop-here", label, can)
                        .when(!can, |d| d.text_color(rgb(theme::now().dim)))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.paste(window, cx);
                        })),
                ),
        )
    }

    /// One line for each step that has run for a second.
    pub(super) fn steps_view(&self, cx: &mut Context<Self>) -> Vec<gpui::Div> {
        let waiting = self.files.jobs.waiting();
        let slow = self.files.jobs.running();
        let slow = slow.into_iter().filter(|step| step.running >= SHOWN_AFTER);
        slow.map(|step| {
            let progress = step.progress;
            let mut facts = String::new();
            if progress.bytes_total > 0 {
                let done = progress.bytes_done.min(progress.bytes_total);
                facts = format!("{}%", done * 100 / progress.bytes_total);
                // Over the whole run, pauses included.
                let speed = done as f64 / step.running.as_secs_f64();
                if !step.paused && speed >= 1.0 {
                    let left = (progress.bytes_total - done) as f64 / speed;
                    facts.push_str(&format!(
                        ", {}/s, {} s left",
                        listing::format_size(speed as u64),
                        left.ceil() as u64
                    ));
                }
            }
            if step.paused {
                facts.push_str(" paused");
            }
            if waiting > 0 {
                facts.push_str(&format!(", {waiting} waiting"));
            }
            let (id, paused) = (step.id, step.paused);
            let pause = if paused { "Resume" } else { "Pause" };
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .px(px(ROW_LEFT))
                .py(px(4.))
                .child(div().min_w_0().truncate().child(step.name))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(rgb(theme::now().dim))
                        .child(facts),
                )
                .child(
                    button(format!("pause-{id}"), pause, false).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            if paused {
                                this.files.jobs.resume(id);
                            } else {
                                this.files.jobs.pause(id);
                            }
                            cx.notify();
                        },
                    )),
                )
                .child(
                    button(format!("cancel-{id}"), "Cancel", false).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            this.files.jobs.cancel(id);
                            cx.notify();
                        },
                    )),
                )
        })
        .collect()
    }

    /// Whether the window may close now. If steps run, asks first.
    pub(super) fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.files.jobs.idle() {
            // The tabs the window closes with are written before it goes.
            self.flush_kept();
            return true;
        }
        if self.files.closing == Closing::No {
            self.files.closing = Closing::Asked;
        }
        cx.notify();
        false
    }

    /// Closes the window, or asks while steps run.
    pub(super) fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close(cx) {
            window.remove_window();
        }
    }

    /// Takes back the wish to close.
    pub(super) fn stay_open(&mut self, cx: &mut Context<Self>) {
        self.files.closing = Closing::No;
        cx.notify();
    }

    pub(super) fn asking_to_close(&self) -> bool {
        self.files.closing != Closing::No
    }

    /// Wait or cancel, over everything.
    pub(super) fn close_question(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let waiting = match self.files.closing {
            Closing::No => return None,
            Closing::Asked => false,
            Closing::Waiting | Closing::Cancelling => true,
        };
        let stay = button("stay", "Stay open", false).on_click(cx.listener(
            |this, _: &ClickEvent, _, cx| {
                this.stay_open(cx);
            },
        ));
        let buttons = div().flex().gap(px(ROW_GAP));
        let buttons = if waiting {
            buttons.child(stay)
        } else {
            buttons
                .child(button("wait", "Wait", true).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.files.closing = Closing::Waiting;
                        this.files.jobs.resume_all();
                        cx.notify();
                    },
                )))
                .child(
                    button("cancel-all", "Cancel the steps", false).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            this.files.closing = Closing::Cancelling;
                            this.files.jobs.cancel_all();
                            cx.notify();
                        },
                    )),
                )
                .child(stay)
        };
        let text = if waiting {
            "Closing when the files are done."
        } else {
            "Files are still being worked on."
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .p(px(24.))
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .bg(rgb(theme::now().raised))
                        .child(text)
                        .child(buttons),
                ),
        )
    }
}
