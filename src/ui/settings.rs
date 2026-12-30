//! The Settings panel over the stage, and the choices that are its own: whether
//! hidden files show, and what became of "Check now".

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    Bounds, ClickEvent, Context, FocusHandle, FontWeight, Pixels, ScrollHandle, SharedString,
    Window, canvas, div, point, prelude::*, px, rgb, transparent_black,
};

use super::Shell;
use super::files::button;
use super::panels::stamp;
use crate::default_app::{self, Folders};
use crate::listing::Date;
use crate::log_file;
use crate::theme::{self, Choice};
use crate::update::{self, Kept, Version};

/// A stage narrower than this has each title above its part.
const NARROW: f32 = 480.0;
/// The width of the titles beside the parts.
const TITLE: f32 = 150.0;
/// The most the parts take.
const WIDEST: f32 = 720.0;
/// The height of a button, and of the line beside a title.
const LINE: f32 = 32.0;
/// Above and below a line of text beside a title: 26 px of text make `LINE`.
const TEXT_PAD: f32 = 3.0;
/// What is left free around a button that Tab has scrolled to.
const ROOM: f32 = 14.0;

static HIDDEN: AtomicBool = AtomicBool::new(false);
static UPDATES_OFF: AtomicBool = AtomicBool::new(false);

/// `$XDG_STATE_HOME/spine/hidden`, beside the theme.
fn hidden_file() -> Option<PathBuf> {
    Some(update::state_folder()?.join("hidden"))
}

/// Whether the file at `path` asks for hidden files to show.
fn read_hidden(path: &Path) -> bool {
    theme::read_word(path, |word| match word {
        b"show" => Some(true),
        b"hide" => Some(false),
        _ => None,
    })
    .unwrap_or(false)
}

fn write_hidden(path: &Path, show: bool) -> std::io::Result<()> {
    theme::write_word(path, if show { "show" } else { "hide" })
}

/// Takes the kept choices. For the start, before the window is there.
pub fn load() {
    HIDDEN.store(
        hidden_file().is_some_and(|path| read_hidden(&path)),
        Ordering::Relaxed,
    );
    let off = update::state_folder().is_some_and(|state| Kept::load(&state).off);
    UPDATES_OFF.store(off, Ordering::Relaxed);
}

/// The stored choice on hidden files. Ctrl+H does not change it.
pub(super) fn hidden() -> bool {
    HIDDEN.load(Ordering::Relaxed)
}

/// The switch on new versions, as it was at the start.
pub(super) fn updates_off() -> bool {
    UPDATES_OFF.load(Ordering::Relaxed)
}

/// Writes the choice on hidden files. Not for the UI thread.
fn keep_hidden() {
    // One at a time, each with the choice of that moment.
    static WRITING: Mutex<()> = Mutex::new(());
    let Some(path) = hidden_file() else {
        return;
    };
    let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(error) = write_hidden(&path, hidden()) {
        log::error!("hidden files: {error}");
    }
}

/// What "Check now" is doing, and what it last found.
#[derive(Default)]
pub(super) struct Looking {
    going: bool,
    /// What was found, and when.
    last: Option<(String, u64)>,
}

impl Looking {
    /// False while a look is going on: twice at once is one.
    pub(super) fn start(&mut self) -> bool {
        !std::mem::replace(&mut self.going, true)
    }

    /// `found` is the newer version, or why there was no looking.
    pub(super) fn done(&mut self, found: Result<Option<Version>, &str>, at: u64) {
        let said = match found {
            Ok(None) => "You have the newest version.".into(),
            Ok(Some(version)) => format!("Spine {version} is out."),
            Err(why) => format!("Could not look: {why}."),
        };
        self.going = false;
        self.last = Some((said, at));
    }

    /// The line under the button.
    fn words(&self, now: u64) -> Option<String> {
        if self.going {
            return Some("Looking…".into());
        }
        let (said, at) = self.last.as_ref()?;
        let date = |seconds: u64| Date::local(seconds as i64);
        Some(match date(*at) {
            Some(then) => format!("{said} {}", looked(then, date(now))),
            None => said.clone(),
        })
    }
}

