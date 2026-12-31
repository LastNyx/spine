//! Searching from the folder title: keys and input methods, the queries run
//! off the UI thread, and the results in place of the folder's list.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, FocusHandle,
    HighlightStyle, Modifiers, MouseButton, MouseDownEvent, Pixels, Point, ScrollStrategy,
    SharedString, Stateful, StyledText, UTF16Selection, UnderlineStyle, Window, canvas, div, font,
    prelude::*, px, rgb, transparent_black, uniform_list,
};

use super::{
    COLUMN, DragName, MINI, Mini, PLACE_COLUMN, ROW_GAP, ROW_LEFT, ROW_RIGHT, ROW_TEXT,
    SIZE_COLUMN, Shell, cell, folder_name, line_width,
};
use crate::bench::Answered;
use crate::index::library::{self, Library};
use crate::listing::{self, Date, Stat};
use crate::mosaic::{self, Content, Wanted};
use crate::search::{self, Found, Hit, InsideLine, Kept, Line, Live, Searched};
use crate::tabs::ROW_HEIGHT;
use crate::{inside, open, reader, sandbox, theme, title};

/// How long after the last letter the files are looked into.
const PAUSE: Duration = Duration::from_millis(250);
/// How often what a search inside files has found is taken.
const TAKE: Duration = Duration::from_millis(100);
/// Height of a result that shows the line found.
const INSIDE_ROW: f32 = 50.0;

/// How often the results are asked for again while the index is being built.
const AGAIN: Duration = Duration::from_secs(1);
/// Results whose size and date are read in one go.
const STATS: usize = 100;
const PLACE_TEXT: f32 = 13.0;

/// What a query found, the entries indexed so far if home is not yet, and when
/// it started and finished.
type Reply = (Found, Option<usize>, Instant, Instant);

/// What to do with a result.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum How {
    Open,
    /// Show the folder it is in, with it selected.
    Folder,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .unwrap_or_else(|| "/".into())
        .into()
}

impl Shell {
    fn library(&self) -> Option<Arc<Library>> {
        self.index.as_ref().map(|index| index.library())
    }

    /// Whether the list and the stage show results rather than the folder.
    pub(super) fn showing_results(&self) -> bool {
        self.searching && !self.search.line.text().trim().is_empty()
    }

    fn path_typed(&self) -> bool {
        search::is_path(self.search.line.text())
    }

    pub(super) fn open_search(&mut self, cx: &mut Context<Self>) {
        if self.searching {
            self.search.line.select_all();
        } else {
            self.behind = None;
        }
        self.searching = true;
        self.leave_wide(cx);
        self.close_settings(cx);
        cx.notify();
    }

