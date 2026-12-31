//! The "Find duplicates" panel, over the stage: what is kept of each group of
//! equal files, and its drawing. The disk is read off the UI thread.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    ClickEvent, Context, FontWeight, Modifiers, ScrollHandle, ScrollStrategy,
    UniformListScrollHandle, Window, div, point, prelude::*, px, rgb, uniform_list,
};
use image::Frame;

use super::files::button;
use super::panels::plain;
use super::{MINI, Mini, ROW_GAP, Shell, Shown, folder_name, item_count, picture_view};
use crate::jobs::{self, Done};
use crate::listing::{self, Date};
use crate::mosaic::{self, Content, Previews, Wanted};
use crate::ops::trash::Trash;
use crate::same::{self, Group, Member, Spares};
use crate::sandbox::Ticket;
use crate::stage::{self, Quality};
use crate::{preview, sizes, theme};

/// The most folders "Keep those in this folder…" offers.
const FOLDERS: usize = 12;
/// The most copies side by side before they are scrolled.
const ACROSS: usize = 4;
/// How often the panel says how far the search is.
const TICK: Duration = Duration::from_millis(100);
/// How often it looks whether the copies are still there.
const LOOK: Duration = Duration::from_secs(2);
/// The height of a line of the list of groups.
const LINE: f32 = 36.0;
const PADDING: f32 = 24.0;
const BETWEEN: f32 = 10.0;

/// Where the keyboard is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Spot {
    Oldest,
    Newest,
    InFolder,
    /// A folder of those offered.
    Folder(usize),
    /// The line that names a group.
    Head(usize),
    /// The box of a copy of a group.
    Tick(usize, usize),
    Keep(usize, usize),
    Cancel,
    Move,
}

/// Which copy of every group is kept.
#[derive(Clone, Debug, PartialEq)]
enum Rule {
    Oldest,
    Newest,
    In(PathBuf),
}

impl Rule {
    fn kept(&self, copies: &[Member]) -> usize {
        match self {
            Rule::Oldest => same::keep_oldest(copies),
            Rule::Newest => same::keep_newest(copies),
            Rule::In(folder) => {
                // One in the folder itself comes before one further down.
                let inside: Vec<Member> = copies
                    .iter()
                    .filter(|copy| copy.path.parent() == Some(folder))
                    .cloned()
                    .collect();
                if inside.is_empty() {
                    return same::keep_in(copies, folder);
                }
                let path = &inside[same::keep_oldest(&inside)].path;
                copies
                    .iter()
                    .position(|copy| copy.path == *path)
                    .unwrap_or(0)
            }
        }
    }
}

/// What a key does while the panel is open.
#[derive(Debug, PartialEq)]
enum Press {
    /// The key does what it always does.
    Pass,
    Nothing,
    Close,
    Move,
}

/// A key while the search still runs, when "Cancel" is all there is.
fn waiting_key(key: &str, combined: bool, repeated: bool) -> Press {
    match key {
        _ if repeated => Press::Nothing,
        _ if combined => Press::Pass,
        "escape" | "space" | "enter" => Press::Close,
        _ => Press::Nothing,
    }
}

/// One group and what is chosen for it.
struct Set {
    group: Group,
    /// The copy that stays. It has no box.
    kept: usize,
    /// Of each copy, whether it goes unless it is the kept one.
    ticked: Vec<bool>,
}

impl Set {
    fn goes(&self, copy: usize) -> bool {
        copy != self.kept && self.ticked[copy]
    }

    /// What is said below a copy's picture. "Keep" names one copy only.
    fn fate(&self, copy: usize) -> &'static str {
        if copy == self.kept {
            "Keep"
        } else if self.goes(copy) {
            "Goes to Trash"
        } else {
            "Stays"
        }
    }

    /// The copy to keep and the ticked ones.
    fn spares(&self) -> Spares {
        let mut spares = self.group.keeping(self.kept);
        let ticked: HashSet<&Path> = (0..self.group.copies.len())
            .filter(|&at| self.goes(at))
            .map(|at| self.group.copies[at].path.as_path())
            .collect();
        spares
            .spares
            .retain(|spare| ticked.contains(spare.path.as_path()));
        spares
    }
}

/// What the search found and what is chosen of it.
struct Choice {
    sets: Vec<Set>,
    rule: Rule,
    /// The group whose copies are side by side.
    current: usize,
    /// The folders to keep from are on show.
    picking: bool,
    /// The folders that have copies, the ones with most first.
    folders: Vec<PathBuf>,
    /// The lines of the list: a group, and a copy of it or its name.
    lines: Vec<(usize, Option<usize>)>,
    unread: usize,
    spot: Spot,
}

impl Choice {
    fn new(found: same::Found) -> Choice {
        let sets = found
            .groups
            .into_iter()
            .map(|group| Set {
                kept: same::keep_oldest(&group.copies),
                ticked: vec![true; group.copies.len()],
                group,
            })
            .collect();
        let mut choice = Choice {
            sets,
            rule: Rule::Oldest,
            current: 0,
            picking: false,
            folders: Vec::new(),
            lines: Vec::new(),
            unread: found.unread,
            spot: Spot::Cancel,
        };
        choice.list();
        choice
    }

    /// The lines and the folders, after the copies have changed.
    fn list(&mut self) {
        self.lines.clear();
        let mut counts: HashMap<&Path, usize> = HashMap::new();
        for (g, set) in self.sets.iter().enumerate() {
            self.lines.push((g, None));
            for (c, copy) in set.group.copies.iter().enumerate() {
                self.lines.push((g, Some(c)));
                if let Some(folder) = copy.path.parent() {
                    *counts.entry(folder).or_default() += 1;
                }
            }
        }
        let mut counts: Vec<_> = counts.into_iter().collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        self.folders = counts
            .into_iter()
            .take(FOLDERS)
            .map(|(folder, _)| folder.to_path_buf())
            .collect();
    }

