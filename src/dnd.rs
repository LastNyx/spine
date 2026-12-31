//! Drag and drop: what a drop does, what a drag offers other programs, and
//! the sample folder of `--sample`.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{ExternalDragPayload, FileDragPaths};

use crate::jobs::How;

const PICTURES: [(&str, &[u8]); 4] = [
    ("metal.webp", include_bytes!("../assets/sample/metal.webp")),
    ("moon.webp", include_bytes!("../assets/sample/moon.webp")),
    (
        "orange.webp",
        include_bytes!("../assets/sample/orange.webp"),
    ),
    (
        "ribbons.webp",
        include_bytes!("../assets/sample/ribbons.webp"),
    ),
];

/// A temp folder of the app's own holding the sample pictures, removed on drop.
pub struct Sample {
    dir: PathBuf,
}

impl Sample {
    pub fn create() -> io::Result<Sample> {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let time = std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spine-sample-{}-{time}-{}",
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        ));
        // Fails if anything is there already, so what is removed later is ours.
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let mut sample = Sample { dir };
        sample.dir = fs::canonicalize(&sample.dir)?;
        for (name, bytes) in PICTURES {
            fs::write(sample.dir.join(name), bytes)?;
        }
        Ok(sample)
    }

    /// The folder, with no links in its path.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Sample {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.dir) {
            log::error!("{}: {error}", self.dir.display());
        }
    }
}

/// Why a drop does nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Refusal {
    Itself,
    OwnChild,
    AlreadyThere,
}

/// What dropping `sources` on `folder` does. Compares paths only; the step
/// itself looks again, through links.
pub fn rule(
    sources: &[impl AsRef<Path>],
    folder: &Path,
    outside: bool,
    control: bool,
    shift: bool,
) -> Result<How, Refusal> {
    if sources.iter().any(|source| source.as_ref() == folder) {
        return Err(Refusal::Itself);
    }
    if sources.iter().any(|source| folder.starts_with(source)) {
        return Err(Refusal::OwnChild);
    }
    if sources
        .iter()
        .all(|source| source.as_ref().parent() == Some(folder))
    {
        return Err(Refusal::AlreadyThere);
    }
    Ok(match (outside, control, shift) {
        (true, ..) | (false, true, _) => How::Copy,
        (false, false, true) => How::Move,
        (false, false, false) => How::Drag,
    })
}

/// What Ctrl+V of `sources` in `folder` does. Copied items may be pasted where
/// they are, which makes a twin of each; cut ones may not.
pub fn paste_rule(
    sources: &[impl AsRef<Path>],
    folder: &Path,
    moving: bool,
) -> Result<How, Refusal> {
    match rule(sources, folder, false, !moving, moving) {
        Ok(_) | Err(Refusal::AlreadyThere) if !moving => Ok(How::Paste),
        other => other,
    }
}

/// Whether the window just left hands a drag to the desktop. `own` is Spine's
/// drag not handed over yet, if `on` says it still runs; it is forgotten here.
pub fn drag_leaves<T>(own: &mut Option<T>, on: impl FnOnce(&T) -> bool) -> bool {
    own.take().is_some_and(|own| on(&own))
}

