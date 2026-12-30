//! Carries out a plan. What is at a target is looked at again before each
//! item: if it is not what the plan saw, the item is left and told as a clash.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::io::Errno;

use super::fs::{
    Op, Replace, Walk, errno, failed, gate, lstat, parent, refuse_into_itself, remove_sources,
    rename_entry, sync_dir,
};
use super::journal::Journal;
use super::plan::{Choice, Clash, Kind, Meets, Mode, Node, Plan, Side, same_mount, space};
use super::trash::{NAME_MAX, Trash, numbered};
use super::{Change, Control, Error, Identity, Outcome, Problem, ProblemKind};

#[derive(Debug, Default)]
pub struct Report {
    pub outcome: Outcome,
    /// Left alone: without a choice it allows, or not as planned any more.
    pub clashes: Vec<Clash>,
}

struct Run<'a> {
    mode: Mode,
    choices: &'a HashMap<PathBuf, Choice>,
    trash: &'a Trash,
    walk: Walk<'a>,
    clashes: Vec<Clash>,
    /// The planned names, which "keep both" must not take.
    claimed: HashSet<PathBuf>,
    /// Merged source folders of a move, each after those inside it.
    emptied: Vec<Emptied>,
}

struct Emptied {
    source: PathBuf,
    target: PathBuf,
    /// Whether something was left in it on purpose.
    left: bool,
    /// The folder as it was before anything left it.
    id: Identity,
    mode: u32,
}

fn side_at(path: &Path) -> Result<Option<Side>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(Side::of(&meta))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed("look at", path)(error)),
    }
}

/// Whether two paths of one name are the same entry: in the same folder.
fn same_entry(source: &Path, target: &Path) -> Result<bool, Error> {
    let folder = |path| {
        let folder = parent(path);
        let found = fs::metadata(folder).map_err(failed("open", folder))?;
        Ok::<_, Error>((found.dev(), found.ino()))
    };
    Ok(source.file_name() == target.file_name() && folder(source)? == folder(target)?)
}

impl<'a> Run<'a> {
    fn control(&self) -> &'a Control {
        self.walk.control
    }

    fn problem(&mut self, path: &Path, kind: ProblemKind) {
        self.walk.out.problems.push(Problem {
            path: path.into(),
            kind,
        });
    }

    fn clash(&mut self, node: &Node, target: &Path, old: Side) {
        self.clashes.push(Clash {
            source: node.source.clone(),
            target: target.into(),
            new: node.side,
            old,
        });
    }

    /// Counts a node as dealt with in one go, or not at all.
    fn passed(&self, node: &Node) {
        self.control().add_bytes(node.bytes);
        for _ in 0..node.items {
            self.control().add_item();
        }
    }

    fn keep(&self, node: &Node) -> Result<bool, Error> {
        self.passed(node);
        Ok(true)
    }

    /// Deals with one node. True if it, or a part of it, stays in the source
    /// because it was to.
    fn node(&mut self, node: &Node) -> Result<bool, Error> {
        self.control().checkpoint()?;
        if self.walk.skips(&node.source) {
            self.passed(node);
            return Ok(true);
        }
        if side_at(&node.source)?.is_none_or(|now| now.kind != node.side.kind) {
            self.problem(&node.source, ProblemKind::SourceChanged);
            return Ok(true);
        }
        let now = side_at(&node.target)?;
        match (&node.meets, now) {
            (Meets::Merge(old, children), Some(now)) if old.still(&now) => {
                let before = lstat(&node.source)?;
                let mut left = false;
                for child in children {
                    left |= self.node(child)?;
                }
                if self.mode == Mode::Move {
                    self.emptied.push(Emptied {
                        source: node.source.clone(),
                        target: node.target.clone(),
                        left,
                        id: Identity::of(&before),
                        mode: before.mode() & 0o7777,
                    });
                }
                self.control().add_item();
                Ok(left)
            }
            (Meets::Nothing | Meets::Merge(..), None) => self.place(node, &node.target, None),
            (Meets::Nothing | Meets::Merge(..), Some(now)) => {
                self.clash(node, &node.target, now);
                Ok(true)
            }
            (Meets::Clash(_), None) => match self.choices.get(&node.source) {
                Some(Choice::Take | Choice::Both) => self.place(node, &node.target, None),
                _ => self.keep(node),
            },
            (Meets::Clash(old), Some(now)) => {
                let choice = self.choices.get(&node.source).copied();
                let clash = Clash {
                    source: node.source.clone(),
                    target: node.target.clone(),
                    new: node.side,
                    old: now,
                };
                match choice.filter(|&choice| old.still(&now) && clash.allows(choice)) {
                    Some(Choice::Keep) => self.keep(node),
                    Some(Choice::Take) => self.place(node, &node.target, Some(now)),
                    // Moving a thing to where it is does nothing.
                    Some(Choice::Both)
                        if self.mode == Mode::Move && same_entry(&node.source, &node.target)? =>
                    {
                        self.keep(node)
                    }
                    Some(Choice::Both) => {
                        let free = self.free_name(&node.target, node.side.kind == Kind::Folder)?;
                        self.place(node, &free, None)
                    }
                    None => {
                        self.clashes.push(clash);
                        Ok(true)
                    }
                }
            }
        }
    }

    fn free_name(&self, target: &Path, folder: bool) -> Result<PathBuf, Error> {
        let name = target.file_name().unwrap_or_default();
        for number in 2u32.. {
            let mark = format!(" ({number})");
            let path = parent(target).join(numbered(name, folder, &mark, NAME_MAX));
            if !self.claimed.contains(&path) && side_at(&path)?.is_none() {
                return Ok(path);
            }
        }
        unreachable!("a free name is found or an error returned")
    }

    /// Copies or moves the node to `target`, where `old` is to make way. An
    /// obstacle of this item alone is told and the step goes on.
    fn place(&mut self, node: &Node, target: &Path, old: Option<Side>) -> Result<bool, Error> {
        let mark = (self.walk.files.len(), self.walk.folders.len());
        let placed = self.put(node, target, old);
        self.walk.replace = None;
        let Err(error) = placed else {
            return Ok(false);
        };
        // A source is removed only if all of its node arrived.
        self.walk.files.truncate(mark.0);
        self.walk.folders.truncate(mark.1);
        match error {
            Error::TrashUnavailable { path, reason } => {
                self.problem(&path, ProblemKind::NoTrash(reason));
            }
            Error::Exists(path) => match side_at(&path)? {
                Some(now) => self.clash(node, &path, now),
                None => return Err(Error::Exists(path)),
            },
            error => return Err(error),
        }
        Ok(true)
    }

    fn put(&mut self, node: &Node, target: &Path, old: Option<Side>) -> Result<(), Error> {
        let replace = old.map(|old| Replace {
            trash: self.trash,
            old: old.id,
        });
        if self.mode == Mode::Move && same_mount(&node.source, parent(target)) {
            // The new one is whole already: it is the source itself.
            let rename = |out: &mut Outcome| rename_entry(&node.source, target, out);
            let renamed = match &replace {
                Some(replace) => replace.replacing(target, self.walk.out, rename),
                None => rename(self.walk.out),
            };
            if renamed? {
                self.passed(node);
                return Ok(());
            }
        }
        refuse_into_itself(&node.source, &lstat(&node.source)?, target)?;
        self.walk.replace = replace;
        self.walk.entry(&node.source, target)
    }

    /// The end of a move: copied sources go, then folders that became empty.
    fn clear_sources(&mut self) -> Result<(), Error> {
        let control = self.control();
        let walk = &mut self.walk;
        remove_sources(&walk.files, &walk.folders, control, walk.out)?;
        let mut synced: HashSet<PathBuf> = walk
            .files
            .iter()
            .chain(&walk.folders)
            .map(|copied| parent(&copied.source).to_path_buf())
            .collect();
        for emptied in std::mem::take(&mut self.emptied) {
            let Emptied { source, left, .. } = emptied;
            control.checkpoint()?;
            let change = Change::RemovedDir {
                path: source.clone(),
                copy: emptied.target,
                id: emptied.id,
                mode: emptied.mode,
            };
            self.walk.out.intend(&change)?;
            match gate(Op::Rmdir, &source).and_then(|()| fs::remove_dir(&source)) {
                Ok(()) => {
                    synced.insert(parent(&source).into());
                    self.walk.out.done(change)?;
                }
                Err(error) if left && errno(&error) == Some(Errno::NOTEMPTY) => {}
                Err(error) => self.problem(&source, ProblemKind::SourceKept(error.to_string())),
            }
        }
        synced
            .iter()
            .filter(|folder| folder.exists())
            .try_for_each(|folder| sync_dir(folder))
    }
}

