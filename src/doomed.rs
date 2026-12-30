//! The question before anything of the Trash is deleted for good: what it
//! says, which button has the focus and what a key answers. No GPUI types.

use crate::listing::format_size;

/// How many names the question shows.
const NAMED: usize = 6;

/// What a key does while the question is open.
#[derive(Debug, PartialEq)]
pub enum Press {
    /// The key does what it always does.
    Pass,
    Nothing,
    Keep,
    Delete,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Focus {
    #[default]
    Keep,
    Delete,
}

/// One thing asked about.
pub struct Doomed<T> {
    pub item: T,
    pub name: String,
    /// The drive whose Trash holds it, unless that is the home one.
    pub drive: Option<String>,
}

/// An open question. It keeps its own copy of the items as they were listed
/// when it opened: exactly those are deleted.
pub struct Question<T> {
    doomed: Vec<Doomed<T>>,
    /// They are all that was listed.
    all: bool,
    /// Of each item, once counted.
    sizes: Option<Vec<u64>>,
    focus: Focus,
}

impl<T: Clone> Question<T> {
    /// `listed` is how many the Trash showed. `None` for nothing to ask about.
    pub fn new(doomed: Vec<Doomed<T>>, listed: usize) -> Option<Question<T>> {
        (!doomed.is_empty()).then(|| Question {
            all: doomed.len() == listed,
            doomed,
            sizes: None,
            focus: Focus::default(),
        })
    }

    pub fn items(&self) -> Vec<T> {
        self.doomed.iter().map(|one| one.item.clone()).collect()
    }

    pub fn counted(&mut self, sizes: Vec<u64>) {
        self.sizes = Some(sizes);
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn title(&self) -> String {
        match &self.doomed[..] {
            [one] => format!("Delete {} for good?", one.name),
            all => {
                let every = if self.all { "all " } else { "" };
                format!("Delete {every}{} items for good?", all.len())
            }
        }
    }

    pub fn warning(&self) -> String {
        let frees = self.sizes.as_ref().map_or_else(
            || "Counting…".into(),
            |sizes| format!("This frees {}.", format_size(sizes.iter().sum())),
        );
        format!(
            "{frees} It cannot be undone, not with Ctrl+Z and not from another file manager: \
             they use the same Trash."
        )
    }

    /// Names the other drives items lie on.
    pub fn drives(&self) -> Option<String> {
        let mut names: Vec<&str> = Vec::new();
        for drive in self.doomed.iter().filter_map(|one| one.drive.as_deref()) {
            if !names.contains(&drive) {
                names.push(drive);
            }
        }
        let (last, others) = names.split_last()?;
        let names = if others.is_empty() {
            last.to_string()
        } else {
            format!("{} and {last}", others.join(", "))
        };
        Some(format!("This includes the Trash of {names}."))
    }

    /// The first names, each with its size once counted.
    pub fn rows(&self) -> Vec<(&str, Option<String>)> {
        let size = |ix: usize| {
            let size = self.sizes.as_ref()?.get(ix)?;
            Some(format_size(*size))
        };
        self.doomed
            .iter()
            .take(NAMED)
            .enumerate()
            .map(|(ix, one)| (one.name.as_str(), size(ix)))
            .collect()
    }

    pub fn more(&self) -> Option<String> {
        let more = self.doomed.len().checked_sub(NAMED).filter(|&n| n > 0)?;
        Some(format!("and {more} more"))
    }

    pub fn keep_label(&self) -> &'static str {
        if self.doomed.len() == 1 {
            "Keep it"
        } else {
            "Keep them"
        }
    }

