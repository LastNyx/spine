//! The theme: the set of colours in use, and the file that keeps the choice.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::log_file;

#[derive(Debug, PartialEq)]
pub struct Theme {
    pub background: u32,
    /// The stage, the shelf and other parts lifted off the background.
    pub raised: u32,
    /// Buttons and a folder's frame.
    pub frame: u32,
    /// The line between tabs.
    pub line: u32,
    pub text: u32,
    pub dim: u32,
    pub accent: u32,
    pub on_accent: u32,
    /// A selected row that is not the one the keyboard is on.
    pub selected: u32,
    /// The miniature of a document, and the lines on it.
    pub paper: u32,
    pub paper_lines: u32,
    /// The shape of a folder without pictures to show.
    pub folder: u32,
    /// A mosaic's tile.
    pub tile: u32,
    /// The opacity of an undone step in the history strip.
    pub undone: f32,
}

pub const DARK: Theme = Theme {
    background: 0x0a0a0b,
    raised: 0x161618,
    frame: 0x2b2b2f,
    line: 0x2b2b2f,
    text: 0xf3f2ef,
    dim: 0xadacb1,
    accent: 0xff5a36,
    on_accent: 0x160400,
    selected: 0x3a1810,
    paper: 0xedebe4,
    paper_lines: 0x5b5a56,
    folder: 0x6b6a70,
    tile: 0x1d1d20,
    undone: 0.6,
};

pub const LIGHT: Theme = Theme {
    background: 0xf1f0ec,
    raised: 0xe3e1db,
    frame: 0xd6d3ca,
    line: 0xcdcac2,
    text: 0x121214,
    dim: 0x504f53,
    selected: 0xffd3c6,
    paper: 0xffffff,
    tile: 0xfbfaf7,
    // Faded, the dim text would be too faint on a light strip.
    undone: 1.0,
    ..DARK
};

/// The theme the user asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Choice {
    #[default]
    Dark,
    Light,
    /// Like the system.
    System,
}

impl Choice {
    const ALL: [Choice; 3] = [Choice::Dark, Choice::Light, Choice::System];

    /// As it is kept in the file.
    fn word(self) -> &'static str {
        match self {
            Choice::Dark => "dark",
            Choice::Light => "light",
            Choice::System => "system",
        }
    }

    /// Whether this draws light, under a desktop that is light or not.
    fn light(self, system_light: bool) -> bool {
        match self {
            Choice::Dark => false,
            Choice::Light => true,
            Choice::System => system_light,
        }
    }
}

/// An index into `Choice::ALL`.
static CHOSEN: AtomicU8 = AtomicU8::new(0);
static SYSTEM_LIGHT: AtomicBool = AtomicBool::new(false);

/// The theme to draw with.
pub fn now() -> &'static Theme {
    if is_light() { &LIGHT } else { &DARK }
}

pub fn is_light() -> bool {
    choice().light(SYSTEM_LIGHT.load(Ordering::Relaxed))
}

pub fn choice() -> Choice {
    let chosen = usize::from(CHOSEN.load(Ordering::Relaxed));
    Choice::ALL.get(chosen).copied().unwrap_or_default()
}

pub fn choose(choice: Choice) {
    CHOSEN.store(choice as u8, Ordering::Relaxed);
}

/// Takes the window's appearance, which "Like the system" follows.
pub fn set_system_light(light: bool) {
    SYSTEM_LIGHT.store(light, Ordering::Relaxed);
}

/// `$XDG_STATE_HOME/spine/theme`, beside the log.
fn file() -> Option<PathBuf> {
    Some(log_file::folder()?.parent()?.join("theme"))
}

/// Takes the kept choice. For the start, before the window is there, so that
/// its first frame is in the right colours.
pub fn load() {
    choose(file().map(|path| read(&path)).unwrap_or_default());
}

/// Writes the theme in use to its file. Not for the UI thread.
pub fn keep() {
    // One at a time, each with the choice of that moment: of quick switches
    // the last one stays.
    static WRITING: Mutex<()> = Mutex::new(());
    let Some(path) = file() else {
        return;
    };
    let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(error) = write(&path, choice()) {
        log::error!("theme: {error}");
    }
}

/// The choice the file at `path` holds.
fn read(path: &Path) -> Choice {
    read_word(path, |word| {
        Choice::ALL
            .into_iter()
            .find(|choice| choice.word().as_bytes() == word)
    })
    .unwrap_or_default()
}

fn write(path: &Path, choice: Choice) -> io::Result<()> {
    write_word(path, choice.word())
}

/// The word of a file of the state folder, as `parse` takes it. `None` without
/// the file, and, with a line in the log, for one that cannot be read or holds
/// something else.
pub fn read_word<T>(path: &Path, parse: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    const MOST: u64 = 16;
    let unread = |why: &dyn std::fmt::Display| log::warn!("{}: {why}", path.display());
    // Opening a pipe would wait for its other end.
    match fs::metadata(path) {
        Ok(found) if found.is_file() => {}
        Ok(_) => {
            unread(&"not a file");
            return None;
        }
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                unread(&error);
            }
            return None;
        }
    }
    let mut bytes = Vec::new();
    if let Err(error) = File::open(path).and_then(|file| file.take(MOST).read_to_end(&mut bytes)) {
        unread(&error);
        return None;
    }
    let found = ((bytes.len() as u64) < MOST)
        .then(|| parse(bytes.trim_ascii()))
        .flatten();
    if found.is_none() {
        unread(&"not a known choice");
    }
    found
}

