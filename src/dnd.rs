//! Dragging out: the sample folder, the only place files may be dragged from.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{ExternalDragPayload, FileDragPaths};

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
            eprintln!("{}: {error}", self.dir.display());
        }
    }
}

/// What a drag of `path` offers other programs: nothing, unless it is a file
/// inside the `sample` folder.
pub fn payload(sample: Option<&Path>, path: &Path) -> Option<ExternalDragPayload> {
    let sample = sample?;
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    // Follows every link, so one that leads out is seen to be out.
    let real = fs::canonicalize(path).ok()?;
    if !path.is_absolute() || !real.starts_with(sample) || !real.is_file() {
        return None;
    }
    Some(ExternalDragPayload::Files(FileDragPaths::new([(
        real, false,
    )])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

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
    fn a_picture_of_the_sample_folder_can_be_dragged() {
        let sample = Sample::create().unwrap();
        let path = sample.dir().join("metal.webp");
        assert_eq!(
            payload(Some(sample.dir()), &path),
            Some(ExternalDragPayload::Files(FileDragPaths::new([(
                path, false
            )])))
        );
    }

    #[test]
    fn nothing_outside_the_sample_folder_can_be_dragged() {
        let sample = Sample::create().unwrap();
        let outside = Sample::create().unwrap();
        let dir = sample.dir();
        let theirs = outside.dir().join("moon.webp");
        let name = outside.dir().file_name().unwrap();
        symlink(&theirs, dir.join("link.webp")).unwrap();
        symlink(outside.dir(), dir.join("folder")).unwrap();
        for path in [
            theirs.clone(),
            dir.join("..").join(name).join("moon.webp"),
            // Back inside, but by way of `..`.
            dir.join("..")
                .join(dir.file_name().unwrap())
                .join("moon.webp"),
            dir.join("link.webp"),
            dir.join("folder/moon.webp"),
            dir.to_path_buf(),
            dir.join("missing.webp"),
            "moon.webp".into(),
        ] {
            assert_eq!(payload(Some(dir), &path), None, "{}", path.display());
        }
        assert_eq!(payload(None, &dir.join("moon.webp")), None);
    }
}