    fn stop_live(&mut self) {
        if let Some(stop) = self.live.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Back to the folder, which kept its selection and scroll position.
    pub(super) fn leave_search(&mut self) {
        if !self.searching {
            return;
        }
        self.searching = false;
        self.search.clear();
        self.engine.begin();
        self.stop_live();
        self.stop_inside();
        self.walked = false;
        self.moved = false;
        self.held = None;
        self.indexing = None;
    }

    fn stop_inside(&mut self) {
        // A dropped ticket cancels its search.
        self.inside_ticket = None;
    }

    /// The folder that "Inside files" searches, with all below it.
    fn inside_scope(&self) -> PathBuf {
        if self.search.all_home {
            home()
        } else {
            self.tabs.active().path().to_path_buf()
        }
    }

    /// Looks into the files for the text as it is, once typing has paused.
    fn search_inside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_inside();
        self.stop_live();
        self.engine.begin();
        (self.walked, self.indexing) = (false, None);
        let asked = self.search.asked();
        let words = self.search.line.text().to_string();
        if !search::enough(&words) {
            self.search.forget_hits();
            return;
        }
        let ticket = sandbox::Ticket::default();
        let cancel = ticket.watch();
        self.inside_ticket = Some(ticket);
        let folder = self.inside_scope();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PAUSE).await;
            let begun = this.update(cx, |this, cx| {
                cx.notify();
                this.search.begin_inside(asked)
            });
            if cancel.is_cancelled() || !matches!(begun, Ok(true)) {
                return;
            }
            let (send, receive) = mpsc::channel();
            // A thread of its own: it may run long.
            thread::spawn(move || {
                let ended = inside::search(&folder, &words, &cancel, &mut |batch| {
                    let _ = send.send(batch);
                });
                if ended.is_err() {
                    let _ = send.send(inside::Batch {
                        unread: 1,
                        ..inside::Batch::default()
                    });
                }
            });
            loop {
                cx.background_executor().timer(TAKE).await;
                let mut batches = Vec::new();
                let over = loop {
                    match receive.try_recv() {
                        Ok(batch) => batches.push(batch),
                        Err(TryRecvError::Empty) => break false,
                        Err(TryRecvError::Disconnected) => break true,
                    }
                };
                let taken = this.update_in(cx, |this, window, cx| {
                    this.take_inside(asked, batches, over, window, cx)
                });
                if over || !matches!(taken, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Shows what search number `asked` has found. False once it is an old one.
    fn take_inside(
        &mut self,
        asked: u64,
        batches: Vec<inside::Batch>,
        over: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if asked != self.search.asked() || !self.search.inside() {
            return false;
        }
        let none = self.search.hits().is_empty();
        let mut changed = over;
        for batch in batches {
            changed |= self.search.found_inside(asked, batch);
        }
        if !changed {
            return true;
        }
        if none {
            self.search_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        if over && self.search.inside_over(asked) {
            self.search_scroll
                .scroll_to_item(self.search.cursor, ScrollStrategy::Nearest);
        }
        self.read_stats(cx);
        if self.search.ready()
            && let Some(how) = self.held.take()
        {
            self.act(how, window, cx);
        }
        cx.notify();
        true
    }

    /// Ctrl+F while a search is on, and the words of the switch.
    pub(super) fn switch_searched(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_wide(cx);
        self.close_settings(cx);
        if !self.search.toggle_searched() {
            return;
        }
        self.search.ask();
        (self.moved, self.held) = (false, None);
        self.ask_anew(window, cx);
        cx.notify();
    }

    /// Runs the search that the switch says, for the text as it is.
    fn ask_anew(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_live();
        self.stop_inside();
        self.walked = false;
        if self.search.inside() {
            self.search_inside(window, cx);
        } else if self.showing_results() {
            self.query(window, cx);
        }
    }

    fn search_all_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.all_home = true;
        self.search.ask();
        self.search.forget_hits();
        (self.moved, self.held) = (false, None);
        self.ask_anew(window, cx);
        cx.notify();
    }

    /// The search inside files that a change of folder is about to leave.
    pub(super) fn search_to_keep(&self) -> Option<(PathBuf, Kept)> {
        (self.showing_results() && self.search.inside())
            .then(|| (self.tabs.active().path().to_path_buf(), self.search.keep()))
    }

    /// Back has arrived where a search inside files was left: shows it again.
    pub(super) fn search_again(&mut self, kept: Kept, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = true;
        self.leave_wide(cx);
        self.close_settings(cx);
        if self.search.restore(kept) {
            self.search_scroll
                .scroll_to_item(self.search.cursor, ScrollStrategy::Center);
            self.read_stats(cx);
        } else {
            self.search_inside(window, cx);
        }
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    /// The buttons of an open search, in the order Tab takes them.
    /// Each with the number `press_search_button` knows it by.
    fn search_buttons(&self) -> Vec<(usize, FocusHandle)> {
        let mut buttons = Vec::new();
        // A wide stage hides the list and what is over it.
        if !self.wide.on() {
            buttons.extend(self.switch_focus.iter().cloned().enumerate());
            // Over the folder's own list there is no such button.
            if self.showing_results()
                && self.search.inside()
                && search::offers_all_home(&self.inside_scope(), &home())
            {
                buttons.push((2, self.all_home_focus.clone()));
            }
        }
        if self.inside_line_shown() {
            buttons.extend((3..).zip(self.step_focus.iter().cloned()));
        }
        buttons
    }

    pub(super) fn search_button_focused(&self, window: &Window) -> bool {
        let buttons = self.search_buttons();
        buttons.iter().any(|(_, button)| button.is_focused(window))
    }

    /// Returns the keyboard to the list when the buttons are gone.
    pub(super) fn sync_search_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut buttons = self.switch_focus.iter().chain([&self.all_home_focus]);
        let left = !self.searching && buttons.any(|button| button.is_focused(window));
        let mut steps = self.step_focus.iter();
        if left || !self.inside_line_shown() && steps.any(|button| button.is_focused(window)) {
            window.focus(&self.focus, cx);
        }
    }

    /// Tab, and Enter or Space on a button of an open search. Returns false for
    /// every other key, after giving the list the keyboard back.
    pub(super) fn search_button_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.path_typed() {
            return false;
        }
        let mut buttons = self.search_buttons();
        let own = buttons.len();
        buttons.extend(
            self.stage_stops()
                .into_iter()
                .map(|stop| (usize::MAX, stop)),
        );
        let on = buttons
            .iter()
            .position(|(_, button)| button.is_focused(window));
        let plain = !(held.control || held.alt || held.platform);
        let pressed = on.filter(|&on| on < own);
        match key {
            "tab" if plain => {
                if !repeated {
                    let next = search::next_button(on, buttons.len(), held.shift);
                    let next = next.map_or(&self.focus, |next| &buttons[next].1);
                    window.focus(next, cx);
                }
                true
            }
            "enter" | "space" if plain && !held.shift && pressed.is_some() => {
                if !repeated {
                    let ix = pressed.map_or(0, |on| buttons[on].0);
                    self.press_search_button(ix, window, cx);
                }
                true
            }
            _ => {
                if pressed.is_some() {
                    window.focus(&self.focus, cx);
                }
                false
            }
        }
    }

    /// "Names", "Inside files", "Search all of Home", "Previous" or "Next".
    /// The keyboard goes back to the list, so that typing goes on in the title.
    fn press_search_button(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        match ix {
            0 | 1 => {
                let wanted = [Searched::Names, Searched::Inside][ix];
                if self.search.searched != wanted {
                    self.switch_searched(window, cx);
                }
            }
            2 => self.search_all_home(window, cx),
            _ => {
                self.inside_step(if ix == 3 { -1 } else { 1 }, window, cx);
            }
        }
    }

    /// Makes `button` press number `ix`, by the pointer and with Tab.
    pub(super) fn search_button(
        &self,
        button: Stateful<gpui::Div>,
        ix: usize,
        focus: &FocusHandle,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        button
            .cursor_pointer()
            .border_2()
            .border_color(transparent_black())
            .track_focus(focus)
            .focus_visible(|style| style.border_color(rgb(theme::now().text)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    // The button is not to keep the keyboard.
                    window.prevent_default();
                    this.press_search_button(ix, window, cx);
                }),
            )
    }

