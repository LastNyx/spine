//! The window's views.

mod duplicates;
mod files;
mod framing;
mod grid;
mod inside_stage;
mod menu;
mod panels;
mod password;
mod search_view;
pub mod settings;
mod sizes;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    ClickEvent, Context, CursorStyle, Decorations, DispatchPhase, Entity, ExternalPaths,
    FocusHandle, Font, FontWeight, HitboxBehavior, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, NavigationDirection, ObjectFit, Pixels, Point, RenderImage,
    ScrollEvent, ScrollStrategy, SharedString, TextRun, UniformListScrollHandle, Window,
    WindowAppearance, canvas, div, font, img, point, prelude::*, px, relative, rgb, uniform_list,
};
use image::Frame;

use crate::bench::{
    Answered, Bench, OpenBench, Painted, SearchBench, SelectBench, StageBench, bench_frame,
    open_bench_frame, search_bench_frame, select_bench_frame, stage_bench_frame,
};
use crate::grid::Shape;
use crate::index::library::Service;
use crate::jobs::To;
use crate::listing::{Date, Key, Row, Stat};
use crate::mosaic::{
    self, Choosing, Content, Face, Folder, Made, Previews, Scan, Tile, Touched, Wanted,
};
use crate::ops::plan::Mode;
use crate::places::{self, Asking, Place};
use crate::preview_cache::{self, Store, Warm};
use crate::reader::{Reader, Ticket, Update};
use crate::search::{self, Engine, Queries, Search};
use crate::stage::{
    Archived, Found, Job, Quality, Song, Stage, Steps, Target, Text, Travel, View, Wheel, Wide,
};
use crate::tabs::{ROW_HEIGHT, Strip, Tabs};
use crate::watch::{Change, Follow, Watches};
use crate::{
    Args, archive, dnd, frame, kept_tabs, listing, open, pins, preview, stage, theme, title, video,
    views, watch,
};
use files::{Files, RowDrag};
use panels::Panels;
use password::FieldKey;
use search_view::How;
use settings::Settings;

/// The size of a row's miniature.
const MINI: (f32, f32) = (28.0, 20.0);
/// How long the line at the bottom stays.
const MESSAGE_FOR: Duration = Duration::from_secs(5);
/// How often at most the kept tabs are written while Spine runs.
const KEPT_EVERY: Duration = Duration::from_secs(1);
/// Height of a line of text in a tile, and the space above the first.
const TILE_LINE: f32 = 19.0;
const TILE_TOP: f32 = 44.0;
/// How long a folder that changed on disk waits to be counted again.
const RESCAN_AFTER: Duration = Duration::from_secs(1);
/// Paths the drop list shows before it only counts.
const DROPPED_SHOWN: usize = 100;
/// Width of the places column.
const PLACES: f32 = 132.0;
/// How faint a pin whose folder is not there is drawn.
const PIN_GONE: f32 = 0.45;
/// How often the free space of the drives is asked for.
const SPACE_EVERY: Duration = Duration::from_secs(30);
/// Width of the files column.
const COLUMN: f32 = 430.0;
const TAB_PADDING: f32 = 10.0;
const TAB_TEXT: f32 = 13.0;
const ROW_TEXT: f32 = 14.0;
/// Space left and right of a row, between its parts, and for its size.
const ROW_LEFT: f32 = 14.0;
const ROW_RIGHT: f32 = 18.0;
const ROW_GAP: f32 = 10.0;
/// Where the name of a row begins.
const NAME_LEFT: f32 = ROW_LEFT + MINI.0 + ROW_GAP;
const SIZE_COLUMN: f32 = 68.0;
const DATE_COLUMN: f32 = 82.0;
/// Where a result is, in place of the date while searching.
const PLACE_COLUMN: f32 = 170.0;

/// A decoded picture, and whether it is drawn as it is, pixel for pixel, rather
/// than over all of its frame.
type Shown = (Arc<RenderImage>, bool);

/// The name of a row of the list, cut to its column, and the face it is in.
fn row_name(row: &Row, window: &Window) -> (String, Font) {
    // A folder has no size, so its name gets that column too.
    let size = if row.is_dir {
        0.0
    } else {
        ROW_GAP + SIZE_COLUMN
    };
    let room = COLUMN - NAME_LEFT - ROW_RIGHT - size - ROW_GAP - DATE_COLUMN;
    let face = if row.is_dir {
        font("Spine Text").bold()
    } else {
        font("Spine Text")
    };
    let name = row.name.replace(char::is_control, " ");
    let shown = listing::cut_tail(&name, room, |text| {
        line_width(window, &face, ROW_TEXT, text)
    });
    (shown, face)
}

fn picture_view((image, as_is): &Shown, scale: f32) -> gpui::Div {
    let frame = div().size_full();
    let picture = img(image.clone());
    if !as_is {
        return frame.child(picture.size_full().object_fit(ObjectFit::Cover));
    }
    let size = image.size(0);
    frame
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .bg(rgb(theme::now().raised))
        .child(
            picture
                .w(px(size.width.0 as f32 / scale))
                .h(px(size.height.0 as f32 / scale))
                .flex_shrink_0(),
        )
}

/// How long after the last of repeated keyboard steps the sharp picture is
/// decoded.
const SETTLE: Duration = Duration::from_millis(80);

/// The width of `text` on one line. It must hold no line break.
fn line_width(window: &Window, face: &Font, size: f32, text: &str) -> f32 {
    let run = TextRun {
        len: text.len(),
        font: face.clone(),
        ..Default::default()
    };
    let line = window
        .text_system()
        .layout_line(text, px(size), &[run], None);
    f32::from(line.width)
}

/// How faint a pin whose folder is not there is drawn; a pin that is there
/// is drawn as any other place.
fn pin_opacity(missing: bool) -> f32 {
    if missing { PIN_GONE } else { 1.0 }
}

/// Kept free around a sheet on the stage.
const SHEET_MARGIN: f32 = 32.0;

/// How long a video is selected before its frames are made without a
/// press.
const DWELL: Duration = Duration::from_millis(500);
/// How thick the line is that shows where a video was dragged to.
const SCRUB_LINE: f32 = 3.0;
/// The artist and length of a sound.
const SONG_TEXT: f32 = 19.0;

/// The length of a video, or once dragged `across` it the time there too.
fn time_at(across: Option<f32>, length: f64) -> String {
    match across {
        Some(across) => format!(
            "{} / {}",
            video::clock(f64::from(across) * length),
            video::clock(length)
        ),
        None => video::clock(length),
    }
}

/// Lies over a video: a press starts to scrub it, and the drag is followed
/// wherever the pointer goes until the button is up.
fn scrub_zone(shell: Entity<Shell>) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            window.set_cursor_style(CursorStyle::ResizeLeftRight, &hitbox);
            let across =
                move |position: Point<Pixels>| (position.x - bounds.left()) / bounds.size.width;
            let entity = shell.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    let held = event.pressed_button == Some(MouseButton::Left);
                    entity.update(cx, |this, cx| {
                        if this.stage.drag(across(event.position), held) {
                            cx.notify();
                        }
                    });
                }
            });
            let entity = shell.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                entity.update(cx, |this, cx| match phase {
                    // A new press anywhere: a release has been lost.
                    DispatchPhase::Capture => this.stage.release(),
                    DispatchPhase::Bubble => {
                        if event.button == MouseButton::Left
                            && hitbox.is_hovered(window)
                            && this.stage.press(across(event.position))
                        {
                            cx.notify();
                        }
                    }
                });
            });
            window.on_mouse_event(move |event: &MouseUpEvent, _, _, cx| {
                if event.button == MouseButton::Left {
                    shell.update(cx, |this, _| this.stage.release());
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

/// A note in the lower right corner of the stage.
fn corner(text: String) -> gpui::Div {
    div()
        .absolute()
        .right(px(10.))
        .bottom(px(8.))
        .px(px(6.))
        .bg(rgb(theme::now().background))
        .text_size(px(13.))
        .text_color(rgb(theme::now().dim))
        .child(text)
}

/// A right-aligned size or date of a row.
fn cell(width: f32, selected: bool) -> gpui::Div {
    div()
        .w(px(width))
        .flex_shrink_0()
        .flex()
        .justify_end()
        .whitespace_nowrap()
        .overflow_hidden()
        .text_size(px(13.))
        .when(!selected, |d| d.text_color(rgb(theme::now().dim)))
}

/// How many entries the list holds, as far as it is read.
fn item_count(count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{} item{plural}", listing::group(count))
}

/// What is said of more than one selected row, out of `total`.
fn selection_text(selected: usize, total: usize, size: mosaic::Size) -> String {
    let (selected, total) = (listing::group(selected), listing::group(total));
    let shown = format!("{selected} of {total} selected");
    if size.over && size.bytes == 0 {
        shown
    } else {
        format!("{shown}, {}", size.text())
    }
}

/// What the miniature of a row shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mini {
    Folder,
    Picture,
    /// A document or text, told by its name alone.
    Paper,
    Archive,
    Sound,
    Other,
}

impl Mini {
    fn of(row: &Row) -> Mini {
        Mini::of_file(Path::new(row.file_name()), row.is_dir)
    }

    fn of_file(path: &Path, is_dir: bool) -> Mini {
        const DOCUMENTS: [&str; 34] = [
            "c", "conf", "cpp", "css", "csv", "doc", "docx", "h", "html", "ini", "java", "js",
            "json", "log", "md", "odp", "ods", "odt", "pdf", "ppt", "pptx", "py", "rs", "rtf",
            "sh", "tex", "toml", "ts", "txt", "xls", "xlsx", "xml", "yaml", "yml",
        ];
        if is_dir {
            Mini::Folder
        } else if stage::has_picture(path) && !stage::is_pdf(path) {
            Mini::Picture
        } else if path.extension().is_some_and(|extension| {
            DOCUMENTS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        }) {
            Mini::Paper
        } else if archive::is_archive(path) {
            Mini::Archive
        } else if stage::is_sound(path) {
            Mini::Sound
        } else {
            Mini::Other
        }
    }

    /// Whether a picture is asked for and shown in the row. A PDF is `Paper`,
    /// which it stays until its first page is there.
    fn has_miniature(row: &Row) -> bool {
        matches!(Mini::of(row), Mini::Picture | Mini::Folder)
            || (!row.is_dir && stage::is_pdf(Path::new(row.file_name())))
    }

    fn view(self, picture: Option<&Shown>, on_accent: bool) -> gpui::Div {
        let frame = div()
            .w(px(MINI.0))
            .h(px(MINI.1))
            .flex_shrink_0()
            .flex()
            .justify_center()
            .overflow_hidden();
        match (self, picture) {
            // A block with a tab: not to be taken for a picture still to come.
            (Mini::Folder, None) => {
                let theme = theme::now();
                let colour = rgb(if on_accent {
                    theme.on_accent
                } else {
                    theme.folder
                });
                frame
                    .flex_col()
                    .py(px(1.))
                    .child(div().w(px(12.)).h(px(4.)).flex_shrink_0().bg(colour))
                    .child(div().w_full().flex_1().bg(colour))
            }
            (Mini::Folder | Mini::Picture | Mini::Paper, Some((picture, _))) => frame.child(
                img(picture.clone())
                    .size_full()
                    .object_fit(ObjectFit::Cover),
            ),
            // Not loaded yet.
            (Mini::Picture, None) => frame.bg(rgb(theme::now().raised)),
            (Mini::Paper, _) => frame.child(
                div()
                    .w(px(16.))
                    .h_full()
                    .py(px(4.))
                    .px(px(3.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .bg(rgb(theme::now().paper))
                    .children((0..3).map(|_| div().h(px(1.)).bg(rgb(theme::now().paper_lines)))),
            ),
            // A box with a band around it.
            (Mini::Archive, _) => {
                let theme = theme::now();
                let (colour, band) = if on_accent {
                    (theme.on_accent, theme.accent)
                } else {
                    (theme.dim, theme.background)
                };
                frame.items_center().child(
                    div()
                        .w(px(18.))
                        .h(px(16.))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .bg(rgb(colour))
                        .child(div().w_full().h(px(3.)).bg(rgb(band))),
                )
            }
            // A note: its head, stem and flag.
            (Mini::Sound, _) => {
                let theme = theme::now();
                let colour = rgb(if on_accent {
                    theme.on_accent
                } else {
                    theme.dim
                });
                let part = |left, top, width, height| {
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(width))
                        .h(px(height))
                        .bg(colour)
                };
                frame.child(
                    div()
                        .relative()
                        .w(px(14.))
                        .h_full()
                        .child(part(2., 12., 7., 6.).rounded_full())
                        .child(part(7., 2., 2., 13.))
                        .child(part(9., 2., 4., 4.)),
                )
            }
            (Mini::Other, _) => frame.border_2().border_color(rgb(if on_accent {
                theme::now().on_accent
            } else {
                theme::now().dim
            })),
        }
    }
}

/// What follows the pointer while a row is dragged inside the window.
struct DragName(SharedString);

impl Render for DragName {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .py(px(4.))
            .bg(rgb(theme::now().raised))
            .text_color(rgb(theme::now().text))
            .font_family("Spine Text")
            .text_size(px(14.))
            .child(self.0.clone())
    }
}

/// The big name of a folder; a root has none, so it shows its path.
fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The opacity of a row and of its miniature. A cut row is faint; a selected
/// one keeps its colours, so that it stays readable, and its miniature alone
/// tells of the cut.
fn cut_fade(cut: bool, picked: bool) -> (f32, f32) {
    match (cut, picked) {
        (false, _) => (1.0, 1.0),
        (true, false) => (0.5, 1.0),
        (true, true) => (1.0, 0.4),
    }
}

/// Every parent of `path`, the root first.
fn crumbs(path: &Path) -> Vec<(PathBuf, String)> {
    let mut crumbs: Vec<_> = path
        .ancestors()
        .skip(1)
        .map(|parent| (parent.to_path_buf(), folder_name(parent)))
        .collect();
    crumbs.reverse();
    crumbs
}

/// Where a key moves the cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Motion {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    /// In the grid alone.
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    /// With `true`, the selection stretches along.
    Move(Motion, bool),
    /// The list, or the grid.
    Show(Shape),
    Sizes,
    SelectAll,
    SelectNone,
    Open,
    Parent,
    Back,
    Forward,
    NewTab,
    /// The tab closed last, again, at its place.
    ReopenTab,
    CloseTab,
    NextTab,
    PreviousTab,
    ToggleHidden,
    Reload,
    Search,
    Copy,
    Cut,
    Paste,
    Rename,
    NewFolder,
    Trash,
    Undo,
    Redo,
    /// The panel over the stage, opened or closed.
    Properties,
    /// The menu of the selected row, or of the folder.
    Menu,
}

impl Command {
    /// Those that change files, or pick them up to: a held key must not run
    /// them again and again.
    fn changes_files(self) -> bool {
        matches!(
            self,
            Command::Copy
                | Command::Cut
                | Command::Paste
                | Command::Rename
                | Command::NewFolder
                | Command::Trash
                | Command::Undo
                | Command::Redo
        )
    }
}

fn light_appearance(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Light | WindowAppearance::VibrantLight
    )
}

/// What a key does to the Extract button over an archive.
#[derive(Clone, Copy, Debug, PartialEq)]
enum StageKey {
    Nothing,
    /// Tab goes to the button.
    ToButton,
    /// Tab goes back to the list.
    ToList,
    /// Space or Enter: the focused button sees the key itself.
    Pressed,
}

/// The keys of the stage while it shows an archive and nothing else has the
/// keyboard.
fn stage_key(
    key: &str,
    control: bool,
    other: bool,
    shift: bool,
    open: bool,
    on_button: bool,
) -> StageKey {
    if !open || control || other {
        return StageKey::Nothing;
    }
    match key {
        "tab" if on_button => StageKey::ToList,
        "tab" => StageKey::ToButton,
        "enter" | "space" if on_button && !shift => StageKey::Pressed,
        _ => StageKey::Nothing,
    }
}

/// What Space does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Space {
    /// The field that has the keyboard takes it.
    Type,
    Nothing,
    /// The stage goes wide, or back.
    Switch,
}

/// What Space does while the title is searched in, a name is changed or a
/// clash or the Trash is on show; `repeated` for one that is held down.
fn space(searching: bool, renaming: bool, column_taken: bool, repeated: bool) -> Space {
    if column_taken {
        Space::Nothing
    } else if searching || renaming {
        Space::Type
    } else if repeated {
        Space::Nothing
    } else {
        Space::Switch
    }
}

