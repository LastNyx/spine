//! The password field above the contents of a locked ZIP. `Field` and the
//! words have no GPUI types; what is below them draws and drives it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use gpui::{
    ClickEvent, ClipboardItem, Context, ElementInputHandler, FontWeight, Modifiers, MouseButton,
    MouseDownEvent, Task, Window, canvas, div, prelude::*, px, rgb,
};

use super::{Shell, files, folder_name};
use crate::ops::unpack::{self, Lock, Secret};
use crate::sandbox::Cancel;
use crate::search::Line;
use crate::{archive, jobs, listing, theme};

const NOT_SAVED: &str = "Spine does not save the password.";
const NAMES_LOCKED: &str = "The names inside are locked too.";
/// What an archive's header takes, and what each further line adds to it.
const PLAIN_HEAD: f32 = 124.0;
const FIELD_HEAD: f32 = 232.0;
const SENTENCE: f32 = 40.0;

/// What came of the press, for the archive on show.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Outcome {
    Opened,
    /// The sentence that goes below the field.
    Wrong(&'static str),
    /// Told in the report as other steps are.
    Failed,
}

type Answer = Arc<Mutex<Option<Outcome>>>;

/// The field and what it is for. It has no `Debug` or `Clone`, and what was
/// typed is overwritten when it goes: with another file, its tab or its window.
pub(super) struct Field {
    visit: u64,
    /// The archives picked, which all get the password.
    picks: Vec<PathBuf>,
    /// The locked one on show.
    path: PathBuf,
    len: u64,
    line: Line,
    shown: bool,
    wrong: Option<&'static str>,
    answer: Option<Answer>,
    /// To take the keyboard as soon as it is on screen.
    pub(super) wants_keys: bool,
}

impl Drop for Field {
    fn drop(&mut self) {
        self.line.wipe();
    }
}

impl Field {
    pub(super) fn new(visit: u64, picks: Vec<PathBuf>, path: PathBuf, len: u64) -> Field {
        Field {
            visit,
            picks,
            path,
            len,
            line: Line::roomy(),
            shown: false,
            wrong: None,
            answer: None,
            wants_keys: false,
        }
    }

    pub(super) fn several(&self) -> bool {
        self.picks.len() > 1
    }

    /// Whether it is still for what is picked: `selected` of one file, else
    /// all of `picked`, in the tab visit it was made in.
    pub(super) fn stays(&self, visit: u64, selected: Option<&Path>, picked: &[PathBuf]) -> bool {
        if visit != self.visit {
            return false;
        }
        if self.several() {
            picked.len() == self.picks.len() && picked.iter().all(|path| self.picks.contains(path))
        } else {
            selected == Some(self.path.as_path())
        }
    }

    /// Types, takes away or moves. The first letter takes the sentence away.
    pub(super) fn edit(&mut self, change: impl FnOnce(&mut Line)) {
        let before = self.line.text().len();
        let selected = !self.line.selection().is_empty();
        change(&mut self.line);
        // A letter typed over the whole selection may leave the length as it was.
        if self.line.text().len() != before || (selected && self.line.selection().is_empty()) {
            self.wrong = None;
        }
    }

    /// While a press is still being worked on.
    fn busy(&self) -> bool {
        // The step holds the other end until it is over or thrown away.
        self.answer
            .as_ref()
            .is_some_and(|answer| Arc::strong_count(answer) > 1)
    }

    /// Whether "Extract here" is on.
    pub(super) fn ready(&self) -> bool {
        !self.line.text().is_empty() && !self.busy()
    }

    /// The password for the steps, and where the one of the archive on show
    /// answers; `None` while the button is off.
    fn press(&mut self) -> Option<(Secret, Answer)> {
        if !self.ready() {
            return None;
        }
        let Some(secret) = Secret::new(self.line.text().to_string()) else {
            self.answered(Outcome::Wrong(unpack::WRONG));
            return None;
        };
        self.wrong = None;
        let answer = Answer::default();
        self.answer = Some(answer.clone());
        Some((secret, answer))
    }