    /// "Names" and "Inside files", over the breadcrumb line. A typed path has
    /// no switch.
    pub(super) fn search_switch(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if !self.searching || self.path_typed() {
            return None;
        }
        let words = [
            ("names", "Names", Searched::Names),
            ("inside", "Inside files", Searched::Inside),
        ];
        let words = words.into_iter().enumerate().map(|(ix, (id, label, is))| {
            let current = self.search.searched == is;
            let word = div()
                .id(id)
                .text_color(rgb(if current {
                    theme::now().text
                } else {
                    theme::now().dim
                }))
                .when(current, |d| d.font_weight(gpui::FontWeight::BOLD))
                .hover(|d| d.text_color(rgb(theme::now().text)))
                .child(label);
            self.search_button(word, ix, &self.switch_focus[ix], cx)
        });
        Some(
            div()
                .flex()
                .gap(px(ROW_GAP))
                .text_size(px(13.))
                .children(words),
        )
    }

    fn all_home_button(&self, cx: &mut Context<Self>) -> Option<Stateful<gpui::Div>> {
        search::offers_all_home(&self.inside_scope(), &home()).then(|| {
            let button = div()
                .id("all-home")
                .flex_shrink_0()
                .px(px(8.))
                .bg(rgb(theme::now().text))
                .text_color(rgb(theme::now().background))
                .hover(|d| {
                    d.bg(rgb(theme::now().accent))
                        .text_color(rgb(theme::now().on_accent))
                })
                .child("Search all of Home");
            self.search_button(button, 2, &self.all_home_focus, cx)
        })
    }

    /// Whether "Inside files" is over and has found nothing.
    fn inside_found_nothing(&self) -> bool {
        self.search.ready() && !self.search.looked.running && self.search.hits().is_empty()
    }

    /// The line over the results of "Inside files", and what it left out.
    fn inside_columns(&self) -> gpui::Div {
        let looked = self.search.looked;
        let files = self.search.hits().len();
        let line = search::inside_line(looked, self.search.matches(), files);
        let note = |text: String| div().px(px(ROW_LEFT)).truncate().child(text);
        div()
            .flex_shrink_0()
            .text_size(px(13.))
            .text_color(rgb(theme::now().dim))
            .children(line.map(|line| note(line).text_color(rgb(theme::now().text))))
            .children(search::inside_notes(looked).into_iter().map(note))
    }

    /// How high the rows of the results on show are.
    pub(super) fn result_height(&self) -> f32 {
        let inside = self.search.hits().first();
        if inside.is_some_and(|hit| hit.inside.is_some()) {
            INSIDE_ROW
        } else {
            ROW_HEIGHT
        }
    }

    /// How many entries the index holds, once it is loaded; for
    /// `--bench-search`.
    pub(crate) fn index_ready(&self) -> Option<usize> {
        let library = self.library()?;
        if library.indexing().is_some() {
            return None;
        }
        let shown = library.shown();
        (!shown.is_empty()).then(|| shown.iter().map(|index| index.len()).sum())
    }

    /// Types `letter` as the keyboard would. Returns the number of the query
    /// that asked for, if any; for `--bench-search`.
    pub(crate) fn bench_type(
        &mut self,
        letter: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let before = self.search.asked();
        self.type_into(window, cx, |line| line.insert(letter));
        let asked = self.search.asked();
        (self.searching && asked != before).then_some(asked)
    }