/// What a key press asks for.
fn command(key: &str, control: bool, alt: bool, shift: bool) -> Option<Command> {
    Some(match (control, alt, key) {
        (true, false, "f") if !shift => Command::Search,
        (true, false, "1") if !shift => Command::Show(Shape::List),
        (true, false, "2") if !shift => Command::Show(Shape::Grid),
        (true, false, "3") if !shift => Command::Sizes,
        (true, false, "c") if !shift => Command::Copy,
        (true, false, "x") if !shift => Command::Cut,
        (true, false, "v") if !shift => Command::Paste,
        (true, false, "n") if shift => Command::NewFolder,
        (true, false, "z") if shift => Command::Redo,
        (true, false, "z") => Command::Undo,
        (false, false, "f2") if !shift => Command::Rename,
        // With shift it would ask for a delete for good, which there is not.
        (false, false, "delete") if !shift => Command::Trash,
        (true, false, "h") if !shift => Command::ToggleHidden,
        (true, false, "t") if shift => Command::ReopenTab,
        (true, false, "t") if !shift => Command::NewTab,
        (true, false, "w") if !shift => Command::CloseTab,
        (true, false, "tab") if shift => Command::PreviousTab,
        (true, false, "tab") => Command::NextTab,
        (false, true, "left") => Command::Back,
        (false, true, "right") => Command::Forward,
        (false, true, "up") | (false, false, "backspace") => Command::Parent,
        (false, false, "f5") => Command::Reload,
        (false, false, "enter") => Command::Open,
        (false, true, "enter") if !shift => Command::Properties,
        (false, false, "menu") if !shift => Command::Menu,
        (false, false, "f10") if shift => Command::Menu,
        (false, false, "up") => Command::Move(Motion::Up, shift),
        (false, false, "down") => Command::Move(Motion::Down, shift),
        (false, false, "pageup") => Command::Move(Motion::PageUp, shift),
        (false, false, "pagedown") => Command::Move(Motion::PageDown, shift),
        (false, false, "home") => Command::Move(Motion::Home, shift),
        (false, false, "end") => Command::Move(Motion::End, shift),
        (true, false, "a") if !shift => Command::SelectAll,
        (false, false, "escape") => Command::SelectNone,
        _ => return None,
    })
}

pub struct Shell {
    pub(crate) tabs: Tabs,
    /// The kept tabs file, when this plain start owns it.
    kept: Option<kept_tabs::Owner>,
    /// The tabs last written to it.
    kept_written: Option<kept_tabs::Kept>,
    /// A write of the kept tabs waits for its second to pass.
    kept_waiting: bool,
    watches: Arc<Watches>,
    /// The name index of home and the local drives.
    index: Option<Service>,
    /// `--rows`: every folder read makes up this many rows instead.
    generated: Option<usize>,
    /// Set until the first read starts the bench.
    bench_scroll: bool,
    title_cache: Rc<RefCell<title::Cache>>,
    /// Tiles instead of rows.
    grid: grid::Grid,
    /// The frame being drawn over the list.
    framing: framing::Framing,
    sizes: sizes::Sizes,
    /// The handle of the list on screen.
    scroll: UniformListScrollHandle,
    /// The visit `scroll` was made for.
    handle_of: Option<u64>,
    /// The visit whose scroll position `scroll` holds.
    shown: Option<u64>,
    focus: FocusHandle,
    /// The Extract button over an archive, reached with Tab.
    extract_focus: FocusHandle,
    /// The field for the password of a locked ZIP on the stage.
    password: Option<password::Field>,
    password_focus: FocusHandle,
    /// Its "Show" button.
    show_focus: FocusHandle,
    /// The shelf, the rename field and the running steps.
    files: Files,
    /// The strip, the reports, the clash choosing and the Trash view.
    panels: Panels,
    /// The right-click menu, while it is open.
    menu: Option<menu::Menu>,
    /// The Settings panel.
    settings: Settings,
    pub(crate) stage: Stage<Shown>,
    /// The stage over the places column and the list. The window's, not a
    /// tab's, and not remembered.
    wide: Wide,
    travel: Travel,
    /// The wheel over a PDF on the stage.
    wheel: Wheel,
    /// Keyboard steps taken, and whether they come in a run still going on.
    steps: u64,
    stepping: bool,
    pace: Steps,
    /// Where the shared thumbnail cache and our preview store are.
    pub(crate) cache_home: PathBuf,
    /// The small versions still to make for the open folder.
    pub(crate) warm: Warm,
    /// Off while `--bench-stage` measures an empty preview store.
    pub(crate) warming: bool,
    /// The system's monospace family.
    mono: SharedString,
    number_cache: Rc<RefCell<title::Cache>>,
    /// The picture the last frame put on the stage.
    pub(crate) drawn: Option<(PathBuf, Quality)>,
    /// Paths dropped on the window, with the visit and selection they arrived
    /// at; they are shown until either changes.
    dropped: Option<(u64, Option<OsString>, Vec<PathBuf>)>,
    /// What the last frame's list showed, for `--bench-open`.
    pub(crate) painted: Option<Painted>,
    /// Set until the first read starts the bench.
    bench_stage: bool,
    strip: Strip,
    /// A press on the top row that becomes a window move if the pointer moves.
    moving: bool,
    places: Vec<Place>,
    /// The pinned folders, in the user's order.
    pins: pins::Pins,
    /// Where the pins are kept; `None` while measuring.
    pins_store: Option<pins::Store>,
    /// The pins whose folder is not there now, checked off the UI thread.
    pins_missing: HashSet<PathBuf>,
    /// How many changes to the pins there have been, so that what was read
    /// before one is dropped.
    pins_asks: u64,
    /// Free bytes of the drives that have answered.
    free: HashMap<PathBuf, u64>,
    asking: Asking,
    /// Changes seen on disk; the mosaic reads again after one.
    changes: u64,
    /// The stage shows a folder's mosaic.
    mosaic_on: bool,
    /// The folder the mosaic was last asked to show.
    scan_wanted: Option<mosaic::Key>,
    /// The scan last finished.
    scanned: Option<mosaic::Key>,
    /// The watch on the selected folder the stage shows.
    staged: Option<(PathBuf, Arc<Ticket>)>,
    scanning: bool,
    /// The folder on the stage and what it holds; `None` inside if it may not
    /// be looked into.
    mosaic: Option<(PathBuf, Option<Folder>)>,
    tiles: Vec<Tile>,
    previews: Previews<Shown>,
    tile_numbers: Vec<Rc<RefCell<title::Cache>>>,
    /// The mosaic of the archive on the stage: names that are no paths.
    archive_tiles: Vec<Tile>,
    archive_numbers: Vec<Rc<RefCell<title::Cache>>>,
    /// The title of a sound without a cover.
    song_cache: Rc<RefCell<title::Cache>>,
    /// The mosaic of selected files on show and the one being chosen.
    choosing: Choosing,
    /// The folders among them are still to be looked into.
    to_look: bool,
    /// They are being looked into, one selection at a time.
    looking: bool,
    /// How often that has added to the mosaic.
    fills: u64,
    /// Set until the first read starts the bench.
    bench_select: bool,
    /// The miniatures of the rows on screen.
    row_previews: Previews<Shown>,
    /// The number of the query whose results the last frame showed.
    pub(crate) answered_drawn: Option<u64>,
    /// When the query last answered ran, for `--bench-search`.
    pub(crate) answered: Option<Answered>,
    queries: Queries,
    /// The title is being typed in.
    searching: bool,
    search: Search,
    engine: Arc<Engine>,
    search_scroll: UniformListScrollHandle,
    /// Held while files are looked into; dropping it stops that.
    inside_ticket: Option<crate::sandbox::Ticket>,
    /// The picked result of "Inside files" as the stage shows it.
    inside_stage: Option<inside_stage::InsideStage>,
    inside_serial: u64,
    inside_scroll: UniformListScrollHandle,
    /// "Previous" and "Next" over it, reached with Tab.
    step_focus: [FocusHandle; 2],
    /// The search inside files that the folder on show was reached from, or
    /// left, and the folder it was in.
    behind: Option<(PathBuf, search::Kept)>,
    /// "Names" and "Inside files", reached with Tab.
    switch_focus: [FocusHandle; 2],
    /// "Search all of Home", reached with Tab.
    all_home_focus: FocusHandle,
    /// "… can be rebuilt…" and "Find duplicates…" above the map.
    sizes_focus: [FocusHandle; 2],
    /// Stops the walk of the skipped folders that is running.
    live: Option<Arc<AtomicBool>>,
    /// The results come from such a walk, which has ended.
    walked: bool,
    /// The cursor has been moved among the results.
    moved: bool,
    /// Enter pressed before its answer was in.
    held: Option<How>,
    /// Entries indexed so far, while home is still being indexed.
    indexing: Option<usize>,
    /// The results are to be asked for again shortly.
    waiting: bool,
    /// Sizes and dates of results are being read.
    stating: bool,
    /// The line at the bottom, and how many there have been.
    message: Option<SharedString>,
    messages: u64,
}

