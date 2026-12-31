//! What the window shows about steps: the clash choosing, the history strip,
//! the reports, the notice of a cut-off step and the Trash. No disk is read or
//! written on the UI thread.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    ClickEvent, ClipboardItem, Context, FontWeight, Modifiers, MouseButton, MouseDownEvent,
    RenderImage, ScrollHandle, ScrollStrategy, SharedString, Task, UniformListScrollHandle, Window,
    div, prelude::*, px, rgb, uniform_list,
};
use image::Frame;

use super::files::{button, line_field};
use super::menu;
use super::{ROW_GAP, ROW_LEFT, ROW_RIGHT, Shell, Shown, folder_name, item_count, picture_view};
use crate::clash::{self, Ask, Duel, From, Newer, Weight};
use crate::doomed::{Doomed, Focus, Press, Question};
use crate::history::Strip;
use crate::jobs::{self, Done, How, To};
use crate::listing::{self, Date};
use crate::ops::Control;
use crate::ops::journal::{self, Journal, Unfinished};
use crate::ops::pack;
use crate::ops::plan::{Choice, Kind, Mode};
use crate::ops::trash::{Item, Listing, Trash};
use crate::rename_many;
use crate::search::Line;
use crate::shelf::{Held, Item as Picked};
use crate::sizes;
use crate::update::{self, Kept, Offer, Program, Source, Staged};
use crate::{preview, props, stage, theme};

/// The size previews of a clash are decoded to.
const PREVIEW: (u32, u32) = (480, 320);
const TEXT_LINES: usize = 10;
/// How often the panel shows how far a folder is counted.
const COUNT_TICK: Duration = Duration::from_millis(100);
/// What the "Can be rebuilt" panel says above the list.
const REBUILT_LEAD: &str = concat!(
    "Build output and downloaded packages. The next build brings them back, ",
    "and takes longer that once."
);

/// What one version of a clash looks like.
pub(super) enum Look {
    Coming,
    Picture(Shown),
    Text(Vec<String>),
    /// Its size says what there is to say.
    Plain,
}

/// A clash being chosen about.
pub(super) struct Choosing {
    duel: Duel,
    /// The shelf a move was made from, given back if nothing is done.
    cut: Option<Held>,
    /// The clash the looks are of, and the one here and the new one.
    looked: Option<usize>,
    looks: [Look; 2],
}

#[derive(Default)]
pub(super) struct TrashView {
    /// `None` until read.
    listing: Option<Result<Arc<Listing>, String>>,
    picked: HashSet<usize>,
    cursor: usize,
    /// The open question on deleting for good. It goes with the view.
    asked: Option<Asked>,
}

/// A question on deleting for good, while its sizes are counted.
struct Asked {
    question: Question<Item>,
    /// Stops the count.
    control: Arc<Control>,
    /// Tells its count apart from that of an earlier question.
    id: u64,
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

/// The first look for a new version, after the start.
const FIRST_LOOK: Duration = Duration::from_secs(3);
/// The wait after a look that had no address or no state folder.
const NOTHING_TO_ASK: Duration = Duration::from_secs(60 * 60);
/// How often the notice says how much of a download has arrived.
const DOWNLOAD_TICK: Duration = Duration::from_millis(500);

/// What the window knows about new versions.
#[derive(Default)]
pub(super) struct Updates {
    /// `None` without an address, a key or curl; then nothing is shown.
    pub(super) source: Option<Arc<Source>>,
    /// The look for new versions is switched off.
    pub(super) off: bool,
    offer: Option<Offer>,
    /// "Check now" found `offer`, which is told of even with the look off.
    by_hand: bool,
    /// The program that can be replaced; without one there is only the notice.
    program: Option<Program>,
    /// What "Install" is doing or has done.
    result: Option<SharedString>,
    working: bool,
    /// Downloaded while a file step ran; installed when the last one ends.
    /// Closing Spine before that installs nothing.
    waiting: Option<(update::Version, Staged)>,
    /// A new version is in place, so no more is offered in this run.
    installed: bool,
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// What "Check now" asks and hears, or why it could not. Blocks.
fn look_by_hand(source: Option<Arc<Source>>) -> Result<(Arc<Source>, Option<Offer>), &'static str> {
    let source = match source {
        Some(source) => source,
        None => Arc::new(Source::built_in().ok_or("no address to ask is built in")?),
    };
    if !source.can_ask() {
        return Err("curl is missing");
    }
    let state = update::state_folder().ok_or("there is no home folder")?;
    let offer = update::check_now(&source, &state, env!("CARGO_PKG_VERSION"), seconds())
        .map_err(|failure| failure.logged())?;
    Ok((source, offer))
}

/// The properties panel, while it is open.
struct Properties {
    panel: props::Panel,
    /// Tells a look at another selection apart.
    asked: u64,
    /// `Shell::changes` at the last look.
    changes: u64,
    stale: bool,
    reading: bool,
}

/// The "Compress" panel, while it is open.
struct Packing {
    form: pack::Form,
    /// Tells its look apart from that of an earlier panel.
    asked: u64,
    /// The visit it was opened in.
    visit: u64,
    /// `Shell::changes` at the last look.
    changes: u64,
    stale: bool,
    reading: bool,
    /// Stops the weighing.
    stop: Arc<AtomicBool>,
}

/// The "Rename" panel, while it is open.
struct Renaming {
    form: rename_many::Form,
    /// The folder every picked item is in.
    folder: PathBuf,
    /// Tells its look apart from that of an earlier panel.
    asked: u64,
    /// The visit it was opened in.
    visit: u64,
    /// `Shell::changes` and the tab's revision at the last look.
    changes: u64,
    revision: u64,
    stale: bool,
    reading: bool,
    scroll: UniformListScrollHandle,
}

impl Drop for Packing {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
    }
}

/// Items the "Compress" panel names before it only counts them.
const PACK_SHOWN: usize = 8;

/// A bit with its label, also the one where it differs.
type Bit = (u32, &'static str, &'static str);

/// The switches, by whom they are for.
const SWITCHES: [(&str, [Bit; 3]); 3] = [
    (
        "Owner",
        [
            (0o400, "read", "read: differs"),
            (0o200, "write", "write: differs"),
            (0o100, "run", "run: differs"),
        ],
    ),
    (
        "Group",
        [
            (0o040, "read", "read: differs"),
            (0o020, "write", "write: differs"),
            (0o010, "run", "run: differs"),
        ],
    ),
    (
        "Others",
        [
            (0o004, "read", "read: differs"),
            (0o002, "write", "write: differs"),
            (0o001, "run", "run: differs"),
        ],
    ),
];

/// The width of the names beside the values.
const FACT_NAME: f32 = 100.0;

#[derive(Default)]
pub(super) struct Panels {
    properties: Option<Properties>,
    pack: Option<Packing>,
    rename: Option<Renaming>,
    rebuilt: Option<RebuiltView>,
    pub(super) duplicates: Option<super::duplicates::View>,
    /// Selections the panel was opened on.
    pub(super) selections: u64,
    pub(super) updates: Updates,
    pub(super) strip: Strip,
    /// The history moved on since `strip` was taken.
    pub(super) stale: bool,
    pub(super) reports: Vec<String>,
    /// Steps an earlier run ended in, until dismissed.
    cut_off: Vec<Unfinished>,
    choosing: Option<Choosing>,
    /// Clashes of other steps, to be asked after this one.
    asks: VecDeque<(Box<Ask>, Option<Held>)>,
    trash: Option<TrashView>,
    /// Reads of the Trash started, so that only the latest is shown.
    reads: u64,
    /// Questions on deleting for good so far.
    questions: u64,
    looks_asked: u64,
    strip_scroll: ScrollHandle,
    duel_scroll: UniformListScrollHandle,
    trash_scroll: UniformListScrollHandle,
}

fn now() -> Option<Date> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Date::local(now.as_secs() as i64)
}

/// The "Can be rebuilt" panel, while it is open.
struct RebuiltView {
    /// The folder it was opened at; it goes when that one is left.
    folder: PathBuf,
    panel: sizes::Panel,
    /// Of the rows, to bring the one Tab has gone to into view.
    scroll: ScrollHandle,
}

/// The day and the time, for telling two versions apart.
pub(super) fn stamp(then: Date, now: Option<Date>) -> String {
    let time = format!("{:02}:{:02}", then.hour, then.minute);
    match now.map(|now| listing::format_date(then, now)) {
        Some(day) if day != time => format!("{day}, {time}"),
        _ => time,
    }
}

/// `DeletionDate` as the date columns show it, or as written.
fn deleted_when(written: &str, now: Option<Date>) -> String {
    let number = |at: std::ops::Range<usize>| written.get(at)?.parse::<u32>().ok();
    let date = (|| {
        Some(Date {
            year: number(0..4)? as i32,
            month: number(5..7)?,
            day: number(8..10)?,
            hour: number(11..13)?,
            minute: number(14..16)?,
        })
    })();
    match (date, now) {
        (Some(date), Some(now)) => listing::format_date(date, now),
        _ => written.into(),
    }
}

/// What "New name and number" says under its fields.
const NUMBER_NOTE: &str =
    "Numbers follow the order of the list. Sort by date first to number photos by time.";

/// The height of one line of "Rename"'s table: the name, and the reason
/// under a name that cannot be used.
const RENAME_ROW: f32 = 44.;

/// A panel's button, with the ring that shows where the keyboard is.
fn ringed(button: gpui::Stateful<gpui::Div>, focused: bool) -> gpui::Stateful<gpui::Div> {
    let theme = theme::now();
    button.border_2().border_color(rgb(if focused {
        theme.text
    } else {
        theme.background
    }))
}

pub(super) fn plain(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// The items of a panel, as names of the folder they are in.
fn rename_picked(items: &[Picked]) -> Vec<rename_many::Picked> {
    items
        .iter()
        .filter_map(|item| {
            Some(rename_many::Picked {
                name: item.path.file_name()?.to_os_string(),
                is_dir: item.is_dir,
            })
        })
        .collect()
}

/// One field of the "Rename" panel: its name, what it holds, and the bar under it.
fn rename_field(
    cx: &mut Context<Shell>,
    form: &rename_many::Form,
    field: rename_many::Field,
) -> gpui::Div {
    let dim = rgb(theme::now().dim);
    let accent = rgb(theme::now().accent);
    let line = form.line(field);
    let focused = form.spot() == rename_many::Spot::Field(field);
    let shown = if line.text().is_empty() {
        let hint = field.hint().unwrap_or("");
        div()
            .flex()
            .items_center()
            .gap(px(2.))
            .when(focused, |d| d.child(div().w(px(1.)).h(px(18.)).bg(accent)))
            .child(div().text_color(dim).child(hint))
            .into_any_element()
    } else if focused {
        line_field(line).into_any_element()
    } else {
        div()
            .truncate()
            .child(line.text().to_string())
            .into_any_element()
    };
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(ROW_GAP))
        .child(
            div()
                .w(px(FACT_NAME))
                .flex_shrink_0()
                .text_color(dim)
                .child(field.label()),
        )
        .child(
            div()
                .id(field.label())
                .when(field.short(), |d| d.w(px(90.)).flex_shrink_0())
                .when(!field.short(), |d| d.flex_1().min_w_0())
                .flex()
                .items_center()
                .h(px(32.))
                .border_b_2()
                .border_color(if focused { accent } else { dim })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.focus_field(field, window, cx);
                }))
                .child(shown),
        )
}