    /// Changes the typed line, starting or ending the search with it.
    fn type_into(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Line),
    ) {
        let before = self.search.line.text().to_string();
        change(&mut self.search.line);
        let text = self.search.line.text().to_string();
        if !self.searching {
            // A space alone starts nothing.
            if text.trim().is_empty() && self.search.line.marked().is_none() {
                self.search.clear();
                return;
            }
            self.searching = true;
            self.behind = None;
            // The results need the list.
            self.leave_wide(cx);
            self.close_settings(cx);
        }
        if text != before {
            if text.is_empty() {
                self.leave_search();
            } else {
                self.moved = false;
                self.walked = false;
                self.held = None;
                self.stop_live();
                self.search.ask();
                self.stop_inside();
                // The results need the list.
                self.leave_wide(cx);
                if self.search.inside() {
                    self.search_inside(window, cx);
                } else {
                    self.query(window, cx);
                }
            }
        }
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    /// Asks for the answer to the text as it is, off the UI thread.
    fn query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asked = self.search.asked();
        let text = self.search.line.text().to_string();
        let at = self.engine.begin();
        let (engine, library) = (self.engine.clone(), self.library());
        if search::is_path(&text) {
            // A folder on a slow disk must not hold up the queries.
            let run = cx.background_spawn(async move {
                let started = Instant::now();
                let mut found = search::folders_for(&text, &home());
                found.place();
                Some((found, None, started, Instant::now()))
            });
            return self.take_answer(asked, run, window, cx);
        }
        let run = self.queries.run(move || {
            let started = Instant::now();
            let Some(library) = library else {
                return Some((Found::default(), None, started, started));
            };
            // Read first: a build that ends meanwhile is asked once more.
            let indexing = library.indexing();
            let mut found = engine.run(&library.shown(), &text, at)?;
            found.place();
            Some((found, indexing, started, Instant::now()))
        });
        self.take_answer(asked, async move { run.await.flatten() }, window, cx);
    }

    /// Shows what query number `asked` answers, once it does.
    fn take_answer(
        &mut self,
        asked: u64,
        run: impl Future<Output = Option<Reply>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let Some((found, indexing, started, finished)) = run.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                // A live walk's results are not to be replaced.
                if this.live.is_some() || this.walked || !this.search.answer(asked, found) {
                    return;
                }
                this.indexing = indexing;
                this.answered = Some(Answered {
                    asked,
                    started,
                    finished,
                });
                // The first stays selected until another is chosen.
                if !this.moved {
                    this.search.cursor = 0;
                    this.search_scroll.scroll_to_item(0, ScrollStrategy::Top);
                }
                this.read_stats(cx);
                if indexing.is_some() {
                    this.ask_again(window, cx);
                }
                if let Some(how) = this.held.take() {
                    this.act(how, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// While the index is being built, results keep coming in.
    fn ask_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.waiting, true) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(AGAIN).await;
            this.update_in(cx, |this, window, cx| {
                this.waiting = false;
                if this.showing_results()
                    && this.indexing.is_some()
                    && !this.path_typed()
                    && !this.search.inside()
                {
                    this.query(window, cx);
                }
            })
        })
        .detach();
    }

    /// Reads the sizes and dates of the results, off the UI thread.
    fn read_stats(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.stating, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let next = this.update(cx, |this, _| {
                    let unread = this.search.unread(STATS);
                    this.stating = !unread.is_empty();
                    (this.search.asked(), unread)
                });
                let Ok((asked, unread)) = next else {
                    break;
                };
                if unread.is_empty() {
                    break;
                }
                let read = cx.background_spawn(async move {
                    let stats = unread
                        .into_iter()
                        .map(|(id, path)| (id, reader::meta(&path)));
                    stats.collect::<Vec<_>>()
                });
                let stats = read.await;
                let applied = this.update(cx, |this, cx| {
                    if this.search.stats(asked, stats) {
                        cx.notify();
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Walks the disk for the text, skipped folders included, and streams
    /// what it finds.
    fn walk_skipped(&mut self, cx: &mut Context<Self>) {
        self.stop_live();
        let stop = Arc::new(AtomicBool::new(false));
        self.live = Some(stop.clone());
        let asked = self.search.asked();
        let text = self.search.line.text().to_string();
        let library = self.library();
        let start = cx.background_spawn(async move {
            let (roots, mounts) = match library {
                Some(library) => library.live(&library::mount_table),
                None => library::live(&library::mount_table, &home(), None),
            };
            Live::new(roots, mounts, &text)
        });
        cx.spawn(async move |this, cx| {
            let mut live = start.await;
            while !stop.load(Ordering::Relaxed) {
                let step = cx.background_spawn(async move {
                    let batch = live.next();
                    (live, batch)
                });
                let (back, batch) = step.await;
                live = back;
                let done = batch.is_none();
                let applied = this.update(cx, |this, cx| {
                    // A cancelled walk is another's business.
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match batch {
                        Some(batch) if !batch.is_empty() => {
                            this.search.stream(asked, batch);
                            this.read_stats(cx);
                        }
                        Some(_) => return,
                        None => {
                            this.live = None;
                            this.walked = true;
                        }
                    }
                    cx.notify();
                });
                if done || applied.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Opens what Enter was pressed on.
    pub(super) fn act(&mut self, how: How, window: &mut Window, cx: &mut Context<Self>) {
        if how == How::Open && !self.path_typed() && self.enter_field(window, cx) {
            return;
        }
        // What is shown may still answer an older text.
        if !self.search.ready() {
            self.held = Some(how);
            return;
        }
        let selected = self.search.selected().map(|hit| hit.path.clone());
        let typed = (self.path_typed() && !self.moved)
            .then(|| search::expand(self.search.line.text(), &home()))
            .flatten();
        self.open_result(typed, selected, how, window, cx);
    }

    /// Opens `typed` if it leads somewhere, else the `selected` result, after
    /// seeing that it is still there.
    fn open_result(
        &mut self,
        typed: Option<PathBuf>,
        selected: Option<PathBuf>,
        how: How,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let asked = self.search.asked();
        let look = cx.background_spawn(async move {
            if let Some(typed) = typed
                && let Some(is_dir) = search::look(&typed)
            {
                return Some((typed, Some(is_dir)));
            }
            selected.map(|path| {
                let found = search::look(&path);
                (path, found)
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some((path, found)) = look.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                // The view has moved on.
                if !this.searching || this.search.asked() != asked {
                    return;
                }
                let Some(is_dir) = found else {
                    return this.drop_gone(path, cx);
                };
                let parent = path.parent().zip(path.file_name());
                match parent {
                    Some((folder, name)) if how == How::Folder => {
                        this.reveal(folder.to_path_buf(), Some(name.into()), window, cx);
                    }
                    _ if is_dir => this.change(window, cx, |tabs| tabs.navigate(path)),
                    _ => this.open_file(path, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn drop_gone(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let said = self.search.drop_result(&path);
        self.say(&said, cx);
        if let Some(library) = self.library() {
            cx.background_spawn(async move { library.forget(&path, &library::mount_table) })
                .detach();
        }
    }

    fn open_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let run = cx.background_spawn(async move { open::open(&path) });
        cx.spawn(async move |this, cx| {
            if let Err(reason) = run.await {
                this.update(cx, |this, cx| this.say(&reason, cx)).ok();
            }
        })
        .detach();
    }

    /// Opens the folder of a result in a new tab, staying in the search.
    fn open_behind(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((folder, name)) = path.parent().zip(path.file_name()) {
            self.tabs
                .open_in_background_at(folder.to_path_buf(), name.into());
            self.start_reads(window, cx);
            self.note_kept(cx);
            cx.notify();
        }
    }

    fn move_results(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.moved = true;
        let at = self.search.step(delta);
        self.search_scroll
            .scroll_to_item(at, ScrollStrategy::Nearest);
        self.stepped(cx);
        cx.notify();
    }

    fn complete_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.path_typed() || !self.search.ready() {
            return;
        }
        let folders: Vec<(PathBuf, bool)> = self
            .search
            .hits()
            .iter()
            .map(|hit| (hit.path.clone(), true))
            .collect();
        let text = self.search.line.text();
        if let Some(done) = search::complete(text, &folders, self.search.cursor) {
            self.type_into(window, cx, |line| line.set(&done));
        }
    }

    /// The keys of an open search. Returns false for those it leaves to the
    /// window or to the input method.
    pub(super) fn search_key(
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
        let results = self.showing_results();
        match (held.control, key) {
            (false, "escape") => {
                if self.live.is_some() {
                    // What it has found stays.
                    self.stop_live();
                    // With nothing found it may be asked for again.
                    self.walked = !self.search.hits().is_empty();
                } else {
                    self.leave_search();
                    window.notify_text_input_changed(&self.focus);
                }
                cx.notify();
            }
            (_, "left") => self.type_into(window, cx, |line| line.left(word, extend)),
            (_, "right") => self.type_into(window, cx, |line| line.right(word, extend)),
            (false, "home") => self.type_into(window, cx, |line| line.home(extend)),
            (false, "end") => self.type_into(window, cx, |line| line.end(extend)),
            (_, "backspace") => self.type_into(window, cx, |line| line.backspace(word)),
            (_, "delete") => self.type_into(window, cx, |line| line.delete(word)),
            (true, "a") => self.type_into(window, cx, Line::select_all),
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.type_into(window, cx, |line| line.insert(&text));
                }
            }
            (true, "c" | "x") => {
                let selected = self.search.line.selection();
                if !selected.is_empty() {
                    let text = self.search.line.text()[selected].to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if key == "x" {
                        self.type_into(window, cx, |line| line.insert(""));
                    }
                }
            }
            (false, "up") if results => self.move_results(-1, cx),
            (false, "down") if results => self.move_results(1, cx),
            (false, "pageup" | "pagedown") if results => {
                let height = self.search_scroll.0.borrow().base_handle.bounds();
                let row = self.result_height();
                let page = ((f32::from(height.size.height) / row) as isize - 1).max(1);
                self.move_results(if key == "pageup" { -page } else { page }, cx);
            }
            (false, "enter") if results => self.act(How::Open, window, cx),
            (true, "enter") if results => self.act(How::Folder, window, cx),
            (false, "tab") => self.complete_path(window, cx),
            _ => return false,
        }
        true
    }

    /// The line that typing goes to: a field of the "Rename" panel, the name
    /// of a new archive, a name being changed, else the title.
    fn typed(&self) -> &Line {
        let rename = self.files.rename.as_ref();
        self.rename_many_line()
            .or_else(|| self.pack_line())
            .unwrap_or_else(|| rename.map_or(&self.search.line, |rename| &rename.line))
    }

    /// Lets input methods and plain typing reach the title.
    pub(super) fn input_area(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let focus = self.focus.clone();
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let handler = ElementInputHandler::new(bounds, entity.clone());
                window.handle_input(&focus, handler, cx);
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    /// The title block: the folder's name, or what is being typed.
    pub(super) fn search_title(&self, cx: &mut Context<Self>) -> gpui::Div {
        let line = &self.search.line;
        let shown = if self.searching {
            div().child(title::field(
                title::Field {
                    text: line.text().to_string().into(),
                    hint: "Find anything".into(),
                    caret: line.cursor(),
                    selection: line.selection(),
                    marked: line.marked(),
                },
                title::FieldColors {
                    text: theme::now().text,
                    hint: theme::now().dim,
                    caret: theme::now().accent,
                    selection: theme::now().selected,
                },
            ))
        } else {
            let name = folder_name(self.tabs.active().path()).into();
            div().child(title::title(
                name,
                self.title_cache.clone(),
                theme::now().text,
            ))
        };
        shown
            .relative()
            .w_full()
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if !this.searching {
                        this.open_search(cx);
                    }
                }),
            )
            .child(self.input_area(cx))
    }

    /// What stands where the breadcrumbs are while results show.
    pub(super) fn search_crumbs(&self, cx: &mut Context<Self>) -> gpui::Div {
        if self.search.inside() {
            let folder = search::told_folder(&self.inside_scope(), &home());
            // With nothing found the button stands under the words for that.
            let button = (!self.inside_found_nothing())
                .then(|| self.all_home_button(cx))
                .flatten();
            return div()
                .min_h(px(20.))
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .text_size(px(13.))
                .text_color(rgb(theme::now().dim))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("Inside files in {folder}")),
                )
                .children(button);
        }
        let path = self.path_typed();
        let count = self
            .search
            .ready()
            .then(|| search::count_text(self.search.total));
        div()
            .min_h(px(20.))
            .flex()
            .gap(px(ROW_GAP))
            .text_size(px(13.))
            .text_color(rgb(theme::now().dim))
            .child(
                div()
                    .flex_1()
                    .child(if path { "Go to a folder" } else { "Everywhere" }),
            )
            .children(count.map(|count| {
                div()
                    .id("count")
                    .flex_shrink_0()
                    .when(!path, |d| {
                        d.tooltip(|_, cx| cx.new(|_| DragName(search::SKIPPED.into())).into())
                    })
                    .child(count)
            }))
    }

    /// The column names over the results, and what there is to know of them.
    pub(super) fn search_columns(&self) -> gpui::Div {
        if self.search.inside() {
            return self.inside_columns();
        }
        let guess = self.search.guess.as_ref().map(|guess| {
            format!(
                "Showing results for {}",
                guess.replace(char::is_control, " ")
            )
        });
        let indexing = self.indexing.filter(|_| !self.path_typed()).map(|count| {
            let count = listing::group(count);
            format!("still indexing, {count} files")
        });
        let walking = self
            .live
            .is_some()
            .then(|| "Searching skipped folders, Esc stops".to_string());
        let note = |text: String| {
            div()
                .px(px(ROW_LEFT))
                .text_color(rgb(theme::now().text))
                .truncate()
                .child(text)
        };
        div()
            .flex_shrink_0()
            .text_size(px(13.))
            .text_color(rgb(theme::now().dim))
            .children([guess, indexing, walking].into_iter().flatten().map(note))
            // No names over an empty list.
            .children((!self.search.hits().is_empty()).then(|| {
                div()
                    .h(px(30.))
                    .pl(px(ROW_LEFT))
                    .pr(px(ROW_RIGHT))
                    .flex()
                    .items_center()
                    .gap(px(ROW_GAP))
                    .child(div().flex_1().child("Name"))
                    .child(div().w(px(SIZE_COLUMN)).flex().justify_end().child("Size"))
                    .child(div().w(px(PLACE_COLUMN)).child("Folder"))
            }))
    }

    /// What is said when there is no result to list.
    fn nothing_found(&self, cx: &mut Context<Self>) -> gpui::Div {
        let note = div()
            .px(px(ROW_LEFT))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(12.))
            .text_color(rgb(theme::now().dim));
        if self.search.inside() {
            if !self.inside_found_nothing() {
                return note;
            }
            return note
                .child("No file here has that text.")
                .children(self.all_home_button(cx));
        }
        if !self.search.ready() || self.live.is_some() {
            return note;
        }
        if self.path_typed() {
            return note.child("No folder starts with that.");
        }
        if self.walked {
            return note.child("Nothing has that name, in skipped folders either.");
        }
        note.child("Nothing has that name.")
            .child(
                div()
                    .id("walk-skipped")
                    .px(px(14.))
                    .py(px(8.))
                    .bg(rgb(theme::now().text))
                    .text_color(rgb(theme::now().background))
                    .hover(|d| {
                        d.bg(rgb(theme::now().accent))
                            .text_color(rgb(theme::now().on_accent))
                    })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.walk_skipped(cx)),
                    )
                    .child("Search skipped folders too"),
            )
            .child(div().text_size(px(13.)).child(
                "Not searched: what is in hidden folders, node_modules, build folders, \
                     virtual environments, caches and the trash.",
            ))
    }

    pub(super) fn results(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let hits = self.search.hits().clone();
        if hits.is_empty() {
            return self.nothing_found(cx).into_any_element();
        }
        uniform_list(
            "results",
            hits.len(),
            cx.processor(move |this: &mut Self, range: Range<usize>, window, cx| {
                // The list also asks for its first row alone, to measure it.
                if range != (0..1) || hits.len() == 1 {
                    this.result_pictures(&hits[range.clone()], window, cx);
                }
                let now = SystemTime::now().duration_since(UNIX_EPOCH).ok();
                let now = now.and_then(|now| Date::local(now.as_secs() as i64));
                range
                    .map(|ix| match &hits[ix].inside {
                        Some(found) => this
                            .inside_result(ix, &hits[ix], found, window, cx)
                            .into_any_element(),
                        None => this
                            .result(ix, &hits[ix], now, window, cx)
                            .into_any_element(),
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.search_scroll)
        .size_full()
        .into_any_element()
    }

    /// Asks for the miniatures of the pictures and folders among the results
    /// on screen.
    fn result_pictures(&mut self, hits: &[Hit], window: &mut Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let wanted = hits
            .iter()
            .filter(|hit| {
                let row = &hit.row;
                row.stat == Stat::Done && Mini::has_miniature(row)
            })
            .map(|hit| Wanted {
                path: hit.path.clone(),
                len: if hit.row.is_dir {
                    hit.row.modified.unwrap_or(0) as u64
                } else {
                    hit.row.size
                },
                size: (device(MINI.0), device(MINI.1)),
                picture: !hit.row.is_dir,
            })
            .collect();
        self.want_miniatures(wanted, window, cx);
    }

    fn result(
        &self,
        ix: usize,
        hit: &Hit,
        now: Option<Date>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let row = &hit.row;
        let selected = ix == self.search.cursor;
        let kind = Mini::of(row);
        let preview = Mini::has_miniature(row)
            .then(|| self.row_previews.get(&hit.path))
            .flatten();
        let mini = match preview {
            Some(Content::Picture(picture)) => kind.view(Some(picture), selected),
            Some(Content::Number) if kind == Mini::Picture => Mini::Other.view(None, selected),
            _ => kind.view(None, selected),
        };
        let size = match row.stat {
            Stat::Done if !row.is_dir => listing::format_size(row.size),
            _ => String::new(),
        };
        // Sized and dated rows tell their date in the folder's tooltip.
        let date = row
            .modified
            .and_then(Date::local)
            .zip(now)
            .map(|(then, now)| listing::format_date(then, now));
        let room =
            COLUMN - ROW_LEFT - ROW_RIGHT - MINI.0 - 3.0 * ROW_GAP - SIZE_COLUMN - PLACE_COLUMN;
        let face = if row.is_dir {
            font("Spine Text").bold()
        } else {
            font("Spine Text")
        };
        let name = row.name.replace(char::is_control, " ");
        let matched = if self.path_typed() {
            Vec::new()
        } else {
            search::matched(&name, self.search.line.text(), self.search.guess.as_deref())
        };
        let (shown, marks) = listing::cut_name(&name, &matched, room, |text| {
            line_width(window, &face, ROW_TEXT, text)
        });
        let shown: SharedString = shown.into();
        let underline = HighlightStyle {
            underline: Some(UnderlineStyle {
                thickness: px(2.),
                color: Some(
                    rgb(if selected {
                        theme::now().on_accent
                    } else {
                        theme::now().accent
                    })
                    .into(),
                ),
                wavy: false,
            }),
            ..Default::default()
        };
        let marks = marks.into_iter().map(|range| (range, underline));
        let folder = hit.path.parent().unwrap_or(Path::new("/"));
        let full: SharedString = match date {
            Some(date) => format!("{}, changed {date}", folder.display()),
            None => folder.display().to_string(),
        }
        .replace(char::is_control, " ")
        .into();
        let plain = font("Spine Text");
        let place = hit.place.fit(PLACE_COLUMN, |text| {
            let text = text.replace(char::is_control, " ");
            line_width(window, &plain, PLACE_TEXT, &text)
        });
        let place = place.replace(char::is_control, " ");
        result_row(hit, selected, ROW_HEIGHT, cx)
            .items_center()
            .child(mini)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(row.is_dir, |d| d.font_weight(gpui::FontWeight::BOLD))
                    .child(StyledText::new(shown).with_highlights(marks)),
            )
            .child(cell(SIZE_COLUMN, selected).child(size))
            .child(
                div()
                    .id("folder")
                    .w(px(PLACE_COLUMN))
                    .flex_shrink_0()
                    .text_size(px(PLACE_TEXT))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .when(!selected, |d| d.text_color(rgb(theme::now().dim)))
                    .tooltip(move |_, cx| cx.new(|_| DragName(full.clone())).into())
                    .child(place),
            )
    }

    /// A result of "Inside files": its name, its folder, the line found with
    /// the words marked, and how many places it has.
    fn inside_result(
        &self,
        ix: usize,
        hit: &Hit,
        found: &InsideLine,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        /// The widest a name is beside its folder.
        const NAME: f32 = 250.0;
        let row = &hit.row;
        let selected = ix == self.search.cursor;
        let kind = Mini::of(row);
        let preview = Mini::has_miniature(row)
            .then(|| self.row_previews.get(&hit.path))
            .flatten();
        let mini = match preview {
            Some(Content::Picture(picture)) => kind.view(Some(picture), selected),
            _ => kind.view(None, selected),
        };
        let face = font("Spine Text").bold();
        let name = row.name.replace(char::is_control, " ");
        let (name, _) = listing::cut_name(&name, &[], NAME, |text| {
            line_width(window, &face, ROW_TEXT, text)
        });
        let folder = hit.path.parent().unwrap_or(Path::new("/"));
        let folder = search::told_folder(folder, &home());
        let (line, marks) = search::shown_line(&found.text, &found.marks);
        let marked = HighlightStyle {
            background_color: Some(rgb(theme::now().selected).into()),
            color: Some(rgb(theme::now().text).into()),
            ..Default::default()
        };
        let marks = marks.into_iter().map(|range| (range, marked));
        let dim = |d: gpui::Div| d.when(!selected, |d| d.text_color(rgb(theme::now().dim)));
        result_row(hit, selected, INSIDE_ROW, cx)
            .items_center()
            .child(mini)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(ROW_GAP))
                            .whitespace_nowrap()
                            .child(div().font_weight(gpui::FontWeight::BOLD).child(name))
                            .child(
                                dim(div())
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(PLACE_TEXT))
                                    .child(folder),
                            ),
                    )
                    .child(
                        dim(div())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(StyledText::new(line).with_highlights(marks)),
                    ),
            )
            .child(div().flex_shrink_0().child(listing::group(found.count)))
    }

    /// Where the mosaic is to show the selected result, a folder.
    pub(super) fn result_mosaic(&mut self) {
        let path = self.path_typed();
        // Until the first answer, the stage stays as it is.
        if !path && !self.search.ready() && self.search.hits().is_empty() {
            return;
        }
        let selected = self.search.selected().filter(|hit| hit.row.is_dir);
        // A typed folder is opened itself, a selected one looked at from the
        // folder it is in.
        let (folder, of_result) = if path {
            let of_result = self.search.ready() && selected.is_some();
            (self.search.path_stage(&home()), of_result)
        } else {
            (selected.map(|hit| hit.path.clone()), true)
        };
        let key = folder.map(|folder| {
            let within = folder.parent().zip(folder.file_name());
            let (open, selected) = match within.filter(|_| of_result) {
                Some((open, name)) => (open.to_path_buf(), Some(name.into())),
                None => (folder, None),
            };
            mosaic::Key {
                open,
                selected,
                hidden: false,
                revision: self.changes,
            }
        });
        // Never another folder's mosaic under a typed path.
        if path
            && let Some(key) = &key
            && self
                .mosaic
                .as_ref()
                .is_some_and(|(base, _)| *base != key.path())
        {
            self.mosaic = None;
            self.scanned = None;
        }
        match key {
            Some(key) => {
                self.mosaic_on = true;
                self.scan_wanted = Some(key);
            }
            None => {
                self.mosaic_on = false;
                self.scan_wanted = None;
                self.scanned = None;
                self.mosaic = None;
            }
        }
    }
}

/// The row of a result, with what its presses do.
fn result_row(
    hit: &Hit,
    selected: bool,
    height: f32,
    cx: &mut Context<Shell>,
) -> Stateful<gpui::Div> {
    let (click, behind) = (hit.path.clone(), hit.path.clone());
    let menu = hit.path.clone();
    div()
        .id(("hit", hit.row.id as usize))
        .w_full()
        .h(px(height))
        .pl(px(ROW_LEFT))
        .pr(px(ROW_RIGHT))
        .flex()
        .gap(px(ROW_GAP))
        .when(selected, |d| {
            d.bg(rgb(theme::now().accent))
                .text_color(rgb(theme::now().on_accent))
        })
        .when(!selected, |d| d.hover(|d| d.bg(rgb(theme::now().raised))))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                // The results may have changed since this row was drawn.
                let hits = this.search.hits();
                let Some(ix) = hits.iter().position(|hit| hit.path == click) else {
                    return;
                };
                this.close_settings(cx);
                this.search.cursor = ix;
                this.moved = true;
                if event.click_count == 2 {
                    this.open_result(None, Some(click.clone()), How::Open, window, cx);
                }
                cx.notify();
            }),
        )
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, _, window, cx| this.open_behind(&behind, window, cx)),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                let at = event.position;
                this.menu_on_result(&menu, (f32::from(at.x), f32::from(at.y)), cx);
            }),
        )
}

