//! Names that exist on both sides: what is asked about them and what has been
//! chosen so far. Nothing here changes a file; no GPUI types.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::ops::plan::{Choice, Clash, Kind, Mode, Side};

/// What was chosen for a source, and the two versions it was chosen about.
#[derive(Clone, Copy, Debug)]
pub struct Answer {
    pub choice: Choice,
    pub old: Side,
    pub new: Side,
}

/// By source.
pub type Answers = HashMap<PathBuf, Answer>;

/// Whether `now` is still the version that was shown. What a folder holds is
/// not part of the choice.
fn unchanged(then: &Side, now: &Side) -> bool {
    let (a, b) = (then.id, now.id);
    then.kind == now.kind
        && if then.kind == Kind::Folder {
            (a.device, a.inode) == (b.device, b.inode)
        } else {
            a == b
        }
}

impl Answer {
    /// Whether this still answers `clash`.
    pub fn holds(&self, clash: &Clash) -> bool {
        unchanged(&self.old, &clash.old)
            && unchanged(&self.new, &clash.new)
            && clash.allows(self.choice)
    }
}

/// How much one version holds: all of it, for a folder.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Weight {
    pub bytes: u64,
    /// Entries inside a folder.
    pub items: u64,
}

/// Links are not followed. Blocks: not for the UI thread.
pub fn weigh(path: &Path) -> Weight {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Weight::default();
    };
    if !meta.is_dir() {
        return Weight {
            bytes: meta.len(),
            items: 0,
        };
    }
    let mut weight = Weight::default();
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            weight.items += 1;
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => folders.push(entry.path()),
                Ok(meta) => weight.bytes += meta.len(),
                Err(_) => {}
            }
        }
    }
    weight
}

/// What is run once every clash has an answer.
#[derive(Clone, Debug)]
pub enum From {
    Transfer {
        sources: Vec<PathBuf>,
        folder: PathBuf,
        mode: Mode,
    },
    /// Steps being done again, from `position` to `target`.
    Redo { position: usize, target: usize },
}

/// Clashes that stopped a step before anything was changed.
#[derive(Debug)]
pub struct Ask {
    pub from: From,
    pub clashes: Vec<Clash>,
    /// Of each clash, the one here and the new one.
    pub weights: Vec<(Weight, Weight)>,
    /// Given before, and kept for what has not changed since.
    pub answers: Answers,
}

impl Ask {
    /// Blocks: not for the UI thread.
    pub fn new(from: From, clashes: Vec<Clash>, answers: Answers) -> Ask {
        let weights = clashes
            .iter()
            .map(|clash| (weigh(&clash.target), weigh(&clash.source)))
            .collect();
        Ask {
            from,
            clashes,
            weights,
            answers,
        }
    }
}