fn held_by(kind: Kind, weight: Weight) -> String {
    let size = listing::format_size(weight.bytes);
    match kind {
        Kind::Folder => format!("Folder, {}, {size}", item_count(weight.items as usize)),
        Kind::Link => "Link".into(),
        _ => size,
    }
}

fn said_of(choice: Option<Choice>) -> &'static str {
    match choice {
        None => "Not decided",
        Some(Choice::Keep) => "Keeping the one here",
        Some(Choice::Take) => "Taking the new one",
        Some(Choice::Both) => "Keeping both",
    }
}

/// Blocks: not for the UI thread.
fn look_at(path: &Path, kind: Kind, cache: &Path) -> Look {
    if kind != Kind::File {
        return Look::Plain;
    }
    if stage::has_picture(path) {
        return match preview::thumb(path, PREVIEW, cache) {
            Ok(pixels) => {
                let image = RenderImage::new(vec![Frame::new(pixels)]);
                Look::Picture((Arc::new(image), false))
            }
            Err(_) => Look::Plain,
        };
    }
    preview::read_text(path).map_or(Look::Plain, |mut lines| {
        lines.truncate(TEXT_LINES);
        Look::Text(lines)
    })
}

impl Panels {
    /// The view goes, and an open question with it: the same as keeping.
    fn leave_trash(&mut self) {
        // A panel over the Trash was about what lies in it.
        if self.trash.take().is_some() {
            self.properties = None;
        }
    }

    /// A step is over, which may have changed what the panel shows.
    pub(super) fn properties_stale(&mut self) {
        if let Some(open) = &mut self.properties {
            open.stale = true;
        }
    }
}

/// The user the program runs as.
fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

impl Shell {
    pub(super) fn switch_properties(&mut self, cx: &mut Context<Self>) {
        if !self.close_properties(cx) && !self.choosing() {
            self.close_settings(cx);
            self.drop_question(cx);
            self.panels.properties = Some(Properties {
                panel: props::Panel::new(Vec::new(), me()),
                asked: 0,
                changes: self.changes,
                stale: true,
                reading: false,
            });
            cx.notify();
        }
    }

    /// Whether there was a panel to close. Its count stops with it. Whatever
    /// closes it closes the "Compress" and "Rename" panels too.
    pub(super) fn close_properties(&mut self, cx: &mut Context<Self>) -> bool {
        self.close_pack(cx);
        self.close_rename_many(cx);
        self.close_rebuilt(cx);
        self.close_duplicates(cx);
        let open = self.panels.properties.take().is_some();
        if open {
            cx.notify();
        }
        open
    }