impl EntityInputHandler for Shell {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        // A password is never read back.
        if self.field_focused(window) {
            return None;
        }
        let line = self.typed();
        let range = line.byte_range(range);
        adjusted.replace(line.to_utf16(range.clone()));
        Some(line.text()[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if self.field_focused(window) {
            return None;
        }
        let line = self.typed();
        let selection = line.selection();
        Some(UTF16Selection {
            reversed: line.cursor() < selection.end,
            range: line.to_utf16(selection),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.field_focused(window) {
            return;
        }
        if self.renaming() {
            self.edit_rename_many(window, cx, |line| line.select(range));
        } else if self.packing() {
            self.edit_pack(window, cx, |line| line.select(range));
        } else {
            match &mut self.files.rename {
                Some(rename) => rename.line.select(range),
                None => self.search.line.select(range),
            }
        }
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.field_focused(window) {
            return None;
        }
        let line = self.typed();
        line.marked().map(|marked| line.to_utf16(marked))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.field_focused(window) {
            return self.edit_password(window, cx, Line::unmark);
        }
        if self.renaming() {
            return self.edit_rename_many(window, cx, Line::unmark);
        }
        if self.packing() {
            return self.edit_pack(window, cx, Line::unmark);
        }
        match &mut self.files.rename {
            Some(rename) => rename.line.unmark(),
            None => self.search.line.unmark(),
        }
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // No typing goes anywhere while these fill the column, or under the menu.
        if self.choosing() || self.in_trash() || self.menu.is_some() {
            return;
        }
        if self.field_focused(window) {
            return self.edit_password(window, cx, |line| line.replace(range, text));
        }
        if self.renaming() {
            return self.edit_rename_many(window, cx, |line| line.replace(range, text));
        }
        if self.packing() {
            return self.edit_pack(window, cx, |line| line.replace(range, text));
        }
        if self.files.rename.is_some() {
            return self.edit_name(window, cx, |line| line.replace(range, text));
        }
        self.type_into(window, cx, |line| line.replace(range, text));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing() || self.in_trash() || self.menu.is_some() {
            return;
        }
        if self.field_focused(window) {
            return self.edit_password(window, cx, |line| line.mark(range, text, selected));
        }
        if self.renaming() {
            return self.edit_rename_many(window, cx, |line| line.mark(range, text, selected));
        }
        if self.packing() {
            return self.edit_pack(window, cx, |line| line.mark(range, text, selected));
        }
        if self.files.rename.is_some() {
            return self.edit_name(window, cx, |line| line.mark(range, text, selected));
        }
        self.type_into(window, cx, |line| line.mark(range, text, selected));
    }

    // Off in the password field: on Wayland no input method then takes part,
    // so none remembers it. Typed keys still arrive.
    fn accepts_text_input(&self, window: &mut Window, _: &mut Context<Self>) -> bool {
        !self.field_focused(window)
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