    /// `combined` with Ctrl, Alt or the system key. A held key that repeats
    /// presses nothing, so that the key that opened the question cannot
    /// answer it.
    pub fn key(&mut self, key: &str, combined: bool, repeated: bool) -> Press {
        if repeated {
            return Press::Nothing;
        }
        if combined {
            return Press::Pass;
        }
        match key {
            "escape" => Press::Keep,
            "tab" => {
                self.focus = match self.focus {
                    Focus::Keep => Focus::Delete,
                    Focus::Delete => Focus::Keep,
                };
                Press::Nothing
            }
            "enter" | "space" => match self.focus {
                Focus::Keep => Press::Keep,
                Focus::Delete => Press::Delete,
            },
            _ => Press::Nothing,
        }
    }
}

/// The line after a deleting for good.
pub fn done_line(count: usize, bytes: u64) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!(
        "Deleted {count} item{s} for good. {} free again",
        format_size(bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doomed(names: &[&'static str]) -> Vec<Doomed<&'static str>> {
        names
            .iter()
            .map(|&name| Doomed {
                item: name,
                name: name.into(),
                drive: None,
            })
            .collect()
    }

    fn asked(names: &[&'static str], listed: usize) -> Question<&'static str> {
        Question::new(doomed(names), listed).unwrap()
    }

    #[test]
    fn empty_trash_asks_about_one_some_or_all() {
        let one = asked(&["a.txt"], 1);
        assert_eq!(one.title(), "Delete a.txt for good?");
        assert_eq!(one.keep_label(), "Keep it");
        let some = asked(&["a", "b", "c"], 5);
        assert_eq!(some.title(), "Delete 3 items for good?");
        assert_eq!(some.keep_label(), "Keep them");
        let all = asked(&["a", "b", "c", "d", "e"], 5);
        assert_eq!(all.title(), "Delete all 5 items for good?");
        assert!(Question::<&str>::new(Vec::new(), 0).is_none());
    }

    #[test]
    fn empty_trash_counts_before_it_says_what_is_freed() {
        let mut question = asked(&["a", "b"], 2);
        assert!(question.warning().starts_with("Counting… It cannot"));
        assert_eq!(question.rows(), [("a", None), ("b", None)]);
        question.counted(vec![1, 2]);
        let frees = format!("This frees {}. It cannot", format_size(3));
        assert!(question.warning().starts_with(&frees));
        assert_eq!(question.rows()[1], ("b", Some(format_size(2))));
    }

    #[test]
    fn empty_trash_names_six_and_counts_the_rest() {
        let names = ["a"; 18];
        let question = asked(&names, 18);
        assert_eq!(question.rows().len(), 6);
        assert_eq!(question.more().as_deref(), Some("and 12 more"));
        assert_eq!(asked(&names[..6], 18).more(), None);
    }

    #[test]
    fn empty_trash_names_the_other_drives_once() {
        let mut all = doomed(&["a", "b", "c", "d"]);
        assert_eq!(Question::new(doomed(&["a"]), 1).unwrap().drives(), None);
        all[1].drive = Some("Data".into());
        all[2].drive = Some("Data".into());
        let question = Question::new(all, 4).unwrap();
        assert_eq!(
            question.drives().as_deref(),
            Some("This includes the Trash of Data.")
        );
        let mut two = doomed(&["a", "b"]);
        two[0].drive = Some("Data".into());
        two[1].drive = Some("Stick".into());
        assert_eq!(
            Question::new(two, 2).unwrap().drives().as_deref(),
            Some("This includes the Trash of Data and Stick.")
        );
    }

    #[test]
    fn empty_trash_starts_on_keep_and_tab_moves_the_focus() {
        let mut question = asked(&["a"], 1);
        assert_eq!(question.focus(), Focus::Keep);
        assert_eq!(question.key("enter", false, false), Press::Keep);
        assert_eq!(question.key("tab", false, false), Press::Nothing);
        assert_eq!(question.focus(), Focus::Delete);
        assert_eq!(question.key("enter", false, false), Press::Delete);
        question.key("tab", false, false);
        assert_eq!(question.focus(), Focus::Keep);
    }

    #[test]
    fn empty_trash_a_repeated_key_presses_nothing() {
        let mut question = asked(&["a"], 1);
        question.key("tab", false, false);
        for key in ["delete", "enter", "space", "escape", "tab"] {
            assert_eq!(question.key(key, false, true), Press::Nothing, "{key}");
        }
        assert_eq!(question.focus(), Focus::Delete);
        // Delete itself answers nothing, held or not.
        assert_eq!(question.key("delete", false, false), Press::Nothing);
    }

    #[test]
    fn empty_trash_escape_keeps_also_from_the_delete_button() {
        let mut question = asked(&["a"], 1);
        question.key("tab", false, false);
        assert_eq!(question.key("escape", false, false), Press::Keep);
        // Ctrl+Tab and the like leave by their own way.
        assert_eq!(question.key("tab", true, false), Press::Pass);
    }

    #[test]
    fn empty_trash_leaves_what_arrives_while_it_is_open() {
        let mut listed = vec!["a", "b"];
        let question = asked(&listed, listed.len());
        listed.push("late");
        assert_eq!(question.items(), ["a", "b"]);
        assert_eq!(question.title(), "Delete all 2 items for good?");
    }

    #[test]
    fn empty_trash_says_what_was_freed() {
        let free = format_size(10);
        assert_eq!(
            done_line(5, 10),
            format!("Deleted 5 items for good. {free} free again")
        );
        assert!(done_line(1, 10).starts_with("Deleted 1 item for good."));
    }
}