    /// Keeps of every group what `rule` says, and ticks all the others.
    fn apply(&mut self, rule: Rule) {
        for set in &mut self.sets {
            set.kept = rule.kept(&set.group.copies);
            set.ticked.fill(true);
        }
        self.rule = rule;
        self.picking = false;
    }

    /// Moves "Keep" to another copy. The one that had it goes again.
    fn keep(&mut self, group: usize, copy: usize) {
        let Some(set) = self.sets.get_mut(group) else {
            return;
        };
        if copy >= set.group.copies.len() || copy == set.kept {
            return;
        }
        set.ticked[set.kept] = true;
        set.ticked[copy] = true;
        set.kept = copy;
    }

    /// Ticks or unticks a copy. The kept one has no box.
    fn tick(&mut self, group: usize, copy: usize) {
        if let Some(set) = self.sets.get_mut(group)
            && copy != set.kept
            && let Some(ticked) = set.ticked.get_mut(copy)
        {
            *ticked = !*ticked;
        }
    }

    /// The bytes all spares take, ticked or not.
    fn extra(&self) -> u64 {
        self.sets
            .iter()
            .map(|set| set.group.size * set.group.copies.len().saturating_sub(1) as u64)
            .sum()
    }

    /// How many copies go, and their bytes.
    fn going(&self) -> (usize, u64) {
        self.sets.iter().fold((0, 0), |(count, bytes), set| {
            let goes = (0..set.group.copies.len())
                .filter(|&at| set.goes(at))
                .count();
            (count + goes, bytes + set.group.size * goes as u64)
        })
    }

    /// What the press asks for: of each group with a ticked copy.
    fn spares(&self) -> Vec<Spares> {
        self.sets
            .iter()
            .map(Set::spares)
            .filter(|spares| !spares.spares.is_empty())
            .collect()
    }

    /// The path of the copy a spot is at, or of the first of its group.
    fn spot_path(&self) -> Option<(PathBuf, Spot)> {
        let (group, copy) = match self.spot {
            Spot::Head(group) => (group, 0),
            Spot::Tick(group, copy) | Spot::Keep(group, copy) => (group, copy),
            _ => return None,
        };
        let member = self.sets.get(group)?.group.copies.get(copy)?;
        Some((member.path.clone(), self.spot))
    }

    fn find(&self, path: &Path) -> Option<(usize, usize)> {
        self.sets.iter().enumerate().find_map(|(g, set)| {
            let c = set.group.copies.iter().position(|copy| copy.path == path)?;
            Some((g, c))
        })
    }

    /// Takes out the copies that are gone, and the groups left with one. False
    /// if none of them was listed.
    fn vanished(&mut self, gone: &HashSet<PathBuf>) -> bool {
        if !gone.iter().any(|path| self.find(path).is_some()) {
            return false;
        }
        let at = self.spot_path();
        let current = self
            .sets
            .get(self.current)
            .map(|set| set.group.copies.clone())
            .unwrap_or_default();
        for set in &mut self.sets {
            let kept = set.group.copies[set.kept].path.clone();
            let mut ticked = set.ticked.iter().copied();
            let mut left = Vec::new();
            set.group.copies.retain(|copy| {
                let was = ticked.next().unwrap_or(false);
                let stays = !gone.contains(&copy.path);
                if stays {
                    left.push(was);
                }
                stays
            });
            set.ticked = left;
            let copies = &set.group.copies;
            set.kept = match copies.iter().position(|copy| copy.path == kept) {
                Some(kept) => kept,
                None if copies.is_empty() => 0,
                None => self.rule.kept(copies),
            };
        }
        self.sets.retain(|set| set.group.copies.len() > 1);
        self.list();
        self.current = current
            .iter()
            .find_map(|copy| self.find(&copy.path))
            .map_or(self.current, |(group, _)| group)
            .min(self.sets.len().saturating_sub(1));
        // The keyboard stays with its file, or goes where nothing is moved.
        if let Some((path, spot)) = at {
            self.spot = match (self.find(&path), spot) {
                (Some((g, _)), Spot::Head(_)) => Spot::Head(g),
                (Some((g, c)), Spot::Tick(..)) if c != self.sets[g].kept => Spot::Tick(g, c),
                (Some((g, c)), _) => Spot::Keep(g, c),
                (None, _) => Spot::Cancel,
            };
        } else if matches!(self.spot, Spot::Folder(_) | Spot::Move) || self.sets.is_empty() {
            self.spot = Spot::Cancel;
        }
        true
    }

    /// Everything Tab goes through, in order.
    fn spots(&self) -> Vec<Spot> {
        if self.sets.is_empty() {
            return vec![Spot::Cancel];
        }
        let mut spots = vec![Spot::Oldest, Spot::Newest, Spot::InFolder];
        if self.picking {
            spots.extend((0..self.folders.len()).map(Spot::Folder));
        }
        for &(g, copy) in &self.lines {
            match copy {
                None => spots.push(Spot::Head(g)),
                Some(c) => {
                    if c != self.sets[g].kept {
                        spots.push(Spot::Tick(g, c));
                    }
                    spots.push(Spot::Keep(g, c));
                }
            }
        }
        spots.extend([Spot::Cancel, Spot::Move]);
        spots
    }

    /// Tab, or Shift+Tab with `by` -1, round the end.
    fn tab(&mut self, by: isize) {
        let spots = self.spots();
        let at = spots.iter().position(|&spot| spot == self.spot);
        let next = (at.unwrap_or(0) as isize + by).rem_euclid(spots.len() as isize);
        self.spot = spots[next as usize];
    }