/// What a drag of `paths`, each with whether it is a folder, offers other
/// programs.
pub fn payload(paths: &[(PathBuf, bool)]) -> Option<ExternalDragPayload> {
    let plain = |path: &Path| {
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
    };
    if paths.is_empty() || !paths.iter().all(|(path, _)| plain(path)) {
        return None;
    }
    Some(ExternalDragPayload::Files(FileDragPaths::new(
        paths.iter().cloned(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn the_sample_folder_is_fresh_and_removed_on_drop() {
        let sample = Sample::create().unwrap();
        let other = Sample::create().unwrap();
        assert_ne!(sample.dir(), other.dir());
        let dir = sample.dir().to_path_buf();
        for (name, bytes) in PICTURES {
            assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
        }
        drop(sample);
        assert!(!dir.exists());
    }

    #[test]
    fn any_absolute_path_can_be_dragged_out() {
        let all = [
            (PathBuf::from("/a/x"), false),
            (PathBuf::from("/a/d"), true),
        ];
        assert_eq!(
            payload(&all),
            Some(ExternalDragPayload::Files(FileDragPaths::new(all.clone())))
        );
        assert_eq!(payload(&[]), None);
        for bad in ["x", "/a/../x"] {
            assert_eq!(payload(&[(bad.into(), false)]), None, "{bad}");
        }
    }

    #[test]
    fn drag_alt_tab_hands_our_drag_over_once() {
        let mut own = Some("row");
        assert!(drag_leaves(&mut own, |_| true));
        // Inactive a second time: it is handed over already.
        assert!(!drag_leaves(&mut own, |_| true));
    }

    #[test]
    fn drag_alt_tab_without_a_drag_hands_nothing_over() {
        // No drag of ours: one from another program, or none at all.
        assert!(!drag_leaves(&mut None::<&str>, |_| true));
        // It was dropped or cancelled before the window was left.
        let mut ended = Some("row");
        assert!(!drag_leaves(&mut ended, |_| false));
        assert_eq!(ended, None);
    }

    #[test]
    fn paste_here_copies_but_a_cut_stays_refused() {
        let here = [PathBuf::from("/a/x"), PathBuf::from("/a/y")];
        let folder = Path::new("/a");
        assert_eq!(paste_rule(&here, folder, false), Ok(How::Paste));
        assert_eq!(paste_rule(&here, folder, true), Err(Refusal::AlreadyThere));
        assert_eq!(paste_rule(&here, Path::new("/b"), true), Ok(How::Move));
        assert_eq!(paste_rule(&here, Path::new("/b"), false), Ok(How::Paste));
        assert_eq!(
            paste_rule(&here, Path::new("/a/x"), false),
            Err(Refusal::Itself)
        );
    }

    #[test]
    fn the_drop_rules() {
        let inside = |source: &str, folder: &str, control, shift| {
            rule(
                &[PathBuf::from(source)],
                Path::new(folder),
                false,
                control,
                shift,
            )
        };
        // Which drive it is decides a drag without keys, in the step.
        assert_eq!(inside("/a/x", "/b", false, false), Ok(How::Drag));
        assert_eq!(inside("/a/x", "/mnt/usb", false, false), Ok(How::Drag));
        assert_eq!(inside("/a/x", "/b", true, false), Ok(How::Copy));
        assert_eq!(inside("/a/x", "/b", false, true), Ok(How::Move));
        assert_eq!(inside("/a/x", "/b", true, true), Ok(How::Copy));
        for keys in [(false, false), (true, false), (false, true)] {
            let (c, s) = keys;
            assert_eq!(inside("/a/x", "/a/x", c, s), Err(Refusal::Itself));
            assert_eq!(inside("/a/x", "/a/x/y/z", c, s), Err(Refusal::OwnChild));
            assert_eq!(inside("/a/x", "/a", c, s), Err(Refusal::AlreadyThere));
        }
        // A longer name is another folder.
        assert_eq!(inside("/a/x", "/a/xy", false, false), Ok(How::Drag));
        // From outside it is a copy, whatever the keys say.
        for (c, s) in [(false, false), (true, false), (false, true)] {
            let dropped = rule(&[PathBuf::from("/o/x")], Path::new("/b"), true, c, s);
            assert_eq!(dropped, Ok(How::Copy));
        }
        // One source that cannot go refuses the drop.
        let two = [PathBuf::from("/c/y"), PathBuf::from("/a/x")];
        let into = rule(&two, Path::new("/a/x/in"), false, false, false);
        assert_eq!(into, Err(Refusal::OwnChild));
        // Some already there: the others still go.
        let some = rule(&two, Path::new("/a"), false, false, false);
        assert_eq!(some, Ok(How::Drag));
    }
}