fn looked(then: Date, now: Option<Date>) -> String {
    let time = format!("{:02}:{:02}", then.hour, then.minute);
    let day_and_time = stamp(then, now);
    if day_and_time == time {
        format!("Looked today at {time}.")
    } else {
        format!("Looked {day_and_time}.")
    }
}

/// The part on the program folders open in.
#[derive(Default)]
struct DefaultApp {
    /// What was read back last. `None` until there is an answer.
    folders: Option<Result<Folders, String>>,
    /// Why the last press did not do it.
    failed: Option<String>,
    working: bool,
    /// Which question the next answer has to be to.
    asked: u64,
}

/// Where Tab stops: a button's focus, and where it was drawn last.
type Stop = (FocusHandle, Rc<Cell<Bounds<Pixels>>>);

#[derive(Default)]
pub(super) struct Settings {
    scroll: ScrollHandle,
    buttons: RefCell<HashMap<&'static str, Stop>>,
    open: bool,
    /// Closed since the last frame: the keyboard may be on a button that is
    /// gone.
    refocus: bool,
    narrow: bool,
    pub(super) looking: Looking,
    default_app: DefaultApp,
}

/// What a key does to the panel.
#[derive(Debug, PartialEq)]
enum Press {
    /// Ctrl+comma.
    Switch,
    Close,
    Next,
    Previous,
    /// The button the keyboard is on takes it.
    Button,
    /// It selects in the list, which closes the panel and goes on.
    Select,
}

fn press(
    key: &str,
    control: bool,
    other: bool,
    shift: bool,
    open: bool,
    on_button: bool,
) -> Option<Press> {
    if control && !other && !shift && key == "," {
        return Some(Press::Switch);
    }
    if !open || other {
        return None;
    }
    Some(match (control, key) {
        (false, "escape") => Press::Close,
        (false, "tab") if shift => Press::Previous,
        (false, "tab") => Press::Next,
        (false, "enter" | "space") if on_button && !shift => Press::Button,
        (false, "up" | "down" | "pageup" | "pagedown" | "home" | "end") => Press::Select,
        (true, "a") if !shift => Press::Select,
        _ => return None,
    })
}

/// The scroll offset at which `button` is inside `view`, both given by their top
/// and bottom. The offset is 0 at the top and negative further down.
fn revealed(offset: f32, view: (f32, f32), button: (f32, f32)) -> f32 {
    let (above, below) = (view.0 - (button.0 - ROOM), button.1 + ROOM - view.1);
    if above > 0.0 {
        (offset + above).min(0.0)
    } else if below > 0.0 {
        offset - below
    } else {
        offset
    }
}

impl Shell {
    pub(super) fn settings_open(&self) -> bool {
        self.settings.open
    }