    /// The line of the list the keyboard is at.
    fn line_at(&self) -> Option<usize> {
        let line = match self.spot {
            Spot::Head(g) => (g, None),
            Spot::Tick(g, c) | Spot::Keep(g, c) => (g, Some(c)),
            _ => return None,
        };
        self.lines.iter().position(|&at| at == line)
    }

    /// A click, or Space or Enter, on `spot`.
    fn press(&mut self, spot: Spot) -> Press {
        match spot {
            Spot::Oldest => self.apply(Rule::Oldest),
            Spot::Newest => self.apply(Rule::Newest),
            Spot::InFolder => self.picking = !self.picking,
            Spot::Folder(at) => {
                if let Some(folder) = self.folders.get(at).cloned() {
                    self.apply(Rule::In(folder));
                    self.spot = Spot::InFolder;
                }
            }
            Spot::Head(g) => self.current = g,
            Spot::Tick(g, c) => {
                self.current = g;
                self.tick(g, c);
            }
            Spot::Keep(g, c) => {
                self.current = g;
                self.keep(g, c);
            }
            Spot::Cancel => return Press::Close,
            Spot::Move if self.going().0 > 0 => return Press::Move,
            Spot::Move => {}
        }
        Press::Nothing
    }

    /// A key while the groups are on show. A held key that repeats presses
    /// nothing.
    fn key(&mut self, key: &str, combined: bool, repeated: bool) -> Press {
        if repeated {
            return Press::Nothing;
        }
        if combined {
            return Press::Pass;
        }
        match key {
            "escape" => Press::Close,
            "tab" => {
                self.tab(1);
                Press::Nothing
            }
            "space" | "enter" => self.press(self.spot),
            _ => Press::Nothing,
        }
    }
}

fn comparing(files: usize) -> String {
    let noun = if files == 1 { "file" } else { "files" };
    format!("Comparing… {} {noun} so far", listing::group(files))
}

fn title(extra: u64) -> String {
    format!("{} in extra copies", listing::format_size(extra))
}

fn lead(place: &str) -> String {
    format!("In {place}. Compared byte for byte. Names do not matter.")
}

fn unread_line(unread: usize) -> String {
    let noun = if unread == 1 { "file" } else { "files" };
    format!("{} {noun} could not be read.", listing::group(unread))
}

fn head_line(copies: usize, size: u64) -> String {
    format!(
        "{} copies, {} each",
        listing::group(copies),
        listing::format_size(size)
    )
}

fn foot((copies, bytes): (usize, u64)) -> String {
    if copies == 0 {
        return "No copy is ticked.".into();
    }
    format!(
        "{}. The space is free once you empty the Trash.",
        listing::format_size(bytes)
    )
}

fn move_label(copies: usize) -> String {
    let noun = if copies == 1 { "copy" } else { "copies" };
    format!("Move {} {noun} to Trash", listing::group(copies))
}

/// Those of `paths` where no file is any more. Blocks.
fn gone_of(paths: Vec<PathBuf>) -> HashSet<PathBuf> {
    paths
        .into_iter()
        .filter(|path| match fs::symlink_metadata(path) {
            Ok(meta) => !meta.is_file(),
            Err(error) => matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ),
        })
        .collect()
}

/// Reads one picture of a copy. Off the UI thread.
fn load(job: &Wanted, cache: &Path) -> Content<Shown> {
    let path = &job.path;
    let pixels = if stage::is_document(path) || stage::is_video(path) {
        // No program is run, and nothing read, for one far away.
        if mosaic::is_remote(path) {
            return Content::Number;
        }
        preview::thumb(path, job.size, cache)
    } else {
        preview::load(path, job.size, Quality::Small, cache).map(|(_, pixels)| pixels)
    };
    match pixels {
        Ok(pixels) => Content::Picture((
            Arc::new(gpui::RenderImage::new(vec![Frame::new(pixels)])),
            false,
        )),
        Err(error) => {
            log::warn!("{}: {error}", path.display());
            Content::Number
        }
    }
}

fn picture_of<'a>(previews: &'a Previews<Shown>, path: &Path) -> Option<&'a Shown> {
    match previews.get(path) {
        Some(Content::Picture(shown)) => Some(shown),
        _ => None,
    }
}

/// The panel, while it is open. Dropping it stops the search.
pub(super) struct View {
    /// Tells it apart from an earlier panel.
    id: u64,
    /// The folder that was on show when it was opened.
    from: PathBuf,
    /// The folder searched.
    folder: PathBuf,
    _ticket: Ticket,
    compared: Arc<AtomicUsize>,
    /// `None` while the search runs.
    found: Option<Choice>,
    /// The pictures side by side, and those of the list.
    large: Previews<Shown>,
    small: Previews<Shown>,
    list: UniformListScrollHandle,
    across: ScrollHandle,
}

#[derive(Clone, Copy)]
enum Size {
    Large,
    Small,
}

fn date_of(member: &Member) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok();
    let now = now.and_then(|since| Date::local(since.as_secs() as i64));
    Date::local(member.id.mtime.0)
        .zip(now)
        .map_or_else(String::new, |(then, now)| listing::format_date(then, now))
}

/// The folder a copy is in, as it is shown.
fn place_of(member: &Member, home: Option<&Path>) -> String {
    let parent = member.path.parent().unwrap_or(Path::new("/"));
    plain(&sizes::place_text(parent, home))
}

fn name_of(member: &Member) -> String {
    let name = member.path.file_name().unwrap_or_default();
    plain(&name.to_string_lossy())
}

/// The frame that shows where the keyboard is.
fn ring<E: Styled>(element: E, focused: bool, pressed: bool) -> E {
    let theme = theme::now();
    let colour = match (focused, pressed) {
        (false, _) => gpui::transparent_black(),
        // A filled button has the text's colour, so it would hide that.
        (true, true) => rgb(theme.accent).into(),
        (true, false) => rgb(theme.text).into(),
    };
    element.border_2().border_color(colour)
}