    fn answered(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Opened => {
                self.line.wipe();
                self.wrong = None;
            }
            Outcome::Wrong(sentence) => {
                self.wrong = Some(sentence);
                self.line.select_all();
            }
            Outcome::Failed => {}
        }
    }

    /// Takes the answer of the step, if it has come.
    pub(super) fn hear(&mut self) {
        let outcome = self
            .answer
            .as_ref()
            .and_then(|answer| answer.lock().unwrap_or_else(PoisonError::into_inner).take());
        if let Some(outcome) = outcome {
            self.answered(outcome);
        }
    }

    /// Copy and cut are off while dots are shown.
    pub(super) fn copied(&self) -> Option<String> {
        let selected = self.line.selection();
        (self.shown && !selected.is_empty()).then(|| self.line.text()[selected].to_string())
    }

    /// The line as it is drawn: the text, or a dot for each letter.
    fn drawn(&self) -> Line {
        let text = self.line.text();
        let mut drawn = Line::default();
        let dots = |to: usize| text[..to].chars().count();
        let selection = self.line.selection();
        let cursor = self.line.cursor();
        let anchor = if cursor == selection.start {
            selection.end
        } else {
            selection.start
        };
        if self.shown {
            drawn.set(text);
            let units = |to: usize| self.line.to_utf16(to..to).start;
            drawn.select(units(anchor)..units(cursor));
        } else {
            drawn.set(&"•".repeat(text.chars().count()));
            drawn.select(dots(anchor)..dots(cursor));
        }
        drawn
    }

    /// How high the header with the field is.
    fn head(&self, names_locked: bool) -> f32 {
        let more = [self.wrong.is_some(), self.several(), names_locked];
        FIELD_HEAD + SENTENCE * more.into_iter().filter(|&on| on).count() as f32
    }
}

/// What stands below the name of a locked ZIP.
fn needs_line(packed: u64) -> String {
    format!(
        "{} packed. It needs a password.",
        listing::format_size(packed)
    )
}

fn several_line(count: usize) -> String {
    format!(
        "Used for all {} archives. One that needs another password is left out and named.",
        listing::group(count)
    )
}

/// What the step of the archive on show tells the field. A wrong password is
/// said there, and taken out of `said` unless one of `several` must be named.
fn outcome(said: &mut Option<String>, made: bool, several: bool) -> Outcome {
    if made {
        return Outcome::Opened;
    }
    let sentence = [unpack::DAMAGED, unpack::WRONG]
        .into_iter()
        .find(|sentence| said.as_ref().is_some_and(|said| said.contains(sentence)));
    match sentence {
        Some(sentence) => {
            if !several {
                *said = None;
            }
            Outcome::Wrong(sentence)
        }
        None => Outcome::Failed,
    }
}

/// Who a key is for, as far as the password field goes.
#[derive(Debug, PartialEq)]
pub(super) enum FieldKey {
    Field,
    /// Back to the list.
    Back,
    /// No one's.
    Nothing,
    /// The field has not got the keyboard.
    Elsewhere,
}

/// While a new listing has the field off the stage (`relisted`), the keyboard
/// is still with it: no key may reach the list or the files.
pub(super) fn field_key(key: &str, focused: bool, shown: bool, relisted: bool) -> FieldKey {
    match () {
        _ if !focused => FieldKey::Elsewhere,
        _ if shown => FieldKey::Field,
        _ if !relisted => FieldKey::Elsewhere,
        _ if key == "escape" => FieldKey::Back,
        _ => FieldKey::Nothing,
    }
}

/// What Enter does with an archive while the stage is hidden.
#[derive(Debug, PartialEq)]
enum Entered {
    /// To the password field.
    Field,
    /// In the other program, as any file.
    Open,
    Nothing,
}

/// `moved` if the folder or the selection changed while the lock was looked up.
fn entered(locked: bool, moved: bool) -> Entered {
    match (moved, locked) {
        (true, _) => Entered::Nothing,
        (false, true) => Entered::Field,
        (false, false) => Entered::Open,
    }
}

/// The first locked ZIP among `paths` and its size, looked up off the UI thread.
fn find_locked(paths: Vec<PathBuf>, cx: &Context<Shell>) -> Task<Option<(PathBuf, u64)>> {
    cx.background_spawn(async move {
        let cancel = Cancel::default();
        paths
            .into_iter()
            // A 7z or RAR is not tried here: unpacking says why it stays.
            .find(|path| {
                Lock::foreign(path).is_none() && unpack::lock_of(path, &cancel) == Some(Lock::Zip)
            })
            .map(|locked| {
                let len = std::fs::metadata(&locked).map_or(0, |meta| meta.len());
                (locked, len)
            })
    })
}