    /// A button of the panel: reached with Tab, pressed with Space or Enter.
    fn choice(
        &self,
        id: &'static str,
        label: &'static str,
        on: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (focus, drawn) = self
            .settings
            .buttons
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| {
                let focus = cx.focus_handle().tab_index(0).tab_stop(true);
                (focus, Rc::default())
            })
            .clone();
        let note = canvas(move |bounds, _, _| drawn.set(bounds), |_, _, _, _| {});
        button(id, label, on)
            .relative()
            .min_h(px(LINE))
            .flex()
            .items_center()
            .border_2()
            .border_color(transparent_black())
            .track_focus(&focus)
            .focus_visible(|style| style.border_color(rgb(theme::now().text)))
            .child(note.absolute().inset_0())
    }

    /// Scrolls the panel to the button Tab has gone to, if it is out of view.
    fn reveal_focused(&mut self, window: &Window, cx: &mut Context<Self>) {
        let buttons = self.settings.buttons.borrow();
        let Some((_, drawn)) = buttons.values().find(|(focus, _)| focus.is_focused(window)) else {
            return;
        };
        let (button, view) = (drawn.get(), self.settings.scroll.bounds());
        let offset = self.settings.scroll.offset();
        let ends = |it: Bounds<Pixels>| (f32::from(it.top()), f32::from(it.bottom()));
        let to = revealed(f32::from(offset.y), ends(view), ends(button));
        self.settings.scroll.set_offset(point(offset.x, px(to)));
        cx.notify();
    }

    /// The place "Settings" and Ctrl+comma.
    pub(super) fn switch_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_settings(cx) || self.choosing() {
            return;
        }
        self.close_menu(cx);
        self.end_rename(window, cx);
        self.leave_wide(cx);
        self.close_properties(cx);
        self.drop_question(cx);
        self.settings.open = true;
        self.settings.scroll = ScrollHandle::new();
        self.ask_default_app(cx);
        cx.notify();
    }

    /// Asked each time the panel opens: it can be changed elsewhere.
    fn ask_default_app(&mut self, cx: &mut Context<Self>) {
        let part = &mut self.settings.default_app;
        // A press answers for itself.
        if part.working {
            return;
        }
        part.failed = None;
        part.asked += 1;
        let asked = part.asked;
        let look = cx.background_spawn(async {
            let Some(desktop) = default_app::default_app_here() else {
                return Err("there is no home folder".to_string());
            };
            default_app::default_app_look(&desktop)
        });
        cx.spawn(async move |this, cx| {
            let folders = look.await;
            let _ = this.update(cx, |this, cx| {
                let part = &mut this.settings.default_app;
                if part.asked == asked {
                    part.folders = Some(folders);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// "Open folders in Spine", or `back` to the program before.
    fn press_default_app(&mut self, back: bool, cx: &mut Context<Self>) {
        let part = &mut self.settings.default_app;
        if std::mem::replace(&mut part.working, true) {
            return;
        }
        part.failed = None;
        part.asked += 1;
        let done = cx.background_spawn(async move {
            let Some(desktop) = default_app::default_app_here() else {
                return (Err("there is no home folder".to_string()), None);
            };
            let done = if back {
                default_app::default_app_give_back(&desktop)
            } else {
                default_app::default_app_take(&desktop)
            };
            match done {
                Ok(folders) => (Ok(folders), None),
                // What is so now is asked again, not guessed.
                Err(why) => (default_app::default_app_look(&desktop), Some(why)),
            }
        });
        cx.spawn(async move |this, cx| {
            let (folders, failed) = done.await;
            let _ = this.update(cx, |this, cx| {
                let part = &mut this.settings.default_app;
                if let Some(why) = &failed {
                    log::warn!("default program: {why}");
                }
                part.folders = Some(folders);
                part.failed = failed;
                part.working = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Whether there was a panel to close.
    pub(super) fn close_settings(&mut self, cx: &mut Context<Self>) -> bool {
        let open = std::mem::take(&mut self.settings.open);
        if open {
            self.settings.refocus = true;
            cx.notify();
        }
        open
    }

    /// Before a frame is drawn.
    pub(super) fn sync_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The clash choosing has the stage to itself.
        if self.choosing() {
            self.close_settings(cx);
        }
        if std::mem::take(&mut self.settings.refocus) {
            window.focus(&self.focus, cx);
        }
        self.settings.narrow = self.stage_size(window).0 < NARROW;
    }

    /// True for a key that the panel has taken.
    pub(super) fn settings_key(
        &mut self,
        key: &str,
        held: gpui::Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let on_button = window.focused(cx).is_some() && !self.focus.is_focused(window);
        // A name being changed keeps its keys.
        let open = self.settings.open && self.files.rename.is_none();
        let other = held.alt || held.platform;
        match press(key, held.control, other, held.shift, open, on_button) {
            Some(Press::Switch) => {
                if !repeated {
                    self.switch_settings(window, cx);
                }
            }
            Some(Press::Close) => {
                self.close_settings(cx);
            }
            Some(Press::Next) => {
                window.focus_next(cx);
                self.reveal_focused(window, cx);
            }
            Some(Press::Previous) => {
                window.focus_prev(cx);
                self.reveal_focused(window, cx);
            }
            // The button has seen it already; it must not open a file too.
            Some(Press::Button) => {}
            Some(Press::Select) => {
                self.close_settings(cx);
                return false;
            }
            None => return false,
        }
        true
    }

    fn choose_theme(&mut self, choice: Choice, cx: &mut Context<Self>) {
        theme::choose(choice);
        cx.background_spawn(async { theme::keep() }).detach();
        cx.notify();
    }

    fn choose_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        HIDDEN.store(show, Ordering::Relaxed);
        cx.background_spawn(async { keep_hidden() }).detach();
        self.save_scroll();
        self.tabs.set_show_hidden(show);
        self.put_scroll();
        cx.notify();
    }

    fn open_log_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(folder) = log_file::folder() else {
            return self.say("There is no log folder", cx);
        };
        self.change(window, cx, |tabs| {
            tabs.open_path_in_background(folder);
            tabs.switch(tabs.len() - 1);
        });
    }

    /// The panel over the stage.
    pub(super) fn settings_view(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.settings.open {
            return None;
        }
        let narrow = self.settings.narrow;
        let dim = rgb(theme::now().dim);
        let part = |title: &'static str| {
            div()
                .w_full()
                .max_w(px(WIDEST))
                .flex_shrink_0()
                .flex()
                .when(narrow, |d| d.flex_col())
                .gap_x(px(18.))
                .py(px(14.))
                .child(
                    div()
                        .when(!narrow, |d| d.w(px(TITLE)))
                        .flex_shrink_0()
                        .h(px(LINE))
                        .flex()
                        .items_center()
                        .font_weight(FontWeight::BOLD)
                        .child(title),
                )
        };
        let line = |d: gpui::Div| d.border_t_1().border_color(rgb(theme::now().line));
        let body = || {
            div()
                .when(!narrow, |d| d.flex_1())
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(6.))
        };
        let buttons = || div().flex().flex_wrap().gap(px(10.));
        let note = |text: SharedString| div().text_color(dim).child(text);
        // Text that comes first beside its title lines up with it.
        let beside = |d: gpui::Div| d.py(px(TEXT_PAD));
        let text = |text: SharedString| beside(div().child(text));

        let commit = option_env!("SPINE_COMMIT").unwrap_or("unknown");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let version =
            body()
                .child(text(
                    format!("Spine {}, commit {commit}", env!("CARGO_PKG_VERSION")).into(),
                ))
                .child(
                    buttons()
                        .child(self.choice("set-check", "Check now", false, cx).on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.check_now(cx)),
                        ))
                        .child(self.choice("set-news", "What is new", false, cx).on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.open_own_page(cx)),
                        )),
                )
                .children(
                    self.settings
                        .looking
                        .words(now)
                        .map(|words| note(words.into())),
                );

        let off = self.panels.updates.off;
        let versions = body()
            .child(
                buttons()
                    .child(self.choice("set-updates-on", "On", !off, cx).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.set_updates(false, cx)),
                    ))
                    .child(self.choice("set-updates-off", "Off", off, cx).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.set_updates(true, cx)),
                    )),
            )
            .child(note(if off {
                "Spine does not look by itself. Check now still works.".into()
            } else {
                "Spine looks at most once an hour and tells you. It installs only when you press Install."
                    .into()
            }));

        let chosen = theme::choice();
        let themes = [
            ("set-dark", "Dark", Choice::Dark),
            ("set-light", "Light", Choice::Light),
            ("set-system", "Like the system", Choice::System),
        ];
        let looks = body().child(buttons().children(themes.map(|(id, label, this_one)| {
            self.choice(id, label, chosen == this_one, cx).on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| this.choose_theme(this_one, cx)),
            )
        })));

        let show = hidden();
        let dots = body()
            .child(
                buttons()
                    .child(
                        self.choice("set-hidden-show", "Always show", show, cx)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.choose_hidden(true, cx)
                            })),
                    )
                    .child(self.choice("set-hidden-hide", "Hide", !show, cx).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.choose_hidden(false, cx)),
                    )),
            )
            .child(note(
                "Names that start with a dot, like .config. Ctrl+H shows them for now only.".into(),
            ));

        let part_of_default = &self.settings.default_app;
        let folders_in = |name: &str| format!("Folders open in {name}");
        let take =
            || {
                buttons().child(
                    self.choice("set-default-take", "Open folders in Spine", false, cx)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.press_default_app(false, cx)
                        })),
                )
            };
        let opening = match &part_of_default.folders {
            None => body().child(beside(note("Asking the system…".into()))),
            Some(Err(why)) => body().child(beside(note(
                format!("Could not ask which program opens folders: {why}.").into(),
            ))),
            Some(Ok(Folders::NotInstalled)) => body().child(beside(note(
                "Spine can open folders only as an installed Spine, put there by install.sh."
                    .into(),
            ))),
            Some(Ok(Folders::Other(name))) => body()
                .child(text(match name {
                    Some(name) => folders_in(name).into(),
                    None => "No program is set to open folders".into(),
                }))
                .child(take()),
            Some(Ok(Folders::Ours(Some(before)))) => {
                body().child(text(folders_in("Spine").into())).child(
                    buttons().child(
                        self.choice("set-default-back", "", false, cx)
                            .child(format!("Use {before} again"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.press_default_app(true, cx);
                            })),
                    ),
                )
            }
            Some(Ok(Folders::Ours(None))) => body().child(text(folders_in("Spine").into())).child(
                note("To use another program, choose it in the system settings.".into()),
            ),
        }
        .children(
            part_of_default
                .failed
                .as_ref()
                .map(|why| note(format!("{why}.").into())),
        );

        let log = body()
            .child(
                buttons().child(
                    self.choice("set-log", "Open log folder", false, cx)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open_log_folder(window, cx);
                        })),
                ),
            )
            .child(note(
                "Errors and file steps of the last 10 runs. It stays on this PC.".into(),
            ));

        Some(
            div()
                .id("settings")
                .absolute()
                .inset_0()
                // Nothing below is clicked or scrolled through it.
                .occlude()
                .overflow_y_scroll()
                .track_scroll(&self.settings.scroll)
                .pt(px(14.))
                .pb(px(40.))
                .px(px(24.))
                .flex()
                .flex_col()
                .bg(rgb(theme::now().background))
                .text_color(rgb(theme::now().text))
                .child(
                    div()
                        .w_full()
                        .max_w(px(WIDEST))
                        .flex_shrink_0()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(16.))
                        .mb(px(22.))
                        .child(
                            div()
                                .text_size(px(34.))
                                .font_weight(FontWeight::BOLD)
                                .child("Settings"),
                        )
                        .child(
                            self.choice("set-close", "Close", false, cx)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.close_settings(cx);
                                })),
                        ),
                )
                .child(part("Version").child(version))
                .child(line(part("New versions")).child(versions))
                .child(line(part("Theme")).child(looks))
                .child(line(part("Hidden files")).child(dots))
                .child(line(part("Default program")).child(opening))
                .child(line(part("Log")).child(log)),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::log_file::tests::Temp;
    use crate::tabs::Tabs;

    #[test]
    fn settings_hidden_files_are_stored_and_read_back() {
        let temp = Temp::new("settings-hidden");
        // The folder is not there yet.
        let path = temp.0.join("spine/hidden");
        for (show, word) in [(true, "show"), (false, "hide"), (true, "show")] {
            write_hidden(&path, show).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), word);
            assert_eq!(read_hidden(&path), show);
        }
        // Renamed into place: nothing is left beside it.
        assert_eq!(fs::read_dir(temp.0.join("spine")).unwrap().count(), 1);
    }

    #[test]
    fn settings_junk_and_a_missing_file_hide_hidden_files() {
        let temp = Temp::new("settings-hidden-junk");
        let path = temp.0.join("hidden");
        assert!(!read_hidden(&path));
        for junk in [&b""[..], b"Show", b"showshow", b"\xff\0"] {
            fs::write(&path, junk).unwrap();
            assert!(!read_hidden(&path), "{junk:?}");
        }
        // A folder in its place.
        assert!(!read_hidden(&temp.0));
    }

    #[test]
    fn settings_ctrl_h_does_not_store() {
        let temp = Temp::new("settings-ctrl-h");
        let path = temp.0.join("hidden");
        write_hidden(&path, true).unwrap();
        let mut tabs = Tabs::new(temp.0.clone());
        tabs.set_show_hidden(read_hidden(&path));
        tabs.toggle_hidden();
        assert!(read_hidden(&path));
    }

    #[test]
    fn settings_check_now_twice_at_once_is_one() {
        let mut looking = Looking::default();
        assert_eq!(looking.words(0), None);
        assert!(looking.start());
        assert!(!looking.start());
        assert_eq!(looking.words(0).as_deref(), Some("Looking…"));
        looking.done(Ok(None), 1_800_000_000);
        assert!(looking.start());
    }

    #[test]
    fn settings_check_now_says_what_it_found_and_when() {
        const AT: u64 = 1_800_000_000;
        let mut looking = Looking::default();
        for (found, start) in [
            (Ok(None), "You have the newest version. Looked today at "),
            (
                Ok(Version::parse("0.2.0")),
                "Spine 0.2.0 is out. Looked today at ",
            ),
            (
                Err("the download failed"),
                "Could not look: the download failed. Looked today at ",
            ),
        ] {
            looking.done(found, AT);
            let words = looking.words(AT).unwrap();
            assert!(words.starts_with(start), "{words}");
        }
        let later = looking.words(AT + 3 * 24 * 60 * 60).unwrap();
        assert!(!later.contains("today"), "{later}");
    }

    #[test]
    fn settings_tab_scrolls_to_a_button_out_of_view() {
        const VIEW: (f32, f32) = (100.0, 500.0);
        // In view: left where it is.
        assert_eq!(revealed(-50.0, VIEW, (200.0, 232.0)), -50.0);
        // Below, and further down than the view is tall.
        assert_eq!(revealed(0.0, VIEW, (600.0, 632.0)), -146.0);
        // Above, and never past the top.
        assert_eq!(revealed(-300.0, VIEW, (40.0, 72.0)), -226.0);
        assert_eq!(revealed(-10.0, VIEW, (98.0, 130.0)), 0.0);
    }

    #[test]
    fn settings_keys_of_the_panel() {
        let plain = |key, open, on_button| press(key, false, false, false, open, on_button);
        for open in [false, true] {
            let comma = press(",", true, false, false, open, false);
            assert_eq!(comma, Some(Press::Switch));
        }
        assert_eq!(plain("escape", true, false), Some(Press::Close));
        assert_eq!(plain("tab", true, false), Some(Press::Next));
        let back = press("tab", false, false, true, true, true);
        assert_eq!(back, Some(Press::Previous));
        for key in ["enter", "space"] {
            assert_eq!(plain(key, true, true), Some(Press::Button));
            assert_eq!(plain(key, true, false), None);
        }
        assert_eq!(plain("down", true, true), Some(Press::Select));
        // Ctrl+Tab goes on to the tabs, and a closed panel takes nothing.
        assert_eq!(press("tab", true, false, false, true, false), None);
        assert_eq!(press("h", true, false, false, true, false), None);
        for key in ["escape", "tab", "enter", "down"] {
            assert_eq!(plain(key, false, false), None);
        }
    }
}