    pub(super) fn close_pack(&mut self, cx: &mut Context<Self>) {
        if self.panels.pack.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn packing(&self) -> bool {
        self.panels.pack.is_some()
    }

    /// The line of the name in the "Compress" panel.
    pub(super) fn pack_line(&self) -> Option<&Line> {
        self.panels.pack.as_ref().map(|open| &open.form.line)
    }

    pub(super) fn edit_pack(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Line),
    ) {
        let open = self.panels.pack.as_mut();
        if let Some(open) = open.filter(|open| open.form.spot == pack::Spot::Name) {
            change(&mut open.form.line);
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    /// The picked items a panel is about; none in the Trash.
    fn panel_picks(&self) -> Vec<Picked> {
        if self.in_trash() {
            Vec::new()
        } else if self.showing_results() {
            let hit = self.search.selected();
            hit.map(|hit| Picked {
                path: hit.path.clone(),
                is_dir: hit.row.is_dir,
            })
            .into_iter()
            .collect()
        } else {
            self.selected_files()
        }
    }

    pub(super) fn open_pack(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.choosing() {
            return;
        }
        let picked = self.panel_picks();
        let is_dir = picked.first().is_some_and(|item| item.is_dir);
        let paths = picked.into_iter().map(|item| item.path).collect();
        let Some(form) = pack::Form::new(paths, is_dir) else {
            return;
        };
        self.close_properties(cx);
        self.close_settings(cx);
        self.drop_question(cx);
        self.end_rename(window, cx);
        self.panels.selections += 1;
        self.panels.pack = Some(Packing {
            form,
            asked: self.panels.selections,
            visit: self.tabs.active().visit(),
            changes: self.changes,
            stale: true,
            reading: false,
            stop: Arc::default(),
        });
        window.focus(&self.focus, cx);
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    /// Closes the panel once the view or the selection has moved on, and
    /// reads the sizes and names it tells of, off the UI thread.
    pub(super) fn sync_pack(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.panels.pack else {
            return;
        };
        let mut picked: Vec<PathBuf> = self.panel_picks().into_iter().map(|i| i.path).collect();
        picked.sort();
        let mut shown = open.form.paths.clone();
        shown.sort();
        // A list being read again has nothing picked for a moment.
        if self.choosing()
            || self.in_trash()
            || open.visit != self.tabs.active().visit()
            || (!picked.is_empty() && picked != shown)
        {
            return self.close_pack(cx);
        }
        let changes = self.changes;
        let Some(open) = &mut self.panels.pack else {
            return;
        };
        if open.reading || !(open.stale || open.changes != changes) {
            return;
        }
        (open.stale, open.reading, open.changes) = (false, true, changes);
        let (asked, paths, stop) = (open.asked, open.form.paths.clone(), open.stop.clone());
        let read = cx.background_spawn(async move { pack::look(&paths, &stop) });
        cx.spawn(async move |this, cx| {
            let seen = read.await;
            this.update(cx, |this, cx| {
                let open = this.panels.pack.as_mut();
                // The view has moved on.
                let Some(open) = open.filter(|open| open.asked == asked) else {
                    return;
                };
                open.form.seen = Some(seen);
                open.reading = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pick_kind(&mut self, kind: pack::Kind, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.panels.pack {
            open.form.kind = kind;
            cx.notify();
        }
    }

    /// "Compress": nothing while the message says why not.
    fn press_pack(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.panels.pack else {
            return;
        };
        let (true, Some(archive)) = (open.form.message().1, open.form.archive()) else {
            return;
        };
        let (sources, kind) = (open.form.paths.clone(), open.form.kind);
        self.close_pack(cx);
        let lane = jobs::drive_of(&archive, self.files.mounts());
        let title = format!("Compressing {}", folder_name(&archive));
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| jobs::pack(history, &sources, &archive, kind, control),
        );
    }

    /// A key while the panel is open. Returns false for plain typing.
    pub(super) fn pack_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if held.alt || held.platform {
            return false;
        }
        let (word, extend) = (held.control, held.shift);
        let press = self.panels.pack.as_ref();
        let press = press.and_then(|open| open.form.press(key));
        match (held.control, key) {
            (false, "escape") => self.close_pack(cx),
            (false, "enter" | "space") if press.is_some() => match press.filter(|_| !repeated) {
                Some(pack::Press::Kind(kind)) => self.pick_kind(kind, cx),
                Some(pack::Press::Cancel) => self.close_pack(cx),
                Some(pack::Press::Compress) => self.press_pack(window, cx),
                None => {}
            },
            (false, "tab") => {
                if let Some(open) = &mut self.panels.pack {
                    open.form.tab(if extend { -1 } else { 1 });
                    cx.notify();
                }
            }
            (_, "left") => self.edit_pack(window, cx, |line| line.left(word, extend)),
            (_, "right") => self.edit_pack(window, cx, |line| line.right(word, extend)),
            (false, "home") => self.edit_pack(window, cx, |line| line.home(extend)),
            (false, "end") => self.edit_pack(window, cx, |line| line.end(extend)),
            (_, "backspace") => self.edit_pack(window, cx, |line| line.backspace(word)),
            (_, "delete") => self.edit_pack(window, cx, |line| line.delete(word)),
            (true, "a") => self.edit_pack(window, cx, Line::select_all),
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.edit_pack(window, cx, |line| line.insert(&text));
                }
            }
            (true, "c" | "x") => {
                let Some(line) = self.pack_line() else {
                    return true;
                };
                let selected = line.selection();
                if !selected.is_empty() {
                    let text = line.text()[selected].to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if key == "x" {
                        self.edit_pack(window, cx, |line| line.insert(""));
                    }
                }
            }
            // Any other command waits until the panel is closed.
            _ => return super::command(key, held.control, held.alt, held.shift).is_some(),
        }
        true
    }

    /// The "Compress" panel over the stage.
    pub(super) fn pack_view(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let form = &self.panels.pack.as_ref()?.form;
        let dim = rgb(theme::now().dim);
        let (message, ready) = form.message();
        let row = |name: &'static str| {
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .child(
                    div()
                        .w(px(FACT_NAME))
                        .flex_shrink_0()
                        .text_color(dim)
                        .child(name),
                )
        };
        let named = form.spot == pack::Spot::Name;
        let kinds = [
            ("pack-zip", "ZIP", pack::Kind::Zip, pack::Spot::Zip),
            (
                "pack-zst",
                "TAR.ZST",
                pack::Kind::TarZst,
                pack::Spot::TarZst,
            ),
        ]
        .map(|(id, label, kind, spot)| {
            ringed(button(id, label, form.kind == kind), form.spot == spot)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.pick_kind(kind, cx)))
        });
        let items = form
            .paths
            .iter()
            .take(PACK_SHOWN)
            .enumerate()
            .map(|(ix, path)| {
                let size = form.seen.as_ref().and_then(|seen| seen.sizes.get(ix));
                div()
                    .flex_shrink_0()
                    .flex()
                    .gap(px(ROW_GAP))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(plain(&folder_name(path))),
                    )
                    .children(size.map(|&bytes| {
                        div()
                            .flex_shrink_0()
                            .text_color(dim)
                            .child(listing::format_size(bytes))
                    }))
            });
        let more = form.paths.len().saturating_sub(PACK_SHOWN);
        let cancel = button("pack-cancel", "Cancel", false);
        let cancel = ringed(cancel, form.spot == pack::Spot::Cancel)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_pack(cx)));
        let compress = button("pack-compress", "Compress", ready);
        let compress = ringed(compress, form.spot == pack::Spot::Go)
            .when(!ready, |d| d.text_color(dim))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.press_pack(window, cx)));
        Some(
            div()
                .id("pack")
                .absolute()
                .inset_0()
                // Nothing below is clicked or scrolled through it.
                .occlude()
                .overflow_y_scroll()
                .p(px(24.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .bg(rgb(theme::now().background))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::BOLD)
                        .child(plain(&form.title())),
                )
                .child(
                    row("Name").child(
                        div()
                            .id("pack-name")
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .h(px(36.))
                            .border_b_2()
                            .border_color(if named { rgb(theme::now().accent) } else { dim })
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                if let Some(open) = &mut this.panels.pack {
                                    open.form.spot = pack::Spot::Name;
                                    cx.notify();
                                }
                            }))
                            // The caret shows only where typing goes.
                            .child(if named {
                                line_field(&form.line).into_any_element()
                            } else {
                                div()
                                    .truncate()
                                    .child(form.line.text().to_string())
                                    .into_any_element()
                            }),
                    ),
                )
                .child(row("Kind").children(kinds))
                .child(row("").child(div().flex_1().text_color(dim).child(form.kind.note())))
                .children(items)
                .when(more > 0, |d| {
                    d.child(
                        div()
                            .flex_shrink_0()
                            .text_color(dim)
                            .child(format!("and {} more", listing::group(more))),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(ROW_GAP))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(dim)
                                .child(plain(&message)),
                        )
                        .child(cancel)
                        .child(compress),
                ),
        )
    }

    pub(super) fn rebuilding(&self) -> bool {
        self.panels.rebuilt.is_some()
    }

    pub(super) fn close_rebuilt(&mut self, cx: &mut Context<Self>) {
        if self.panels.rebuilt.take().is_some() {
            cx.notify();
        }
    }

    /// "66.1 GB can be rebuilt…": the panel, on what the count has found.
    pub(super) fn open_rebuilt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.choosing() {
            return;
        }
        let items = self.rebuilt_here();
        if items.is_empty() {
            return;
        }
        self.close_properties(cx);
        self.close_settings(cx);
        self.drop_question(cx);
        self.end_rename(window, cx);
        self.panels.rebuilt = Some(RebuiltView {
            folder: self.tabs.active().path().to_path_buf(),
            panel: sizes::Panel::open(&items, seconds() as i64),
            scroll: ScrollHandle::new(),
        });
        cx.notify();
    }

    /// Closes the panel once the view or the folder on show has moved on.
    pub(super) fn sync_rebuilt(&mut self, cx: &mut Context<Self>) {
        let moved = self
            .panels
            .rebuilt
            .as_ref()
            .is_some_and(|open| !self.mapped() || open.folder != self.tabs.active().path());
        if moved {
            self.close_rebuilt(cx);
        }
    }

    fn flip_rebuilt(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.panels.rebuilt {
            open.panel.flip(ix);
            cx.notify();
        }
    }

    /// A key while the panel is open. False lets a command through.
    pub(super) fn rebuild_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let combined = held.control || held.alt || held.platform;
        let Some(open) = &mut self.panels.rebuilt else {
            return false;
        };
        let press = if key == "tab" && held.shift && !combined && !repeated {
            open.panel.tab(-1);
            sizes::Press::Nothing
        } else {
            open.panel.key(key, combined, repeated)
        };
        if let sizes::Spot::Row(ix) = open.panel.spot() {
            open.scroll.scroll_to_item(ix);
        }
        match press {
            sizes::Press::Pass => return false,
            sizes::Press::Nothing => cx.notify(),
            sizes::Press::Close => self.close_rebuilt(cx),
            sizes::Press::Trash => self.press_rebuilt(window, cx),
        }
        true
    }

    /// "Move to Trash": the picked folders, each looked at once more on the
    /// step's thread, as one step that one undo brings back.
    fn press_rebuilt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.panels.rebuilt else {
            return;
        };
        let picked = open.panel.picked();
        let Some(first) = picked.first() else {
            return;
        };
        let paths: Vec<PathBuf> = picked.iter().map(|item| item.path.clone()).collect();
        let lane = jobs::drive_of(&first.path, self.files.mounts());
        let title = format!("Moving {} to the Trash", item_count(picked.len()));
        self.close_rebuilt(cx);
        self.note_trashing(&paths);
        let home = super::sizes::home();
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| match Trash::from_env() {
                Ok(trash) => {
                    jobs::trash_rebuilt(history, &picked, home.as_deref(), &trash, control)
                }
                Err(error) => Done::told(format!("The Trash is not there: {error}")),
            },
        );
    }

    /// The "Can be rebuilt" panel, over the stage.
    pub(super) fn rebuild_view(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let open = self.panels.rebuilt.as_ref()?;
        let panel = &open.panel;
        let theme = theme::now();
        let dim = rgb(theme.dim);
        let home = super::sizes::home();
        let box_of = |picked: bool| {
            let frame = div()
                .flex_shrink_0()
                .w(px(20.))
                .h(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .border_2()
                .border_color(rgb(if picked { theme.accent } else { theme.dim }))
                .bg(rgb(if picked {
                    theme.accent
                } else {
                    theme.background
                }));
            if picked {
                frame.child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme.on_accent))
                        .child("✓"),
                )
            } else {
                frame
            }
        };
        let rows = panel.rows().iter().enumerate().map(|(ix, row)| {
            let path = &row.folder.path;
            let parent = path.parent().unwrap_or(Path::new("/"));
            let above = parent.parent().unwrap_or(Path::new("/"));
            let place = sizes::place_text(above, home.as_deref());
            let where_it_is = if row.changed {
                format!("in {place} · changed just now")
            } else {
                format!("in {place}")
            };
            let name = format!("{} / {}", folder_name(parent), folder_name(path));
            div()
                .id(("rebuilt-row", ix))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(12.))
                .py(px(8.))
                .border_b_1()
                .border_color(rgb(theme.line))
                .when(panel.spot() == sizes::Spot::Row(ix), |d| {
                    d.bg(rgb(theme.selected))
                })
                .hover(|d| d.bg(rgb(theme.raised)))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.flip_rebuilt(ix, cx)))
                .child(box_of(row.picked))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .truncate()
                                .child(plain(&name)),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(dim)
                                .truncate()
                                .child(plain(&where_it_is)),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(dim)
                        .child(listing::format_size(row.folder.bytes)),
                )
        });
        let any = !panel.picked().is_empty();
        let cancel = ringed(
            button("rebuilt-cancel", "Cancel", false),
            panel.spot() == sizes::Spot::Cancel,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_rebuilt(cx)));
        let go = ringed(
            button("rebuilt-trash", "Move to Trash", true).when(!any, |d| d.text_color(dim)),
            panel.spot() == sizes::Spot::Trash,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.press_rebuilt(window, cx)));
        Some(
            div()
                .id("rebuilt")
                .absolute()
                .inset_0()
                // Nothing below is clicked or scrolled through it.
                .occlude()
                .p(px(24.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .bg(rgb(theme.background))
                .text_color(rgb(theme.text))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::BOLD)
                        .child("Can be rebuilt"),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(560.))
                        .text_color(dim)
                        .child(REBUILT_LEAD),
                )
                .child(
                    div()
                        .id("rebuilt-rows")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&open.scroll)
                        .flex()
                        .flex_col()
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .children(rows),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(ROW_GAP))
                        .pt(px(12.))
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(dim)
                                .child(plain(&panel.foot())),
                        )
                        .child(cancel)
                        .child(go),
                ),
        )
    }

    pub(super) fn renaming(&self) -> bool {
        self.panels.rename.is_some()
    }

    /// The line of "Rename"'s field that typing goes to.
    pub(super) fn rename_many_line(&self) -> Option<&Line> {
        let open = self.panels.rename.as_ref()?;
        Some(open.form.line_in_focus())
    }

    pub(super) fn edit_rename_many(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Line),
    ) {
        if let Some(open) = &mut self.panels.rename {
            open.form.edit(change);
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    /// F2 with several picked: the panel, for items of one folder.
    pub(super) fn open_rename_many(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.choosing() {
            return;
        }
        let items = self.panel_picks();
        let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        let Some(folder) = pack::folder_of(&paths).map(Path::to_path_buf) else {
            return self.say(rename_many::NOT_ONE_FOLDER, cx);
        };
        let picked = rename_picked(&items);
        if picked.len() < 2 {
            return;
        }
        self.close_properties(cx);
        self.close_settings(cx);
        self.drop_question(cx);
        self.end_rename(window, cx);
        self.panels.selections += 1;
        let (visit, revision) = {
            let tab = self.tabs.active();
            (tab.visit(), tab.revision())
        };
        self.panels.rename = Some(Renaming {
            form: rename_many::Form::new(picked),
            folder,
            asked: self.panels.selections,
            visit,
            changes: self.changes,
            revision,
            stale: true,
            reading: false,
            scroll: UniformListScrollHandle::new(),
        });
        window.focus(&self.focus, cx);
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    pub(super) fn close_rename_many(&mut self, cx: &mut Context<Self>) {
        if self.panels.rename.take().is_some() {
            cx.notify();
        }
    }

    /// Closes the panel once the view has moved on, follows the picks, and
    /// reads the names in the folder again after a change. The disk is read
    /// off the UI thread.
    pub(super) fn sync_rename_many(&mut self, cx: &mut Context<Self>) {
        if self.panels.rename.is_none() {
            return;
        }
        /// What the panel does next, with the borrow of it let go.
        enum Next {
            Close,
            Wait,
            Read {
                asked: u64,
                folder: PathBuf,
                names: Vec<std::ffi::OsString>,
            },
        }
        let items = self.panel_picks();
        let picked = rename_picked(&items);
        let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        let folder = pack::folder_of(&paths).map(Path::to_path_buf);
        let moving = self.choosing() || self.in_trash();
        let (visit, revision) = {
            let tab = self.tabs.active();
            (tab.visit(), tab.revision())
        };
        let changes = self.changes;
        let next = {
            let Some(open) = &mut self.panels.rename else {
                return;
            };
            let stale = open.stale || (open.changes, open.revision) != (changes, revision);
            if moving || open.visit != visit {
                Next::Close
            } else if picked.is_empty() {
                // A list being read again has nothing picked for a moment.
                Next::Wait
            } else if picked.len() < 2 || folder.as_deref() != Some(open.folder.as_path()) {
                Next::Close
            } else {
                let mut read = stale;
                if open.form.picked() != picked.as_slice() {
                    // What was read of the old picks says nothing of these.
                    self.panels.selections += 1;
                    open.form.pick(picked);
                    open.asked = self.panels.selections;
                    open.stale = true;
                    open.reading = false;
                    read = true;
                }
                if open.reading || !read {
                    Next::Wait
                } else {
                    (open.stale, open.reading, open.changes, open.revision) =
                        (false, true, changes, revision);
                    Next::Read {
                        asked: open.asked,
                        folder: open.folder.clone(),
                        names: open.form.names(),
                    }
                }
            }
        };
        match next {
            Next::Close => self.close_rename_many(cx),
            Next::Wait => {}
            Next::Read {
                asked,
                folder,
                names,
            } => {
                let read = cx.background_spawn(async move { rename_many::look(&folder, &names) });
                cx.spawn(async move |this, cx| {
                    let seen = read.await;
                    this.update(cx, |this, cx| {
                        let open = this.panels.rename.as_mut();
                        // The panel has moved on.
                        let Some(open) = open.filter(|open| open.asked == asked) else {
                            return;
                        };
                        open.form.seen(seen);
                        open.reading = false;
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    /// A click on one of the panel's fields puts the keyboard in it.
    fn focus_field(
        &mut self,
        field: rename_many::Field,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(open) = &mut self.panels.rename {
            open.form.set_focus(field);
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    fn pick_how(&mut self, how: rename_many::How, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.panels.rename {
            open.form.set_how(how);
            cx.notify();
        }
    }

    /// "Rename": nothing while the foot's message says why not.
    fn press_rename_many(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.panels.rename else {
            return;
        };
        let foot = open.form.foot();
        let pairs = open.form.pairs();
        if !foot.ready || pairs.is_empty() {
            return;
        }
        let folder = open.folder.clone();
        let title = format!("Renaming {}", item_count(pairs.len()));
        self.close_rename_many(cx);
        let lane = jobs::drive_of(&folder, self.files.mounts());
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| jobs::rename_many(history, &folder, pairs, control),
        );
    }

    /// A key while the "Rename" panel is open; false is plain typing.
    pub(super) fn rename_many_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if held.alt || held.platform {
            return false;
        }
        let (word, extend) = (held.control, held.shift);
        let press = self.panels.rename.as_ref();
        let press = press.and_then(|open| open.form.press(key));
        match (held.control, key) {
            (false, "escape") => self.close_rename_many(cx),
            (false, "enter" | "space") if press.is_some() => match press.filter(|_| !repeated) {
                Some(rename_many::Press::How(how)) => self.pick_how(how, cx),
                Some(rename_many::Press::Cancel) => self.close_rename_many(cx),
                Some(rename_many::Press::Rename) => self.press_rename_many(window, cx),
                None => {}
            },
            (false, "tab") => {
                if let Some(open) = &mut self.panels.rename {
                    open.form.tab(if extend { -1 } else { 1 });
                    window.notify_text_input_changed(&self.focus);
                    cx.notify();
                }
            }
            (_, "left") => self.edit_rename_many(window, cx, |line| line.left(word, extend)),
            (_, "right") => self.edit_rename_many(window, cx, |line| line.right(word, extend)),
            (_, "home") => self.edit_rename_many(window, cx, |line| line.home(extend)),
            (_, "end") => self.edit_rename_many(window, cx, |line| line.end(extend)),
            (_, "backspace") => self.edit_rename_many(window, cx, |line| {
                line.backspace(word);
            }),
            (_, "delete") => self.edit_rename_many(window, cx, |line| line.delete(word)),
            (true, "a") => self.edit_rename_many(window, cx, |line| line.select_all()),
            (true, "c" | "x") => {
                let Some(line) = self.rename_many_line() else {
                    return true;
                };
                let selected = line.selection();
                if !selected.is_empty() {
                    let text = line.text()[selected].to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if key == "x" {
                        self.edit_rename_many(window, cx, |line| line.insert(""));
                    }
                }
            }
            (true, "v") => {
                let text = cx.read_from_clipboard().and_then(|item| item.text());
                if let Some(text) = text {
                    self.edit_rename_many(window, cx, |line| {
                        line.insert(&text);
                    });
                }
            }
            _ => return super::command(key, held.control, held.alt, held.shift).is_some(),
        }
        true
    }

    pub(super) fn rename_many_view(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let open = self.panels.rename.as_ref()?;
        let form = &open.form;
        let dim = rgb(theme::now().dim);
        let row = |name: &'static str| {
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .child(
                    div()
                        .w(px(FACT_NAME))
                        .flex_shrink_0()
                        .text_color(dim)
                        .child(name),
                )
        };
        let hows = [
            (
                "rename-change",
                "Change the names",
                rename_many::How::Change,
            ),
            (
                "rename-number",
                "New name and number",
                rename_many::How::Number,
            ),
        ]
        .map(|(id, label, how)| {
            let focused = form.spot() == rename_many::Spot::How(how);
            ringed(button(id, label, form.how() == how), focused)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.pick_how(how, cx)))
        });
        let fields: Vec<gpui::Div> = form
            .fields()
            .iter()
            .map(|&field| rename_field(cx, form, field))
            .collect();
        let header = div()
            .flex_shrink_0()
            .flex()
            .gap(px(ROW_GAP))
            .pl(px(ROW_LEFT))
            .pr(px(ROW_RIGHT))
            .text_size(px(12.))
            .text_color(dim)
            .child(div().flex_1().min_w_0().child("Now"))
            .child(div().flex_1().min_w_0().child("New name"));
        let table = uniform_list(
            "rename-rows",
            form.rows().len(),
            cx.processor(|this: &mut Self, range: std::ops::Range<usize>, _, _| {
                let Some(open) = &this.panels.rename else {
                    return Vec::new();
                };
                let rows = open.form.rows();
                range
                    .filter_map(|ix| {
                        let row = rows.get(ix)?;
                        let (dim, tint) = (rgb(theme::now().dim), rgb(theme::now().selected));
                        let new = div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .when(row.bad.is_some(), |d| d.bg(tint))
                            .child(
                                div()
                                    .flex()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .when(row.differs, |d| d.text_color(rgb(theme::now().text)))
                                    .when(!row.differs, |d| d.text_color(dim))
                                    .children(row.parts().into_iter().map(|(text, changed)| {
                                        div()
                                            .flex_shrink_0()
                                            .when(changed, |d| d.bg(tint))
                                            .child(text.to_string())
                                    })),
                            )
                            .when(row.bad.is_some(), |d| {
                                d.child(div().text_size(px(12.)).truncate().child(
                                    row.bad.as_ref().map(|why| why.said()).unwrap_or_default(),
                                ))
                            });
                        Some(
                            div()
                                .id(("rename-row", ix))
                                .h(px(RENAME_ROW))
                                .w_full()
                                .flex()
                                .items_start()
                                .gap(px(ROW_GAP))
                                .pl(px(ROW_LEFT))
                                .pr(px(ROW_RIGHT))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .pt(px(4.))
                                        .text_color(dim)
                                        .child(row.now.clone()),
                                )
                                .child(div().flex_1().min_w_0().pt(px(4.)).child(new)),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&open.scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        let foot = form.foot();
        let cancel = button("rename-cancel", "Cancel", false);
        let cancel = ringed(cancel, form.spot() == rename_many::Spot::Cancel)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_rename_many(cx)));
        let rename = button("rename-go", foot.button.clone(), foot.ready);
        let rename = ringed(rename, form.spot() == rename_many::Spot::Go)
            .when(!foot.ready, |d| d.text_color(dim))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.press_rename_many(window, cx);
            }));
        Some(
            div()
                .id("rename")
                .absolute()
                .inset_0()
                // Nothing below is clicked or scrolled through it.
                .occlude()
                .overflow_hidden()
                .p(px(24.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .bg(rgb(theme::now().background))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::BOLD)
                        .child(plain(&form.title())),
                )
                .child(row("How").children(hows))
                .children(fields)
                .when(form.how() == rename_many::How::Number, |d| {
                    d.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .gap(px(ROW_GAP))
                            .child(div().w(px(FACT_NAME)).flex_shrink_0())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(dim)
                                    .child(NUMBER_NOTE),
                            ),
                    )
                })
                .child(header)
                .child(table)
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(ROW_GAP))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(dim)
                                .child(plain(&foot.said)),
                        )
                        .child(cancel)
                        .child(rename),
                ),
        )
    }

    pub(super) fn properties_open(&self) -> bool {
        self.panels.properties.is_some()
    }

    /// Has the panel follow the selection, and look again after changes. The
    /// disk is read off the UI thread.
    pub(super) fn sync_properties(&mut self, cx: &mut Context<Self>) {
        // The clash choosing has the stage to itself.
        if self.choosing() {
            self.panels.properties = None;
        }
        if self.panels.properties.is_none() {
            return;
        }
        let paths: Vec<PathBuf> = if self.in_trash() {
            let picked = self.trash_picked();
            picked.into_iter().map(|item| item.file).collect()
        } else if self.showing_results() {
            let hit = self.search.selected();
            hit.map(|hit| hit.path.clone()).into_iter().collect()
        } else {
            let files = self.selected_files();
            let mut paths: Vec<PathBuf> = files.into_iter().map(|item| item.path).collect();
            // With nothing selected, the folder's own.
            if paths.is_empty() {
                paths.push(self.tabs.active().path().to_path_buf());
            }
            paths
        };
        let changes = self.changes;
        let Some(open) = &mut self.panels.properties else {
            return;
        };
        if open.panel.paths != paths {
            self.panels.selections += 1;
            open.asked = self.panels.selections;
            open.panel = props::Panel::new(paths, me());
            (open.stale, open.reading) = (true, false);
        }
        if open.reading || !(open.stale || open.changes != changes) {
            return;
        }
        (open.stale, open.reading, open.changes) = (false, true, changes);
        let (asked, paths) = (open.asked, open.panel.paths.clone());
        let read = cx.background_spawn(async move { props::read(&paths) });
        cx.spawn(async move |this, cx| {
            let entries = read.await;
            let first = this.update(cx, |this, cx| {
                let open = this.panels.properties.as_mut();
                // The view has moved on.
                let Some(open) = open.filter(|open| open.asked == asked) else {
                    return false;
                };
                let first = open.panel.entries().is_none();
                open.panel.arrived(entries);
                open.reading = false;
                cx.notify();
                first
            });
            if !matches!(first, Ok(true)) {
                return;
            }
            // The count grows on the screen while it goes on.
            loop {
                cx.background_executor().timer(COUNT_TICK).await;
                let going = this.update(cx, |this, cx| {
                    let open = this.panels.properties.as_ref();
                    let Some(open) = open.filter(|open| open.asked == asked) else {
                        return false;
                    };
                    cx.notify();
                    open.panel.counting()
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_permissions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &mut self.panels.properties else {
            return;
        };
        if let props::Press::Apply { items, add, remove } = open.panel.press() {
            self.queue(
                "/".into(),
                "Changing permissions".into(),
                None,
                false,
                window,
                cx,
                move |history, control| jobs::permissions(history, items, add, remove, control),
            );
        }
        cx.notify();
    }

    /// The panel over the stage.
    pub(super) fn properties_view(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let panel = &self.panels.properties.as_ref()?.panel;
        let now = now();
        let when = |seconds| {
            Date::local(seconds).map_or_else(|| "unknown".into(), |then| stamp(then, now))
        };
        let dim = rgb(theme::now().dim);
        let row = |name: &'static str| {
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .child(
                    div()
                        .w(px(FACT_NAME))
                        .flex_shrink_0()
                        .text_color(dim)
                        .child(name),
                )
        };
        let facts = panel.facts(when).into_iter().map(|(name, value)| {
            row(name)
                .items_start()
                .child(div().flex_1().min_w_0().child(plain(&value)))
        });
        // What lies in the Trash is left as it is.
        let switches = (panel.switches() && !self.in_trash()).then(|| {
            let rows = SWITCHES.iter().map(|&(who, bits)| {
                row(who).children(bits.map(|(bit, label, differs)| {
                    let switch = panel.switch(bit);
                    let label = match switch {
                        props::Switch::Mixed => differs,
                        props::Switch::On | props::Switch::Off => label,
                    };
                    let id = format!("mode-{bit:o}");
                    button(id, label, switch == props::Switch::On).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            if let Some(open) = &mut this.panels.properties {
                                open.panel.touch(bit);
                                cx.notify();
                            }
                        },
                    ))
                }))
            });
            let warning = panel.warning();
            let label = if warning.is_some() {
                "Apply anyway"
            } else {
                "Apply"
            };
            let apply = button("apply-permissions", label, panel.changed()).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.apply_permissions(window, cx)),
            );
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(ROW_GAP))
                .child(div().font_weight(FontWeight::BOLD).child("Permissions"))
                .children(rows)
                .children(
                    warning
                        .map(|warning| div().font_weight(FontWeight::BOLD).child(plain(&warning))),
                )
                .child(div().flex().child(apply))
        });
        Some(
            div()
                .id("properties")
                .absolute()
                .inset_0()
                // Nothing below is clicked or scrolled through it.
                .occlude()
                .overflow_y_scroll()
                .p(px(24.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .bg(rgb(theme::now().background))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::BOLD)
                        .child(plain(&panel.title())),
                )
                .children(facts)
                .children(switches)
                .children(
                    panel
                        .refusal()
                        .map(|why| div().flex_shrink_0().child(plain(&why))),
                ),
        )
    }

    pub(super) fn choosing(&self) -> bool {
        self.panels.choosing.is_some()
    }

    pub(super) fn in_trash(&self) -> bool {
        self.panels.trash.is_some()
    }

    /// Takes a question of a step: it is asked now, or after the one on show.
    pub(super) fn ask(
        &mut self,
        ask: Box<Ask>,
        cut: Option<Held>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panels.asks.push_back((ask, cut));
        self.next_ask(window, cx);
    }

    fn next_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panels.choosing.is_some() {
            return;
        }
        let Some((ask, cut)) = self.panels.asks.pop_front() else {
            return;
        };
        self.end_rename(window, cx);
        self.drop_question(cx);
        // The choosing takes the list's column.
        self.leave_wide(cx);
        self.panels.choosing = Some(Choosing {
            duel: Duel::new(*ask),
            cut,
            looked: None,
            looks: [Look::Plain, Look::Plain],
        });
        self.panels.duel_scroll = UniformListScrollHandle::new();
        cx.notify();
    }

    fn drop_looks(looks: [Look; 2], window: &mut Window, cx: &mut Context<Self>) {
        for look in looks {
            if let Look::Picture((image, _)) = look {
                cx.drop_image(image, Some(window));
            }
        }
    }

    /// Before a frame: reads the two versions of the clash looked at.
    pub(super) fn sync_looks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cache = self.cache_home.clone();
        let Some(choosing) = &mut self.panels.choosing else {
            return;
        };
        let at = choosing.duel.at();
        if choosing.looked == Some(at) {
            return;
        }
        let Some(clash) = choosing.duel.ask.clashes.get(at) else {
            return;
        };
        choosing.looked = Some(at);
        let old = (clash.target.clone(), clash.old.kind);
        let new = (clash.source.clone(), clash.new.kind);
        let before = std::mem::replace(&mut choosing.looks, [Look::Coming, Look::Coming]);
        self.panels.looks_asked += 1;
        let asked = self.panels.looks_asked;
        Self::drop_looks(before, window, cx);
        let read = cx.background_spawn(async move {
            [
                look_at(&old.0, old.1, &cache),
                look_at(&new.0, new.1, &cache),
            ]
        });
        cx.spawn_in(window, async move |this, cx| {
            let looks = read.await;
            this.update_in(cx, |this, window, cx| {
                match &mut this.panels.choosing {
                    Some(choosing) if this.panels.looks_asked == asked => {
                        choosing.looks = looks;
                    }
                    // The view has moved on.
                    _ => Self::drop_looks(looks, window, cx),
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn duel(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Duel)) {
        if let Some(choosing) = &mut self.panels.choosing {
            change(&mut choosing.duel);
            let at = choosing.duel.at();
            self.panels
                .duel_scroll
                .scroll_to_item(at, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    /// Escape: nothing is done.
    fn cancel_choosing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(choosing) = self.panels.choosing.take() else {
            return;
        };
        if let Some(held) = choosing.cut {
            self.files.shelf.give_back(held);
        }
        Self::drop_looks(choosing.looks, window, cx);
        self.next_ask(window, cx);
        cx.notify();
    }

    /// Enter: runs the step, once every clash has a choice.
    fn finish_choosing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(answers) = self.panels.choosing.as_ref().and_then(|c| c.duel.answers()) else {
            return;
        };
        let redo = self
            .panels
            .choosing
            .as_ref()
            .is_some_and(|c| matches!(c.duel.ask.from, From::Redo { .. }));
        // A redo cannot start beside another step: the choices stay until then.
        if redo && !self.files.idle() {
            return self.say("Wait until the files are done", cx);
        }
        let Some(choosing) = self.panels.choosing.take() else {
            return;
        };
        Self::drop_looks(choosing.looks, window, cx);
        match choosing.duel.ask.from {
            From::Transfer {
                sources,
                folder,
                mode,
            } => {
                let how = match mode {
                    Mode::Copy => How::Copy,
                    Mode::Move => How::Move,
                };
                self.transfer(sources, folder, how, choosing.cut, answers, window, cx);
            }
            From::Redo { position, target } => {
                self.travel(To::At(target), Some(position), answers, window, cx);
            }
        }
        self.next_ask(window, cx);
        cx.notify();
    }

    /// A key while clashes are chosen about. Every key is taken.
    pub(super) fn duel_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if held.control || held.alt || held.platform {
            return;
        }
        match key {
            "up" => self.duel(cx, |duel| duel.step(-1)),
            "down" => self.duel(cx, |duel| duel.step(1)),
            // A held key must not answer one clash after another.
            _ if repeated => {}
            "1" => self.choose_version(Choice::Keep, cx),
            "2" => self.choose_version(Choice::Take, cx),
            "3" => self.choose_version(Choice::Both, cx),
            "enter" => self.finish_choosing(window, cx),
            "escape" => self.cancel_choosing(window, cx),
            _ => {}
        }
    }

    fn choose_version(&mut self, choice: Choice, cx: &mut Context<Self>) {
        self.duel(cx, |duel| {
            duel.choose(choice);
        });
    }

    /// The file column while clashes are chosen about.
    pub(super) fn duel_column(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let choosing = self.panels.choosing.as_ref()?;
        let duel = &choosing.duel;
        let count = duel.ask.clashes.len();
        let title = match count {
            1 => "1 clash".to_string(),
            count => format!("{count} clashes"),
        };
        let (into, run) = match &duel.ask.from {
            From::Transfer { folder, mode, .. } => (
                format!("Into {}", plain(&folder.to_string_lossy())),
                match mode {
                    Mode::Copy => "Copy now",
                    Mode::Move => "Move now",
                },
            ),
            From::Redo { .. } => ("Doing a step again".into(), "Do it now"),
        };
        let rows = uniform_list(
            "clashes",
            count,
            cx.processor(|this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                let Some(choosing) = &this.panels.choosing else {
                    return Vec::new();
                };
                let duel = &choosing.duel;
                range
                    .filter_map(|ix| {
                        let clash = duel.ask.clashes.get(ix)?;
                        let name = clash.target.file_name().unwrap_or_default();
                        // Which of several files of one name it is.
                        let above = clash.target.parent().map(folder_name).unwrap_or_default();
                        let name = format!("{above} / {}", name.to_string_lossy());
                        Some(
                            div()
                                .id(("clash", ix))
                                .h(px(30.))
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(px(ROW_GAP))
                                .pl(px(ROW_LEFT))
                                .pr(px(ROW_RIGHT))
                                .when(ix == duel.at(), |d| d.bg(rgb(theme::now().selected)))
                                .child(div().flex_1().min_w_0().truncate().child(plain(&name)))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(13.))
                                        .text_color(rgb(theme::now().dim))
                                        .child(said_of(duel.pick(ix))),
                                )
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.duel(cx, |duel| duel.select(ix));
                                })),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.panels.duel_scroll)
        .size_full();
        let left = duel.left();
        let buttons = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .px(px(ROW_LEFT))
            .py(px(10.))
            .child(if left > 0 {
                div().child(format!("{left} left to decide"))
            } else {
                div().child(button("run-choices", run, true).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.finish_choosing(window, cx)
                    }),
                ))
            })
            .child(
                button("newest", "Newest for all", false).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.duel(cx, Duel::newest_for_all);
                    },
                )),
            )
            .child(button("cancel-choosing", "Cancel", false).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.cancel_choosing(window, cx)),
            ));
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_shrink_0()
                        .pt(px(20.))
                        .px(px(ROW_LEFT))
                        .pb(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .truncate()
                                .text_color(rgb(theme::now().dim))
                                .child(into),
                        )
                        .child(
                            div()
                                .text_size(px(28.))
                                .font_weight(FontWeight::BOLD)
                                .child(title),
                        )
                        .child(div().text_color(rgb(theme::now().dim)).child(
                            "Pick which version stays. A replaced file goes to the Trash. \
                             A file you don't take stays where it was.",
                        )),
                )
                .child(div().flex_1().min_h_0().child(rows))
                .child(buttons),
        )
    }

    /// Both versions of the clash looked at, one above the other.
    pub(super) fn duel_stage(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let choosing = self.panels.choosing.as_ref()?;
        let duel = &choosing.duel;
        let at = duel.at();
        let clash = duel.ask.clashes.get(at)?;
        let (old, new) = duel.ask.weights.get(at).copied()?;
        let pick = duel.pick(at);
        let now = now();
        let newer = clash::newer(clash);
        let side = |ix: usize, choice: Choice, cx: &mut Context<Self>| {
            let (path, side, weight, title, key) = if ix == 0 {
                (&clash.target, clash.old, old, "Keep this", "1")
            } else {
                (&clash.source, clash.new, new, "Take this", "2")
            };
            let folder = path.parent().map(folder_name).unwrap_or_default();
            let place = if ix == 0 {
                format!("Already in {}", plain(&folder))
            } else {
                format!("Coming from {}", plain(&folder))
            };
            let date = Date::local(side.id.mtime.0).map(|date| stamp(date, now));
            let latest = matches!((ix, newer), (0, Some(Newer::Old)) | (1, Some(Newer::New)));
            let chosen = pick == Some(choice);
            let may = clash.allows(choice);
            let shown = match &choosing.looks[ix] {
                Look::Picture(picture) => picture_view(picture, window.scale_factor()),
                Look::Text(lines) => div()
                    .size_full()
                    .p(px(16.))
                    .overflow_hidden()
                    .font_family(self.mono.clone())
                    .text_size(px(13.))
                    .children(
                        lines
                            .iter()
                            .map(|line| div().h(px(20.)).whitespace_nowrap().child(line.clone())),
                    ),
                look => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(28.))
                    .text_color(rgb(theme::now().dim))
                    .child(match look {
                        Look::Coming => "Reading…".to_string(),
                        _ => held_by(side.kind, weight),
                    }),
            };
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .bg(rgb(theme::now().raised))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_hidden()
                        .child(shown),
                )
                .child(
                    div()
                        .id(("version", ix))
                        .w(px(232.))
                        .flex_shrink_0()
                        .h_full()
                        .p(px(16.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .bg(rgb(if chosen {
                            theme::now().accent
                        } else {
                            theme::now().frame
                        }))
                        .text_color(rgb(if chosen {
                            theme::now().on_accent
                        } else if may {
                            theme::now().text
                        } else {
                            theme::now().dim
                        }))
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .child(format!("{key}  {title}")),
                        )
                        .child(div().truncate().child(place))
                        .child(held_by(side.kind, weight))
                        .children(date)
                        .when(latest, |d| {
                            d.child(div().font_weight(FontWeight::BOLD).child("Newer"))
                        })
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.choose_version(choice, cx);
                        })),
                )
        };
        let name = plain(&clash.target.file_name()?.to_string_lossy());
        let here = side(0, Choice::Keep, cx);
        let coming = side(1, Choice::Take, cx);
        Some(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(here)
                .child(coming)
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(ROW_GAP))
                        .p(px(12.))
                        .child(div().flex_1().min_w_0().truncate().child(format!(
                            "{name}  {} of {}",
                            at + 1,
                            duel.ask.clashes.len()
                        )))
                        .child(
                            button(
                                "both",
                                "3  Keep both, rename the new one",
                                pick == Some(Choice::Both),
                            )
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _, cx| {
                                    this.choose_version(Choice::Both, cx);
                                },
                            )),
                        ),
                ),
        )
    }

    /// Takes the steps as they are now, unless a step holds them.
    pub(super) fn sync_strip(&mut self) {
        if !self.panels.stale {
            return;
        }
        let Some(strip) = self.files.strip() else {
            return;
        };
        if strip != self.panels.strip {
            self.panels.strip = strip;
            self.panels
                .strip_scroll
                .scroll_to_item(self.panels.strip.shown());
        }
        self.panels.stale = false;
    }

    /// The strip at the bottom: the running steps, then one entry per step.
    pub(super) fn strip_view(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let steps = self.steps_view(cx);
        let strip = &self.panels.strip;
        if steps.is_empty() && strip.is_empty() {
            return None;
        }
        let mut entries = div()
            .id("strip")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .gap(px(4.))
            .overflow_x_scroll()
            .track_scroll(&self.panels.strip_scroll);
        let mut undone = false;
        for (ix, entry) in strip.entries().enumerate() {
            if entry.undone && !std::mem::replace(&mut undone, true) {
                entries = entries.child(
                    div()
                        .flex_shrink_0()
                        .px(px(6.))
                        .text_color(rgb(theme::now().dim))
                        .child("Undone"),
                );
            }
            let to = entry.to;
            entries = entries.child(
                div()
                    .id(("step", ix))
                    .flex_shrink_0()
                    .max_w(px(260.))
                    .truncate()
                    .px(px(8.))
                    .py(px(3.))
                    .whitespace_nowrap()
                    .when(entry.current, |d| {
                        d.font_weight(FontWeight::BOLD).bg(rgb(theme::now().frame))
                    })
                    .when(entry.undone, |d| {
                        d.text_color(rgb(theme::now().dim))
                            .opacity(theme::now().undone)
                    })
                    .hover(|d| d.bg(rgb(theme::now().selected)))
                    .map(|d| {
                        if !entry.gone {
                            return d.child(entry.label);
                        }
                        // Beside the label, so that a long one does not cut
                        // it off.
                        d.flex()
                            .gap(px(4.))
                            .text_color(rgb(theme::now().dim))
                            .opacity(theme::now().undone)
                            .child(div().min_w_0().truncate().child(entry.label))
                            .child(div().flex_shrink_0().child("· deleted for good"))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.travel(To::At(to), None, Default::default(), window, cx);
                    })),
            );
        }
        Some(
            div()
                .flex_shrink_0()
                .w_full()
                .flex()
                .flex_col()
                .bg(rgb(theme::now().raised))
                .text_size(px(13.))
                .children(steps)
                .when(!strip.is_empty(), |d| {
                    d.child(div().h(px(34.)).flex().px(px(ROW_LEFT)).child(entries))
                }),
        )
    }

    /// Ctrl+Z, Ctrl+Shift+Z and a click in the strip.
    pub(super) fn travel(
        &mut self,
        to: To,
        from: Option<usize>,
        answers: clash::Answers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing() {
            return self.say("Decide the clashes first, or cancel", cx);
        }
        // A step still running is not yet in the history.
        if !self.files.idle() {
            return self.say("Wait until the files are done", cx);
        }
        match to {
            To::Undo if !self.panels.strip.can_undo() => {
                return self.say("Nothing to undo", cx);
            }
            To::Redo if !self.panels.strip.can_redo() => {
                return self.say("Nothing to redo", cx);
            }
            _ => {}
        }
        let title = match to {
            To::Undo => "Undoing",
            To::Redo => "Doing again",
            To::At(_) => "Going through the history",
        };
        self.queue(
            "/".into(),
            title.into(),
            None,
            false,
            window,
            cx,
            move |history, control| {
                let moved = from.is_some_and(|from| {
                    history
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .position()
                        != from
                });
                if moved {
                    return jobs::Done::told("The history has moved on; nothing was done");
                }
                match Trash::from_env() {
                    Ok(trash) => jobs::travel(history, to, &answers, &trash, control),
                    Err(error) => jobs::Done::told(format!("The Trash is not there: {error}")),
                }
            },
        );
    }

    /// Looks, once at start and off the UI thread, for steps that were cut
    /// off.
    pub(super) fn read_cut_off(&mut self, cx: &mut Context<Self>) {
        let read = cx.background_spawn(async {
            match Journal::folder() {
                Ok(folder) => jobs::at_start(&folder),
                Err(error) => {
                    log::warn!("journals: {error}");
                    Vec::new()
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let found = read.await;
            let _ = this.update(cx, |this, cx| {
                this.panels.cut_off = found;
                cx.notify();
            });
        })
        .detach();
    }

    fn dismiss_cut_off(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.panels.cut_off.len() {
            return;
        }
        let journal = self.panels.cut_off.remove(ix).journal;
        cx.background_spawn(async move {
            if let Err(error) = journal::told(&journal) {
                log::warn!("journal {}: {error}", journal.display());
            }
        })
        .detach();
        cx.notify();
    }

    /// The notices of cut-off steps, in the place of the reports.
    fn cut_off_notices(&self, cx: &mut Context<Self>) -> Vec<gpui::Div> {
        let notice = |(ix, step): (usize, &Unfinished)| {
            let open = step.folder.clone().map(|folder| {
                button(format!("cut-off-open-{ix}"), "Open folder", false).on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        let folder = folder.clone();
                        this.change(window, cx, |tabs| {
                            if tabs.active().path() != folder {
                                tabs.navigate(folder);
                            }
                        });
                    },
                ))
            });
            let dismiss = button(format!("cut-off-dismiss-{ix}"), "Dismiss", false).on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.dismiss_cut_off(ix, cx);
                }),
            );
            // The buttons are below, so that the paths have the full width.
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(ROW_GAP))
                .px(px(ROW_LEFT))
                .py(px(10.))
                .child(
                    div()
                        .min_w_0()
                        .font_weight(FontWeight::BOLD)
                        .children(step.lines().iter().map(|line| div().child(plain(line)))),
                )
                .child(div().flex().gap(px(ROW_GAP)).children(open).child(dismiss))
        };
        self.panels.cut_off.iter().enumerate().map(notice).collect()
    }

    /// Tells of a known newer version at once, and looks for one shortly after
    /// the start and then each hour.
    pub(super) fn follow_updates(&mut self, cx: &mut Context<Self>) {
        let Some(source) = Source::built_in() else {
            return;
        };
        if !source.can_ask() {
            log::warn!("update: curl is missing, so new versions are not looked for");
            return;
        }
        let source = Arc::new(source);
        self.panels.updates.source = Some(source.clone());
        let start = cx.background_spawn(async move {
            let running = std::env::current_exe().ok();
            let program = running.and_then(|path| Program::installed(&path));
            let state = update::state_folder();
            let off = state.as_deref().is_some_and(|state| Kept::load(state).off);
            let known = state.and_then(|state| {
                update::known(&source, &state, env!("CARGO_PKG_VERSION"), seconds())
            });
            (program, off, known)
        });
        cx.spawn(async move |this, cx| {
            let (program, off, known) = start.await;
            let kept = this.update(cx, |this, cx| {
                let updates = &mut this.panels.updates;
                updates.program = program;
                updates.off = off;
                // "Check now" may have been faster.
                if !updates.by_hand {
                    updates.offer = known;
                }
                cx.notify();
            });
            if kept.is_err() {
                return;
            }
            cx.background_executor().timer(FIRST_LOOK).await;
            while let Ok(look) = this.update(cx, |this, cx| this.look_for_update(cx)) {
                let wait = look.await;
                cx.background_executor().timer(wait).await;
            }
        })
        .detach();
    }

    /// Asks if it is time and shows what is known. The task gives how long it
    /// is until the next look.
    fn look_for_update(&mut self, cx: &mut Context<Self>) -> Task<Duration> {
        let source = self.panels.updates.source.clone();
        let look = cx.background_spawn(async move {
            let (source, state) = (source?, update::state_folder()?);
            let now = seconds();
            let offer = update::check(&source, &state, env!("CARGO_PKG_VERSION"), now);
            Some((offer, update::next_look(&state, now)))
        });
        cx.spawn(async move |this, cx| {
            // Without a source or a state folder there is nothing to do soon.
            let Some((offer, wait)) = look.await else {
                return NOTHING_TO_ASK;
            };
            let _ = this.update(cx, |this, cx| {
                let updates = &mut this.panels.updates;
                // A running install keeps its offer. Switched off, a look
                // finds nothing; what "Check now" found stays.
                if !updates.working && !(updates.off && updates.by_hand) {
                    updates.offer = offer;
                    cx.notify();
                }
            });
            wait
        })
    }

    /// "Check now" in Settings. A found version gets the usual notice.
    pub(super) fn check_now(&mut self, cx: &mut Context<Self>) {
        if !self.settings.looking.start() {
            return;
        }
        let source = self.panels.updates.source.clone();
        let look = cx.background_spawn(async move { look_by_hand(source) });
        cx.spawn(async move |this, cx| {
            let found = look.await;
            let _ = this.update(cx, |this, cx| {
                let found = found.map(|(source, offer)| {
                    let version = offer.as_ref().map(|offer| offer.version);
                    let updates = &mut this.panels.updates;
                    updates.by_hand = offer.is_some();
                    updates.offer = offer;
                    updates.source = Some(source);
                    version
                });
                this.settings.looking.done(found, seconds());
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// "What is new" in Settings: the release page of this version.
    pub(super) fn open_own_page(&mut self, cx: &mut Context<Self>) {
        let open = cx.background_spawn(async {
            let version = update::Version::parse(env!("CARGO_PKG_VERSION"));
            let (Some(source), Some(version)) = (Source::built_in(), version) else {
                return Err("this build has no release page");
            };
            update::open_page(&source.page(version)).map_err(|failure| failure.logged())
        });
        cx.spawn(async move |this, cx| {
            if let Err(plain) = open.await {
                let _ = this.update(cx, |this, cx| this.say(plain, cx));
            }
        })
        .detach();
    }

    /// "New versions" in Settings: the look by itself.
    pub(super) fn set_updates(&mut self, off: bool, cx: &mut Context<Self>) {
        if self.panels.updates.off == off {
            return;
        }
        self.panels.updates.off = off;
        self.panels.updates.by_hand = false;
        let keep = cx.background_spawn(async move {
            if let Some(state) = update::state_folder() {
                Kept::switch(&state, off);
            }
        });
        cx.spawn(async move |this, cx| {
            keep.await;
            if !off {
                let _ = this.update(cx, |this, cx| this.look_for_update(cx).detach());
            }
        })
        .detach();
        cx.notify();
    }

    fn put_off_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = self.panels.updates.offer.take() else {
            return;
        };
        cx.background_spawn(async move {
            if let Some(state) = update::state_folder() {
                Kept::put_off(&state, offer.version, seconds());
            }
        })
        .detach();
        cx.notify();
    }

    fn open_release_page(&mut self, cx: &mut Context<Self>) {
        let updates = &self.panels.updates;
        let (Some(source), Some(offer)) = (&updates.source, &updates.offer) else {
            return;
        };
        let url = source.page(offer.version);
        let open = cx.background_spawn(async move { update::open_page(&url) });
        cx.spawn(async move |this, cx| {
            if let Err(failure) = open.await {
                let plain = failure.logged();
                let _ = this.update(cx, |this, cx| this.say(plain, cx));
            }
        })
        .detach();
    }

    /// "Install": downloads and checks, then swaps the program if no step is
    /// running by then.
    fn install_update(&mut self, cx: &mut Context<Self>) {
        if !self.files.idle() {
            return self.say("Wait until the files are done", cx);
        }
        let updates = &mut self.panels.updates;
        let (Some(source), Some(offer), Some(program)) = (
            updates.source.clone(),
            updates.offer.clone(),
            updates.program.clone(),
        ) else {
            return;
        };
        if std::mem::replace(&mut updates.working, true) {
            return;
        }
        let version = offer.version;
        updates.result = Some(format!("Downloading Spine {version}…").into());
        let (from, wanted) = (source.clone(), offer.clone());
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(DOWNLOAD_TICK).await;
                let going = this.update(cx, |this, cx| {
                    let updates = &mut this.panels.updates;
                    let downloading = updates.working && updates.waiting.is_none();
                    if downloading {
                        updates.result = Some(wanted.downloading(from.arrived()).into());
                        cx.notify();
                    }
                    downloading
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        let prepare =
            cx.background_spawn(async move { update::prepare(&source, &offer, &program) });
        cx.spawn(async move |this, cx| {
            let done = prepare.await;
            let _ = this.update(cx, |this, cx| match done {
                Ok(staged) => this.swap_update(version, staged, cx),
                Err(failure) => this.update_over(version, Err(failure), cx),
            });
        })
        .detach();
        cx.notify();
    }

    /// Swaps the downloaded program in, or keeps it while a file step runs.
    fn swap_update(&mut self, version: update::Version, staged: Staged, cx: &mut Context<Self>) {
        let idle = self.files.idle();
        let swap = cx.background_spawn(async move { staged.swap(idle) });
        cx.spawn(async move |this, cx| {
            let done = swap.await;
            let _ = this.update(cx, |this, cx| match done {
                Ok(None) => this.update_over(version, Ok(()), cx),
                Ok(Some(staged)) => {
                    let updates = &mut this.panels.updates;
                    updates.waiting = Some((version, staged));
                    let said = format!("Spine {version} is installed when the files are done");
                    updates.result = Some(said.into());
                    // The last step may have ended in the meantime.
                    if this.files.idle() && !this.asking_to_close() {
                        this.install_waiting(cx);
                    }
                    cx.notify();
                }
                Err(failure) => this.update_over(version, Err(failure), cx),
            });
        })
        .detach();
    }

    /// For when the last file step has ended.
    pub(super) fn install_waiting(&mut self, cx: &mut Context<Self>) {
        if let Some((version, staged)) = self.panels.updates.waiting.take() {
            self.swap_update(version, staged, cx);
        }
    }

    /// Says what became of installing `version`.
    fn update_over(
        &mut self,
        version: update::Version,
        done: Result<(), update::Failure>,
        cx: &mut Context<Self>,
    ) {
        let updates = &mut self.panels.updates;
        updates.working = false;
        updates.installed = done.is_ok();
        let said = match done {
            Ok(()) => {
                log::info!("update: Spine {version} is installed");
                format!("Spine {version} is installed. Start Spine again to use it")
            }
            Err(failure) => format!("Spine {version} was not installed: {}", failure.logged()),
        };
        updates.result = Some(said.into());
        cx.notify();
    }

    /// The notice of a new version, or what became of installing it.
    fn update_notice(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let updates = &self.panels.updates;
        let mut buttons = div().flex().flex_wrap().gap(px(ROW_GAP));
        let said: SharedString =
            if let Some(result) = &updates.result {
                if !updates.working {
                    buttons = buttons.child(button("update-dismiss", "Dismiss", false).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.panels.updates.result = None;
                            cx.notify();
                        }),
                    ));
                }
                result.clone()
            } else {
                let offer = updates.offer.as_ref()?;
                if (updates.off && !updates.by_hand) || updates.installed {
                    return None;
                }
                if updates.program.is_some() {
                    buttons = buttons.child(button("update-install", "Install", true).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.install_update(cx)),
                    ));
                }
                buttons = buttons
                    .child(button("update-new", "What is new", false).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.open_release_page(cx)),
                    ))
                    .child(button("update-later", "Later", false).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.put_off_update(cx)),
                    ));
                format!("Spine {} is out", offer.version).into()
            };
        Some(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(ROW_GAP))
                .px(px(ROW_LEFT))
                .py(px(10.))
                .child(div().min_w_0().font_weight(FontWeight::BOLD).child(said))
                .child(buttons),
        )
    }

    /// The reports of what did not go as asked, until dismissed.
    pub(super) fn reports_view(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let update = self.update_notice(cx);
        if self.panels.reports.is_empty() && self.panels.cut_off.is_empty() && update.is_none() {
            return None;
        }
        let cut_off = self.cut_off_notices(cx);
        let reports = self.panels.reports.iter().enumerate().map(|(ix, report)| {
            div()
                .flex_shrink_0()
                .flex()
                .items_start()
                .gap(px(ROW_GAP))
                .px(px(ROW_LEFT))
                .py(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::BOLD)
                        .children(report.lines().map(|line| div().child(plain(line)))),
                )
                .child(
                    button(format!("dismiss-{ix}"), "Dismiss", false).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            if ix < this.panels.reports.len() {
                                this.panels.reports.remove(ix);
                            }
                            cx.notify();
                        },
                    )),
                )
        });
        Some(
            div()
                .id("reports")
                .flex_shrink_0()
                .max_h(px(220.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .bg(rgb(theme::now().text))
                .text_color(rgb(theme::now().background))
                .children(update)
                .children(cut_off)
                .children(reports),
        )
    }

    pub(super) fn open_trash(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_search();
        self.end_rename(window, cx);
        self.leave_wide(cx);
        self.close_properties(cx);
        self.close_settings(cx);
        self.panels.trash = Some(TrashView::default());
        self.panels.trash_scroll = UniformListScrollHandle::new();
        self.read_trash(cx);
        cx.notify();
    }

    pub(super) fn leave_trash(&mut self) {
        self.panels.leave_trash();
    }

    /// The selected items of the Trash.
    pub(super) fn trash_picked(&self) -> Vec<Item> {
        let Some(view) = &self.panels.trash else {
            return Vec::new();
        };
        let all = self.trash_items();
        (0..all.len())
            .filter(|ix| view.picked.contains(ix))
            .map(|ix| all[ix].clone())
            .collect()
    }

    /// Whether nothing is listed, also while it is still read.
    pub(super) fn trash_empty(&self) -> bool {
        self.trash_items().is_empty()
    }

    /// A click on the empty space: nothing stays selected.
    pub(super) fn unpick_trashed(&mut self) {
        if let Some(view) = &mut self.panels.trash {
            view.picked.clear();
        }
    }

    /// Selects `items` again. False if one of them is not there any more.
    pub(super) fn pick_trashed(&mut self, items: &[Item]) -> bool {
        let same = |a: &Item, b: &Item| {
            a.file == b.file && a.original == b.original && a.deleted == b.deleted
        };
        let Some(found) = menu::positions(self.trash_items(), items, same) else {
            return false;
        };
        if let (Some(view), Some(&first)) = (&mut self.panels.trash, found.first()) {
            view.cursor = first;
            view.picked = found.into_iter().collect();
        }
        true
    }

    /// The selected row the keyboard is on, and the list it is in.
    pub(super) fn trash_at(&self) -> Option<(usize, UniformListScrollHandle)> {
        let view = self.panels.trash.as_ref()?;
        let ix = Some(view.cursor)
            .filter(|ix| view.picked.contains(ix))
            .or_else(|| view.picked.iter().min().copied())?;
        Some((ix, self.panels.trash_scroll.clone()))
    }

    /// Reads the Trash off the UI thread, while it is on show.
    pub(super) fn read_trash(&mut self, cx: &mut Context<Self>) {
        if self.panels.trash.is_none() {
            return;
        }
        self.panels.reads += 1;
        let asked = self.panels.reads;
        let read = cx.background_spawn(async {
            Trash::from_env()
                .map(|trash| Arc::new(trash.list()))
                .map_err(|error| format!("The Trash is not there: {error}"))
        });
        cx.spawn(async move |this, cx| {
            let listing = read.await;
            this.update(cx, |this, cx| {
                let latest = this.panels.reads == asked;
                if let Some(view) = this.panels.trash.as_mut().filter(|_| latest) {
                    // Rows may stand for other items now.
                    view.picked.clear();
                    let count = listing.as_ref().map_or(0, |l| l.items.len());
                    view.cursor = view.cursor.min(count.saturating_sub(1));
                    view.listing = Some(listing);
                    cx.notify();
                }
            })
        })
        .detach();
    }

    fn trash_items(&self) -> &[Item] {
        match self.panels.trash.as_ref().and_then(|v| v.listing.as_ref()) {
            Some(Ok(listing)) => &listing.items,
            _ => &[],
        }
    }

    fn trash_cursor(&mut self, by: isize, cx: &mut Context<Self>) {
        let last = self.trash_items().len().saturating_sub(1);
        if let Some(view) = &mut self.panels.trash {
            view.cursor = view.cursor.saturating_add_signed(by).min(last);
            view.picked = HashSet::from([view.cursor]);
            let cursor = view.cursor;
            self.panels
                .trash_scroll
                .scroll_to_item(cursor, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    /// "Delete for good…": asks about the selected items.
    pub(super) fn ask_delete_picked(&mut self, cx: &mut Context<Self>) {
        let items = self.trash_picked();
        if items.is_empty() {
            return self.say("Select what to delete first", cx);
        }
        self.ask_delete(items, cx);
    }

    /// "Empty Trash…": asks about all that is listed.
    pub(super) fn ask_empty_trash(&mut self, cx: &mut Context<Self>) {
        let items = self.trash_items().to_vec();
        self.ask_delete(items, cx);
    }

    /// Opens the question on a copy of `items`, and counts their sizes off
    /// the UI thread.
    fn ask_delete(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        let doomed = items
            .iter()
            .map(|item| Doomed {
                item: item.clone(),
                name: plain(&folder_name(&item.original)),
                drive: item.drive().map(|top| plain(&folder_name(top))),
            })
            .collect();
        let Some(question) = Question::new(doomed, self.trash_items().len()) else {
            return;
        };
        // The question has the stage to itself.
        self.close_properties(cx);
        self.close_settings(cx);
        self.close_menu(cx);
        let control = Arc::new(Control::default());
        self.panels.questions += 1;
        let id = self.panels.questions;
        let Some(view) = &mut self.panels.trash else {
            return;
        };
        view.asked = Some(Asked {
            question,
            control: control.clone(),
            id,
        });
        let count = cx.background_spawn(async move {
            Trash::from_env()
                .ok()
                .map(|trash| trash.sizes(&items, &control))
        });
        cx.spawn(async move |this, cx| {
            let Some(sizes) = count.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let view = this.panels.trash.as_mut();
                let asked = view.and_then(|view| view.asked.as_mut());
                // The question may be answered, and another one open.
                if let Some(asked) = asked.filter(|asked| asked.id == id) {
                    asked.question.counted(sizes);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Keeping: closes the question, if one is open.
    pub(super) fn drop_question(&mut self, cx: &mut Context<Self>) {
        let view = self.panels.trash.as_mut();
        if view.and_then(|view| view.asked.take()).is_some() {
            cx.notify();
        }
    }

    /// A key while the question is open. False for keys that do what they
    /// always do, and without a question.
    pub(super) fn question_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let view = self.panels.trash.as_mut();
        let Some(asked) = view.and_then(|view| view.asked.as_mut()) else {
            return false;
        };
        let combined = held.control || held.alt || held.platform;
        match asked.question.key(key, combined, repeated) {
            Press::Pass => return false,
            Press::Nothing => cx.notify(),
            Press::Keep => self.drop_question(cx),
            Press::Delete => self.delete_for_good(window, cx),
        }
        true
    }

    /// "Delete for good" in the question: exactly the items it holds.
    fn delete_for_good(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &mut self.panels.trash else {
            return;
        };
        let Some(asked) = view.asked.take() else {
            return;
        };
        view.picked.clear();
        let items = asked.question.items();
        let Some(first) = items.first() else {
            return;
        };
        let lane = jobs::drive_of(&first.file, self.files.mounts());
        let title = format!("Deleting {} for good", item_count(items.len()));
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| match Trash::from_env() {
                Ok(trash) => jobs::purge(history, &items, &trash, control),
                Err(error) => jobs::Done::told(format!("The Trash is not there: {error}")),
            },
        );
        cx.notify();
    }

    /// The question, over the stage.
    fn question_view(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let question = &self.panels.trash.as_ref()?.asked.as_ref()?.question;
        let dim = rgb(theme::now().dim);
        let row = || {
            div()
                .flex_shrink_0()
                .flex()
                .gap(px(16.))
                .py(px(7.))
                .border_b_1()
                .border_color(rgb(theme::now().frame))
        };
        let rows = question.rows().into_iter().map(|(name, size)| {
            row()
                .child(div().flex_1().min_w_0().truncate().child(name.to_string()))
                .children(size.map(|size| div().flex_shrink_0().text_color(dim).child(size)))
        });
        // The ring shows where the focus is.
        let ringed = |button: gpui::Stateful<gpui::Div>, focused: bool| {
            button.border_2().border_color(rgb(if focused {
                theme::now().text
            } else {
                theme::now().background
            }))
        };
        let keep = ringed(
            button("keep", question.keep_label(), false),
            question.focus() == Focus::Keep,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.drop_question(cx)));
        let delete = ringed(
            button("delete-for-good", "Delete for good", true),
            question.focus() == Focus::Delete,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.delete_for_good(window, cx)));
        Some(
            div()
                .id("question")
                .absolute()
                .inset_0()
                // Nothing below is clicked or scrolled through it.
                .occlude()
                .overflow_y_scroll()
                .p(px(24.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .bg(rgb(theme::now().background))
                .text_color(rgb(theme::now().text))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(32.))
                        .font_weight(FontWeight::BOLD)
                        .child(question.title()),
                )
                .child(div().flex_shrink_0().child(question.warning()))
                .children(
                    question
                        .drives()
                        .map(|line| div().flex_shrink_0().child(line)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .mt(px(10.))
                        .border_t_1()
                        .border_color(rgb(theme::now().frame))
                        .children(rows)
                        .children(question.more().map(|more| row().child(more))),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .gap(px(10.))
                        .mt(px(10.))
                        .child(keep)
                        .child(delete),
                ),
        )
    }

    /// A key while the Trash is shown. False for keys that do what they
    /// always do.
    pub(super) fn trash_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if held.control && key == "a" {
            let count = self.trash_items().len();
            if let Some(view) = &mut self.panels.trash {
                view.picked = (0..count).collect();
                cx.notify();
            }
            return true;
        }
        // The menu keys do here what they do elsewhere.
        if held.control
            || held.alt
            || held.platform
            || key == "menu"
            || (key == "f10" && held.shift)
        {
            return false;
        }
        match key {
            "up" => self.trash_cursor(-1, cx),
            "down" => self.trash_cursor(1, cx),
            "home" => self.trash_cursor(isize::MIN, cx),
            "end" => self.trash_cursor(isize::MAX, cx),
            "escape" => {
                // The first only closes the panel.
                if !self.close_properties(cx) {
                    self.leave_trash();
                    cx.notify();
                }
            }
            "f5" => self.read_trash(cx),
            // Only here, and it asks first. Not with Shift.
            "delete" if !held.shift && !repeated => self.ask_delete_picked(cx),
            // Nothing else: no key here may act on the folder behind.
            _ => {}
        }
        true
    }

    pub(super) fn put_back_picked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &self.panels.trash else {
            return;
        };
        let all = self.trash_items();
        let items: Vec<Item> = (0..all.len())
            .filter(|ix| view.picked.contains(ix))
            .map(|ix| all[ix].clone())
            .collect();
        let Some(first) = items.first() else {
            return self.say("Select what to put back first", cx);
        };
        let lane = jobs::drive_of(&first.original, self.files.mounts());
        let title = format!("Putting back {}", item_count(items.len()));
        // Not to be put back twice while this runs.
        if let Some(view) = &mut self.panels.trash {
            view.picked.clear();
            view.asked = None;
        }
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| match Trash::from_env() {
                Ok(trash) => jobs::put_back(history, &items, &trash, control),
                Err(error) => jobs::Done::told(format!("The Trash is not there: {error}")),
            },
        );
    }

    /// The file column while the Trash is shown.
    pub(super) fn trash_column(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let view = self.panels.trash.as_ref()?;
        let note = |text: String| {
            div()
                .px(px(ROW_LEFT))
                .text_color(rgb(theme::now().dim))
                .child(text)
                .into_any_element()
        };
        let list = match &view.listing {
            None => note("Reading…".into()),
            Some(Err(error)) => note(error.clone()),
            Some(Ok(listing)) if listing.items.is_empty() => note("Empty".into()),
            Some(Ok(listing)) => uniform_list(
                "trash",
                listing.items.len(),
                cx.processor(|this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                    let now = now();
                    range
                        .filter_map(|ix| this.trash_row(ix, now, cx))
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.panels.trash_scroll)
            .size_full()
            .into_any_element(),
        };
        let unreadable = match &view.listing {
            Some(Ok(listing)) if !listing.unreadable.is_empty() => Some(format!(
                "{} in the Trash could not be read",
                item_count(listing.unreadable.len())
            )),
            _ => None,
        };
        let column =
            |width: f32, name: &'static str| div().w(px(width)).flex_shrink_0().child(name);
        // A button that is off is faint and takes no click.
        let act = |id: &'static str,
                   label: &'static str,
                   on: bool,
                   press: fn(&mut Shell, &mut Context<Shell>)| {
            button(id, label, false).map(|d| {
                if on {
                    d.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| press(this, cx)))
                } else {
                    d.opacity(0.4)
                }
            })
        };
        // Put back keeps the accent when it is on.
        let restore = button("restore", "Put back", !view.picked.is_empty()).map(|d| {
            if view.picked.is_empty() {
                d.opacity(0.4)
            } else {
                d.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.put_back_picked(window, cx);
                }))
            }
        });
        let delete = act(
            "purge",
            "Delete for good…",
            !view.picked.is_empty(),
            Shell::ask_delete_picked,
        );
        let empty = act(
            "empty-trash",
            "Empty Trash…",
            !self.trash_items().is_empty(),
            Shell::ask_empty_trash,
        );
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_shrink_0()
                        .pt(px(20.))
                        .px(px(ROW_LEFT))
                        .pb(px(12.))
                        .text_size(px(28.))
                        .font_weight(FontWeight::BOLD)
                        .child("Trash"),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .gap(px(ROW_GAP))
                        .pl(px(ROW_LEFT))
                        .pr(px(ROW_RIGHT))
                        .pb(px(6.))
                        .text_size(px(12.))
                        .text_color(rgb(theme::now().dim))
                        .child(div().flex_1().child("Name"))
                        .child(column(140., "Was in"))
                        .child(column(82., "Deleted")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        // The empty space below the rows.
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                let at = event.position;
                                this.menu_on_space((f32::from(at.x), f32::from(at.y)), cx);
                            }),
                        )
                        .child(list),
                )
                .children(unreadable.map(note))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_wrap()
                        .gap(px(ROW_GAP))
                        .px(px(ROW_LEFT))
                        .py(px(10.))
                        .child(restore)
                        .child(delete)
                        .child(div().flex_1())
                        .child(empty),
                ),
        )
    }

    fn trash_row(
        &self,
        ix: usize,
        now: Option<Date>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let item = self.trash_items().get(ix)?;
        let picked = self.panels.trash.as_ref()?.picked.contains(&ix);
        let name: SharedString = plain(&folder_name(&item.original)).into();
        let was_in = item.original.parent().map(folder_name).unwrap_or_default();
        let column = |width: f32, text: String| {
            div()
                .w(px(width))
                .flex_shrink_0()
                .truncate()
                .text_size(px(13.))
                .text_color(rgb(theme::now().dim))
                .child(text)
        };
        Some(
            div()
                .id(("trashed", ix))
                .h(px(30.))
                .w_full()
                .flex()
                .items_center()
                .gap(px(ROW_GAP))
                .pl(px(ROW_LEFT))
                .pr(px(ROW_RIGHT))
                .when(picked, |d| d.bg(rgb(theme::now().selected)))
                .child(div().flex_1().min_w_0().truncate().child(name))
                .child(column(140., plain(&was_in)))
                .child(column(82., deleted_when(&item.deleted, now)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        // Not on to the empty space behind.
                        cx.stop_propagation();
                        if let Some(view) = &mut this.panels.trash {
                            menu::take_trashed(&mut view.picked, &mut view.cursor, ix);
                            let at = event.position;
                            this.menu_on_trash((f32::from(at.x), f32::from(at.y)), cx);
                            cx.notify();
                        }
                    }),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    let keys = event.modifiers();
                    this.close_settings(cx);
                    if let Some(view) = &mut this.panels.trash {
                        if keys.control {
                            if !view.picked.remove(&ix) {
                                view.picked.insert(ix);
                            }
                        } else if keys.shift {
                            let (a, b) = (view.cursor.min(ix), view.cursor.max(ix));
                            view.picked = (a..=b).collect();
                        } else {
                            view.picked = HashSet::from([ix]);
                        }
                        if !keys.shift {
                            view.cursor = ix;
                        }
                        cx.notify();
                    }
                })),
        )
    }

    /// Beside the Trash: where the item looked at was, in full.
    pub(super) fn trash_stage(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let view = self.panels.trash.as_ref()?;
        let item = self.trash_items().get(view.cursor);
        let facts = item.map(|item| {
            let was: PathBuf = item.original.clone();
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .child(div().text_size(px(28.)).child(plain(&folder_name(&was))))
                .child(plain(&was.to_string_lossy()))
                .child(plain(&item.deleted.replace('T', " ")))
        });
        Some(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .bg(rgb(theme::now().raised))
                .text_color(rgb(theme::now().dim))
                .relative()
                .children(facts)
                .children(self.properties_view(cx))
                .children(self.settings_view(cx))
                .children(self.question_view(cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn empty_trash_leaving_the_trash_keeps_and_stops_the_count() {
        let dir = std::env::temp_dir().join(format!("spine-panels-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        fs::write(root.join("a"), "a").unwrap();
        let uid = fs::metadata("/proc/self").unwrap().uid();
        let trash = Trash::new(root.join("data"), vec![root.clone()], uid);
        trash.trash(&root.join("a"), &Control::default());
        let items = trash.list().items;
        let doomed = vec![Doomed {
            item: items[0].clone(),
            name: "a".into(),
            drive: None,
        }];
        let control = Arc::new(Control::default());
        let mut panels = Panels {
            trash: Some(TrashView {
                asked: Some(Asked {
                    question: Question::new(doomed, 1).unwrap(),
                    control: control.clone(),
                    id: 1,
                }),
                ..TrashView::default()
            }),
            ..Panels::default()
        };

        panels.leave_trash();

        assert!(panels.trash.is_none());
        assert!(control.is_cancelled());
        // Nothing was deleted: the item is still listed.
        assert_eq!(trash.list().items.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