/// How high the header of an archive on the stage is.
pub(super) fn head_height(field: Option<&Field>, lock: Option<Lock>, names_locked: bool) -> f32 {
    match (lock, field) {
        (Some(Lock::Zip), Some(field)) => field.head(names_locked),
        (Some(_), _) if names_locked => PLAIN_HEAD + SENTENCE,
        _ => PLAIN_HEAD,
    }
}

impl Shell {
    /// Whether nothing else has the stage's place or the keyboard.
    pub(super) fn stage_free(&self) -> bool {
        !self.stage_hidden()
            && !self.settings_open()
            && !self.packing()
            && !self.rebuilding()
            && !self.duplicating()
            && !self.renaming()
            && !self.choosing()
            && self.files.rename.is_none()
            && !self.asking_to_close()
    }

    pub(super) fn field_shown(&self) -> bool {
        self.password.as_ref().is_some_and(|field| {
            let listed = self
                .stage
                .archived()
                .is_some_and(|(_, archived)| archived.lock == Some(Lock::Zip));
            (field.several() || listed) && self.stage_free()
        })
    }

    pub(super) fn field_focused(&self, window: &Window) -> bool {
        self.password.is_some() && self.password_focus.is_focused(window)
    }

    /// What Tab goes through: the buttons above the map in Sizes, then those on
    /// the stage.
    pub(super) fn stage_stops(&self) -> Vec<gpui::FocusHandle> {
        let stage = if self.field_shown() {
            let mut stops = vec![self.password_focus.clone(), self.show_focus.clone()];
            if self.password.as_ref().is_some_and(Field::ready) {
                stops.push(self.extract_focus.clone());
            }
            stops
        } else if self.archive_button_shown() {
            vec![self.extract_focus.clone()]
        } else {
            Vec::new()
        };
        self.with_line_stops(stage)
    }

    /// The file the selection or the search results are on.
    fn picked_one(&self) -> Option<PathBuf> {
        if self.showing_results() {
            return self.search.selected().map(|hit| hit.path.clone());
        }
        let tab = self.tabs.active();
        tab.selected_name().map(|name| tab.path().join(name))
    }

