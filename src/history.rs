//! What the strip at the bottom shows of the session's steps: one entry per
//! step, with where a click on it goes. No GPUI types.

use std::path::{Path, PathBuf};

use crate::ops::plan::Mode;
use crate::ops::undo::{Action, History};

/// The name in quotes, so that it is not read as part of the sentence.
fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let name = name.to_string_lossy().replace(char::is_control, " ");
    format!("\"{name}\"")
}

fn several(paths: &[PathBuf]) -> String {
    match paths {
        [path] => name_of(path),
        _ => format!("{} items", paths.len()),
    }
}

/// What a step did, in a few words.
pub fn label(action: &Action) -> String {
    match action {
        Action::Transfer {
            sources,
            folder,
            mode,
            ..
        } => {
            let verb = match mode {
                Mode::Copy => "Copied",
                Mode::Move => "Moved",
            };
            format!("{verb} {} to {}", several(sources), name_of(folder))
        }
        Action::Rename { from, to } => {
            format!("Renamed {} to {}", name_of(from), name_of(to))
        }
        Action::RenameMany { folder, pairs } => match &pairs[..] {
            [pair] => format!(
                "Renamed {} to {}",
                name_of(&folder.join(&pair.from)),
                name_of(&folder.join(&pair.to))
            ),
            _ => format!("Renamed {} items", pairs.len()),
        },
        Action::NewFolder { path } => format!("Made {}", name_of(path)),
        Action::Trash { paths } => format!("Trashed {}", several(paths)),
        Action::Spares { groups } => {
            match groups.iter().map(|group| group.spares.len()).sum::<usize>() {
                1 => "Trashed 1 copy".into(),
                n => format!("Trashed {n} copies"),
            }
        }
        Action::Restore { items } => {
            let originals: Vec<PathBuf> = items.iter().map(|item| item.1.clone()).collect();
            format!("Put back {}", several(&originals))
        }
        Action::Permissions { items, .. } => {
            let paths: Vec<PathBuf> = items.iter().map(|item| item.0.clone()).collect();
            format!("Changed permissions of {}", several(&paths))
        }
        Action::Unpack { archive, .. } => {
            let name = archive.file_name().unwrap_or(archive.as_os_str());
            let name = name.to_string_lossy().replace(char::is_control, " ");
            format!("Extracted {name}")
        }
        Action::Pack { archive, .. } => {
            let name = archive.file_name().unwrap_or(archive.as_os_str());
            let name = name.to_string_lossy().replace(char::is_control, " ");
            format!("Made {name}")
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub label: String,
    pub undone: bool,
    /// The latest step that is done.
    pub current: bool,
    /// The position a click goes to: before a step that is done, after one
    /// that is undone.
    pub to: usize,
    /// What its way back needs is deleted for good.
    pub gone: bool,
}

/// The steps as last seen, so that drawing never waits for a step.
#[derive(Debug, Default, PartialEq)]
pub struct Strip {
    labels: Vec<String>,
    position: usize,
    /// Per step, whether nothing of it can be taken back any more.
    gone: Vec<bool>,
}

impl Strip {
    pub fn of(history: &History) -> Strip {
        Strip {
            labels: history.steps().iter().map(|s| label(&s.action)).collect(),
            position: history.position(),
            gone: history.steps().iter().map(|s| s.gone_for_good()).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    pub fn can_undo(&self) -> bool {
        self.position > 0
    }

    pub fn can_redo(&self) -> bool {
        self.position < self.labels.len()
    }

    pub fn entries(&self) -> impl Iterator<Item = Entry> + '_ {
        self.labels.iter().enumerate().map(|(ix, label)| {
            let undone = ix >= self.position;
            Entry {
                label: label.clone(),
                undone,
                current: ix + 1 == self.position,
                to: if undone { ix + 1 } else { ix },
                gone: self.gone.get(ix) == Some(&true),
            }
        })
    }

    /// The entry to keep in sight.
    pub fn shown(&self) -> usize {
        self.position.saturating_sub(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(labels: &[&str], position: usize) -> Strip {
        Strip {
            labels: labels.iter().map(|label| label.to_string()).collect(),
            position,
            gone: Vec::new(),
        }
    }

    #[test]
    fn a_click_goes_before_a_done_step_and_after_an_undone_one() {
        let strip = strip(&["a", "b", "c"], 2);
        let entries: Vec<_> = strip
            .entries()
            .map(|e| (e.undone, e.current, e.to))
            .collect();
        assert_eq!(
            entries,
            [(false, false, 0), (false, true, 1), (true, false, 3)]
        );
        assert_eq!(strip.shown(), 1);
        assert!(strip.can_undo() && strip.can_redo());
    }

    #[test]
    fn with_all_undone_none_is_current() {
        let strip = strip(&["a"], 0);
        assert!(strip.entries().all(|e| e.undone && !e.current));
        assert!(!strip.can_undo() && strip.can_redo());
        assert_eq!(strip.shown(), 0);
    }

    #[test]
    fn twelve_steps_have_twelve_entries() {
        let labels = ["x"; 12];
        let strip = strip(&labels, 12);
        assert_eq!(strip.entries().count(), 12);
        assert_eq!(strip.entries().filter(|e| e.current).count(), 1);
        assert_eq!(strip.shown(), 11);
    }

    #[test]
    fn steps_are_told_in_a_few_words() {
        let to = |path: &str| PathBuf::from(path);
        let transfer = |sources: &[&str], mode| Action::Transfer {
            sources: sources.iter().map(|s| to(s)).collect(),
            folder: to("/h/Docs"),
            mode,
            choices: Default::default(),
        };
        assert_eq!(
            label(&transfer(&["/h/a.txt"], Mode::Copy)),
            "Copied \"a.txt\" to \"Docs\""
        );
        assert_eq!(
            label(&transfer(&["/h/a", "/h/b"], Mode::Move)),
            "Moved 2 items to \"Docs\""
        );
        let rename = Action::Rename {
            from: to("/h/a"),
            to: to("/h/b"),
        };
        assert_eq!(label(&rename), "Renamed \"a\" to \"b\"");
        let made = Action::NewFolder {
            path: to("/h/New folder"),
        };
        assert_eq!(label(&made), "Made \"New folder\"");
        let trashed = Action::Trash {
            paths: vec![to("/h/a\nb")],
        };
        assert_eq!(label(&trashed), "Trashed \"a b\"");
        let back = Action::Restore {
            items: vec![(to("/t/files/a"), to("/h/a"))],
        };
        assert_eq!(label(&back), "Put back \"a\"");
    }
}