impl Shell {
    pub fn new(
        args: Args,
        kept: Option<kept_tabs::Owner>,
        (store, views): (Option<views::Store>, views::Views),
        (pins_store, pins): (Option<pins::Store>, pins::Pins),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Breadcrumbs need every parent of a relative path.
        let path = std::path::absolute(&args.path).unwrap_or(args.path);
        // What was given as a file or an address is already looked at.
        let mut started = args.start.tabs.into_iter();
        // The tabs a plain start opens again, or nothing for the home folder.
        let opened = kept.as_ref().and_then(|owner| owner.kept()).cloned();
        let tabs = match started.next() {
            Some(first) => {
                let mut tabs = Tabs::new(first.folder);
                if let Some(name) = first.select {
                    tabs.select_on_arrival(name);
                }
                for next in started {
                    match next.select {
                        Some(name) => tabs.open_in_background_at(next.folder, name),
                        None => tabs.open_path_in_background(next.folder),
                    }
                }
                tabs
            }
            None => match &opened {
                Some(kept) => Tabs::from_kept(kept),
                None => Tabs::new(path),
            },
        };
        let mut shell = Shell {
            tabs,
            kept,
            kept_written: opened,
            kept_waiting: false,
            watches: Arc::new(Watches::new()),
            index: None,
            generated: args.rows,
            bench_scroll: args.bench_scroll,
            title_cache: Rc::default(),
            sizes: sizes::Sizes::default(),
            grid: grid::Grid::new(store, views),
            framing: framing::Framing::default(),
            scroll: UniformListScrollHandle::new(),
            handle_of: None,
            shown: None,
            focus,
            extract_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            password: None,
            password_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            show_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            files: Files::default(),
            panels: Panels::default(),
            menu: None,
            settings: Settings::default(),
            stage: Stage::default(),
            wide: Wide::default(),
            travel: Travel::default(),
            wheel: Wheel::default(),
            steps: 0,
            stepping: false,
            pace: Steps::default(),
            cache_home: preview::cache_home(),
            warm: Warm::default(),
            warming: !args.cold,
            mono: "DejaVu Sans Mono".into(),
            number_cache: Rc::default(),
            drawn: None,
            dropped: None,
            painted: None,
            bench_stage: args.bench_stage,
            strip: Strip::default(),
            moving: false,
            places: Vec::new(),
            pins,
            pins_store,
            pins_missing: HashSet::new(),
            pins_asks: 0,
            free: HashMap::new(),
            asking: Asking::default(),
            changes: 0,
            mosaic_on: false,
            scan_wanted: None,
            scanned: None,
            staged: None,
            scanning: false,
            mosaic: None,
            tiles: Vec::new(),
            previews: Previews::default(),
            tile_numbers: Vec::new(),
            archive_tiles: Vec::new(),
            archive_numbers: Vec::new(),
            song_cache: Rc::default(),
            choosing: Choosing::default(),
            to_look: false,
            looking: false,
            fills: 0,
            bench_select: args.bench_select,
            row_previews: Previews::default(),
            answered_drawn: None,
            answered: None,
            queries: Queries::default(),
            searching: false,
            search: Search::default(),
            engine: Arc::default(),
            search_scroll: UniformListScrollHandle::new(),
            inside_ticket: None,
            inside_stage: None,
            inside_serial: 0,
            inside_scroll: UniformListScrollHandle::new(),
            step_focus: [(); 2].map(|()| cx.focus_handle().tab_index(0).tab_stop(true)),
            behind: None,
            switch_focus: [(); 2].map(|()| cx.focus_handle().tab_index(0).tab_stop(true)),
            all_home_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            sizes_focus: [(); 2].map(|()| cx.focus_handle().tab_index(0).tab_stop(true)),
            live: None,
            walked: false,
            moved: false,
            held: None,
            indexing: None,
            waiting: false,
            stating: false,
            message: None,
            messages: 0,
        };
        // An empty preview store of its own, hidden in the sample folder.
        if args.cold {
            shell.cache_home = shell.tabs.active().path().join(".cache");
        }
        shell.trim_previews(cx);
        shell.tabs.set_show_hidden(settings::hidden());
        shell.panels.updates.off = settings::updates_off();
        if args.start.refused {
            shell.say(crate::default_app::NOT_HERE, cx);
        }
        // Before the first frame, for "Like the system", and on every change.
        theme::set_system_light(light_appearance(window.appearance()));
        cx.observe_window_appearance(window, |_, window, cx| {
            theme::set_system_light(light_appearance(window.appearance()));
            cx.notify();
        })
        .detach();
        // Not while measuring, and not for made-up files.
        let measuring =
            args.bench_scroll || args.bench_stage || args.bench_open || args.bench_select;
        if !measuring && !args.sample && args.rows.is_none() {
            shell.start_index();
            shell.follow_updates(cx);
        }
        if args.bench_open {
            open_bench_frame(cx.entity(), OpenBench::starting_now(), window);
        }
        if let Some(words) = args.bench_search {
            search_bench_frame(cx.entity(), SearchBench::new(&words), window);
        }
        let entity = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            entity
                .update(cx, |this, cx| this.may_close(cx))
                .unwrap_or(true)
        });
        // The menu does not stay over a window that is left; another window
        // may have pinned or moved a folder since it was last at the front.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.sync_pins(cx);
                this.check_pins(cx);
            } else {
                this.close_menu(cx);
                this.cancel_frame(cx);
                this.window_left(window, cx);
            }
        })
        .detach();
        shell.read_mounts(cx);
        shell.read_cut_off(cx);
        shell.start_reads(window, cx);
        shell.follow_places(cx);
        shell.check_pins(cx);
        shell.follow_clipboard(window, cx);
        shell.find_monospace(cx);
        shell
    }

    /// Loads the name index, keeps it fresh and has it hear the folder watches.
    fn start_index(&mut self) {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let dir = preview::cache_home().join("spine");
        let started = Service::start(dir, home.into()).and_then(|index| {
            self.watches.listen(index.listener()?);
            Ok(index)
        });
        match started {
            Ok(index) => self.index = Some(index),
            Err(error) => log::error!("index: {error}"),
        }
    }

    /// Brings the preview store back under its limit, off the UI thread.
    fn trim_previews(&self, cx: &mut Context<Self>) {
        let store = Store::under(&self.cache_home);
        cx.background_spawn(async move { store.trim(preview_cache::LIMIT) })
            .detach();
    }

    /// Follows which folder is open, and makes its missing small versions.
    fn warm_up(&mut self, cx: &mut Context<Self>) {
        let tab = self.tabs.active();
        self.warm.open(tab.visit());
        // Made-up rows have no files behind them.
        if self.generated.is_some() || !self.warming {
            return;
        }
        if self.warm.wants_first()
            && let Some(Ok(rows)) = tab.rows()
            && rows.listed
        {
            let first = rows
                .shown
                .iter()
                .filter(|row| stage::is_picture(Path::new(row.file_name())))
                .take(preview_cache::FIRST)
                .map(|row| row.file_name().to_os_string())
                .collect();
            self.warm.set_first(first);
        }
        let folder = tab.path().to_path_buf();
        for name in self.warm.next() {
            let (path, cache) = (folder.join(name), self.cache_home.clone());
            let make = cx.background_spawn(async move { preview::make_small(&path, &cache) });
            cx.spawn(async move |this, cx| {
                make.await;
                this.update(cx, |this, cx| {
                    this.warm.finished();
                    this.warm_up(cx);
                    if this.warm.is_idle() {
                        this.trim_previews(cx);
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    /// Asks for the system's monospace family, off the UI thread.
    fn find_monospace(&self, cx: &mut Context<Self>) {
        let find = cx.background_spawn(async { preview::monospace_family() });
        cx.spawn(async move |this, cx| {
            let Some(family) = find.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.mono = family.into();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Keeps the places column and its free space up to date.
    fn follow_places(&self, cx: &mut Context<Self>) {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|config| config.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        let feed = places::follow(home, config);
        cx.spawn(async move |this, cx| {
            loop {
                let places = feed.next().await;
                let updated = this.update(cx, |this, cx| {
                    this.free
                        .retain(|path, _| places.iter().any(|place| place.path == *path));
                    if let Some(index) = &this.index {
                        let drives = places.iter().filter(|place| place.drive);
                        index.set_drives(drives.map(|place| place.path.clone()).collect());
                    }
                    this.places = places;
                    // A drive of a pin may have come or gone with the mounts.
                    this.check_pins(cx);
                    this.read_mounts(cx);
                    this.measure(cx);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SPACE_EVERY).await;
                if this.update(cx, |this, cx| this.measure(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Asks every drive for its free space, off the UI thread.
    fn measure(&self, cx: &mut Context<Self>) {
        for drive in self.places.iter().filter(|place| place.drive) {
            let (asking, path) = (self.asking.clone(), drive.path.clone());
            cx.spawn(async move |this, cx| {
                let asked = path.clone();
                let ask = cx.background_spawn(async move {
                    asking.ask(&asked, places::TIMEOUT, places::free_space)
                });
                let free = ask.await;
                this.update(cx, |this, cx| {
                    let before = match free {
                        Some(free) => this.free.insert(path, free),
                        None => this.free.remove(&path),
                    };
                    if before != free {
                        cx.notify();
                    }
                })
            })
            .detach();
        }
    }

    /// Writes the pins not yet written, at once, for a window that is closing.
    fn flush_pins(&self) {
        if let Some(Err(error)) = self.pins_store.as_ref().map(pins::Store::sync) {
            log::error!("pins: {error}");
        }
    }

    /// Writes what has been pinned or moved and reads the file, off the UI
    /// thread.
    fn sync_pins(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.pins_store.clone() else {
            return;
        };
        let asks = self.pins_asks;
        let reader = store.clone();
        let synced = cx.background_spawn(async move { reader.sync() });
        cx.spawn(async move |this, cx| {
            let synced = synced.await;
            this.update(cx, |this, cx| match synced {
                Ok(pins) if this.pins_asks == asks => {
                    let changed = this.pins != pins;
                    this.pins = pins;
                    let kept = &this.pins;
                    this.pins_missing.retain(|path| kept.has(path));
                    if changed {
                        this.check_pins(cx);
                        cx.notify();
                    }
                }
                Ok(_) => {}
                Err(error) => store.failed(&error),
            })
            .ok();
        })
        .detach();
    }

    /// Checks off the UI thread which pins are not there now.
    fn check_pins(&mut self, cx: &mut Context<Self>) {
        let paths = self.pins.paths().to_vec();
        if paths.is_empty() {
            if !self.pins_missing.is_empty() {
                self.pins_missing.clear();
                cx.notify();
            }
            return;
        }
        let asked = paths.clone();
        let found = cx.background_spawn(async move { places::missing(&asked) });
        cx.spawn(async move |this, cx| {
            let missing = found.await;
            this.update(cx, |this, cx| {
                if this.pins.paths() != paths.as_slice() {
                    return;
                }
                if this.pins_missing != missing {
                    this.pins_missing = missing;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Pins or unpins `path`, and writes the file off the UI thread.
    fn set_pin(&mut self, path: PathBuf, pin: bool, cx: &mut Context<Self>) {
        if pin && !self.pins.has(&path) && self.pins.paths().len() >= pins::MOST {
            return self.say(&format!("No more than {} pinned folders", pins::MOST), cx);
        }
        let change = if pin {
            pins::Change::Pin(path.clone())
        } else {
            pins::Change::Unpin(path.clone())
        };
        self.pins.apply(&change);
        self.pins_asks += 1;
        if let Some(store) = &self.pins_store {
            store.ask(change);
        }
        let name = places::last_part(&path);
        let said = if pin { "Pinned" } else { "Unpinned" };
        self.say(&format!("{said} {name}"), cx);
        let kept = &self.pins;
        self.pins_missing.retain(|path| kept.has(path));
        self.check_pins(cx);
        self.sync_pins(cx);
        cx.notify();
    }

    /// Moves the pin `path` one place up or down.
    fn move_pin(&mut self, path: &Path, up: bool, cx: &mut Context<Self>) {
        let change = pins::Change::Move {
            path: path.to_path_buf(),
            up,
        };
        self.pins.apply(&change);
        self.pins_asks += 1;
        if let Some(store) = &self.pins_store {
            store.ask(change);
        }
        self.sync_pins(cx);
        cx.notify();
    }

    /// The column of places: the standard folders, the pins, then the drives,
    /// with the open folder in bold. Settings stays in reach below them.
    fn places_column(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let in_trash = self.in_trash();
        let open = self.tabs.active().path();
        let mut rows = places::column(&self.places, &self.pins, &self.pins_missing, open);
        if in_trash {
            // In the Trash, the Trash is the place that is here.
            for row in &mut rows {
                row.current = false;
            }
        }
        let mut list = div()
            .id("places")
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .pt(px(17.))
            .pb(px(9.));
        let mut first_pin = true;
        let mut first_drive = true;
        for (ix, row) in rows.iter().enumerate() {
            let place = &row.place;
            let bold = row.current;
            let missing = row.missing;
            let gap = (row.pin && first_pin) || (place.drive && first_drive);
            if row.pin {
                first_pin = false;
            }
            if place.drive {
                first_drive = false;
            }
            let free = if row.pin {
                None
            } else {
                self.free.get(&place.path)
            };
            let (here, behind, target) =
                (place.path.clone(), place.path.clone(), place.path.clone());
            let name = if row.pin {
                let face = font("Spine Text");
                let face = if bold { face.bold() } else { face };
                let room = PLACES - 20.0 - 8.0;
                let clean = place.name.replace(char::is_control, " ");
                listing::cut_middle(&clean, room, |text| {
                    line_width(window, &face, ROW_TEXT, text)
                })
            } else {
                place.name.replace(char::is_control, " ")
            };
            let row_id = if row.pin { "pin" } else { "place" };
            let mut element = div()
                .id((row_id, ix))
                .min_h(px(28.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .justify_center()
                .when(gap, |d| d.mt(px(16.)))
                .text_color(rgb(if bold {
                    theme::now().text
                } else {
                    theme::now().dim
                }))
                .opacity(pin_opacity(missing))
                .hover(|d| d.text_color(rgb(theme::now().text)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        if missing {
                            return this.say(&places::gone(&here), cx);
                        }
                        // The current place too: it ends a search.
                        this.close_settings(cx);
                        let path = here.clone();
                        this.change(window, cx, |tabs| {
                            if tabs.active().path() != path {
                                tabs.navigate(path);
                            }
                        });
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| {
                        if missing {
                            return this.say(&places::gone(&behind), cx);
                        }
                        let path = behind.clone();
                        this.change(window, cx, |tabs| tabs.open_path_in_background(path));
                    }),
                );
            if row.pin {
                let path = target.clone();
                let full: SharedString = place.path.to_string_lossy().into_owned().into();
                element = element
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            let at = (f32::from(event.position.x), f32::from(event.position.y));
                            this.menu_on_pin(&path, at, cx);
                        }),
                    )
                    .tooltip(move |_, cx| cx.new(|_| DragName(full.clone())).into());
            }
            element = element.child(
                div()
                    .w_full()
                    .truncate()
                    .when(bold, |d| d.font_weight(FontWeight::BOLD))
                    .child(name),
            );
            element = element.children(free.map(|&free| {
                div()
                    .w_full()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(rgb(theme::now().dim))
                    .child(format!("{} free", listing::format_size(free)))
            }));
            list = list.child(self.drop_target(element, target, false, cx));
        }
        let list = list.child(
            div()
                .id("trash-place")
                .min_h(px(28.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .mt(px(16.))
                .text_color(rgb(if in_trash {
                    theme::now().text
                } else {
                    theme::now().dim
                }))
                .when(in_trash, |d| d.font_weight(FontWeight::BOLD))
                .hover(|d| d.text_color(rgb(theme::now().text)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.open_trash(window, cx)),
                )
                .child("Trash"),
        );
        let open = self.settings_open();
        let settings = div()
            .id("settings-place")
            .min_h(px(28.))
            .flex()
            .items_center()
            .text_color(rgb(if open {
                theme::now().text
            } else {
                theme::now().dim
            }))
            .when(open, |d| d.font_weight(FontWeight::BOLD))
            .hover(|d| d.text_color(rgb(theme::now().text)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.switch_settings(window, cx)),
            )
            .child("Settings");
        // The list scrolls; Settings stays at the bottom, in reach.
        div()
            .w(px(PLACES))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .pl(px(20.))
            .pr(px(8.))
            .child(list)
            .child(div().pt(px(16.)).pb(px(9.)).flex_shrink_0().child(settings))
    }

    /// Reads, off the UI thread, every folder the tabs have asked for, and then
    /// keeps each up to date until its tab moves on.
    fn start_reads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (visit, path) in self.tabs.take_reads() {
            let Some(ticket) = self.tabs.ticket(visit) else {
                continue;
            };
            let order = self.tabs.order();
            let mut reader = match self.generated {
                Some(count) => Reader::generated(count, order, ticket.clone()),
                None => Reader::new(path.clone(), order, ticket.clone()),
            };
            // Made-up rows have no folder to watch.
            let watches = self.generated.is_none().then(|| self.watches.clone());
            cx.spawn_in(window, async move |this, cx| {
                // Watched before it is read, so that no change falls between.
                let follow = match watches {
                    Some(watches) => {
                        let ticket = ticket.clone();
                        let set =
                            cx.background_spawn(async move { Follow::new(watches, path, ticket) });
                        Some(set.await)
                    }
                    None => None,
                };
                loop {
                    let load = cx.background_spawn(async move {
                        let update = reader.next();
                        (reader, update)
                    });
                    let (back, update) = load.await;
                    reader = back;
                    let Some(update) = update else {
                        break;
                    };
                    let applied = this.update_in(cx, |this, window, cx| {
                        this.apply_read(visit, update, window, cx)
                    });
                    if !matches!(applied, Ok(true)) {
                        break;
                    }
                }
                let Some(mut follow) = follow else {
                    return;
                };
                loop {
                    ticket.changes.ready().await;
                    cx.background_executor().timer(watch::WINDOW).await;
                    let collect = cx.background_spawn(async move {
                        let change = follow.collect();
                        (follow, change)
                    });
                    let (back, change) = collect.await;
                    follow = back;
                    let Some(change) = change else {
                        break;
                    };
                    let applied =
                        this.update_in(cx, |this, _, cx| this.apply_change(visit, change, cx));
                    if !matches!(applied, Ok(true)) {
                        break;
                    }
                }
                // Dropping the watch waits for the watcher's thread.
                cx.background_spawn(async move { drop(follow) }).await;
            })
            .detach();
        }
    }

    /// Takes what has changed on disk. Returns false if the tab is gone.
    fn apply_change(&mut self, visit: u64, change: Change, cx: &mut Context<Self>) -> bool {
        if self.counting_sizes()
            && let Some(tab) = self.tabs.tabs().iter().find(|tab| tab.visit() == visit)
        {
            let touched = change.touched(tab.path());
            self.sizes_touched(&touched);
        }
        self.save_scroll();
        if !self.tabs.apply_change(visit, change) {
            return false;
        }
        self.put_scroll();
        if visit == self.tabs.active().visit() {
            self.changes += 1;
        }
        cx.notify();
        true
    }

    /// Takes one batch of a read. Returns false if no tab wants more.
    fn apply_read(
        &mut self,
        visit: u64,
        update: Result<Update, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let over = update.as_ref().map_or(true, |update| update.done);
        if (self.bench_scroll || self.bench_stage || self.bench_select)
            && let Err(error) = &update
        {
            eprintln!("{error}");
            std::process::exit(1);
        }
        self.save_scroll();
        if !self.tabs.apply(visit, update) {
            return false;
        }
        self.put_scroll();
        // These benches measure a whole list.
        if over && std::mem::take(&mut self.bench_scroll) {
            bench_frame(cx.entity(), Bench::default(), window);
        }
        if over && std::mem::take(&mut self.bench_stage) {
            stage_bench_frame(cx.entity(), StageBench::default(), window);
        }
        if over && std::mem::take(&mut self.bench_select) {
            select_bench_frame(cx.entity(), SelectBench::default(), window);
        }
        cx.notify();
        true
    }

    /// Whether the stage shows all there is to show of the selection.
    pub(crate) fn selection_settled(&self) -> bool {
        let tab = self.tabs.active();
        let chosen = !tab.several()
            || self.choosing.settled(tab.visit(), tab.revision())
                && self
                    .choosing
                    .shown()
                    .is_some_and(|made| made.fills == self.fills)
                && !(self.to_look && self.mosaic_on);
        chosen && !self.scanning && !self.looking && self.previews.is_idle()
    }

    /// The error shown in place of the active tab's list.
    pub(crate) fn read_error(&self) -> Option<&str> {
        self.tabs
            .active()
            .rows()?
            .as_ref()
            .err()
            .map(String::as_str)
    }

    /// The stage's width and height.
    fn stage_size(&self, window: &Window) -> (f32, f32) {
        let viewport = window.viewport_size();
        (
            self.wide.width(f32::from(viewport.width), PLACES + COLUMN),
            f32::from(viewport.height) - frame::HEIGHT,
        )
    }

    /// Space: the stage takes the whole window below the tab row, or gives it
    /// back.
    fn switch_wide(&mut self, cx: &mut Context<Self>) {
        if !self.leave_wide(cx) {
            let height = self.scroll.0.borrow().base_handle.bounds().size.height;
            self.wide.switch(f32::from(height));
            cx.notify();
        }
    }

    /// Brings the list back, the cursor's row in view. False if the stage was
    /// not wide.
    pub(super) fn leave_wide(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.wide.leave() {
            return false;
        }
        let tab = self.tabs.active();
        // A list still waiting for its position gets it as it would have.
        if self.shown == self.handle_of
            && let Some(ix) = tab.cursor().or(tab.selected())
        {
            self.scroll
                .scroll_to_item(self.line_of(ix), ScrollStrategy::Nearest);
        }
        cx.notify();
        true
    }

    /// Points the stage at the selection, at the size it has now.
    fn sync_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (image, _) in self.stage.spent() {
            cx.drop_image(image, Some(window));
        }
        if self.showing_results() {
            self.sync_result_stage(window, cx);
            return;
        }
        self.drop_inside(window, cx);
        let tab = self.tabs.active();
        // While a folder is read, the stage stays as it is.
        let Some(rows) = tab.rows() else {
            return;
        };
        // Several files are shown as a mosaic, by `sync_mosaic`.
        if tab.several() {
            for job in self.stage.want(Target::Nothing, Vec::new(), self.stepping) {
                self.start(job, window, cx);
            }
            return;
        }
        let row = tab
            .selected()
            .and_then(|ix| rows.as_ref().ok().and_then(|rows| rows.get(ix)));
        // Nor while the selected file, or its size, is still to come.
        let coming = tab.selected_name().is_some() && row.is_none() && tab.reading();
        if coming || row.is_some_and(|row| row.stat == Stat::Pending) {
            if let Some(name) = tab.selected_name() {
                self.stage.leave(&tab.path().join(name));
            }
            return;
        }
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let (width, height) = self.stage_size(window);
        let size = (device(width), device(height));
        let margin = device(SHEET_MARGIN);
        let target = stage::inset(Target::of(tab.path(), row, size), margin);
        let mut ahead = Vec::new();
        if let (Target::Picture(wanted), Some(at), Ok(rows)) = (&target, tab.selected(), rows)
            && stage::is_picture(&wanted.path)
        {
            self.travel.to(at);
            ahead = stage::neighbours(rows.len(), at, self.travel.backwards, |ix| {
                let row = rows.get(ix).filter(|row| row.stat == Stat::Done);
                match Target::of(tab.path(), row, size) {
                    // Only selected documents are read ahead, by their pages.
                    Target::Picture(picture) if stage::is_picture(&picture.path) => Some(picture),
                    _ => None,
                }
            });
        }
        for job in self.stage.want(target, ahead, self.stepping) {
            self.start(job, window, cx);
        }
    }

    /// Asks for the frames of a video that stays selected.
    fn wait_on_video(&mut self, cx: &mut Context<Self>) {
        let Some(visit) = self.stage.dwell() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DWELL).await;
            this.update(cx, |this, cx| {
                this.stage.dwelt(visit);
                cx.notify();
            })
        })
        .detach();
    }

    /// Points the stage at the selected result.
    fn sync_result_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The matches take the stage: nothing else is loaded for it.
        if self.sync_inside(window, cx) {
            for job in self.stage.want(Target::Nothing, Vec::new(), self.stepping) {
                self.start(job, window, cx);
            }
            return;
        }
        let path = search::is_path(self.search.line.text());
        // Until the first answer, the stage stays as it is.
        if !path && !self.search.ready() && self.search.hits().is_empty() {
            return;
        }
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let (width, height) = self.stage_size(window);
        // A typed path leads to folders alone: the mosaic shows them.
        let hit = self.search.selected().filter(|_| !path);
        // Nor while its size is still to come.
        if let Some(hit) = hit.filter(|hit| hit.row.stat == Stat::Pending) {
            self.stage.leave(&hit.path);
            return;
        }
        let target = hit.map_or(Target::Nothing, |hit| {
            let folder = hit.path.parent().unwrap_or(Path::new("/"));
            let size = (device(width), device(height));
            stage::inset(
                Target::of(folder, Some(&hit.row), size),
                device(SHEET_MARGIN),
            )
        });
        for job in self.stage.want(target, Vec::new(), self.stepping) {
            self.start(job, window, cx);
        }
    }

    /// Lays out the mosaic of the archive on the stage, if it is one.
    fn sync_archive(&mut self, window: &Window) {
        let (width, height) = self.stage_size(window);
        self.archive_tiles = match self.stage.view() {
            View::Found(Found::Archive(archived)) if !archived.names_locked => {
                let head = password::head_height(
                    self.password.as_ref(),
                    archived.lock,
                    archived.names_locked,
                );
                mosaic::tiles(archived.folder.as_ref(), width, (height - head).max(1.0))
            }
            _ => Vec::new(),
        };
        self.archive_numbers
            .resize_with(self.archive_tiles.len(), Rc::default);
    }

    /// Says which folder the mosaic is to show for the tab. Returns false
    /// while the stage is to stay as it is.
    fn want_mosaic(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let tab = self.tabs.active();
        // While a folder is read, the stage stays as it is.
        let Some(rows) = tab.rows() else {
            return false;
        };
        let row = tab
            .selected()
            .and_then(|ix| rows.as_ref().ok().and_then(|rows| rows.get(ix)));
        let folder = match row {
            Some(row) => row.is_dir,
            // The open folder waits until it is read.
            None if tab.reading() && !tab.several() => return false,
            None => true,
        };
        let several = tab.several();
        // A mosaic of selected files is no folder's: it goes at once.
        if !several && self.choosing.clear() {
            self.mosaic = None;
        }
        let choose = several && rows.is_ok();
        // Made-up rows have no folder behind them.
        match rows {
            Ok(_) if several => {
                self.mosaic_on = self.generated.is_none();
                self.scan_wanted = None;
                self.scanned = None;
                // Another folder's selection goes at once.
                if let Some((base, Some(folder))) = &self.mosaic
                    && folder.picked
                    && base != tab.path()
                {
                    self.mosaic = None;
                }
            }
            Ok(rows) if folder && self.generated.is_none() => {
                self.mosaic_on = true;
                self.scan_wanted = Some(mosaic::Key {
                    open: tab.path().to_path_buf(),
                    selected: row.map(|row| row.file_name().to_os_string()),
                    hidden: rows.show_hidden(),
                    revision: self.changes,
                });
            }
            _ => {
                self.mosaic_on = false;
                self.scan_wanted = None;
                self.scanned = None;
                self.mosaic = None;
            }
        }
        if choose {
            self.choose(window, cx);
        }
        true
    }

    /// Watches the selected folder on the stage for as long as it is shown.
    /// The open folder has its watch already.
    fn watch_staged(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = self.scan_wanted.as_ref();
        let wanted = wanted
            .filter(|key| key.selected.is_some())
            .map(mosaic::Key::path);
        if self.staged.as_ref().map(|(path, _)| path) == wanted.as_ref() {
            return;
        }
        if let Some((_, ticket)) = self.staged.take() {
            ticket.stop();
        }
        let Some(path) = wanted else {
            return;
        };
        let ticket = Arc::<Ticket>::default();
        self.staged = Some((path.clone(), ticket.clone()));
        let watches = self.watches.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (folder, told) = (path.clone(), ticket.clone());
            let set = cx.background_spawn(async move {
                // Nothing in a network or FUSE mount is read unasked.
                (!mosaic::is_remote(&folder)).then(|| Follow::new(watches, folder, told))
            });
            let Some(mut follow) = set.await else {
                return;
            };
            loop {
                ticket.changes.ready().await;
                cx.background_executor().timer(watch::WINDOW).await;
                let folder = path.clone();
                let collect = cx.background_spawn(async move {
                    let touched = follow.collect().map(|change| change.touched(&folder));
                    (follow, touched)
                });
                let (back, touched) = collect.await;
                follow = back;
                let Some(touched) = touched else {
                    break;
                };
                let applied =
                    this.update_in(cx, |this, window, cx| this.forget(&touched, window, cx));
                if applied.is_err() {
                    break;
                }
            }
            // Dropping the watch waits for the watcher's thread.
            cx.background_spawn(async move { drop(follow) }).await;
        })
        .detach();
    }

    /// Has all that is shown of touched paths, and of the folders above and
    /// below them, read again.
    pub(super) fn forget(
        &mut self,
        touched: &Touched,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if touched.is_empty() {
            return;
        }
        self.forget_faces(touched, window, cx);
        self.sizes_touched(touched);
        self.forget_map_pictures(touched, window, cx);
        let rows = self.row_previews.forget(touched);
        for (image, _) in self.previews.forget(touched).into_iter().chain(rows) {
            cx.drop_image(image, Some(window));
        }
        // Its pictures are freed before the next frame.
        self.stage.forget(touched);
        if let Some((base, Some(folder))) = &mut self.mosaic
            && folder.picked
            && folder.forget(base, touched)
        {
            self.to_look = true;
            self.fills += 1;
        }
        let near = |key: &mosaic::Key| touched.near(&key.path());
        if self.scan_wanted.as_ref().is_some_and(near) || self.scanned.as_ref().is_some_and(near) {
            // A new revision: the folder is counted again.
            self.changes += 1;
        }
        cx.notify();
    }

    /// Points the mosaic at the open or selected folder, lays it out and asks
    /// for the previews of its tiles.
    fn sync_mosaic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.showing_results() {
            self.choosing.clear();
            self.result_mosaic();
        } else if !self.want_mosaic(window, cx) {
            return;
        }
        // A held arrow key passes folders by; they are not all read.
        if !self.stepping {
            self.watch_staged(window, cx);
            self.scan(window, cx);
            self.look(window, cx);
        }

        let (width, height) = self.stage_size(window);
        match &self.mosaic {
            // Laid out by `choose`, off this thread.
            Some((_, Some(folder))) if folder.picked => {}
            Some((_, Some(folder))) => self.tiles = mosaic::tiles(folder, width, height),
            _ => self.tiles = Vec::new(),
        }
        self.tile_numbers.resize_with(self.tiles.len(), Rc::default);
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let base = self.mosaic.as_ref().map(|(base, _)| base.as_path());
        let files = self.tiles.iter().filter_map(|tile| {
            let name = tile.name.as_ref()?;
            if tile.face != Face::File {
                return None;
            }
            let path = base?.join(&tile.within).join(name);
            let picture = stage::has_picture(&path);
            if !picture && !mosaic::reads_text(tile.rect) {
                return None;
            }
            Some(Wanted {
                path,
                len: tile.size?.bytes,
                size: if picture {
                    (device(tile.rect.w), device(tile.rect.h))
                } else {
                    (0, 0)
                },
                picture,
            })
        });
        // The pictures a folder tile shows, two beside each other at most.
        let in_folders = self.tiles.iter().flat_map(|tile| {
            let folder = base
                .zip(tile.name.as_ref())
                .map(|(base, name)| base.join(&tile.within).join(name));
            let count = tile.pictures.len();
            let columns = count.clamp(1, 2);
            let size = (
                device(tile.rect.w / columns as f32),
                device(tile.rect.h / count.div_ceil(columns).max(1) as f32),
            );
            tile.pictures.iter().filter_map(move |(name, len)| {
                Some(Wanted {
                    path: folder.as_ref()?.join(name),
                    len: *len,
                    size,
                    picture: true,
                })
            })
        });
        let wanted = files.chain(in_folders).collect();
        let (jobs, free) = self.previews.want(wanted);
        for (image, _) in free {
            cx.drop_image(image, Some(window));
        }
        for job in jobs {
            self.preview(job, false, window, cx);
        }
    }

    /// Asks for the miniatures of the pictures and folders among the rows on
    /// screen.
    fn row_pictures(&mut self, rows: &[Row], window: &mut Window, cx: &mut Context<Self>) {
        // Made-up rows have no files behind them.
        if self.generated.is_some() {
            return;
        }
        self.warm.open(self.tabs.active().visit());
        self.warm.see(
            rows.iter()
                .filter(|row| stage::is_picture(Path::new(row.file_name())))
                .map(|row| row.file_name().to_os_string())
                .collect(),
        );
        self.warm_up(cx);
        let folder = self.tabs.active().path();
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let wanted = rows
            .iter()
            .filter(|row| row.stat == Stat::Done && Mini::has_miniature(row))
            .map(|row| Wanted {
                path: folder.join(row.file_name()),
                // A folder has no size; its time tells when to look again.
                len: if row.is_dir {
                    row.modified.unwrap_or(0) as u64
                } else {
                    row.size
                },
                size: (device(MINI.0), device(MINI.1)),
                // Of a row, what is no picture is a folder.
                picture: !row.is_dir,
            })
            .collect();
        self.want_miniatures(wanted, window, cx);
    }

    /// Loads the miniatures that are wanted and drops the others.
    fn want_miniatures(
        &mut self,
        wanted: Vec<Wanted>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (jobs, free) = self.row_previews.want(wanted);
        for (image, _) in free {
            cx.drop_image(image, Some(window));
        }
        for job in jobs {
            self.preview(job, true, window, cx);
        }
    }

    /// Chooses and lays out the mosaic of the selected rows off the UI thread,
    /// unless the one on show is what is wanted.
    fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs.active();
        let Some((rows, picked)) = tab.snapshot() else {
            return;
        };
        let made = Made {
            visit: tab.visit(),
            revision: tab.revision(),
            fills: self.fills,
            size: self.stage_size(window),
        };
        let Some(stop) = self.choosing.want(made, &picked) else {
            return;
        };
        let base = tab.path().to_path_buf();
        let before = match &self.mosaic {
            Some((at, Some(folder))) if folder.picked && *at == base => Some(folder.clone()),
            _ => None,
        };
        let flag = stop.clone();
        let choose = cx.background_spawn(async move {
            mosaic::choose(&rows, &picked, before.as_ref(), made.size, &flag)
        });
        cx.spawn_in(window, async move |this, cx| {
            let chosen = choose.await;
            this.update(cx, |this, cx| {
                // Dropped if a newer selection has taken over.
                let Some(fresh) = this.choosing.finish(&stop) else {
                    return;
                };
                let Some((mut folder, tiles)) = chosen else {
                    return;
                };
                // Folders looked into while this ran.
                if let Some((at, Some(now))) = &this.mosaic
                    && now.picked
                    && *at == base
                {
                    folder.keep(now);
                }
                this.to_look |= fresh;
                this.mosaic = Some((base, Some(folder)));
                this.tiles = tiles;
                cx.notify();
            })
        })
        .detach();
    }

    /// Looks into the folders of the selection's mosaic, off the UI thread.
    fn look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.looking || !self.to_look || !self.mosaic_on {
            return;
        }
        let (Some(made), Some((base, Some(folder)))) = (self.choosing.shown(), &self.mosaic) else {
            return;
        };
        let (base, names) = (base.clone(), folder.folder_names());
        self.to_look = false;
        if names.is_empty() {
            return;
        }
        let tab = self.tabs.active();
        let rows = tab.rows().and_then(|rows| rows.as_ref().ok());
        let hidden = rows.is_some_and(|rows| rows.show_hidden());
        self.looking = true;
        let look = cx.background_spawn(async move { mosaic::look_into(&base, names, hidden) });
        cx.spawn_in(window, async move |this, cx| {
            let found = look.await;
            this.update(cx, |this, cx| {
                this.looking = false;
                // Dropped if the selection has changed meanwhile.
                let rows = |made: Made| (made.visit, made.revision);
                if this.choosing.shown().map(rows) == Some(rows(made))
                    && let Some((_, Some(folder))) = &mut this.mosaic
                    && folder.picked
                {
                    folder.fill(found);
                    // Laid out again by `choose`.
                    this.fills += 1;
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Reads the wanted folder off the UI thread, one scan at a time.
    fn scan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.scan_wanted.clone() else {
            return;
        };
        if self.scanning || self.scanned.as_ref() == Some(&key) {
            return;
        }
        self.scanning = true;
        // The folder is shown complete already: it is replaced only by another
        // complete count, so that no tile jumps while this one runs.
        let refresh = self
            .scanned
            .as_ref()
            .is_some_and(|scanned| scanned.same_folder(&key));
        let mut scan = Scan::new(key);
        cx.spawn_in(window, async move |this, cx| {
            if refresh {
                cx.background_executor().timer(RESCAN_AFTER).await;
            }
            let mut latest = None;
            loop {
                let step = cx.background_spawn(async move {
                    let folder = scan.next();
                    (scan, folder)
                });
                let (back, folder) = step.await;
                scan = back;
                let more = this.update_in(cx, |this, window, cx| {
                    let key = scan.key();
                    // Dropped if the stage has moved on to another folder. A
                    // change on disk lets this one finish and then reads again.
                    let current = this
                        .scan_wanted
                        .as_ref()
                        .is_some_and(|wanted| wanted.same_folder(key));
                    match folder {
                        Some(folder) if current => {
                            if refresh {
                                latest = Some(folder);
                            } else {
                                this.mosaic = Some((key.path(), folder));
                                // No longer what an earlier scan finished with.
                                this.scanned = None;
                                cx.notify();
                            }
                            true
                        }
                        done => {
                            this.scanning = false;
                            if done.is_none() && current {
                                if let Some(folder) = latest.take() {
                                    this.mosaic = Some((key.path(), folder));
                                    cx.notify();
                                }
                                this.scanned = Some(key.clone());
                            }
                            this.scan(window, cx);
                            false
                        }
                    }
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Loads the preview of one tile, or of a row, off the UI thread.
    fn preview(
        &mut self,
        wanted: Wanted,
        of_row: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let job = wanted.clone();
        let cache = self.cache_home.clone();
        let load = cx.background_spawn(async move {
            if of_row && !job.picture {
                let pictures = mosaic::folder_pictures(&job.path);
                preview::folder_miniature(&pictures, job.size, &cache).map_or(
                    Content::Number,
                    |pixels| {
                        let image = RenderImage::new(vec![Frame::new(pixels)]);
                        Content::Picture((Arc::new(image), false))
                    },
                )
            } else if stage::is_document(&job.path) || stage::is_video(&job.path) {
                // No program is run, and nothing read, for one far away.
                if mosaic::is_remote(&job.path) {
                    return Content::Number;
                }
                match preview::thumb(&job.path, job.size, &cache) {
                    Ok(pixels) => {
                        let image = RenderImage::new(vec![Frame::new(pixels)]);
                        Content::Picture((Arc::new(image), false))
                    }
                    Err(error) => {
                        log::warn!("{}: {error}", job.path.display());
                        Content::Number
                    }
                }
            } else if job.picture {
                // A row's miniature is filled whatever the picture's size.
                let zoomed = (!of_row)
                    .then(|| preview::zoomed(&job.path, job.size))
                    .flatten();
                let loaded = match zoomed {
                    Some(pixels) => Ok((pixels, true)),
                    None => preview::load(&job.path, job.size, Quality::Small, &cache)
                        .map(|(_, pixels)| (pixels, false)),
                };
                match loaded {
                    Ok((pixels, as_is)) => {
                        let image = RenderImage::new(vec![Frame::new(pixels)]);
                        Content::Picture((Arc::new(image), as_is))
                    }
                    Err(error) => {
                        log::warn!("{error}");
                        Content::Number
                    }
                }
            } else {
                preview::read_text(&job.path)
                    .map_or(Content::Number, |lines| Content::Text(lines.into()))
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let content = load.await;
            this.update_in(cx, |this, window, cx| {
                let previews = if of_row {
                    &mut this.row_previews
                } else {
                    &mut this.previews
                };
                if let Some((image, _)) = previews.finish(&wanted, content) {
                    cx.drop_image(image, Some(window));
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Selects what a tile stands for, opening its folder if it is inside one.
    fn reveal(
        &mut self,
        folder: PathBuf,
        name: Option<OsString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut row = None;
        self.change(window, cx, |tabs| row = tabs.reveal(folder, name));
        if let Some(ix) = row {
            self.shown = self.handle_of;
            self.scroll
                .scroll_to_item(self.line_of(ix), ScrollStrategy::Center);
        }
    }

    /// The treemap of the folder on the stage.
    fn mosaic_view(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let area = div().relative().size_full().overflow_hidden();
        let Some((base, folder)) = &self.mosaic else {
            return area;
        };
        let note = |text: &'static str| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(theme::now().dim))
                .child(text)
        };
        match folder {
            None => return area.child(note("Not looked into")),
            Some(folder) if folder.count == 0 => return area.child(note("Empty")),
            Some(_) => {}
        }
        area.children(self.tiles.iter().enumerate().flat_map(|(ix, tile)| {
            let numbers = self.tile_numbers[ix].clone();
            self.tile(ix, tile, Some(base), numbers, window, cx)
        }))
    }

    /// The treemap of what an archive holds, under its name, sizes and the
    /// button that extracts it beside itself. Its tiles lead nowhere: nothing
    /// in it is a file.
    fn archive_view(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let Some((file, archived)) = self.stage.archived() else {
            return div().size_full();
        };
        let head = match archived.lock {
            Some(lock) => self.locked_head(
                &file.path,
                file.len,
                lock,
                archived.names_locked,
                window,
                cx,
            ),
            None => self.archive_head(file, archived, cx),
        };
        let area = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden();
        // Names that could not be read are no empty archive.
        let inside = if archived.names_locked {
            area
        } else if self.archive_tiles.is_empty() {
            area.flex()
                .items_center()
                .justify_center()
                .text_color(rgb(theme::now().dim))
                .child("Empty")
        } else {
            area.children(
                self.archive_tiles
                    .iter()
                    .enumerate()
                    .flat_map(|(ix, tile)| {
                        let numbers = self.archive_numbers[ix].clone();
                        self.tile(ix, tile, None, numbers, window, cx)
                    }),
            )
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(head)
            .child(inside)
    }

    /// What sits above an archive's contents: its name, its sizes, and an
    /// accent button that extracts it beside itself.
    fn archive_head(
        &self,
        file: &stage::File,
        archived: &Archived,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let name = folder_name(&file.path).replace(char::is_control, " ");
        let reachable = self.archive_button_shown();
        let mut button = files::button("archive-extract", "Extract here", true)
            .border_2()
            .border_color(gpui::transparent_black())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.extract_stage(window, cx);
            }));
        if reachable {
            button = button
                .track_focus(&self.extract_focus)
                .focus_visible(|style| style.border_color(rgb(theme::now().text)));
        }
        div()
            .flex_shrink_0()
            .w_full()
            .h(px(password::head_height(None, None, false)))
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
            )
            .child(
                div()
                    .w_full()
                    .truncate()
                    .mt(px(4.))
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .text_color(rgb(theme::now().dim))
                    .child(stage::packed_line(
                        file.len,
                        archived.folder.bytes,
                        archived.complete,
                    )),
            )
            .child(div().mt(px(10.)).child(button))
    }

    /// The cover of a sound, or else what it says of itself: the title in large
    /// type, the artist and length below it.
    fn song_view(&self, song: &Song<Shown>) -> gpui::Div {
        let area = div().size_full().overflow_hidden();
        if let Some((cover, _)) = &song.cover {
            return area.p(px(SHEET_MARGIN)).child(
                img(cover.clone())
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            );
        }
        let title = title::title(
            song.title.clone().into(),
            self.song_cache.clone(),
            theme::now().text,
        );
        let below = |line: &String| {
            div()
                .w_full()
                .truncate()
                .text_size(px(SONG_TEXT))
                .child(line.replace(char::is_control, " "))
        };
        area.flex()
            .flex_col()
            .justify_center()
            .px(px(32.))
            .child(div().w_full().child(title))
            .children(song.artist.as_ref().map(below))
            .children(
                song.length
                    .as_ref()
                    .map(|line| below(line).text_color(rgb(theme::now().dim))),
            )
    }

    /// Over a video: the frame last dragged to, a line that shows where that
    /// is, and the time there or else the length.
    fn video_view(&self, area: gpui::Div, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let scale = window.scale_factor();
        let frame = self
            .stage
            .frame()
            .map(|frame| picture_view(frame, scale).absolute().inset_0());
        let across = self.stage.pointed();
        let line = across.map(|across| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(SCRUB_LINE))
                .bg(rgb(theme::now().background))
                .child(
                    div()
                        .h_full()
                        .w(relative(across))
                        .bg(rgb(theme::now().accent)),
                )
        });
        let time = self.stage.length().map(|length| time_at(across, length));
        area.children(frame)
            .children(time.map(corner))
            .children(line.filter(|_| self.stage.length().is_some()))
            .child(scrub_zone(cx.entity()))
    }

    /// What a folder tile without a frame shows: its pictures, or else how
    /// many it holds.
    fn folder_inside(&self, tile: &Tile, folder: &Path, scale: f32) -> gpui::Div {
        let path = tile.name.as_ref().map(|name| folder.join(name));
        let loaded: Vec<&Shown> = tile
            .pictures
            .iter()
            .filter_map(
                |(name, _)| match self.previews.get(&path.as_ref()?.join(name)) {
                    Some(Content::Picture(picture)) => Some(picture),
                    _ => None,
                },
            )
            .collect();
        if !loaded.is_empty() {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .children(loaded.chunks(2).map(|row| {
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .children(row.iter().map(|&picture| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .overflow_hidden()
                                .child(picture_view(picture, scale))
                        }))
                }));
        }
        let narrow = tile.rect.w < 80.0;
        let text = match tile.holds {
            Some(0) => "Empty".into(),
            Some(count) if narrow => listing::group(count),
            Some(count) => item_count(count),
            // Not looked into: its size, if that much is known.
            None => tile
                .size
                .map_or_else(|| "Folder".into(), mosaic::Size::text),
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(if narrow { 11.0 } else { TAB_TEXT }))
            .child(text)
    }

    /// One tile and, over a frame, its lid.
    fn tile(
        &self,
        ix: usize,
        tile: &Tile,
        // `None` for an archive: its tiles are told, not looked into.
        base: Option<&Path>,
        numbers: Rc<RefCell<title::Cache>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl Iterator<Item = gpui::Stateful<gpui::Div>> + use<> {
        let rect = tile.rect;
        let real = base.is_some();
        // Relative for an archive, so that no preview is found under it.
        let folder = base.unwrap_or(Path::new("")).join(&tile.within);
        let name = tile.name.clone();
        let shown = name.as_ref().map_or_else(String::new, |name| {
            name.to_string_lossy().replace(char::is_control, " ")
        });
        let frame = tile.face == Face::Frame;
        let size = tile.size.map_or_else(String::new, mosaic::Size::text);
        let number = |text: String| {
            div()
                .absolute()
                .top(px(10.))
                .bottom(px(10.))
                .left(px(10.))
                .right(px(10.))
                .child(title::number(
                    text.into(),
                    numbers.clone(),
                    theme::now().text,
                ))
        };
        let big = rect.w >= 64.0 && rect.h >= 70.0;
        let content = name
            .as_ref()
            .filter(|_| real)
            .and_then(|name| self.previews.get(&folder.join(name)));
        let mut body = div()
            .id(("tile", ix))
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .h(px(rect.h))
            .overflow_hidden()
            .bg(rgb(if frame || tile.face == Face::Folder {
                theme::now().frame
            } else {
                theme::now().tile
            }))
            .border_2()
            .border_color(rgb(if tile.inner {
                theme::now().frame
            } else {
                theme::now().background
            }));
        let chip = mosaic::chip(rect);
        let narrow = rect.w < 110.0;
        body = match (tile.face, content) {
            (Face::More(rest), _) => body.child(number(format!("+{}", listing::group(rest)))),
            (Face::File, Some(Content::Picture(picture))) => {
                body.child(picture_view(picture, window.scale_factor()))
            }
            (Face::File, Some(Content::Text(lines))) => {
                let top = if chip { TILE_TOP } else { 6.0 };
                let room = ((rect.h - top) / TILE_LINE).max(0.0) as usize;
                body.child(
                    div()
                        .size_full()
                        .pt(px(top))
                        .px(px(if narrow { 5.0 } else { 14.0 }))
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .font_family(self.mono.clone())
                        .text_size(px(12.))
                        .text_color(rgb(theme::now().dim))
                        .children(lines.iter().take(room).map(|line| {
                            div()
                                .h(px(TILE_LINE))
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .child(line.clone())
                        })),
                )
            }
            (Face::File, Some(Content::Number)) if big => body.child(number(size.clone())),
            // Too small to be worth reading: a picture or text comes later, or
            // never.
            (Face::File, None)
                if big
                    && (!real
                        || !mosaic::reads_text(rect) && !stage::has_picture(Path::new(&shown))) =>
            {
                body.child(number(size.clone()))
            }
            (Face::Folder, _) => {
                body.child(self.folder_inside(tile, &folder, window.scale_factor()))
            }
            _ => body,
        };
        if !frame {
            if real {
                body = body.hover(|d| d.border_color(rgb(theme::now().accent)));
            }
            let face = font("Spine Text");
            let width = |text: &str| line_width(window, &face, TAB_TEXT, text);
            let padding = if narrow { 5.0 } else { 10.0 };
            if name.is_some() && chip {
                body = body.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .px(px(padding))
                        .py(px(5.))
                        .bg(rgb(theme::now().background))
                        .text_size(px(TAB_TEXT))
                        .whitespace_nowrap()
                        .child(mosaic::label(&shown, rect.w - 4.0 - 2.0 * padding, width)),
                );
            } else if name.is_some() {
                // Too low for a label: the name comes with the pointer.
                let name = SharedString::from(shown.clone());
                body = body.tooltip(move |_, cx| cx.new(|_| DragName(name.clone())).into());
            }
        }
        // A frame is clicked on its lid; a tile anywhere.
        let target = (folder, name);
        let click = cx.listener(move |this, _: &MouseDownEvent, window, cx| {
            if !real {
                return;
            }
            let (folder, name) = target.clone();
            this.reveal(folder, name, window, cx);
        });
        let lid = if frame {
            let lid = div()
                .id(("lid", ix))
                .absolute()
                .left(px(rect.x + 2.0))
                .top(px(rect.y + 2.0))
                .w(px(rect.w - 4.0))
                .h(px(mosaic::LID))
                .px(px(10.))
                .flex()
                .items_center()
                .gap(px(6.))
                .overflow_hidden()
                .whitespace_nowrap()
                .when(real, |d| {
                    d.hover(|d| {
                        d.bg(rgb(theme::now().accent))
                            .text_color(rgb(theme::now().on_accent))
                    })
                })
                .on_mouse_down(MouseButton::Left, click)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::BOLD)
                        .child(shown),
                )
                .child(div().flex_shrink_0().child(match tile.holds {
                    Some(0) => "Empty".into(),
                    Some(count) if tile.picked => item_count(count),
                    // Not looked into (yet): nothing to count.
                    None if tile.picked => String::new(),
                    _ => size,
                }));
            Some(lid)
        } else {
            body = body.on_mouse_down(MouseButton::Left, click);
            None
        };
        [body].into_iter().chain(lid)
    }

    /// Loads a picture or a text off the UI thread.
    fn start(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        match job {
            Job::Picture(picture, quality) => {
                let (path, size, page) = (picture.path.clone(), picture.size, picture.page);
                let cache = self.cache_home.clone();
                let cancel = self.stage.cancel_of(&picture, quality);
                let stop = cancel.clone();
                let decode = cx.background_spawn(async move {
                    let mut length = None;
                    let loaded = if stage::is_document(&path) {
                        preview::sheet(&path, page, size, quality, &cache, &stop)
                            .map(|(quality, pixels, pages)| (quality, pixels, false, pages))
                    } else if stage::is_video(&path) {
                        // One frame, sharp at once.
                        preview::film(&path, size, &stop).map(|(pixels, seconds)| {
                            length = seconds;
                            (Quality::Sharp, pixels, false, None)
                        })
                    } else {
                        // A small one is as sharp as it gets.
                        match preview::zoomed(&path, size) {
                            Some(pixels) => Ok((Quality::Sharp, pixels, true, None)),
                            None => preview::load(&path, size, quality, &cache)
                                .map(|(quality, pixels)| (quality, pixels, false, None)),
                        }
                    };
                    loaded.map(|(quality, pixels, as_is, pages)| {
                        let bytes = pixels.len();
                        let image = RenderImage::new(vec![Frame::new(pixels)]);
                        ((quality, (Arc::new(image), as_is), bytes), pages, length)
                    })
                });
                cx.spawn_in(window, async move |this, cx| {
                    let decoded = decode.await;
                    this.update_in(cx, |this, window, cx| {
                        let (free, next) = match decoded {
                            Ok((decoded, pages, length)) => {
                                if let Some(length) = length {
                                    this.stage.timed(&picture.path, length);
                                }
                                if let Some(pages) = pages {
                                    this.stage.counted(&picture.path, pages);
                                }
                                this.stage.finish(&picture, quality, Some(decoded))
                            }
                            Err(_) if cancel.is_cancelled() => {
                                (Vec::new(), this.stage.cancelled(&picture, quality))
                            }
                            Err(error) => {
                                log::warn!("{}: {error}", picture.path.display());
                                // What a program could not draw says why.
                                let next = if !stage::is_picture(&picture.path) {
                                    this.stage.refuse(&picture, quality, error)
                                } else {
                                    this.stage.finish(&picture, quality, None).1
                                };
                                (Vec::new(), next)
                            }
                        };
                        for (image, _) in free {
                            cx.drop_image(image, Some(window));
                        }
                        for job in next {
                            this.start(job, window, cx);
                        }
                        cx.notify();
                    })
                })
                .detach();
            }
            Job::Look(file) => {
                let path = file.path.clone();
                let cancel = self.stage.cancel_of_look(&file);
                let stop = cancel.clone();
                let scale = window.scale_factor();
                let device = |length: f32| (length * scale).round().max(1.0) as u32;
                let (width, height) = self.stage_size(window);
                let size = (device(width), device(height));
                let look = cx.background_spawn(async move {
                    if stage::is_sound(&path) {
                        preview::song(&path, size, &stop).map(|song| {
                            let cover = song.cover.map(|pixels| {
                                (Arc::new(RenderImage::new(vec![Frame::new(pixels)])), false)
                            });
                            Found::Song(Song {
                                title: song.title,
                                artist: song.artist,
                                length: song.seconds.map(video::clock),
                                cover,
                            })
                        })
                    } else {
                        archive::look(&path, &stop).map(|listing| {
                            Found::Archive(Archived {
                                folder: Arc::new(listing.folder),
                                complete: listing.complete,
                                lock: listing.lock,
                                names_locked: listing.names_locked,
                            })
                        })
                    }
                });
                cx.spawn_in(window, async move |this, cx| {
                    let found = look.await;
                    this.update_in(cx, |this, window, cx| {
                        if let Err(error) = &found
                            && !cancel.is_cancelled()
                        {
                            log::warn!("{}: {error}", file.path.display());
                        }
                        let found = (!cancel.is_cancelled()).then_some(found);
                        for job in this.stage.finish_look(&file, found) {
                            this.start(job, window, cx);
                        }
                        cx.notify();
                    })
                })
                .detach();
            }
            Job::Frames(picture) => {
                let mut frames =
                    preview::Frames::new(&picture.path, picture.size, &self.cache_home);
                let cancel = self.stage.cancel_of_frames(&picture);
                cx.spawn_in(window, async move |this, cx| {
                    loop {
                        let stop = cancel.clone();
                        let draw = cx.background_spawn(async move {
                            let drawn = frames.draw(&stop).map(|frame| {
                                frame.map(|(place, pixels)| {
                                    let image = RenderImage::new(vec![Frame::new(pixels)]);
                                    (place, (Arc::new(image), false))
                                })
                            });
                            (frames, drawn)
                        });
                        let (back, drawn) = draw.await;
                        frames = back;
                        let more = this.update_in(cx, |this, window, cx| {
                            cx.notify();
                            match drawn {
                                Ok(Some((place, frame))) if !cancel.is_cancelled() => {
                                    this.stage.add_frame(&picture, place, frame);
                                    true
                                }
                                drawn => {
                                    if let Err(error) = drawn
                                        && !cancel.is_cancelled()
                                    {
                                        log::warn!("{}: {error}", picture.path.display());
                                    }
                                    let stopped = cancel.is_cancelled();
                                    for job in this.stage.finish_frames(&picture, stopped) {
                                        this.start(job, window, cx);
                                    }
                                    false
                                }
                            }
                        });
                        if !matches!(more, Ok(true)) {
                            break;
                        }
                    }
                })
                .detach();
            }
            Job::Text(file) => {
                let path = file.path.clone();
                let read =
                    cx.background_spawn(async move { preview::read_text(&path).map(Text::from) });
                cx.spawn_in(window, async move |this, cx| {
                    let text = read.await;
                    this.update_in(cx, |this, window, cx| {
                        for job in this.stage.finish_text(&file, text) {
                            this.start(job, window, cx);
                        }
                        cx.notify();
                    })
                })
                .detach();
            }
        }
    }

    /// Empties the stage and its memory, for `--bench-stage`.
    pub(crate) fn clear_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (image, _) in self.stage.clear() {
            cx.drop_image(image, Some(window));
        }
        self.drawn = None;
    }

    /// While the grid has the stage's place: nothing of it is loaded or kept.
    fn unload_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_stage(window, cx);
        self.drop_inside(window, cx);
        self.choosing.clear();
        (self.mosaic, self.mosaic_on) = (None, false);
        (self.scan_wanted, self.scanned, self.to_look) = (None, None, false);
        self.tiles.clear();
        self.tile_numbers.clear();
        self.archive_tiles.clear();
        self.archive_numbers.clear();
        // With no folder wanted, its watch stops.
        self.watch_staged(window, cx);
        for (image, _) in self.previews.want(Vec::new()).1 {
            cx.drop_image(image, Some(window));
        }
    }

    /// In a run of keyboard steps, puts the sharp decode off until the keyboard
    /// has been still a moment.
    fn stepped(&mut self, cx: &mut Context<Self>) {
        self.steps += 1;
        self.stepping = self.pace.repeats(Instant::now());
        if !self.stepping {
            return;
        }
        let step = self.steps;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            this.update(cx, |this, cx| {
                if this.steps == step {
                    this.stepping = false;
                    cx.notify();
                }
            })
        })
        .detach();
    }

    /// A file's size across the stage, under its name if given.
    fn big_size(&self, name: Option<&str>, bytes: u64) -> gpui::Div {
        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .px(px(32.))
            .children(name.map(|name| {
                div()
                    .w_full()
                    .truncate()
                    .font_weight(FontWeight::BOLD)
                    .child(name.to_string())
            }))
            .child(div().w_full().child(title::title(
                listing::format_size(bytes).into(),
                self.number_cache.clone(),
                theme::now().text,
            )))
    }

    /// The right-hand side: the picture or size, the drop list and, while files
    /// are dragged over the window, an accent border.
    fn stage_area(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut area = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(theme::now().raised));
        let matches = self.inside_body(window, cx);
        area = match self.stage.view() {
            _ if matches.is_some() => area.children(matches),
            // Several picks with a locked one among them ask for its password.
            _ if self.field_shown() && self.password.as_ref().is_some_and(|f| f.several()) => {
                area.child(self.several_view(window, cx))
            }
            View::Nothing if self.mosaic_on => area.child(self.mosaic_view(window, cx)),
            View::Nothing => area,
            View::Picture((picture, _)) if self.stage.sheet() => area
                .child(
                    div().size_full().p(px(SHEET_MARGIN)).child(
                        img(picture.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    ),
                )
                .children(
                    self.stage
                        .page()
                        .map(|(page, pages)| corner(format!("{page} of {pages}"))),
                ),
            View::Picture(picture) => area.child(picture_view(picture, window.scale_factor())),
            View::Found(Found::Archive(_)) => area.child(self.archive_view(window, cx)),
            View::Found(Found::Song(song)) => area.child(self.song_view(song)),
            View::Text(lines) => area.child(
                div()
                    .size_full()
                    .py(px(40.))
                    .px(px(32.))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .font_family(self.mono.clone())
                    .text_size(px(14.))
                    .children(lines.iter().map(|line| {
                        div()
                            .h(px(22.))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .child(line.clone())
                    })),
            ),
            View::Number(bytes) => area.child(self.big_size(None, *bytes)),
            View::Coming(name, bytes) => area.child(self.big_size(Some(name), *bytes)),
            View::Refused(bytes, why) => area.child(self.big_size(None, *bytes)).child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(24.))
                    .flex()
                    .justify_center()
                    .text_color(rgb(theme::now().dim))
                    .child(why.clone()),
            ),
        };
        if self.inside_gone() {
            area = area.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(24.))
                    .flex()
                    .justify_center()
                    .text_color(rgb(theme::now().dim))
                    .child("The text is not there any more"),
            );
        }
        // Also before the first picture: the pointer asks for the frames.
        if self.stage.on_video() {
            area = self.video_view(area, window, cx);
        }
        if self.stage.page().is_some() {
            area = area.on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                // Down the wheel is on through the pages.
                let down = -f32::from(event.delta.pixel_delta(px(40.)).y);
                let pages = this.wheel.pages(down);
                this.turn(pages, window, cx);
            }));
        }
        let tab = self.tabs.active();
        if let Some((visit, selected, paths)) = &self.dropped
            && *visit == tab.visit()
            && selected.as_deref() == tab.selected_name()
        {
            let more = paths.len().saturating_sub(DROPPED_SHOWN);
            area = area.child(
                div()
                    .absolute()
                    .inset_0()
                    .p(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .overflow_hidden()
                    .bg(rgb(theme::now().background))
                    .child(div().font_weight(FontWeight::BOLD).child("Dropped here"))
                    .children(paths.iter().take(DROPPED_SHOWN).map(|path| {
                        let shown = path.to_string_lossy().replace(char::is_control, " ");
                        div().w_full().flex_shrink_0().truncate().child(shown)
                    }))
                    .when(more > 0, |d| {
                        d.child(format!("and {} more", listing::group(more)))
                    }),
            );
        }
        area = area
            .children(self.properties_view(cx))
            .children(self.pack_view(cx))
            .children(self.rebuild_view(cx))
            .children(self.duplicates_view(window, cx))
            .children(self.rename_many_view(cx))
            .children(self.settings_view(cx));
        area.child(
            div()
                // A group of its own, so that it gets a hitbox to be styled by.
                .group("stage-border")
                .absolute()
                .inset_0()
                .border_2()
                .border_color(gpui::transparent_black())
                .group_drag_over::<ExternalPaths>("window", |style| {
                    style.border_color(rgb(theme::now().accent))
                }),
        )
    }

    /// Turns the pages of the PDF on the stage.
    fn turn(&mut self, by: i32, window: &mut Window, cx: &mut Context<Self>) {
        if by == 0 {
            return;
        }
        for job in self.stage.turn(by) {
            self.start(job, window, cx);
        }
        cx.notify();
    }

    /// Keeps the active tab's scroll position, if its list is the one on screen.
    fn save_scroll(&mut self) {
        let tab = self.tabs.active();
        let state = self.scroll.0.borrow();
        if self.handle_of != Some(tab.visit()) || state.last_item_size.is_none() {
            return;
        }
        let offset = -f32::from(state.base_handle.offset().y);
        // A list still waiting for its position counts once it is scrolled.
        if self.shown == Some(tab.visit()) || offset > 0.0 {
            self.shown = Some(tab.visit());
            self.tabs.set_scroll(offset);
        }
    }

    /// Moves the list to where the tab says it is, after the rows changed.
    fn put_scroll(&mut self) {
        let tab = self.tabs.active();
        if self.shown == Some(tab.visit())
            && let Some(offset) = tab.scroll()
        {
            let state = self.scroll.0.borrow();
            state.base_handle.set_offset(point(px(0.), px(-offset)));
        }
    }

    /// Once the active tab's rows allow it, puts its list where the tab left it.
    fn restore_scroll(&mut self) {
        let tab = self.tabs.active();
        if self.handle_of != Some(tab.visit()) {
            // A fresh handle carries nothing over from the last list.
            self.scroll = UniformListScrollHandle::new();
            self.handle_of = Some(tab.visit());
        }
        let has_rows = matches!(tab.rows(), Some(Ok(rows)) if !rows.is_empty());
        if self.shown == Some(tab.visit()) || !has_rows || tab.holding() {
            return;
        }
        match (tab.scroll(), tab.selected()) {
            (Some(offset), _) => {
                let state = self.scroll.0.borrow();
                state.base_handle.set_offset(point(px(0.), px(-offset)));
            }
            (None, Some(ix)) => self
                .scroll
                .scroll_to_item(self.line_of(ix), ScrollStrategy::Center),
            (None, None) => {}
        }
        self.shown = Some(tab.visit());
    }

    /// Changes which folder or tab is shown.
    fn change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Tabs),
    ) {
        self.behind = self.search_to_keep();
        self.leave_search();
        self.leave_trash();
        self.end_rename(window, cx);
        self.save_scroll();
        let visit = self.tabs.active().visit();
        change(&mut self.tabs);
        // Another folder or tab is what the user wants to see.
        if self.tabs.active().visit() != visit {
            self.close_settings(cx);
        }
        self.put_scroll();
        self.start_reads(window, cx);
        self.note_kept(cx);
        cx.notify();
    }

    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut last = false;
        self.change(window, cx, |tabs| last = tabs.close(ix));
        if last {
            self.close_window(window, cx);
        }
    }

    /// Writes the kept tabs soon after they change, at most once a second.
    /// Nothing for a window that does not keep them.
    fn note_kept(&mut self, cx: &mut Context<Self>) {
        let Some(owner) = self.kept.clone() else {
            return;
        };
        let tabs = self.tabs.kept();
        if self.kept_written.as_ref() == Some(&tabs) || self.kept_waiting {
            return;
        }
        self.kept_waiting = true;
        // The number is given when the tabs are taken, not when they land.
        let ask = owner.ask();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(KEPT_EVERY).await;
            let written = tabs.clone();
            let write = cx.background_spawn(async move { owner.store(&written, ask) });
            let done = write.await;
            this.update(cx, |this, cx| {
                this.kept_waiting = false;
                match done {
                    Ok(true) => this.kept_written = Some(tabs),
                    Ok(false) => {}
                    Err(error) => {
                        log::error!("kept tabs: {error}");
                        this.kept_written = Some(tabs);
                    }
                }
                this.note_kept(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Writes the kept tabs, and the choices of view not yet written, at once,
    /// for a window that is closing.
    fn flush_kept(&mut self) {
        self.flush_pins();
        self.flush_views();
        let Some(owner) = self.kept.clone() else {
            return;
        };
        let tabs = self.tabs.kept();
        if self.kept_written.as_ref() == Some(&tabs) {
            return;
        }
        let ask = owner.ask();
        match owner.store(&tabs, ask) {
            Ok(_) => self.kept_written = Some(tabs),
            Err(error) => log::error!("kept tabs: {error}"),
        }
    }

    /// Moves the cursor with the keyboard and brings it into view.
    fn travel_to(&mut self, motion: Motion, extend: bool, cx: &mut Context<Self>) {
        if self.mapped() {
            return self.travel_in_sizes(motion, extend, cx);
        }
        if self.grid.shape == Shape::Grid {
            return self.travel_in_grid(motion, extend, cx);
        }
        let height = self.scroll.0.borrow().base_handle.bounds().size.height;
        let height = self.wide.list_height(f32::from(height));
        // One row stays in sight from page to page.
        let page = ((height / ROW_HEIGHT) as isize - 1).max(1);
        let delta = match motion {
            Motion::Up => -1,
            Motion::Down => 1,
            Motion::PageUp => -page,
            Motion::PageDown => page,
            Motion::Home | Motion::End | Motion::Left | Motion::Right => 0,
        };
        let ix = match motion {
            Motion::Home => self.tabs.go_end(false, extend),
            Motion::End => self.tabs.go_end(true, extend),
            _ if extend => self.tabs.extend_step(delta),
            _ => self.tabs.step(delta),
        };
        if let Some(ix) = ix {
            self.stepped(cx);
            self.show_row(ix, cx);
        }
    }

    fn show_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.shown = self.handle_of;
        self.scroll
            .scroll_to_item(self.line_of(ix), ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Enters the selected folder, or opens the selected file.
    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.enter_field(window, cx) {
            return;
        }
        self.open_cursor(window, cx);
    }

    /// What `open_selected` does where there is no password to ask for.
    fn open_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut file = None;
        self.change(window, cx, |tabs| file = tabs.open_selected());
        // Made-up rows have no files behind them.
        let Some(path) = file.filter(|_| self.generated.is_none()) else {
            return;
        };
        let run = cx.background_spawn(async move { open::open(&path) });
        cx.spawn(async move |this, cx| {
            if let Err(reason) = run.await {
                this.update(cx, |this, cx| this.say(&reason, cx)).ok();
            }
        })
        .detach();
    }

    /// Shows `text` in the line at the bottom for a while.
    fn say(&mut self, text: &str, cx: &mut Context<Self>) {
        self.message = Some(text.replace(char::is_control, " ").into());
        self.messages += 1;
        let said = self.messages;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MESSAGE_FOR).await;
            this.update(cx, |this, cx| {
                if this.messages == said {
                    this.message = None;
                    cx.notify();
                }
            })
        })
        .detach();
    }

    fn run(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::Move(motion, extend) => self.travel_to(motion, extend, cx),
            Command::Show(shape) => self.set_shape(shape, cx),
            Command::Sizes => self.show_sizes(window, cx),
            Command::SelectAll => {
                self.close_settings(cx);
                self.tabs.select_all();
                cx.notify();
            }
            Command::SelectNone => {
                // The first Escape only leaves the wide stage.
                if !self.leave_wide(cx) {
                    self.tabs.select_none();
                    cx.notify();
                }
            }
            Command::Open => self.open_selected(window, cx),
            Command::Parent => self.change(window, cx, Tabs::up),
            Command::Back => {
                let behind = self.behind.take();
                let mut moved = false;
                self.change(window, cx, |tabs| moved = tabs.back());
                if let Some((folder, kept)) = behind
                    && moved
                    && self.tabs.active().path() == folder
                {
                    self.search_again(kept, window, cx);
                }
            }
            Command::Forward => self.change(window, cx, |tabs| {
                tabs.forward();
            }),
            Command::NewTab => self.change(window, cx, Tabs::duplicate),
            Command::ReopenTab => {
                // Nothing closed to open: nothing happens.
                if self.tabs.can_reopen() {
                    self.change(window, cx, |tabs| {
                        tabs.reopen();
                    });
                }
            }
            Command::CloseTab => self.close_tab(self.tabs.active_index(), window, cx),
            Command::NextTab => self.change(window, cx, |tabs| tabs.cycle(1)),
            Command::PreviousTab => self.change(window, cx, |tabs| tabs.cycle(-1)),
            Command::ToggleHidden => self.change(window, cx, Tabs::toggle_hidden),
            // The tab's own task does the reading.
            Command::Reload => {
                self.count_anew();
                self.tabs.reload();
            }
            Command::Search => {
                self.leave_trash();
                // In a search it switches what is searched.
                if self.searching && !search::is_path(self.search.line.text()) {
                    self.switch_searched(window, cx);
                } else {
                    self.open_search(cx);
                }
            }
            Command::Copy => self.pick_up(Mode::Copy, cx),
            Command::Cut => self.pick_up(Mode::Move, cx),
            Command::Paste => self.paste(window, cx),
            Command::Rename => self.start_rename(window, cx),
            Command::NewFolder => self.make_folder(window, cx),
            Command::Trash => self.trash_selection(window, cx),
            // While a name is searched for, these are not about files.
            Command::Undo | Command::Redo if self.searching => {}
            Command::Undo => self.travel(To::Undo, None, Default::default(), window, cx),
            Command::Redo => self.travel(To::Redo, None, Default::default(), window, cx),
            Command::Properties => self.switch_properties(cx),
            Command::Menu => self.menu_from_keys(cx),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let held = event.keystroke.modifiers;
        // Behind the question on closing, no key does anything.
        if self.asking_to_close() {
            if key == "escape" {
                self.stay_open(cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.menu.is_some() {
            self.menu_key(key, event.is_held, window, cx);
            cx.stop_propagation();
            return;
        }
        // While a frame is drawn, Escape ends it and no other key does
        // anything.
        if self.framing.select.dragging() {
            if key == "escape" {
                self.cancel_frame(cx);
            }
            cx.stop_propagation();
            return;
        }
        // Before every other key: nothing behind the question may take one.
        if self.question_key(key, held, event.is_held, window, cx) {
            cx.stop_propagation();
            return;
        }
        // In the password field every key is its own: no search, nothing done
        // to files.
        let focused = self.field_focused(window);
        match password::field_key(key, focused, self.field_shown(), self.field_relisted()) {
            FieldKey::Field => {
                let typed = event.keystroke.key_char.is_some();
                if self.password_key(key, typed, held, event.is_held, window, cx) {
                    cx.stop_propagation();
                }
                return;
            }
            FieldKey::Back => {
                window.focus(&self.focus, cx);
                cx.notify();
                cx.stop_propagation();
                return;
            }
            FieldKey::Nothing => {
                cx.stop_propagation();
                return;
            }
            FieldKey::Elsewhere => {}
        }
        // Ctrl+comma, and the keys of the Settings panel while it is open.
        if self.settings_key(key, held, event.is_held, window, cx) {
            cx.stop_propagation();
            return;
        }
        // The "Can be rebuilt" panel has the keyboard; a command goes on past
        // it.
        if self.rebuilding() && self.rebuild_key(key, held, event.is_held, window, cx) {
            cx.stop_propagation();
            return;
        }
        // So has the duplicates panel.
        if self.duplicating() && self.duplicates_key(key, held, event.is_held, window, cx) {
            cx.stop_propagation();
            return;
        }
        // The "Compress" panel has the keyboard; plain typing reaches its
        // name through the input handler.
        if self.packing() {
            if self.pack_key(key, held, event.is_held, window, cx) {
                cx.stop_propagation();
            }
            return;
        }
        // The "Rename" panel has the keyboard; plain typing reaches its field
        // through the input handler.
        if self.renaming() {
            if self.rename_many_key(key, held, event.is_held, window, cx) {
                cx.stop_propagation();
            }
            return;
        }
        // Before Space would be typed and Escape would leave the search.
        if self.searching
            && self.files.rename.is_none()
            && self.inside_key(key, held, event.is_held, window, cx)
        {
            cx.stop_propagation();
            return;
        }
        // In a search Tab goes to the switch and "Search all of Home".
        if self.searching
            && self.files.rename.is_none()
            && self.search_button_key(key, held, event.is_held, window, cx)
        {
            cx.stop_propagation();
            return;
        }
        // Tab reaches the Extract button of an archive, and Space or Enter
        // presses it there.
        if self.stage_key_taken(key, held, event.is_held, window, cx) {
            cx.stop_propagation();
            return;
        }
        if key == "space" && !(held.control || held.alt || held.platform || held.shift) {
            let taken = self.choosing() || self.in_trash();
            let renaming = self.files.rename.is_some();
            match space(self.searching, renaming, taken, event.is_held) {
                // Left to reach the input handler.
                Space::Type => return,
                Space::Nothing => {}
                Space::Switch => self.switch_wide(cx),
            }
            cx.stop_propagation();
            return;
        }
        if self.choosing() {
            self.duel_key(key, held, event.is_held, window, cx);
            cx.stop_propagation();
            return;
        }
        if self.in_trash() && self.trash_key(key, held, event.is_held, cx) {
            cx.stop_propagation();
            return;
        }
        if self.files.rename.is_some() {
            if self.rename_key(key, held, window, cx) {
                cx.stop_propagation();
            }
            return;
        }
        let tiles = (self.grid.shape == Shape::Grid || self.tabs.active().sizes())
            && !self.searching
            && !self.in_trash();
        let command = command(key, held.control, held.alt, held.shift).or_else(|| {
            tiles
                .then(|| grid::sideways(key, held.control, held.alt, held.shift))
                .flatten()
        });
        // Before the search, which would take both.
        if command == Some(Command::Properties) {
            if !event.is_held {
                self.switch_properties(cx);
            }
            cx.stop_propagation();
            return;
        }
        if key == "escape" && self.close_properties(cx) {
            cx.stop_propagation();
            return;
        }
        if event.is_held && command.is_some_and(Command::changes_files) {
            cx.stop_propagation();
            return;
        }
        // With a PDF on the stage, the page keys turn it; the arrows still
        // move in the list.
        let turn = match command {
            Some(Command::Move(Motion::PageUp, false)) => Some(-1),
            Some(Command::Move(Motion::PageDown, false)) => Some(1),
            _ => None,
        };
        if let Some(by) = turn.filter(|_| self.stage.page().is_some()) {
            self.turn(by, window, cx);
            cx.stop_propagation();
            return;
        }
        let taken = self.searching
            && command != Some(Command::Search)
            && self.search_key(key, held, window, cx);
        if !taken {
            // What is left is typing, which reaches the input handler.
            let Some(command) = command else {
                return;
            };
            self.run(command, window, cx);
        }
        cx.stop_propagation();
    }

    /// True for a key that a stop of Tab has taken: the stage's Extract button
    /// or a button above the map in Sizes.
    fn stage_key_taken(
        &mut self,
        key: &str,
        held: gpui::Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let above = self.line_button_focused(window);
        if above && key == "escape" {
            window.focus(&self.focus, cx);
            cx.notify();
            return true;
        }
        let on_button =
            above || self.extract_focus.is_focused(window) || self.show_focus.is_focused(window);
        let open = !self.stage_stops().is_empty();
        match stage_key(
            key,
            held.control,
            held.alt || held.platform,
            held.shift,
            open,
            on_button,
        ) {
            StageKey::Nothing => false,
            StageKey::ToButton | StageKey::ToList => {
                if !repeated {
                    self.tab_stage(held.shift, window, cx);
                }
                true
            }
            StageKey::Pressed => true,
        }
    }

    /// Whether the stage's Extract button is on screen and hears keys.
    fn archive_button_shown(&self) -> bool {
        // A locked one has its button by the field, or none.
        self.stage
            .archived()
            .is_some_and(|(_, archived)| archived.lock.is_none())
            && self.stage_free()
    }

    /// Returns the keyboard to the list when the Extract button is gone.
    fn sync_extract_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.archive_button_shown()
            && !self.field_shown()
            && self.extract_focus.is_focused(window)
        {
            window.focus(&self.focus, cx);
        }
    }

    /// Whether there are rows that no frame has laid out yet.
    pub(crate) fn awaits_layout(&self) -> bool {
        let rows = self.tabs.active().rows();
        matches!(rows, Some(Ok(rows)) if !rows.is_empty())
            && self.scroll.0.borrow().last_item_size.is_none()
    }

    /// Moves the list to `progress` (0 to 1) of the way from top to bottom.
    pub(crate) fn scroll_to_progress(&self, progress: f32) {
        let state = self.scroll.0.borrow();
        if let Some(size) = state.last_item_size {
            let end = (size.contents.height - size.item.height).max(px(0.));
            state.base_handle.set_offset(point(px(0.), -end * progress));
        }
    }

    fn row(
        &self,
        ix: usize,
        row: &Row,
        visit: u64,
        now: Option<Date>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tab = self.tabs.active();
        let picked = tab.is_picked(row.file_name());
        // The accent marks the selected row the keyboard is on.
        let selected = picked && tab.cursor() == Some(ix);
        let kind = Mini::of(row);
        let preview = Mini::has_miniature(row)
            .then(|| self.row_previews.get(&tab.path().join(row.file_name())))
            .flatten();
        let mini = match preview {
            Some(Content::Picture(picture)) => kind.view(Some(picture), selected),
            // A picture that cannot be read is like any other file.
            Some(Content::Number) if kind == Mini::Picture => Mini::Other.view(None, selected),
            _ => kind.view(None, selected),
        };
        // A folder has no size, so its name gets that column too.
        let size = (!row.is_dir).then(|| match row.stat {
            Stat::Done => listing::format_size(row.size),
            Stat::Pending | Stat::Failed => String::new(),
        });
        let date = row
            .modified
            .and_then(Date::local)
            .zip(now)
            .map_or_else(String::new, |(then, now)| listing::format_date(then, now));
        let id = row.id;
        let (shown, _) = row_name(row, window);
        let path = self.tabs.active().path().join(row.file_name());
        let field = self.rename_field(row.file_name());
        let (_, mini_fade) = cut_fade(self.files.shelf.is_cut(&path), picked);
        let element = div()
            .id(id as usize)
            .w_full()
            .h(px(ROW_HEIGHT))
            .pl(px(ROW_LEFT))
            .pr(px(ROW_RIGHT))
            .flex()
            .items_center()
            .gap(px(ROW_GAP))
            .when(selected, |d| {
                d.bg(rgb(theme::now().accent))
                    .text_color(rgb(theme::now().on_accent))
            })
            .when(picked && !selected, |d| d.bg(rgb(theme::now().selected)))
            .when(!picked, |d| d.hover(|d| d.bg(rgb(theme::now().raised))))
            .child(mini.opacity(mini_fade))
            .child(field.unwrap_or_else(|| {
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(row.is_dir, |d| d.font_weight(FontWeight::BOLD))
                    .child(shown)
            }))
            .children(size.map(|size| cell(SIZE_COLUMN, selected).child(size)))
            .child(cell(DATE_COLUMN, selected).child(date));
        self.act_as_file(element, row, visit, cx)
    }

    /// What a row and a tile do alike: the clicks, the menu, being dragged,
    /// being dropped on and the faded look of a cut file.
    fn act_as_file(
        &self,
        element: gpui::Stateful<gpui::Div>,
        row: &Row,
        visit: u64,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = row.id;
        let picked = self.tabs.active().is_picked(row.file_name());
        let path = self.tabs.active().path().join(row.file_name());
        let (row_fade, _) = cut_fade(self.files.shelf.is_cut(&path), picked);
        // Made-up rows have no files behind them, and a field is not dragged.
        let drag =
            (self.generated.is_none() && self.rename_field(row.file_name()).is_none()).then(|| {
                RowDrag {
                    path: path.clone(),
                    name: row.name.clone().into(),
                    is_dir: row.is_dir,
                    picked,
                    dragged: Rc::default(),
                }
            });
        let shell = cx.entity();
        let element = element
            .when_some(drag, |d, drag| {
                d.on_drag(drag, move |drag, _, _, cx| {
                    let dragged = drag.dragged.get_or_init(|| shell.read(cx).dragged(drag));
                    let name = match dragged.files.len() {
                        1 => drag.name.clone(),
                        count => item_count(count).into(),
                    };
                    let at_pointer = cx.new(|_| DragName(name));
                    let held = Some(at_pointer.downgrade());
                    shell.update(cx, |this, _| this.files.dragging = held);
                    at_pointer
                })
                .external_drag_payload(|drag: &RowDrag, _, _| {
                    dnd::payload(&drag.dragged.get()?.files)
                })
            })
            .opacity(row_fade)
            // One of several is picked alone only if it was not dragged.
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let keys = event.modifiers();
                let tab = this.tabs.active();
                if keys.control || keys.shift || event.click_count() != 1 || !tab.several() {
                    return;
                }
                if let Some(ix) = tab.index_of(id).filter(|_| tab.visit() == visit) {
                    this.tabs.select(ix);
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // The list may have changed since this row was drawn.
                    let tab = this.tabs.active();
                    let Some(ix) = tab.index_of(id).filter(|_| tab.visit() == visit) else {
                        return;
                    };
                    // A click into the field is not one on the row.
                    if this.files.rename.is_some() {
                        if this.tabs.active().cursor() == Some(ix) {
                            return;
                        }
                        this.end_rename(window, cx);
                    }
                    // Used where it is: do not move it later.
                    this.shown = Some(visit);
                    this.close_settings(cx);
                    if event.modifiers.control {
                        this.tabs.toggle(ix);
                    } else if event.modifiers.shift && this.mapped() {
                        // The map has no order to stretch along: it is added.
                        if !this.tabs.active().is_picked_at(ix) {
                            this.tabs.toggle(ix);
                        }
                    } else if event.modifiers.shift {
                        this.tabs.extend_to(ix);
                    } else {
                        let tab = this.tabs.active();
                        let held = tab.several() && tab.is_picked_at(ix);
                        if held && event.click_count == 1 {
                            // It may be the start of a drag of them all.
                            return;
                        }
                        // The tiles may have moved since the first click.
                        let again = this.tabs.active().cursor() == Some(ix);
                        this.tabs.select(ix);
                        if event.click_count == 2 && again {
                            this.open_selected(window, cx);
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    let tab = this.tabs.active();
                    if let Some(ix) = tab.index_of(id).filter(|_| tab.visit() == visit) {
                        this.change(window, cx, |tabs| tabs.open_in_background(ix));
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    // Not on to the empty space behind.
                    cx.stop_propagation();
                    let tab = this.tabs.active();
                    if let Some(ix) = tab.index_of(id).filter(|_| tab.visit() == visit) {
                        let at = event.position;
                        this.close_settings(cx);
                        this.menu_on_row(ix, (f32::from(at.x), f32::from(at.y)), cx);
                    }
                }),
            );
        if row.is_dir && self.generated.is_none() {
            self.drop_target(element, path, false, cx)
        } else {
            element
        }
    }

    /// The column names; a click sorts by one, a second click turns it round.
    fn columns(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let order = self.tabs.order();
        let column = |key: Key, name: &'static str| {
            let sorted = order.key == key;
            let mark = match (sorted, order.reverse) {
                (false, _) => "",
                (true, false) => " ↑",
                (true, true) => " ↓",
            };
            div()
                .id(name)
                .when(sorted, |d| d.text_color(rgb(theme::now().text)))
                .hover(|d| d.text_color(rgb(theme::now().text)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.change(window, cx, |tabs| tabs.sort_by(key));
                    }),
                )
                .child(format!("{name}{mark}"))
        };
        if self.gridded() {
            return div()
                .h(px(34.))
                .flex_shrink_0()
                .pl(px(ROW_LEFT))
                .pr(px(ROW_RIGHT))
                .flex()
                .items_center()
                .gap(px(18.))
                .text_size(px(13.))
                .text_color(rgb(theme::now().dim))
                .child(column(Key::Name, "Name"))
                .child(column(Key::Size, "Size"))
                .child(column(Key::Modified, "Changed"));
        }
        div()
            .h(px(30.))
            .flex_shrink_0()
            .pl(px(ROW_LEFT))
            .pr(px(ROW_RIGHT))
            .flex()
            .items_center()
            .gap(px(ROW_GAP))
            .text_size(px(13.))
            .text_color(rgb(theme::now().dim))
            .child(div().flex_1().flex().child(column(Key::Name, "Name")))
            .child(
                div()
                    .w(px(SIZE_COLUMN))
                    .flex()
                    .justify_end()
                    .child(column(Key::Size, "Size")),
            )
            .child(
                div()
                    .w(px(DATE_COLUMN))
                    .flex()
                    .justify_end()
                    .child(column(Key::Modified, "Changed")),
            )
    }

    fn list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let note = |text: SharedString| {
            div()
                .px(px(14.))
                .text_color(rgb(theme::now().dim))
                .child(text)
                .into_any_element()
        };
        let visit = self.tabs.active().visit();
        let reading = self.tabs.active().reading();
        match self.tabs.active().rows() {
            None => note("Reading…".into()),
            Some(Err(error)) => note(error.clone().into()),
            Some(Ok(rows)) if rows.is_empty() && reading => note("Reading…".into()),
            Some(Ok(rows)) if rows.is_empty() => note("Empty".into()),
            Some(Ok(rows)) => {
                let rows = rows.shown.clone();
                if self.gridded() {
                    let tiles = self.tile_list(rows, cx);
                    return self.framed(tiles, cx);
                }
                let list = uniform_list(
                    "rows",
                    rows.len(),
                    cx.processor(
                        move |this: &mut Self, range: std::ops::Range<usize>, window, cx| {
                            // Their sizes are read before the others'.
                            this.tabs.want(range.clone());
                            // The list also asks for its first row alone, to
                            // measure it: that is not what is on screen.
                            if range != (0..1) || rows.len() == 1 {
                                this.row_pictures(&rows[range.clone()], window, cx);
                            }
                            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok();
                            let now = now.and_then(|now| Date::local(now.as_secs() as i64));
                            range
                                .map(|ix| this.row(ix, &rows[ix], visit, now, window, cx))
                                .collect::<Vec<_>>()
                        },
                    ),
                )
                .track_scroll(&self.scroll)
                .size_full()
                .into_any_element();
                self.framed(list, cx)
            }
        }
    }

    /// The tabs, `room` pixels at most, scrolled by the wheel; a lone tab is
    /// just its name. Names are cut in the middle.
    fn tab_strip(
        &mut self,
        room: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let count = self.tabs.len();
        let (width, offset) = self.strip.layout(count, self.tabs.active_index(), room);
        let mut strip = div()
            .id("tabs")
            .relative()
            .w(px((count as f32 * width).min(room)))
            .h_full()
            .flex_shrink_0()
            .overflow_hidden()
            .text_size(px(TAB_TEXT))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(40.));
                let (x, y) = (f32::from(delta.x), f32::from(delta.y));
                this.strip.wheel(if x.abs() > y.abs() { x } else { y });
                cx.notify();
            }));
        for (ix, tab) in self.tabs.tabs().iter().enumerate() {
            let active = ix == self.tabs.active_index();
            let marked = active && count > 1;
            let face = if marked {
                font("Spine Text").bold()
            } else {
                font("Spine Text")
            };
            let name = folder_name(tab.path()).replace(char::is_control, " ");
            let shown = listing::cut_middle(&name, width - 2.0 * TAB_PADDING, |text| {
                line_width(window, &face, TAB_TEXT, text)
            });
            let target = tab.path().to_path_buf();
            let element = div()
                .id(("tab", ix))
                .absolute()
                .left(px(ix as f32 * width - offset))
                .top_0()
                .w(px(width))
                .h_full()
                .px(px(TAB_PADDING))
                .flex()
                .items_center()
                .when(count > 1, |d| d.justify_center())
                .overflow_hidden()
                .whitespace_nowrap()
                .when(marked, |d| {
                    d.bg(rgb(theme::now().raised)).font_weight(FontWeight::BOLD)
                })
                .when(!active, |d| {
                    d.text_color(rgb(theme::now().dim))
                        .hover(|d| d.text_color(rgb(theme::now().text)))
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.change(window, cx, |tabs| tabs.switch(ix));
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| this.close_tab(ix, window, cx)),
                )
                .child(shown)
                // A thin line between inactive tabs.
                .when(!active, |d| {
                    d.child(
                        div()
                            .absolute()
                            .right_0()
                            .top(px(10.))
                            .bottom(px(10.))
                            .w(px(1.))
                            .bg(rgb(theme::now().line)),
                    )
                });
            strip = strip.child(self.drop_target(element, target, false, cx));
        }
        strip
    }

    /// The row across the top of the window: the tabs, empty space and, unless
    /// the server draws a frame, the window buttons. It moves the window.
    fn top_row(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let own_frame = matches!(window.window_decorations(), Decorations::Client { .. });
        let buttons = if own_frame { frame::BUTTONS } else { 0.0 };
        let room = (f32::from(window.viewport_size().width) - buttons - frame::GRIP).max(0.0);
        let release = |this: &mut Self| this.moving = false;
        div()
            .w_full()
            .h(px(frame::HEIGHT))
            .flex()
            .flex_shrink_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    this.moving = event.click_count == 1;
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| release(this)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| release(this)),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, _| {
                if event.pressed_button == Some(MouseButton::Left)
                    && std::mem::take(&mut this.moving)
                {
                    window.start_window_move();
                }
            }))
            .child(self.tab_strip(room, window, cx))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .on_mouse_down(MouseButton::Left, |event, window, _| {
                        if event.click_count == 2 {
                            window.zoom_window();
                        }
                    })
                    .on_mouse_down(MouseButton::Right, |event, window, _| {
                        window.show_window_menu(event.position);
                    }),
            )
            .when(own_frame, |d| {
                let shell = cx.entity();
                d.child(frame::buttons(move |window, cx| {
                    shell.update(cx, |this, cx| this.close_window(window, cx));
                }))
            })
    }

    /// Every parent folder, wrapping so that each stays clickable.
    fn breadcrumbs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut line = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .gap_x(px(4.))
            .text_size(px(13.))
            .text_color(rgb(theme::now().dim));
        for (ix, (path, name)) in crumbs(self.tabs.active().path()).into_iter().enumerate() {
            // The root is a slash itself.
            if ix > 1 {
                line = line.child("/");
            }
            let target = path.clone();
            let element = div()
                .id(("crumb", ix))
                .max_w_full()
                .truncate()
                .hover(|d| d.text_color(rgb(theme::now().text)).underline())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.change(window, cx, |tabs| tabs.go_up_to(&path));
                    }),
                )
                .child(name.replace(char::is_control, " "));
            line = line.child(self.drop_target(element, target, false, cx));
        }
        let tab = self.tabs.active();
        let count = tab.rows().and_then(|rows| rows.as_ref().ok()).map(|rows| {
            if !tab.several() {
                return item_count(rows.len());
            }
            // The folders counted so far are in the selection's mosaic.
            let shown = match &self.mosaic {
                Some((base, Some(folder))) if folder.picked && base == tab.path() => Some(folder),
                _ => None,
            };
            let picked = |name: &OsStr| tab.is_picked(name);
            let size = mosaic::selected_size(tab.tally(), shown, picked);
            selection_text(tab.count(), rows.len(), size)
        });
        div()
            .min_h(px(20.))
            .flex()
            .items_start()
            .gap(px(ROW_GAP))
            .text_size(px(13.))
            .text_color(rgb(theme::now().dim))
            .child(line)
            .children(count.map(|count| div().flex_shrink_0().child(count)))
            .children(self.view_switch(cx))
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_grid(window, cx);
        self.sync_sizes(window, cx);
        self.restore_scroll();
        self.bring_selection();
        self.sync_frame(window);
        // The stage waits until the frame is let go.
        let framing = self.framing.select.dragging();
        self.sync_files(window, cx);
        self.sync_looks(window, cx);
        self.sync_menu();
        self.sync_settings(window, cx);
        if !framing {
            self.sync_properties(cx);
        }
        self.sync_pack(cx);
        self.sync_rename_many(cx);
        self.sync_rebuilt(cx);
        self.sync_duplicates(window, cx);
        // A folder that was left gets no more small versions made.
        self.warm.open(self.tabs.active().visit());
        // The grid may have the stage's place.
        let full = self.stage_hidden();
        if full {
            self.unload_stage(window, cx);
        } else if !framing {
            self.sync_stage(window, cx);
            self.wait_on_video(cx);
            self.sync_mosaic(window, cx);
        }
        // Before the tiles, which lie below the field.
        self.sync_password(window, cx);
        if !full && !framing {
            self.sync_archive(window);
        }
        self.sync_extract_focus(window, cx);
        self.sync_search_focus(window, cx);
        self.sync_line_focus(window, cx);
        let rows = self.tabs.active().rows();
        self.painted = rows.and_then(|rows| {
            let rows = rows.as_ref().ok()?;
            Some(Painted {
                rows: rows.len(),
                listed: rows.listed,
                done: rows.done,
            })
        });
        self.drawn = self
            .stage
            .showing()
            .map(|(picture, quality)| (picture.path.clone(), quality));
        let dropped = cx.listener(|this, paths: &ExternalPaths, _, cx| {
            // Listed only: nothing is copied, moved or opened.
            let tab = this.tabs.active();
            let selected = tab.selected_name().map(OsString::from);
            this.dropped = Some((tab.visit(), selected, paths.paths().to_vec()));
            cx.notify();
        });
        let top_row = self.top_row(window, cx);
        let resizable = frame::resizable(
            window.window_decorations(),
            window.is_maximized() || window.is_fullscreen(),
        );
        let results = self.showing_results();
        self.answered_drawn = (results && self.search.ready()).then(|| self.search.asked());
        let (crumbs, columns, list) = if results {
            (
                self.search_crumbs(cx).into_any_element(),
                self.search_columns().into_any_element(),
                self.results(cx),
            )
        } else {
            let crumbs = self.breadcrumbs(cx).into_any_element();
            let rows = self.tabs.active().rows();
            let mapped = rows
                .and_then(|rows| rows.as_ref().ok())
                .filter(|rows| !rows.is_empty() && self.mapped())
                .map(|rows| rows.shown.clone());
            match mapped {
                Some(rows) => (
                    crumbs,
                    self.sizes_line(cx).into_any_element(),
                    self.size_map(rows, window, cx),
                ),
                None => (crumbs, self.columns(cx).into_any_element(), self.list(cx)),
            }
        };
        let title = self.search_title(cx);
        let back = cx.listener(|this, _: &MouseDownEvent, window, cx| {
            this.run(Command::Back, window, cx);
        });
        let forward = cx.listener(|this, _: &MouseDownEvent, window, cx| {
            this.run(Command::Forward, window, cx);
        });
        let empty_space = cx.listener(|this, event: &MouseDownEvent, _, cx| {
            let at = event.position;
            this.menu_on_space((f32::from(at.x), f32::from(at.y)), cx);
        });
        let column = div()
            .id("column")
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Right, empty_space)
            .child(list);
        let column = if results || self.generated.is_some() || self.in_trash() {
            column
        } else {
            let folder = self.tabs.active().path().to_path_buf();
            self.drop_target(column, folder, true, cx)
        };
        // What lies below the list, or below the wide stage.
        let notes: Vec<gpui::AnyElement> = [
            self.reports_view(cx).map(IntoElement::into_any_element),
            self.shelf_view(cx)
                .filter(|_| !self.choosing())
                .map(IntoElement::into_any_element),
            self.message.clone().map(|message| {
                div()
                    .flex_shrink_0()
                    .px(px(ROW_LEFT))
                    .py(px(10.))
                    .bg(rgb(theme::now().text))
                    .text_color(rgb(theme::now().background))
                    .font_weight(FontWeight::BOLD)
                    .child(message)
                    .into_any_element()
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(theme::now().background))
            .text_color(rgb(theme::now().text))
            .font_family("Spine Text")
            .text_size(px(14.))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            // A click anywhere takes the keyboard back to the list, also from
            // the Extract button.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    let on_stage = [&this.extract_focus, &this.password_focus, &this.show_focus];
                    if on_stage.iter().any(|focus| focus.is_focused(window))
                        || this.line_button_focused(window)
                    {
                        window.focus(&this.focus, cx);
                    }
                }),
            )
            .group("window")
            .on_drop(dropped)
            // The line under a drag follows the keys.
            .on_modifiers_changed(cx.listener(|_, _, _, cx| {
                if cx.has_active_drag() {
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Back), back)
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Forward), forward)
            .child(top_row)
            .child(div().flex_1().min_h_0().flex().map(|body| {
                if self.wide.on() {
                    // The list is not there to ask for the selected row's size.
                    self.tabs.want(0..0);
                    body.child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            // Typing starts a search here too.
                            .child(self.input_area(cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .child(self.stage_area(window, cx)),
                            )
                            .children(notes),
                    )
                } else {
                    body.child(self.places_column(window, cx))
                        .child(
                            div()
                                .map(|d| {
                                    if full {
                                        d.flex_1().min_w_0()
                                    } else {
                                        d.w(px(COLUMN)).flex_shrink_0()
                                    }
                                })
                                .h_full()
                                .flex()
                                .flex_col()
                                .map(|d| {
                                    if let Some(duel) = self.duel_column(cx) {
                                        d.child(div().flex_1().min_h_0().child(duel))
                                    } else if let Some(trash) = self.trash_column(cx) {
                                        d.child(div().flex_1().min_h_0().child(trash))
                                    } else {
                                        d.child(
                                            div()
                                                .pt(px(20.))
                                                .pl(px(ROW_LEFT))
                                                .pr(px(ROW_RIGHT))
                                                .children(self.search_switch(cx))
                                                .child(crumbs)
                                                .child(title),
                                        )
                                        .child(columns)
                                        .child(column)
                                    }
                                })
                                .children(notes),
                        )
                        .map(|d| {
                            if let Some(duel) = self.duel_stage(window, cx) {
                                d.child(duel)
                            } else if let Some(trash) = self.trash_stage(cx) {
                                d.child(trash)
                            } else if full {
                                d
                            } else {
                                d.child(self.stage_area(window, cx))
                            }
                        })
                }
            }))
            .children(self.strip_view(cx))
            .children(self.drag_line(window))
            .children(self.close_question(cx))
            .children(self.menu_view(window, cx))
            // Last, so that it lies over everything.
            .when(resizable, |d| d.child(frame::resize_zone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_trash_shift_delete_asks_for_nothing_outside_the_trash() {
        assert_eq!(command("delete", false, false, true), None);
        assert_eq!(command("delete", true, false, true), None);
        // The plain key moves to the Trash, which deletes nothing.
        assert_eq!(command("delete", false, false, false), Some(Command::Trash));
    }

    #[test]
    fn folder_names() {
        assert_eq!(
            folder_name(Path::new("/home/someone/Documents/")),
            "Documents"
        );
        assert_eq!(folder_name(Path::new("/")), "/");
    }

    #[test]
    fn rows_get_the_miniature_of_their_kind() {
        let mini = |name: &str, is_dir| Mini::of(&Row::new(0, name.into(), is_dir));
        assert_eq!(mini("photos.jpg", true), Mini::Folder);
        assert_eq!(mini("a.JPG", false), Mini::Picture);
        assert_eq!(mini("notes.MD", false), Mini::Paper);
        assert_eq!(mini("report.pdf", false), Mini::Paper);
        assert_eq!(mini("disk.iso", false), Mini::Archive);
        assert_eq!(mini("disk.bin", false), Mini::Other);
        assert_eq!(mini("README", false), Mini::Other);
        assert_eq!(mini("a.tar.xz", false), Mini::Archive);
        assert_eq!(mini("a.ZIP", false), Mini::Archive);
        assert_eq!(mini("a.flac", false), Mini::Sound);
        assert_eq!(mini("a.zip", true), Mini::Folder);
    }

    #[test]
    fn a_row_asks_for_a_picture_where_there_is_one() {
        let has = |name: &str, is_dir| Mini::has_miniature(&Row::new(0, name.into(), is_dir));
        for name in ["a.jpg", "report.PDF", "drawing.svg", "clip.mp4"] {
            assert!(has(name, false), "{name}");
        }
        for name in ["a.zip", "a.tar.xz", "a.flac", "notes.md", "disk.bin"] {
            assert!(!has(name, false), "{name}");
        }
        assert!(has("folder", true));
    }

    #[test]
    fn a_video_tells_the_time_under_the_pointer() {
        assert_eq!(time_at(None, 760.0), "12:40");
        assert_eq!(time_at(Some(0.0), 760.0), "0:00 / 12:40");
        assert_eq!(time_at(Some(0.329), 760.0), "4:10 / 12:40");
    }

    #[test]
    fn items_are_counted() {
        assert_eq!(item_count(0), "0 items");
        assert_eq!(item_count(1), "1 item");
        assert_eq!(item_count(999), "999 items");
        assert_eq!(item_count(1000), "1,000 items");
        assert_eq!(item_count(100_000), "100,000 items");
        assert_eq!(item_count(1_234_567), "1,234,567 items");
    }

    #[test]
    fn a_selection_is_told_with_its_size() {
        let size = |bytes, over| mosaic::Size { bytes, over };
        let mb = 41 * 1_000_000;
        let shown = listing::format_size(mb);
        assert_eq!(
            selection_text(3, 6, size(mb, false)),
            format!("3 of 6 selected, {shown}")
        );
        // Folders are not counted: there is at least this much.
        assert_eq!(
            selection_text(3, 6, size(mb, true)),
            format!("3 of 6 selected, over {shown}")
        );
        assert_eq!(selection_text(2, 6, size(0, true)), "2 of 6 selected");
        assert_eq!(
            selection_text(1_000, 2_000, size(0, false)),
            format!("1,000 of 2,000 selected, {}", listing::format_size(0))
        );
    }

    #[test]
    fn keys() {
        let ctrl = |key, shift| command(key, true, false, shift);
        let alt = |key| command(key, false, true, false);
        let plain = |key| command(key, false, false, false);
        assert_eq!(ctrl("h", false), Some(Command::ToggleHidden));
        assert_eq!(ctrl("f", false), Some(Command::Search));
        assert_eq!(ctrl("t", false), Some(Command::NewTab));
        assert_eq!(ctrl("t", true), Some(Command::ReopenTab));
        assert_eq!(ctrl("w", false), Some(Command::CloseTab));
        assert_eq!(ctrl("tab", false), Some(Command::NextTab));
        assert_eq!(ctrl("tab", true), Some(Command::PreviousTab));
        assert_eq!(alt("left"), Some(Command::Back));
        assert_eq!(alt("right"), Some(Command::Forward));
        assert_eq!(alt("up"), Some(Command::Parent));
        assert_eq!(plain("backspace"), Some(Command::Parent));
        assert_eq!(plain("enter"), Some(Command::Open));
        assert_eq!(plain("f5"), Some(Command::Reload));
        for (key, motion) in [
            ("up", Motion::Up),
            ("down", Motion::Down),
            ("pageup", Motion::PageUp),
            ("pagedown", Motion::PageDown),
            ("home", Motion::Home),
            ("end", Motion::End),
        ] {
            assert_eq!(plain(key), Some(Command::Move(motion, false)), "{key}");
            let shifted = command(key, false, false, true);
            assert_eq!(shifted, Some(Command::Move(motion, true)), "{key}");
        }
        assert_eq!(ctrl("a", false), Some(Command::SelectAll));
        assert_eq!(plain("escape"), Some(Command::SelectNone));
        assert_eq!(ctrl("c", false), Some(Command::Copy));
        assert_eq!(ctrl("x", false), Some(Command::Cut));
        assert_eq!(ctrl("v", false), Some(Command::Paste));
        assert_eq!(ctrl("n", true), Some(Command::NewFolder));
        assert_eq!(plain("f2"), Some(Command::Rename));
        assert_eq!(plain("delete"), Some(Command::Trash));
        assert_eq!(
            command("enter", false, true, false),
            Some(Command::Properties)
        );
        assert_eq!(command("delete", false, false, true), None);
        assert_eq!(plain("a"), None);
        for key in ["t", "w", "tab", "left"] {
            assert_eq!(plain(key), None, "{key}");
        }
    }

    #[test]
    fn grid_ctrl_1_and_ctrl_2_switch_the_view() {
        let ctrl = |key, shift| command(key, true, false, shift);
        assert_eq!(ctrl("1", false), Some(Command::Show(Shape::List)));
        assert_eq!(ctrl("2", false), Some(Command::Show(Shape::Grid)));
        assert_eq!(ctrl("3", false), Some(Command::Sizes));
        assert_eq!(ctrl("2", true), None);
        assert_eq!(command("2", false, false, false), None);
        assert!(!Command::Show(Shape::Grid).changes_files());
        // Left and right are not the list's.
        assert_eq!(command("left", false, false, false), None);
        assert_eq!(command("right", false, false, false), None);
    }

    #[test]
    fn unpack_stage_tab_reaches_the_button() {
        use StageKey::*;
        let open = |key, control, other, shift, on_button| {
            stage_key(key, control, other, shift, true, on_button)
        };
        assert_eq!(open("tab", false, false, false, false), ToButton);
        assert_eq!(open("tab", false, false, true, false), ToButton);
        assert_eq!(open("tab", false, false, false, true), ToList);
        assert_eq!(open("enter", false, false, false, true), Pressed);
        assert_eq!(open("space", false, false, false, true), Pressed);
        // Not without an archive on the stage, not with a modifier.
        assert_eq!(stage_key("tab", false, false, false, false, false), Nothing);
        assert_eq!(open("enter", false, false, false, false), Nothing);
        assert_eq!(open("space", false, false, true, true), Nothing);
        assert_eq!(open("tab", true, false, false, false), Nothing);
        assert_eq!(open("tab", false, true, false, false), Nothing);
    }

    #[test]
    fn wide_space_switches_from_the_list() {
        assert_eq!(space(false, false, false, false), Space::Switch);
    }

    #[test]
    fn wide_space_is_a_letter_in_the_search_and_the_rename_field() {
        // Held too: a letter repeats as letters do.
        for held in [false, true] {
            assert_eq!(space(true, false, false, held), Space::Type);
            assert_eq!(space(false, true, false, held), Space::Type);
        }
    }

    #[test]
    fn wide_space_does_nothing_over_a_clash_or_the_trash() {
        assert_eq!(space(false, false, true, false), Space::Nothing);
        // A search open when the question came does not make it a letter.
        assert_eq!(space(true, false, true, false), Space::Nothing);
    }

    #[test]
    fn wide_a_held_space_counts_once() {
        assert_eq!(space(false, false, false, true), Space::Nothing);
    }

    #[test]
    fn breadcrumbs_list_every_parent_from_the_root() {
        let crumbs = crumbs(Path::new("/a/b/c"));
        let shown: Vec<_> = crumbs
            .iter()
            .map(|(path, name)| (path.to_str().unwrap(), name.as_str()))
            .collect();
        assert_eq!(shown, [("/", "/"), ("/a", "a"), ("/a/b", "b")]);
        assert!(super::crumbs(Path::new("/")).is_empty());
    }

    #[test]
    fn stale_a_cut_row_that_is_selected_stays_readable() {
        let light = |colour: u32| {
            let part = |shift: u32| {
                let part = ((colour >> shift) & 0xff) as f32 / 255.0;
                if part <= 0.04045 {
                    part / 12.92
                } else {
                    ((part + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(16) + 0.7152 * part(8) + 0.0722 * part(0)
        };
        let contrast = |a: u32, b: u32| {
            let (a, b) = (light(a) + 0.05, light(b) + 0.05);
            a.max(b) / a.min(b)
        };
        // The row keeps its colours, the cursor's and a selected one's.
        assert_eq!(cut_fade(true, true).0, 1.0);
        for theme in [theme::DARK, theme::LIGHT] {
            assert!(contrast(theme.on_accent, theme.accent) >= 4.5);
            assert!(contrast(theme.text, theme.selected) >= 4.5);
        }
        // And still tells that it is cut.
        assert!(cut_fade(true, true).1 < 1.0 && cut_fade(true, false).0 < 1.0);
    }

    #[test]
    fn pins_a_gone_pin_is_faint() {
        assert_eq!(pin_opacity(false), 1.0);
        assert!(pin_opacity(true) < 0.5);
    }
}