    /// Makes, keeps or empties the field after what is picked, and hands the
    /// keyboard back to the list once it is gone.
    pub(super) fn sync_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visit = self.tabs.active().visit();
        let selected = self.picked_one();
        let picked = match &self.password {
            Some(field) if field.several() => {
                let files = self.selected_files();
                files.into_iter().map(|item| item.path).collect()
            }
            _ => Vec::new(),
        };
        if let Some(field) = &mut self.password {
            field.hear();
            if !field.stays(visit, selected.as_deref(), &picked) {
                self.password = None;
            }
        }
        if self.password.is_none()
            && let Some((file, archived)) = self.stage.archived()
            && archived.lock == Some(Lock::Zip)
            && selected.as_ref() == Some(&file.path)
        {
            let picks = vec![file.path.clone()];
            self.password = Some(Field::new(visit, picks, file.path.clone(), file.len));
        }
        let shown = self.field_shown();
        if shown
            && let Some(field) = &mut self.password
            && std::mem::take(&mut field.wants_keys)
        {
            window.focus(&self.password_focus, cx);
        }
        let held = self.password_focus.is_focused(window) || self.show_focus.is_focused(window);
        if !shown && !self.field_relisted() && held {
            window.focus(&self.focus, cx);
        }
    }

    /// A new listing of the same archive takes the field off the stage for a
    /// moment; the keyboard stays with it.
    pub(super) fn field_relisted(&self) -> bool {
        self.password.as_ref().is_some_and(|field| {
            self.stage_free() && !field.several() && self.stage.awaits(&field.path)
        })
    }

    /// Enter on a locked ZIP that is on the stage goes to its field.
    pub(super) fn enter_field(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // The grid and Sizes may have the stage's place.
        if !self.searching && self.stage_hidden() {
            return self.enter_hidden(window, cx);
        }
        // Nothing yet while the listing is on its way: whether it is locked is
        // not known, and another program would ask for the password itself.
        let coming = self.stage_free()
            && self.picked_one().is_some_and(|path| {
                // One file: the stage looks into no folder and no several.
                let one = if self.showing_results() {
                    self.search.selected().is_some_and(|hit| !hit.row.is_dir)
                } else {
                    matches!(&self.selected_files()[..], [item] if !item.is_dir)
                };
                one && archive::is_archive(&path) && self.stage.awaits(&path)
            });
        if coming {
            return true;
        }
        let on_it = self.field_shown()
            && self.password.as_ref().is_some_and(|field| {
                !field.several() && Some(&field.path) == self.picked_one().as_ref()
            });
        if on_it {
            window.focus(&self.password_focus, cx);
            cx.notify();
        }
        on_it
    }

    /// "Extract here" in the menu: a locked ZIP among `paths` asks for its
    /// password first.
    pub(super) fn extract_picks(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visit = self.tabs.active().visit();
        let look = find_locked(paths.clone(), cx);
        cx.spawn_in(window, async move |this, cx| {
            let locked = look.await;
            this.update_in(cx, |this, window, cx| {
                if this.tabs.active().visit() != visit {
                    return;
                }
                let Some((path, len)) = locked else {
                    return this.unpack_paths(&paths, window, cx);
                };
                this.ask_password(paths, path, len, cx);
            })
        })
        .detach();
    }

    /// Widens the stage if it is hidden and puts the keyboard in the field for
    /// `path`, the locked one of `picks`.
    fn ask_password(
        &mut self,
        picks: Vec<PathBuf>,
        path: PathBuf,
        len: u64,
        cx: &mut Context<Self>,
    ) {
        self.close_settings(cx);
        // The grid may have the stage's place.
        if self.stage_hidden() {
            self.switch_wide(cx);
        }
        // What was typed for the same picks stays.
        let same = self
            .password
            .as_ref()
            .is_some_and(|field| field.picks == picks);
        if !same {
            let visit = self.tabs.active().visit();
            self.password = Some(Field::new(visit, picks, path, len));
        }
        if let Some(field) = &mut self.password {
            field.wants_keys = true;
        }
        cx.notify();
    }

    /// Enter on one archive while the stage is hidden: a locked ZIP asks for
    /// its password, any other opens as ever. False if it is no archive.
    fn enter_hidden(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.picked_one().filter(|path| {
            matches!(&self.selected_files()[..], [item] if !item.is_dir && item.path == *path)
                && archive::is_archive(path)
        }) else {
            return false;
        };
        let visit = self.tabs.active().visit();
        let look = find_locked(vec![path.clone()], cx);
        cx.spawn_in(window, async move |this, cx| {
            let locked = look.await;
            this.update_in(cx, |this, window, cx| {
                let moved = this.tabs.active().visit() != visit
                    || this.picked_one().as_ref() != Some(&path)
                    || this.selected_files().len() != 1;
                match (entered(locked.is_some(), moved), locked) {
                    (Entered::Field, Some((path, len))) => {
                        this.ask_password(vec![path.clone()], path, len, cx);
                    }
                    (Entered::Open, _) => this.open_cursor(window, cx),
                    _ => {}
                }
            })
        })
        .detach();
        true
    }

    pub(super) fn edit_password(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Line),
    ) {
        if let Some(field) = &mut self.password {
            field.edit(change);
            window.notify_text_input_changed(&self.password_focus);
            cx.notify();
        }
    }

    /// Enter in the field, or its button.
    fn press_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.field_shown() {
            return;
        }
        let Some(field) = &mut self.password else {
            return;
        };
        let pressed = field.press();
        // Also from the button, whose click took the keyboard to the list: what
        // is typed after a wrong one must not start a search.
        window.focus(&self.password_focus, cx);
        cx.notify();
        let Some((secret, answer)) = pressed else {
            return;
        };
        let (paths, own, several) = (field.picks.clone(), field.path.clone(), field.several());
        let Some(first) = paths.first() else {
            return;
        };
        let lane = jobs::drive_of(first, &self.files.mounts);
        let secret = Arc::new(secret);
        for path in paths {
            let title = format!(
                "Extracting {}",
                folder_name(&path).replace(char::is_control, " ")
            );
            let secret = secret.clone();
            let answer = (path == own).then(|| answer.clone());
            self.queue(
                lane.clone(),
                title,
                None,
                false,
                window,
                cx,
                move |history, control| {
                    let mut done = jobs::unpack_locked(history, &path, &secret, several, control);
                    if let Some(answer) = answer {
                        let made = done.made.is_some();
                        let outcome = outcome(&mut done.said, made, several);
                        *answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
                    }
                    done
                },
            );
        }
    }

    /// Every key while the field has the keyboard. False leaves it to be
    /// typed; nothing reaches the list, the search or the files.
    pub(super) fn password_key(
        &mut self,
        key: &str,
        typed: bool,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (word, extend) = (held.control, held.shift);
        if held.alt || held.platform {
            return true;
        }
        match (held.control, key) {
            (false, "escape") => window.focus(&self.focus, cx),
            (false, "enter") => {
                if !repeated {
                    self.press_password(window, cx);
                }
            }
            (false, "tab") => {
                if !repeated {
                    self.tab_stage(extend, window, cx);
                }
            }
            (_, "left") => self.edit_password(window, cx, |line| line.left(word, extend)),
            (_, "right") => self.edit_password(window, cx, |line| line.right(word, extend)),
            (false, "home") => self.edit_password(window, cx, |line| line.home(extend)),
            (false, "end") => self.edit_password(window, cx, |line| line.end(extend)),
            (_, "backspace") => self.edit_password(window, cx, |line| line.backspace(word)),
            (_, "delete") => self.edit_password(window, cx, |line| line.delete(word)),
            (true, "a") => self.edit_password(window, cx, Line::select_all),
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    let text = text.trim_end_matches(['\n', '\r']);
                    self.edit_password(window, cx, |line| line.insert(text));
                }
            }
            (true, "c" | "x") => {
                if let Some(text) = self.password.as_ref().and_then(Field::copied) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if key == "x" {
                        self.edit_password(window, cx, |line| line.insert(""));
                    }
                }
            }
            (false, _) => return !typed,
            (true, _) => {}
        }
        true
    }

    /// Tab from one stop of the stage to the next, then back to the list.
    pub(super) fn tab_stage(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let stops = self.stage_stops();
        let on = stops.iter().position(|stop| stop.is_focused(window));
        let next = crate::search::next_button(on, stops.len(), back);
        let next = next.map_or(&self.focus, |next| &stops[next]);
        window.focus(next, cx);
        cx.notify();
    }

    /// The header of a locked archive: the field for a ZIP, else only why it
    /// stays shut.
    pub(super) fn locked_head(
        &self,
        path: &Path,
        len: u64,
        lock: Lock,
        names_locked: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let dim = rgb(theme::now().dim);
        let name = folder_name(path).replace(char::is_control, " ");
        let line = |text: String| {
            div()
                .w_full()
                .mt(px(4.))
                .text_size(px(13.))
                .line_height(px(18.))
                .text_color(dim)
                .child(text)
        };
        let head = div()
            .flex_shrink_0()
            .w_full()
            .h(px(head_height(
                self.password.as_ref(),
                Some(lock),
                names_locked,
            )))
            .px(px(28.))
            .pt(px(20.))
            .flex()
            .flex_col()
            .items_start()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_size(px(22.))
                    .line_height(px(28.))
                    .font_weight(FontWeight::BOLD)
                    .child(name),
            );
        if let Some(refusal) = lock.refusal() {
            return head
                .child(line(format!("{} packed.", listing::format_size(len))))
                .child(line(refusal.into()).text_color(rgb(theme::now().text)))
                .children(names_locked.then(|| line(NAMES_LOCKED.into())));
        }
        let head = head.child(line(needs_line(len)));
        let Some(field) = &self.password else {
            return head;
        };
        let focused = self.password_focus.is_focused(window);
        let drawn = field.drawn();
        let shown = if focused {
            files::line_field(&drawn).into_any_element()
        } else {
            div()
                .truncate()
                .child(drawn.text().to_string())
                .into_any_element()
        };
        let entity = cx.entity();
        let focus = self.password_focus.clone();
        let input = canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let handler = ElementInputHandler::new(bounds, entity.clone());
                window.handle_input(&focus, handler, cx);
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let border = rgb(if focused {
            theme::now().accent
        } else {
            theme::now().dim
        });
        let boxed = div()
            .id("password")
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(32.))
            .flex()
            .items_center()
            .overflow_hidden()
            .border_b_2()
            .border_color(border)
            .cursor_text()
            .track_focus(&self.password_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.password_focus, cx);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(shown)
            .child(input);
        let show = files::button("password-show", "Show", field.shown)
            .border_2()
            .border_color(gpui::transparent_black())
            .track_focus(&self.show_focus)
            .focus_visible(|style| style.border_color(rgb(theme::now().text)))
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if let Some(field) = &mut this.password {
                    field.shown = !field.shown;
                }
                // With the pointer, typing goes on.
                if matches!(event, ClickEvent::Mouse(_)) {
                    window.focus(&this.password_focus, cx);
                }
                cx.notify();
            }));
        let ready = field.ready();
        let mut button = files::button("password-extract", "Extract here", ready)
            .border_2()
            .border_color(gpui::transparent_black());
        if ready {
            button = button
                .track_focus(&self.extract_focus)
                .focus_visible(|style| style.border_color(rgb(theme::now().text)))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.press_password(window, cx);
                }));
        } else {
            button = button.text_color(dim);
        }
        head.child(line("Password".into()).mt(px(10.)))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(boxed)
                    .child(show),
            )
            .children(
                field
                    .wrong
                    .map(|wrong| line(wrong.into()).text_color(rgb(theme::now().text))),
            )
            .children(
                field
                    .several()
                    .then(|| line(several_line(field.picks.len()))),
            )
            .child(div().mt(px(10.)).child(button))
            .child(line(NOT_SAVED.into()))
            .children(names_locked.then(|| line(NAMES_LOCKED.into())))
    }

    /// The stage while several archives wait for one password.
    pub(super) fn several_view(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let area = div().size_full().flex().flex_col().overflow_hidden();
        match &self.password {
            Some(field) => {
                area.child(self.locked_head(&field.path, field.len, Lock::Zip, false, window, cx))
            }
            None => area,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(names: &[&str]) -> Field {
        let picks: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        Field::new(1, picks.clone(), picks[0].clone(), 31_000_000)
    }

    fn typed(text: &str) -> Field {
        let mut field = field(&["/a.zip"]);
        field.edit(|line| line.insert(text));
        field
    }

    #[test]
    fn password_field_only_for_a_locked_zip_has_the_room() {
        let one = field(&["/a.zip"]);
        assert_eq!(head_height(Some(&one), Some(Lock::Zip), false), FIELD_HEAD);
        assert_eq!(head_height(None, None, false), PLAIN_HEAD);
        assert_eq!(
            head_height(Some(&one), Some(Lock::SevenZip), false),
            PLAIN_HEAD
        );
        assert_eq!(
            head_height(None, Some(Lock::Rar), true),
            PLAIN_HEAD + SENTENCE
        );
    }

    #[test]
    fn password_wording() {
        assert!(needs_line(31_000_000).ends_with(" packed. It needs a password."));
        assert_eq!(
            several_line(3),
            "Used for all 3 archives. One that needs another password is left out and named."
        );
        assert_eq!(NOT_SAVED, "Spine does not save the password.");
        assert_eq!(NAMES_LOCKED, "The names inside are locked too.");
        assert_eq!(
            Lock::SevenZip.refusal(),
            Some("Spine can't open locked 7z archives yet.")
        );
    }

    #[test]
    fn password_enter_with_an_empty_field_does_nothing() {
        let mut field = field(&["/a.zip"]);
        assert!(!field.ready());
        assert!(field.press().is_none());
        assert_eq!(field.wrong, None);
    }

    #[test]
    fn password_wrong_stays_selected_until_a_letter_is_typed() {
        let mut field = typed("secret");
        let pressed = field.press();
        assert!(pressed.is_some() && !field.ready());
        if let Some((_, answer)) = &pressed {
            *answer.lock().unwrap() = Some(Outcome::Wrong(unpack::WRONG));
        }
        drop(pressed);
        field.hear();
        assert_eq!(field.wrong, Some("That password does not open it."));
        assert_eq!(field.line.text(), "secret");
        assert_eq!(field.line.selection(), 0..6);
        // Moving in it keeps the sentence.
        field.edit(|line| line.select_all());
        assert!(field.wrong.is_some());
        field.edit(|line| line.insert("x"));
        assert_eq!(field.wrong, None);
        assert_eq!(field.line.text(), "x");
    }

    #[test]
    fn password_keys_wait_while_the_archive_is_listed_anew() {
        for key in ["a", "delete", "enter", "backspace", "x", "tab", "f2"] {
            assert_eq!(field_key(key, true, false, true), FieldKey::Nothing);
            assert_eq!(field_key(key, true, true, false), FieldKey::Field);
            // Without the keyboard in it, the list has its keys.
            assert_eq!(field_key(key, false, false, true), FieldKey::Elsewhere);
            assert_eq!(field_key(key, true, false, false), FieldKey::Elsewhere);
        }
        assert_eq!(field_key("escape", true, false, true), FieldKey::Back);
    }

    #[test]
    fn password_enter_on_a_hidden_stage() {
        assert_eq!(entered(true, false), Entered::Field);
        assert_eq!(entered(false, false), Entered::Open);
        // Another folder or selection by the time the answer comes.
        assert_eq!(entered(true, true), Entered::Nothing);
        assert_eq!(entered(false, true), Entered::Nothing);
    }

    #[test]
    fn password_step_thrown_away_leaves_the_button_on() {
        let mut field = typed("secret");
        drop(field.press());
        assert!(field.ready());
    }

    #[test]
    fn password_too_long_is_wrong_without_a_step() {
        let mut field = typed(&"a".repeat(2000));
        assert!(field.press().is_none());
        assert_eq!(field.wrong, Some(unpack::WRONG));
    }

    #[test]
    fn password_emptied_once_it_opened_the_archive() {
        let mut field = typed("secret");
        field.answered(Outcome::Opened);
        assert_eq!(field.line.text(), "");
    }

    #[test]
    fn password_emptied_on_another_file_tab_or_picks() {
        // A field that does not stay is dropped, which overwrites it.
        let one = field(&["/a.zip"]);
        let a = Path::new("/a.zip");
        assert!(one.stays(1, Some(a), &[]));
        assert!(!one.stays(1, Some(Path::new("/b.zip")), &[]));
        assert!(!one.stays(1, None, &[]));
        // Another tab, or the same one closed and the next shown.
        assert!(!one.stays(2, Some(a), &[]));
        let two = field(&["/a.zip", "/b.zip"]);
        let both = [PathBuf::from("/b.zip"), PathBuf::from("/a.zip")];
        assert!(two.stays(1, None, &both));
        assert!(!two.stays(1, None, &both[..1]));
    }

    #[test]
    fn password_copy_is_off_while_dots_are_shown() {
        let mut field = typed("pässword");
        field.edit(Line::select_all);
        assert_eq!(field.copied(), None);
        assert_eq!(field.drawn().text(), "••••••••");
        assert_eq!(field.drawn().selection(), 0..24);
        field.shown = true;
        assert_eq!(field.copied().as_deref(), Some("pässword"));
        assert_eq!(field.drawn().text(), "pässword");
    }

    #[test]
    fn password_for_several_archives_answers_the_field_and_names_the_rest() {
        let wrong = || Some(format!("a.zip: {}", unpack::WRONG));
        let mut said = wrong();
        assert_eq!(
            outcome(&mut said, false, true),
            Outcome::Wrong(unpack::WRONG)
        );
        assert_eq!(said, wrong());
        // Of one, it is said below the field alone.
        let mut said = Some(unpack::DAMAGED.to_string());
        assert_eq!(
            outcome(&mut said, false, false),
            Outcome::Wrong(unpack::DAMAGED)
        );
        assert_eq!(said, None);
        let mut said = Some("not enough space".to_string());
        assert_eq!(outcome(&mut said, false, false), Outcome::Failed);
        assert!(said.is_some());
        assert_eq!(outcome(&mut None, true, false), Outcome::Opened);
    }
}
