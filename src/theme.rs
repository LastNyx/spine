//! The theme: the set of colours in use, and the file that keeps the choice.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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

static LIGHT_ON: AtomicBool = AtomicBool::new(false);

/// The theme to draw with.
pub fn now() -> &'static Theme {
    if is_light() { &LIGHT } else { &DARK }
}

pub fn is_light() -> bool {
    LIGHT_ON.load(Ordering::Relaxed)
}

pub fn set_light(light: bool) {
    LIGHT_ON.store(light, Ordering::Relaxed);
}

/// `$XDG_STATE_HOME/spine/theme`, beside the log.
fn file() -> Option<PathBuf> {
    Some(log_file::folder()?.parent()?.join("theme"))
}

/// Takes the kept choice. For the start, before the window is there, so that
/// its first frame is in the right colours.
pub fn load() {
    set_light(file().is_some_and(|path| read(&path)));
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
    if let Err(error) = write(&path, is_light()) {
        log::error!("theme: {error}");
    }
}

/// Whether the file at `path` asks for the light theme.
fn read(path: &Path) -> bool {
    const MOST: u64 = 16;
    // Opening a pipe would wait for its other end.
    if !fs::metadata(path).is_ok_and(|found| found.is_file()) {
        return false;
    }
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|file| file.take(MOST).read_to_end(&mut bytes));
    read.is_ok() && (bytes.len() as u64) < MOST && bytes.trim_ascii() == b"light"
}

/// Keeps the choice in the file at `path`, which is never left half written.
fn write(path: &Path, light: bool) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let new = path.with_extension(format!("new-{}", std::process::id()));
    fs::write(&new, if light { "light" } else { "dark" })?;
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
    fn light_the_saved_word_is_read_back() {
        let temp = Temp::new("theme-word");
        // The folder is not there yet.
        let path = temp.0.join("spine/theme");
        for (light, word) in [(true, "light"), (false, "dark"), (true, "light")] {
            write(&path, light).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), word);
            assert_eq!(read(&path), light);
        }
        assert_eq!(fs::read_dir(temp.0.join("spine")).unwrap().count(), 1);
        fs::write(&path, "light\n").unwrap();
        assert!(read(&path));
    }

    #[test]
    fn light_a_missing_or_unreadable_file_means_dark() {
        let temp = Temp::new("theme-junk");
        let path = temp.0.join("theme");
        assert!(!read(&path));
        for junk in [&b""[..], b"Light theme", b"lightlight", b"\xff\xfe\0"] {
            fs::write(&path, junk).unwrap();
            assert!(!read(&path), "{junk:?}");
        }
        fs::write(&path, format!("light{}x", " ".repeat(100))).unwrap();
        assert!(!read(&path));
        // A folder in its place.
        assert!(!read(&temp.0));
    }
}