/// Keeps `word` in the file at `path`, which is never left half written.
pub fn write_word(path: &Path, word: &str) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let new = path.with_extension(format!("new-{}", std::process::id()));
    fs::write(&new, word)?;
    fs::rename(&new, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;

    fn channels(colour: u32) -> [f32; 3] {
        [16, 8, 0].map(|shift| ((colour >> shift) & 0xff) as f32 / 255.0)
    }

    fn luminance(colour: [f32; 3]) -> f32 {
        let [r, g, b] = colour.map(|part| {
            if part <= 0.04045 {
                part / 12.92
            } else {
                ((part + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
        let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
        a.max(b) / a.min(b)
    }

    #[test]
    fn light_every_text_colour_is_readable_where_it_is_drawn() {
        for (name, theme) in [("dark", &DARK), ("light", &LIGHT)] {
            let under = [
                theme.background,
                theme.raised,
                theme.frame,
                theme.selected,
                theme.tile,
            ];
            let mut pairs = vec![
                (theme.on_accent, theme.accent),
                // The message, the reports and the line under a drag.
                (theme.background, theme.text),
            ];
            for colour in [theme.text, theme.dim] {
                pairs.extend(under.map(|under| (colour, under)));
            }
            for (text, under) in pairs {
                let ratio = contrast(channels(text), channels(under));
                assert!(ratio >= 4.5, "{name}: {text:06x} on {under:06x}: {ratio}");
            }
        }
    }

    #[test]
    fn light_an_undone_step_stays_readable() {
        // The strip is raised, and a step under the pointer is selected.
        for under in [LIGHT.raised, LIGHT.selected] {
            let (text, under) = (channels(LIGHT.dim), channels(under));
            let shown = [0, 1, 2].map(|ix| under[ix] + (text[ix] - under[ix]) * LIGHT.undone);
            assert!(contrast(shown, under) >= 4.5);
        }
    }

    #[test]
    fn light_dark_is_as_it_was() {
        let dark = Theme {
            background: 0x0a0a0b,
            raised: 0x161618,
            frame: 0x2b2b2f,
            line: 0x2b2b2f,
            text: 0xf3f2ef,
            dim: 0xadacb1,
            accent: 0xff5a36,
            on_accent: 0x160400,
            selected: 0x3a1810,
            paper: 0xedebe4,
            paper_lines: 0x5b5a56,
            folder: 0x6b6a70,
            tile: 0x1d1d20,
            undone: 0.6,
        };
        assert_eq!(DARK, dark);
    }

    #[test]
    fn light_has_the_colours_of_the_mockup() {
        let light = Theme {
            background: 0xf1f0ec,
            raised: 0xe3e1db,
            frame: 0xd6d3ca,
            line: 0xcdcac2,
            text: 0x121214,
            dim: 0x504f53,
            selected: 0xffd3c6,
            paper: 0xffffff,
            tile: 0xfbfaf7,
            undone: 1.0,
            ..DARK
        };
        assert_eq!(LIGHT, light);
    }

    #[test]
    fn settings_theme_is_stored_and_read_back() {
        let temp = Temp::new("theme-word");
        // The folder is not there yet.
        let path = temp.0.join("spine/theme");
        for (choice, word) in [
            (Choice::Light, "light"),
            (Choice::Dark, "dark"),
            (Choice::System, "system"),
            (Choice::Light, "light"),
        ] {
            write(&path, choice).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), word);
            assert_eq!(read(&path), choice);
        }
        assert_eq!(fs::read_dir(temp.0.join("spine")).unwrap().count(), 1);
        // As older files have it.
        fs::write(&path, "light\n").unwrap();
        assert_eq!(read(&path), Choice::Light);
    }

    #[test]
    fn settings_theme_of_a_missing_or_junk_file_is_dark() {
        let temp = Temp::new("theme-junk");
        let path = temp.0.join("theme");
        assert_eq!(read(&path), Choice::Dark);
        for junk in [&b""[..], b"Light theme", b"lightlight", b"\xff\xfe\0"] {
            fs::write(&path, junk).unwrap();
            assert_eq!(read(&path), Choice::Dark, "{junk:?}");
        }
        fs::write(&path, format!("light{}x", " ".repeat(100))).unwrap();
        assert_eq!(read(&path), Choice::Dark);
        // A folder in its place.
        assert_eq!(read(&temp.0), Choice::Dark);
    }

    #[test]
    fn settings_theme_like_the_system_goes_both_ways() {
        for system in [false, true] {
            assert_eq!(Choice::System.light(system), system);
            assert!(!Choice::Dark.light(system));
            assert!(Choice::Light.light(system));
        }
    }
}