/// Which of the two was changed last; `None` if both at the same time.
pub fn newer(clash: &Clash) -> Option<Newer> {
    match clash.new.id.mtime.cmp(&clash.old.id.mtime) {
        std::cmp::Ordering::Greater => Some(Newer::New),
        std::cmp::Ordering::Less => Some(Newer::Old),
        std::cmp::Ordering::Equal => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Newer {
    /// The one that is here.
    Old,
    /// The one coming.
    New,
}

/// The choosing: one clash is looked at, each gets a choice.
#[derive(Debug)]
pub struct Duel {
    pub ask: Ask,
    picks: Vec<Option<Choice>>,
    at: usize,
}

impl Duel {
    pub fn new(ask: Ask) -> Duel {
        let picks: Vec<_> = ask
            .clashes
            .iter()
            .map(|clash| {
                let answer = ask.answers.get(&clash.source)?;
                answer.holds(clash).then_some(answer.choice)
            })
            .collect();
        let at = picks.iter().position(Option::is_none).unwrap_or(0);
        Duel { ask, picks, at }
    }

    /// The clash looked at.
    pub fn at(&self) -> usize {
        self.at
    }

    pub fn pick(&self, ix: usize) -> Option<Choice> {
        self.picks.get(ix).copied().flatten()
    }

    /// Clashes without a choice.
    pub fn left(&self) -> usize {
        self.picks.iter().filter(|pick| pick.is_none()).count()
    }

    pub fn select(&mut self, ix: usize) {
        self.at = ix.min(self.picks.len().saturating_sub(1));
    }

    /// The arrows.
    pub fn step(&mut self, by: isize) {
        self.select(self.at.saturating_add_signed(by));
    }

    /// Gives the clash looked at a choice it allows, then looks at the next
    /// without one, from here on and then from the top.
    pub fn choose(&mut self, choice: Choice) -> bool {
        let Some(clash) = self.ask.clashes.get(self.at) else {
            return false;
        };
        if !clash.allows(choice) {
            return false;
        }
        self.picks[self.at] = Some(choice);
        let count = self.picks.len();
        let next = (1..count)
            .map(|step| (self.at + step) % count)
            .find(|&ix| self.picks[ix].is_none());
        self.at = next.unwrap_or(self.at);
        true
    }

    /// The newer version for every clash. At equal times the one here stays,
    /// so that nothing is replaced for no reason. Where the newer one cannot
    /// take the older one's place, the choice stays as it was.
    pub fn newest_for_all(&mut self) {
        for (clash, pick) in self.ask.clashes.iter().zip(&mut self.picks) {
            let choice = match newer(clash) {
                Some(Newer::New) => Choice::Take,
                Some(Newer::Old) | None => Choice::Keep,
            };
            if clash.allows(choice) {
                *pick = Some(choice);
            }
        }
        if let Some(ix) = self.picks.iter().position(Option::is_none) {
            self.at = ix;
        }
    }

    /// The answers, once every clash has one.
    pub fn answers(&self) -> Option<Answers> {
        let mut answers = self.ask.answers.clone();
        for (clash, pick) in self.ask.clashes.iter().zip(&self.picks) {
            let answer = Answer {
                choice: (*pick)?,
                old: clash.old,
                new: clash.new,
            };
            answers.insert(clash.source.clone(), answer);
        }
        Some(answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::Identity;

    fn side(kind: Kind, inode: u64, time: i64) -> Side {
        Side {
            kind,
            id: Identity {
                device: 1,
                inode,
                size: 3,
                mtime: (time, 0),
            },
        }
    }

    fn clash(name: &str, new: Side, old: Side) -> Clash {
        Clash {
            source: Path::new("/from").join(name),
            target: Path::new("/to").join(name),
            new,
            old,
        }
    }

    fn duel(clashes: Vec<Clash>) -> Duel {
        let from = From::Redo {
            position: 0,
            target: 1,
        };
        Duel::new(Ask::new(from, clashes, Answers::new()))
    }

    fn files(times: &[(i64, i64)]) -> Vec<Clash> {
        times
            .iter()
            .enumerate()
            .map(|(ix, &(new, old))| {
                let ix = ix as u64;
                clash(
                    &format!("f{ix}"),
                    side(Kind::File, ix * 2 + 1, new),
                    side(Kind::File, ix * 2 + 2, old),
                )
            })
            .collect()
    }

    #[test]
    fn nothing_is_answered_until_every_clash_has_a_choice() {
        let mut duel = duel(files(&[(1, 2), (1, 2), (1, 2)]));
        assert_eq!((duel.left(), duel.at()), (3, 0));
        assert!(duel.answers().is_none());
        duel.step(1);
        assert!(duel.choose(Choice::Take));
        assert_eq!(duel.at(), 2);
        assert!(duel.choose(Choice::Both));
        // Round to the one passed over.
        assert_eq!((duel.left(), duel.at()), (1, 0));
        assert!(duel.answers().is_none());
        assert!(duel.choose(Choice::Keep));
        let answers = duel.answers().unwrap();
        let chosen = |name: &str| answers[&Path::new("/from").join(name)].choice;
        assert_eq!(
            [chosen("f0"), chosen("f1"), chosen("f2")],
            [Choice::Keep, Choice::Take, Choice::Both]
        );
        // A choice can be changed.
        duel.select(1);
        duel.choose(Choice::Keep);
        assert_eq!(duel.pick(1), Some(Choice::Keep));
    }

    #[test]
    fn the_arrows_stop_at_both_ends() {
        let mut duel = duel(files(&[(1, 2), (1, 2)]));
        duel.step(-1);
        assert_eq!(duel.at(), 0);
        duel.step(5);
        assert_eq!(duel.at(), 1);
    }

    #[test]
    fn newest_for_all_keeps_the_one_here_at_equal_times() {
        let mut duel = duel(files(&[(5, 2), (2, 5), (4, 4)]));
        duel.newest_for_all();
        assert_eq!(
            [duel.pick(0), duel.pick(1), duel.pick(2)],
            [Some(Choice::Take), Some(Choice::Keep), Some(Choice::Keep)]
        );
        assert_eq!(newer(&duel.ask.clashes[2]), None);
        assert_eq!(duel.left(), 0);
    }

    #[test]
    fn a_folder_and_a_file_never_take_each_others_place() {
        let mut duel = duel(vec![clash(
            "x",
            side(Kind::Folder, 1, 9),
            side(Kind::File, 2, 1),
        )]);
        duel.newest_for_all();
        assert_eq!((duel.pick(0), duel.left()), (None, 1));
        assert!(!duel.choose(Choice::Take));
        assert!(duel.choose(Choice::Both));
    }

    #[test]
    fn an_answer_no_longer_holds_for_a_version_that_changed() {
        let first = files(&[(1, 2)]).remove(0);
        let answer = Answer {
            choice: Choice::Take,
            old: first.old,
            new: first.new,
        };
        assert!(answer.holds(&first));
        let mut changed = first.clone();
        changed.old.id.size += 1;
        assert!(!answer.holds(&changed));
        let mut changed = first;
        changed.new.id.mtime.0 += 1;
        assert!(!answer.holds(&changed));
    }
}