/// Has a click on `element` do what Space does on `spot`.
fn clicking(
    element: gpui::Stateful<gpui::Div>,
    spot: Spot,
    cx: &mut Context<Shell>,
) -> gpui::Stateful<gpui::Div> {
    element.on_click(
        cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.click_duplicates(spot, window, cx)
        }),
    )
}

/// A button that is filled while what it says holds.
fn choice_button(
    id: String,
    label: String,
    pressed: bool,
    focused: bool,
) -> gpui::Stateful<gpui::Div> {
    let theme = theme::now();
    ring(button(id, label, false), focused, pressed).when(pressed, |d| {
        d.bg(rgb(theme.text)).text_color(rgb(theme.background))
    })
}

impl Shell {
    pub(super) fn duplicating(&self) -> bool {
        self.panels.duplicates.is_some()
    }

    /// Closes the panel and stops its search.
    pub(super) fn close_duplicates(&mut self, cx: &mut Context<Self>) {
        let Some(mut view) = self.panels.duplicates.take() else {
            return;
        };
        for previews in [&mut view.large, &mut view.small] {
            for (image, _) in previews.want(Vec::new()).1 {
                cx.drop_image(image, None);
            }
        }
        cx.notify();
    }

    /// Opens the panel and looks in `folder` and below.
    pub(super) fn open_duplicates(
        &mut self,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing() || self.in_trash() || self.showing_results() {
            return;
        }
        self.close_properties(cx);
        self.close_settings(cx);
        self.drop_question(cx);
        self.end_rename(window, cx);
        self.leave_search();
        self.panels.selections += 1;
        let id = self.panels.selections;
        let ticket = Ticket::default();
        let cancel = ticket.watch();
        let compared = Arc::new(AtomicUsize::new(0));
        self.panels.duplicates = Some(View {
            id,
            from: self.tabs.active().path().to_path_buf(),
            folder: folder.clone(),
            _ticket: ticket,
            compared: compared.clone(),
            found: None,
            large: Previews::default(),
            small: Previews::default(),
            list: UniformListScrollHandle::new(),
            across: ScrollHandle::new(),
        });
        let search = cx.background_spawn(async move {
            same::find(&folder, &cancel, &mut |count| {
                compared.store(count, Relaxed)
            })
        });
        cx.spawn(async move |this, cx| {
            let found = search.await;
            this.update(cx, |this, cx| this.duplicates_found(id, found, cx))
                .ok();
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let mut wait = TICK;
            loop {
                cx.background_executor().timer(wait).await;
                let Ok(Some((next, paths))) =
                    this.update(cx, |this, cx| this.duplicates_tick(id, cx))
                else {
                    break;
                };
                wait = next;
                if paths.is_empty() {
                    continue;
                }
                let gone = cx.background_spawn(async move { gone_of(paths) }).await;
                let told = this.update(cx, |this, cx| this.duplicates_gone(id, &gone, cx));
                if told.is_err() {
                    break;
                }
            }
        })
        .detach();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn duplicates(&mut self, id: u64) -> Option<&mut View> {
        self.panels.duplicates.as_mut().filter(|view| view.id == id)
    }

    fn duplicates_found(
        &mut self,
        id: u64,
        found: io::Result<Option<same::Found>>,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.duplicates(id) else {
            return;
        };
        match found {
            Ok(Some(found)) => view.found = Some(Choice::new(found)),
            // Cancelled.
            Ok(None) => return,
            Err(error) => {
                let name = folder_name(&view.folder);
                self.close_duplicates(cx);
                return self.say(&format!("{name} could not be read: {error}"), cx);
            }
        }
        cx.notify();
    }

    /// Shows how far the search is, or says which copies to look at. `None`
    /// once the panel is closed.
    fn duplicates_tick(
        &mut self,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Option<(Duration, Vec<PathBuf>)> {
        let view = self.duplicates(id)?;
        let Some(choice) = &view.found else {
            cx.notify();
            return Some((TICK, Vec::new()));
        };
        let paths = choice
            .sets
            .iter()
            .flat_map(|set| &set.group.copies)
            .map(|copy| copy.path.clone())
            .collect();
        Some((LOOK, paths))
    }

    fn duplicates_gone(&mut self, id: u64, gone: &HashSet<PathBuf>, cx: &mut Context<Self>) {
        let choice = self.duplicates(id).and_then(|view| view.found.as_mut());
        if choice.is_some_and(|choice| choice.vanished(gone)) {
            cx.notify();
        }
    }

    /// Before a frame: closes the panel once the folder has been left, and asks
    /// for the pictures side by side.
    pub(super) fn sync_duplicates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &self.panels.duplicates else {
            return;
        };
        if self.in_trash() || self.searching || view.from != self.tabs.active().path() {
            return self.close_duplicates(cx);
        }
        let Some(choice) = &view.found else {
            return;
        };
        let (width, height) = self.compare_size(choice, window);
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let wanted = choice
            .sets
            .get(choice.current)
            .map_or_else(Vec::new, |set| {
                set.group
                    .copies
                    .iter()
                    .filter(|copy| stage::has_picture(&copy.path))
                    .map(|copy| Wanted {
                        path: copy.path.clone(),
                        len: copy.id.size,
                        size: (device(width), device(height)),
                        picture: true,
                    })
                    .collect()
            });
        self.duplicate_pictures(Size::Large, wanted, window, cx);
    }

    /// The width and height of each picture side by side.
    fn compare_size(&self, choice: &Choice, window: &Window) -> (f32, f32) {
        let (width, height) = self.stage_size(window);
        let across = choice
            .sets
            .get(choice.current)
            .map_or(1, |set| set.group.copies.len().clamp(1, ACROSS));
        let room = width - 2.0 * PADDING - (across - 1) as f32 * BETWEEN;
        (
            (room / across as f32).max(80.0),
            (height * 0.27).clamp(120.0, 236.0),
        )
    }

    fn duplicate_pictures(
        &mut self,
        size: Size,
        wanted: Vec<Wanted>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = &mut self.panels.duplicates else {
            return;
        };
        let id = view.id;
        let previews = match size {
            Size::Large => &mut view.large,
            Size::Small => &mut view.small,
        };
        let (jobs, free) = previews.want(wanted);
        for (image, _) in free {
            cx.drop_image(image, Some(window));
        }
        for job in jobs {
            let (asked, cache) = (job.clone(), self.cache_home.clone());
            let read = cx.background_spawn(async move { load(&asked, &cache) });
            cx.spawn_in(window, async move |this, cx| {
                let content = read.await;
                this.update_in(cx, |this, window, cx| {
                    let Some(view) = this.duplicates(id) else {
                        return;
                    };
                    let previews = match size {
                        Size::Large => &mut view.large,
                        Size::Small => &mut view.small,
                    };
                    if let Some((image, _)) = previews.finish(&job, content) {
                        cx.drop_image(image, Some(window));
                    }
                    cx.notify();
                })
            })
            .detach();
        }
    }

    /// A key while the panel is open. False lets a command through.
    pub(super) fn duplicates_key(
        &mut self,
        key: &str,
        held: Modifiers,
        repeated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let combined = held.control || held.alt || held.platform;
        let Some(view) = &mut self.panels.duplicates else {
            return false;
        };
        let press = match &mut view.found {
            None => waiting_key(key, combined, repeated),
            Some(choice) => {
                let current = choice.current;
                let press = if key == "tab" && held.shift && !combined && !repeated {
                    choice.tab(-1);
                    Press::Nothing
                } else {
                    choice.key(key, combined, repeated)
                };
                if let Some(line) = choice.line_at() {
                    view.list.scroll_to_item(line, ScrollStrategy::Nearest);
                }
                if choice.current != current {
                    view.across.set_offset(point(px(0.), px(0.)));
                }
                press
            }
        };
        match press {
            Press::Pass => return false,
            Press::Nothing => cx.notify(),
            Press::Close => self.close_duplicates(cx),
            Press::Move => self.move_spares(window, cx),
        }
        true
    }

    fn click_duplicates(&mut self, spot: Spot, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &mut self.panels.duplicates else {
            return;
        };
        let press = match &mut view.found {
            Some(choice) => {
                let current = choice.current;
                let press = choice.press(spot);
                if choice.current != current {
                    view.across.set_offset(point(px(0.), px(0.)));
                }
                press
            }
            None => Press::Close,
        };
        match press {
            Press::Pass | Press::Nothing => cx.notify(),
            Press::Close => self.close_duplicates(cx),
            Press::Move => self.move_spares(window, cx),
        }
    }

    /// "Move N copies to Trash": one step that one undo brings back. Each spare
    /// is looked at again on the step's thread.
    fn move_spares(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.panels.duplicates.as_ref();
        let Some(choice) = view.and_then(|view| view.found.as_ref()) else {
            return;
        };
        let groups = choice.spares();
        let paths: Vec<PathBuf> = groups
            .iter()
            .flat_map(|group| &group.spares)
            .map(|spare| spare.path.clone())
            .collect();
        let Some(first) = paths.first() else {
            return;
        };
        let lane = jobs::drive_of(first, self.files.mounts());
        let title = format!("Moving {} to the Trash", item_count(paths.len()));
        self.close_duplicates(cx);
        self.note_trashing(&paths);
        self.queue(
            lane,
            title,
            None,
            false,
            window,
            cx,
            move |history, control| match Trash::from_env() {
                Ok(trash) => jobs::trash_spares(history, &groups, &trash, control),
                Err(error) => Done::told(format!("The Trash is not there: {error}")),
            },
        );
    }

    /// The panel, over the stage.
    pub(super) fn duplicates_view(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let view = self.panels.duplicates.as_ref()?;
        let theme = theme::now();
        let dim = rgb(theme.dim);
        let home = super::sizes::home();
        let place = plain(&sizes::place_text(&view.folder, home.as_deref()));
        let note = |text: String| div().flex_shrink_0().text_color(dim).child(text);
        let panel = div()
            .id("duplicates")
            .absolute()
            .inset_0()
            // Nothing below is clicked or scrolled through it.
            .occlude()
            .p(px(PADDING))
            .flex()
            .flex_col()
            .gap(px(BETWEEN))
            .bg(rgb(theme.background))
            .text_color(rgb(theme.text));
        let cancel = |focused: bool, cx: &mut Context<Self>| {
            ring(button("duplicates-cancel", "Cancel", false), focused, false)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_duplicates(cx)))
        };
        let Some(choice) = &view.found else {
            return Some(
                panel
                    .child(
                        div()
                            .flex_shrink_0()
                            .child(comparing(view.compared.load(Relaxed))),
                    )
                    .child(div().flex().child(cancel(true, cx))),
            );
        };
        let unread = (choice.unread > 0).then(|| note(unread_line(choice.unread)));
        if choice.sets.is_empty() {
            return Some(
                panel
                    .child(note(lead(&place)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .child("No two files here are the same."),
                    )
                    .children(unread)
                    .child(div().flex().child(cancel(true, cx))),
            );
        }
        let spot = choice.spot;
        let in_folder = match &choice.rule {
            Rule::In(folder) if Some(folder) == home.as_ref() => "Keep those in Home".into(),
            Rule::In(folder) => format!("Keep those in {}", plain(&folder_name(folder))),
            _ => "Keep those in this folder…".into(),
        };
        let rules = [
            (
                Spot::Oldest,
                "Keep the oldest".to_string(),
                choice.rule == Rule::Oldest,
            ),
            (
                Spot::Newest,
                "Keep the newest".to_string(),
                choice.rule == Rule::Newest,
            ),
            (
                Spot::InFolder,
                in_folder,
                matches!(choice.rule, Rule::In(_)) || choice.picking,
            ),
        ];
        let rules = rules
            .into_iter()
            .enumerate()
            .map(|(at, (own, label, pressed))| {
                let id = format!("duplicates-rule-{at}");
                clicking(choice_button(id, label, pressed, spot == own), own, cx)
            })
            .collect::<Vec<_>>();
        let folders = choice.picking.then(|| {
            let buttons = choice
                .folders
                .iter()
                .enumerate()
                .map(|(at, folder)| {
                    let label = plain(&sizes::place_text(folder, home.as_deref()));
                    let id = format!("duplicates-folder-{at}");
                    let button = choice_button(id, label, false, spot == Spot::Folder(at));
                    clicking(button, Spot::Folder(at), cx)
                })
                .collect::<Vec<_>>();
            div()
                .flex_shrink_0()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .pb(px(BETWEEN))
                .border_b_1()
                .border_color(rgb(theme.line))
                .children(buttons)
        });

        let set = &choice.sets[choice.current];
        let (width, height) = self.compare_size(choice, window);
        let scale = window.scale_factor();
        let tiles = set.group.copies.iter().enumerate().map(|(c, copy)| {
            let shot = div().w_full().h(px(height)).overflow_hidden();
            let shot = match picture_of(&view.large, &copy.path) {
                Some(shown) => shot.child(picture_view(shown, scale)),
                // No picture: its face, name and size.
                None => shot
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .child(Mini::of_file(&copy.path, false).view(None, false))
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .font_weight(FontWeight::BOLD)
                            .child(name_of(copy)),
                    )
                    .child(
                        div()
                            .text_color(dim)
                            .child(listing::format_size(set.group.size)),
                    ),
            };
            div()
                .w(px(width))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .bg(rgb(theme.raised))
                .child(shot)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .px(px(8.))
                        .py(px(6.))
                        .when(c == set.kept, |d| d.bg(rgb(theme.selected)))
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::BOLD)
                                .child(place_of(copy, home.as_deref())),
                        )
                        .child(div().text_color(dim).child(date_of(copy)))
                        .child(set.fate(c)),
                )
        });
        let across = div()
            .id("duplicates-across")
            .flex_shrink_0()
            .w_full()
            .flex()
            .gap(px(BETWEEN))
            .overflow_x_scroll()
            .track_scroll(&view.across)
            .children(tiles);

        let list = uniform_list(
            "duplicates-groups",
            choice.lines.len(),
            cx.processor(
                |this: &mut Self, range: std::ops::Range<usize>, window, cx| {
                    // One line alone is the list measuring itself.
                    if range != (0..1) {
                        this.small_pictures(range.clone(), window, cx);
                    }
                    range
                        .filter_map(|line| this.duplicate_line(line, cx))
                        .collect::<Vec<_>>()
                },
            ),
        )
        .track_scroll(&view.list)
        .flex_1()
        .min_h_0()
        .border_t_1()
        .border_color(rgb(theme.line));

        let going = choice.going();
        let go = ring(
            button("duplicates-move", move_label(going.0), going.0 > 0),
            spot == Spot::Move,
            false,
        )
        .when(going.0 == 0, |d| d.text_color(dim));
        let go = clicking(go, Spot::Move, cx);
        Some(
            panel
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(20.))
                        .font_weight(FontWeight::BOLD)
                        .child(title(choice.extra())),
                )
                .child(note(lead(&place)))
                .children(unread)
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .children(rules),
                )
                .children(folders)
                .child(across)
                .child(list)
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(ROW_GAP))
                        .pt(px(12.))
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .child(div().flex_1().min_w_0().text_color(dim).child(foot(going)))
                        .child(cancel(spot == Spot::Cancel, cx))
                        .child(go),
                ),
        )
    }

    /// Asks for the small pictures of the groups in sight.
    fn small_pictures(
        &mut self,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = self.panels.duplicates.as_ref();
        let Some(choice) = view.and_then(|view| view.found.as_ref()) else {
            return;
        };
        let scale = window.scale_factor();
        let device = |length: f32| (length * scale).round().max(1.0) as u32;
        let wanted = range
            .filter_map(|line| match choice.lines.get(line)? {
                &(g, None) => choice.sets[g].group.copies.first(),
                _ => None,
            })
            .filter(|copy| stage::has_picture(&copy.path))
            .map(|copy| Wanted {
                path: copy.path.clone(),
                len: copy.id.size,
                size: (device(MINI.0), device(MINI.1)),
                picture: true,
            })
            .collect();
        self.duplicate_pictures(Size::Small, wanted, window, cx);
    }

    /// One line of the list: the name of a group, or a copy of it.
    fn duplicate_line(&self, line: usize, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let view = self.panels.duplicates.as_ref()?;
        let choice = view.found.as_ref()?;
        let &(g, copy) = choice.lines.get(line)?;
        let set = choice.sets.get(g)?;
        let theme = theme::now();
        let dim = rgb(theme.dim);
        let spot = choice.spot;
        let outer = div().w_full().h(px(LINE)).flex().items_center();
        let Some(c) = copy else {
            let first = set.group.copies.first()?;
            let current = g == choice.current;
            let head = div()
                .id(("duplicates-head", g))
                .size_full()
                .flex()
                .items_center()
                .gap(px(12.))
                .px(px(8.))
                .when(current, |d| d.bg(rgb(theme.selected)))
                .hover(|d| d.bg(rgb(theme.raised)))
                .child(
                    div().w(px(44.)).flex().justify_center().child(
                        Mini::of_file(&first.path, false)
                            .view(picture_of(&view.small, &first.path), false),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::BOLD)
                        .child(name_of(first)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(dim)
                        .child(head_line(set.group.copies.len(), set.group.size)),
                );
            let head = clicking(head, Spot::Head(g), cx);
            let head = ring(head, spot == Spot::Head(g), false);
            return Some(outer.border_t_1().border_color(rgb(theme.line)).child(head));
        };
        let member = set.group.copies.get(c)?;
        let kept = c == set.kept;
        let home = super::sizes::home();
        let tick = div().w(px(44.)).flex_shrink_0().flex().justify_center();
        let tick = if kept {
            tick
        } else {
            let ticked = set.ticked[c];
            let box_of = div()
                .w(px(18.))
                .h(px(18.))
                .flex()
                .items_center()
                .justify_center()
                .border_2()
                .border_color(rgb(if ticked { theme.accent } else { theme.dim }))
                .when(ticked, |d| {
                    d.bg(rgb(theme.accent))
                        .text_size(px(13.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme.on_accent))
                        .child("✓")
                });
            let pad = div().id(("duplicates-tick", line)).p(px(4.)).child(box_of);
            let pad = clicking(pad, Spot::Tick(g, c), cx);
            tick.child(ring(pad, spot == Spot::Tick(g, c), false))
        };
        let keep = choice_button(
            format!("duplicates-keep-{line}"),
            "Keep".into(),
            kept,
            spot == Spot::Keep(g, c),
        );
        let keep = clicking(keep, Spot::Keep(g, c), cx);
        Some(
            outer
                .gap(px(12.))
                .px(px(8.))
                .child(tick)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(place_of(member, home.as_deref())),
                )
                .child(
                    div()
                        .w(px(100.))
                        .flex_shrink_0()
                        .text_color(dim)
                        .child(date_of(member)),
                )
                .child(keep),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::Identity;

    fn member(path: &str, seconds: i64) -> Member {
        Member {
            path: path.into(),
            id: Identity {
                mtime: (seconds, 0),
                ..Identity::default()
            },
        }
    }

    /// Three copies of 100 bytes and two of 1000.
    fn choice() -> Choice {
        Choice::new(same::Found {
            groups: vec![
                Group {
                    size: 1000,
                    copies: vec![member("/h/Camera/a", 5), member("/h/Old/a", 1)],
                },
                Group {
                    size: 100,
                    copies: vec![
                        member("/h/Camera/b", 2),
                        member("/h/Down/b", 9),
                        member("/h/Old/b", 3),
                    ],
                },
            ],
            unread: 0,
        })
    }

    fn kept(choice: &Choice) -> Vec<String> {
        choice
            .sets
            .iter()
            .map(|set| set.group.copies[set.kept].path.display().to_string())
            .collect()
    }

    fn gone(paths: &[&str]) -> HashSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn never_all(choice: &Choice) {
        for set in &choice.sets {
            assert!(!set.goes(set.kept));
            let spares = set.spares();
            let stays = spares.kept.unwrap();
            assert!(spares.spares.len() < set.group.copies.len());
            assert!(spares.spares.iter().all(|spare| spare.path != stays.path));
        }
    }

    #[test]
    fn same_view_words_with_one_and_more() {
        assert_eq!(comparing(1), "Comparing… 1 file so far");
        assert_eq!(comparing(3410), "Comparing… 3,410 files so far");
        assert_eq!(move_label(1), "Move 1 copy to Trash");
        assert_eq!(move_label(14), "Move 14 copies to Trash");
        assert_eq!(unread_line(1), "1 file could not be read.");
        assert_eq!(unread_line(2), "2 files could not be read.");
        let size = listing::format_size(2_800_000_000);
        assert_eq!(title(2_800_000_000), format!("{size} in extra copies"));
        assert_eq!(
            lead("Home"),
            "In Home. Compared byte for byte. Names do not matter."
        );
        assert_eq!(
            head_line(3, 2_800_000_000),
            format!("3 copies, {size} each")
        );
        assert_eq!(foot((0, 0)), "No copy is ticked.");
        assert_eq!(
            foot((2, 2_800_000_000)),
            format!("{size}. The space is free once you empty the Trash.")
        );
    }

    #[test]
    fn same_view_each_rule_keeps_its_copy() {
        let mut choice = choice();
        assert_eq!(choice.rule, Rule::Oldest);
        assert_eq!(kept(&choice), ["/h/Old/a", "/h/Camera/b"]);
        choice.tick(1, 1);
        choice.apply(Rule::Newest);
        assert_eq!(kept(&choice), ["/h/Camera/a", "/h/Down/b"]);
        // A rule ticks all the others again.
        assert_eq!(choice.going().0, 3);
        choice.apply(Rule::In("/h/Old".into()));
        assert_eq!(kept(&choice), ["/h/Old/a", "/h/Old/b"]);
        // A group without one there keeps its oldest.
        choice.apply(Rule::In("/h/Down".into()));
        assert_eq!(kept(&choice), ["/h/Old/a", "/h/Down/b"]);
    }

    #[test]
    fn same_view_folders_with_most_copies_come_first() {
        let mut choice = choice();
        assert_eq!(
            choice.folders,
            [
                PathBuf::from("/h/Camera"),
                PathBuf::from("/h/Old"),
                PathBuf::from("/h/Down")
            ]
        );
        choice.press(Spot::InFolder);
        assert!(choice.picking);
        choice.press(Spot::Folder(1));
        assert!(!choice.picking);
        assert_eq!(choice.rule, Rule::In("/h/Old".into()));
        let many = Choice::new(same::Found {
            groups: vec![Group {
                size: 1,
                copies: (0..20).map(|n| member(&format!("/{n}/a"), n)).collect(),
            }],
            unread: 0,
        });
        assert_eq!(many.folders.len(), FOLDERS);
    }

    #[test]
    fn same_view_keep_moves_to_another_copy() {
        let mut choice = choice();
        choice.tick(1, 1);
        choice.keep(1, 2);
        assert_eq!(kept(&choice), ["/h/Old/a", "/h/Old/b"]);
        // The one that had it goes, the unticked one still stays.
        assert!(choice.sets[1].goes(0));
        assert!(!choice.sets[1].goes(1));
        never_all(&choice);
    }

    #[test]
    fn same_view_an_unticked_copy_stays() {
        let mut choice = choice();
        choice.tick(0, 0);
        assert_eq!(choice.going(), (2, 200));
        assert_eq!(choice.spares().len(), 1);
        let set = &choice.sets[0];
        let fates: Vec<_> = (0..set.group.copies.len()).map(|c| set.fate(c)).collect();
        assert_eq!(fates.iter().filter(|&&f| f == "Keep").count(), 1);
        assert_eq!(set.fate(0), "Stays");
        choice.tick(0, 0);
        assert_eq!(choice.going(), (3, 1200));
    }

    #[test]
    fn same_view_never_all_ticked() {
        let mut choice = choice();
        // The kept copy has no box.
        choice.tick(1, 0);
        assert_eq!(choice.going().0, 3);
        for step in 0..60 {
            let (g, c) = (step % 2, step % 3);
            if step % 4 == 0 {
                choice.keep(g, c);
            } else {
                choice.tick(g, c);
            }
            never_all(&choice);
        }
    }

    #[test]
    fn same_view_sum_is_of_the_ticked() {
        let mut choice = choice();
        assert_eq!(choice.extra(), 1200);
        assert_eq!(choice.going(), (3, 1200));
        choice.tick(1, 1);
        assert_eq!(choice.going(), (2, 1100));
        // The title counts all spares.
        assert_eq!(choice.extra(), 1200);
    }

    #[test]
    fn same_view_a_vanished_copy_leaves_the_list() {
        let mut choice = choice();
        choice.tick(1, 1);
        choice.current = 1;
        choice.spot = Spot::Keep(1, 2);
        assert!(!choice.vanished(&gone(&["/h/elsewhere"])));
        // The kept copy goes: the rule picks among the rest.
        assert!(choice.vanished(&gone(&["/h/Camera/b"])));
        assert_eq!(kept(&choice), ["/h/Old/a", "/h/Old/b"]);
        assert_eq!(choice.spot, Spot::Keep(1, 1));
        assert_eq!(choice.lines.len(), 6);
        never_all(&choice);
        // A group with one copy left goes.
        assert!(choice.vanished(&gone(&["/h/Old/a"])));
        assert_eq!(choice.sets.len(), 1);
        assert_eq!(choice.current, 0);
        assert_eq!(choice.spot, Spot::Keep(0, 1));
        assert!(!choice.sets[0].goes(0));
        assert!(choice.vanished(&gone(&["/h/Old/b"])));
        assert!(choice.sets.is_empty());
        assert_eq!(choice.spot, Spot::Cancel);
        assert_eq!(choice.spots(), [Spot::Cancel]);
    }

    #[test]
    fn same_view_gone_files_are_told_from_those_there() {
        let dir = std::env::temp_dir().join(format!("spine-dup-gone-{}", std::process::id()));
        fs::create_dir_all(dir.join("folder")).unwrap();
        fs::write(dir.join("there"), "x").unwrap();
        let paths = ["there", "missing", "folder", "there/below"].map(|name| dir.join(name));
        let found = gone_of(paths.to_vec());
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, paths[1..].iter().cloned().collect::<HashSet<_>>());
    }

    #[test]
    fn same_view_repeated_keys_press_nothing() {
        let mut choice = choice();
        assert_eq!(choice.spot, Spot::Cancel);
        assert_eq!(choice.key("enter", false, true), Press::Nothing);
        assert_eq!(choice.key("tab", false, true), Press::Nothing);
        assert_eq!(choice.spot, Spot::Cancel);
        assert_eq!(waiting_key("enter", false, true), Press::Nothing);
        assert_eq!(waiting_key("enter", false, false), Press::Close);
        assert_eq!(choice.key("z", true, false), Press::Pass);
        assert_eq!(choice.key("tab", false, false), Press::Nothing);
        assert_eq!(choice.spot, Spot::Move);
        assert_eq!(choice.key("enter", false, true), Press::Nothing);
        assert_eq!(choice.key("enter", false, false), Press::Move);
    }

    #[test]
    fn same_view_tab_reaches_every_button() {
        let mut choice = choice();
        choice.press(Spot::InFolder);
        let spots = choice.spots();
        // 3 rules, 3 folders, 2 names, 3 boxes, 5 "Keep" and the foot.
        assert_eq!(spots.len(), 3 + 3 + 2 + 3 + 5 + 2);
        for _ in &spots {
            choice.tab(1);
        }
        assert_eq!(choice.spot, Spot::Cancel);
        choice.tab(-1);
        assert_eq!(choice.spot, Spot::Keep(1, 2));
        assert_eq!(choice.line_at(), Some(6));
    }

    #[test]
    fn same_view_move_is_off_with_nothing_ticked() {
        let mut choice = choice();
        for (g, c) in [(0, 0), (1, 1), (1, 2)] {
            choice.tick(g, c);
        }
        assert_eq!(choice.press(Spot::Move), Press::Nothing);
        assert!(choice.spares().is_empty());
        assert_eq!(foot(choice.going()), "No copy is ticked.");
    }
}