/// Bytes on disk the run will write with these choices.
fn needed(mode: Mode, nodes: &[Node], folder: &Path, choices: &HashMap<PathBuf, Choice>) -> u64 {
    nodes
        .iter()
        .map(|node| match &node.meets {
            Meets::Merge(_, children) => needed(mode, children, folder, choices),
            _ if mode == Mode::Move && same_mount(&node.source, folder) => 0,
            Meets::Nothing => node.space,
            Meets::Clash(_) => match choices.get(&node.source) {
                Some(Choice::Take | Choice::Both) => node.space,
                _ => 0,
            },
        })
        .sum()
}

fn claim(nodes: &[Node], claimed: &mut HashSet<PathBuf>) {
    for node in nodes {
        claimed.insert(node.target.clone());
        if let Meets::Merge(_, children) = &node.meets {
            claim(children, claimed);
        }
    }
}

/// Runs `plan` with a choice for each clash, by its source. Every change is
/// recorded in `journal` before and after it is made. Blocks: not for the UI
/// thread.
pub fn run(
    plan: &Plan,
    choices: &HashMap<PathBuf, Choice>,
    trash: &Trash,
    journal: Arc<Journal>,
    control: &Control,
) -> Report {
    let mut outcome = Outcome {
        journal: Some(journal),
        ..Outcome::default()
    };
    let doing = match plan.mode {
        Mode::Copy => "copy",
        Mode::Move => "move",
    };
    outcome.begin(doing, &plan.folder);
    let mut claimed = HashSet::new();
    claim(&plan.nodes, &mut claimed);
    let mut run = Run {
        mode: plan.mode,
        choices,
        trash,
        walk: Walk::new(control, &mut outcome),
        clashes: Vec::new(),
        claimed,
        emptied: Vec::new(),
    };
    run.walk.skip = Some(&plan.skip);
    control.expect(plan.items, plan.bytes);
    let done = control
        .checkpoint()
        .and_then(|()| {
            let needed = needed(plan.mode, &plan.nodes, &plan.folder, choices);
            let (free, _) = space(&plan.folder)?;
            if needed > free {
                return Err(Error::NoSpace { needed, free });
            }
            plan.nodes
                .iter()
                .try_for_each(|node| run.node(node).map(drop))
        })
        .and_then(|()| match plan.mode {
            // A copy removes nothing.
            Mode::Copy => Ok(()),
            Mode::Move => run.clear_sources(),
        });
    let clashes = run.clashes;
    outcome.error = done.err();
    outcome.close();
    Report { outcome, clashes }
}
