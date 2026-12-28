//! What the properties panel shows and what its switches ask for. No GPUI
//! types. `read` and the counting thread are all that look at the disk.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::UNIX_EPOCH;

use crate::listing::{format_size, group};
use crate::ops::Identity;
use crate::places;

/// The owner's right to enter a folder.
const OWNER_ENTER: u32 = 0o100;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Folder,
    File,
    Link,
    /// A pipe, socket or device.
    Other(&'static str),
}

/// One item as it was looked at, never through a link.
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub id: Identity,
    pub kind: Kind,
    /// The permission bits, set-id and sticky too.
    pub mode: u32,
    pub uid: u32,
    pub size: u64,
    pub on_disk: u64,
    /// Seconds since 1970.
    pub modified: i64,
    pub accessed: i64,
    /// Not every filesystem tells.
    pub created: Option<i64>,
    pub target: Option<PathBuf>,
    pub owner: String,
    pub group: String,
}

impl Entry {
    fn name(&self) -> String {
        let name = self.path.file_name().unwrap_or(self.path.as_os_str());
        name.to_string_lossy().into_owned()
    }

    fn kind_text(&self) -> String {
        match self.kind {
            Kind::Folder => "Folder".into(),
            Kind::Link => "Link".into(),
            Kind::Other(what) => what.into(),
            Kind::File => match self.path.extension() {
                Some(end) => format!("{} file", end.to_string_lossy().to_uppercase()),
                None => "File".into(),
            },
        }
    }
}

/// The name a line of `/etc/passwd` or `/etc/group` gives `id`, else the number.
fn name_in(table: &str, id: u32) -> String {
    table
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            (fields.nth(1)?.parse() == Ok(id)).then(|| name.to_string())
        })
        .unwrap_or_else(|| id.to_string())
}

/// Looks at each item; one that cannot be seen is left out. Blocks: not for the
/// UI thread.
pub fn read(paths: &[PathBuf]) -> Vec<Entry> {
    let users = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let groups = fs::read_to_string("/etc/group").unwrap_or_default();
    paths
        .iter()
        .filter_map(|path| {
            let meta = fs::symlink_metadata(path).ok()?;
            let file_type = meta.file_type();
            let kind = if file_type.is_symlink() {
                Kind::Link
            } else if file_type.is_dir() {
                Kind::Folder
            } else if file_type.is_file() {
                Kind::File
            } else if file_type.is_fifo() {
                Kind::Other("Pipe")
            } else if file_type.is_socket() {
                Kind::Other("Socket")
            } else {
                Kind::Other("Device")
            };
            let created = meta.created().ok();
            Some(Entry {
                path: path.clone(),
                id: Identity::of(&meta),
                kind,
                mode: meta.mode() & 0o7777,
                uid: meta.uid(),
                size: meta.size(),
                on_disk: meta.blocks() * 512,
                modified: meta.mtime(),
                accessed: meta.atime(),
                created: created
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|since| since.as_secs() as i64),
                target: (kind == Kind::Link)
                    .then(|| fs::read_link(path).ok())
                    .flatten(),
                owner: name_in(&users, meta.uid()),
                group: name_in(&groups, meta.gid()),
            })
        })
        .collect()
}

/// What has been found inside the folders so far.
#[derive(Debug, Default)]
pub struct Tally {
    pub items: AtomicU64,
    pub bytes: AtomicU64,
    pub on_disk: AtomicU64,
    /// Folders that could not be read.
    pub unread: AtomicU64,
    pub done: AtomicBool,
    stop: AtomicBool,
}

/// Counts what is below `roots`, following no link and going into no folder
/// that another mount is on.
fn walk(roots: Vec<PathBuf>, mounts: &HashSet<PathBuf>, tally: &Tally) {
    // Mount points are told by their real paths.
    let mut folders: Vec<PathBuf> = roots
        .into_iter()
        .map(|root| fs::canonicalize(&root).unwrap_or(root))
        .collect();
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            tally.unread.fetch_add(1, SeqCst);
            continue;
        };
        for entry in entries {
            if tally.stop.load(SeqCst) {
                return;
            }
            // Of the entry itself, also where it is a link.
            let Ok((path, meta)) = entry.and_then(|entry| Ok((entry.path(), entry.metadata()?)))
            else {
                continue;
            };
            tally.items.fetch_add(1, SeqCst);
            if !meta.is_dir() {
                tally.bytes.fetch_add(meta.size(), SeqCst);
                tally.on_disk.fetch_add(meta.blocks() * 512, SeqCst);
            } else if !mounts.contains(&path) {
                tally.on_disk.fetch_add(meta.blocks() * 512, SeqCst);
                folders.push(path);
            }
        }
    }
    tally.done.store(true, SeqCst);
}

/// A count on a thread of its own, which stops when this is dropped.
#[derive(Debug)]
pub struct Counting(Arc<Tally>);

impl Counting {
    fn start(roots: Vec<PathBuf>) -> Counting {
        let tally = Arc::new(Tally::default());
        let shared = tally.clone();
        std::thread::spawn(move || {
            let table = fs::read("/proc/self/mountinfo").unwrap_or_default();
            let mounts = places::mounts(&table)
                .into_iter()
                .map(|(point, _)| point)
                .collect();
            walk(roots, &mounts, &shared);
        });
        Counting(tally)
    }
}

impl Drop for Counting {
    fn drop(&mut self) {
        self.0.stop.store(true, SeqCst);
    }
}

/// How a switch stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Switch {
    On,
    Off,
    /// Some of the items have it.
    Mixed,
}

/// What a press of Apply comes to.
#[derive(Debug, PartialEq)]
pub enum Press {
    Nothing,
    /// To be pressed again; this is what it means.
    Confirm,
    Apply {
        items: Vec<(PathBuf, Identity)>,
        add: u32,
        remove: u32,
    },
}

/// The panel for one selection.
#[derive(Debug)]
pub struct Panel {
    pub paths: Vec<PathBuf>,
    /// Who runs the program.
    me: u32,
    /// `None` until the first look is in.
    entries: Option<Vec<Entry>>,
    /// The bits of the switches that were touched.
    add: u32,
    remove: u32,
    confirm: bool,
    counting: Option<Counting>,
}

impl Panel {
    pub fn new(paths: Vec<PathBuf>, me: u32) -> Panel {
        Panel {
            paths,
            me,
            entries: None,
            add: 0,
            remove: 0,
            confirm: false,
            counting: None,
        }
    }

    pub fn entries(&self) -> Option<&[Entry]> {
        self.entries.as_deref()
    }

    /// Takes what `read` found. Folders are counted from the first look on;
    /// what was touched stays while the items are the same files.
    pub fn arrived(&mut self, entries: Vec<Entry>) {
        let files = |entries: &[Entry]| -> Vec<(PathBuf, u64)> {
            let files = entries.iter();
            files.map(|e| (e.path.clone(), e.id.inode)).collect()
        };
        match &self.entries {
            None => {
                let folders: Vec<PathBuf> = entries
                    .iter()
                    .filter(|entry| entry.kind == Kind::Folder)
                    .map(|entry| entry.path.clone())
                    .collect();
                if !folders.is_empty() {
                    self.counting = Some(Counting::start(folders));
                }
            }
            Some(old) if files(old) != files(&entries) => {
                (self.add, self.remove, self.confirm) = (0, 0, false);
            }
            Some(_) => {}
        }
        self.entries = Some(entries);
    }

    pub fn counting(&self) -> bool {
        self.counting
            .as_ref()
            .is_some_and(|counting| !counting.0.done.load(SeqCst))
    }

    /// Those a switch changes: a link has no mode of its own.
    fn targets(&self) -> impl Iterator<Item = &Entry> {
        let entries = self.entries.iter().flatten();
        entries.filter(|entry| entry.kind != Kind::Link)
    }

    /// Whether the switches are shown.
    pub fn switches(&self) -> bool {
        self.targets().next().is_some() && self.targets().all(|entry| entry.uid == self.me)
    }

    /// Why there are no switches, where there are none.
    pub fn refusal(&self) -> Option<String> {
        let entries = self.entries.as_ref()?;
        if let Some(other) = self.targets().find(|entry| entry.uid != self.me) {
            return Some(format!(
                "{} belongs to {}: only they can change its permissions",
                other.name(),
                other.owner
            ));
        }
        (!entries.is_empty() && self.targets().next().is_none())
            .then(|| "A link has no permissions of its own to change".into())
    }

    /// How the items have `bit`, whatever was touched.
    fn found(&self, bit: u32) -> Switch {
        let with = self.targets().filter(|entry| entry.mode & bit != 0).count();
        if with == 0 {
            Switch::Off
        } else if with == self.targets().count() {
            Switch::On
        } else {
            Switch::Mixed
        }
    }

    pub fn switch(&self, bit: u32) -> Switch {
        if self.add & bit != 0 {
            Switch::On
        } else if self.remove & bit != 0 {
            Switch::Off
        } else {
            self.found(bit)
        }
    }

    /// One press of a switch. It comes round to untouched again.
    pub fn touch(&mut self, bit: u32) {
        let bit = bit & 0o777;
        let found = self.found(bit);
        let (added, removed) = (self.add & bit != 0, self.remove & bit != 0);
        self.add &= !bit;
        self.remove &= !bit;
        self.confirm = false;
        match found {
            Switch::Off if !added => self.add |= bit,
            Switch::On if !removed => self.remove |= bit,
            Switch::Mixed if added => self.remove |= bit,
            Switch::Mixed if !removed => self.add |= bit,
            _ => {}
        }
    }

    /// Whether Apply would change anything.
    pub fn changed(&self) -> bool {
        self.switches()
            && self
                .targets()
                .any(|entry| (entry.mode & !self.remove) | self.add != entry.mode)
    }

    /// What the second press is asked for, once the first was made.
    pub fn warning(&self) -> Option<String> {
        if !self.confirm {
            return None;
        }
        let shut: Vec<&Entry> = self.shut_out().collect();
        let what = match shut[..] {
            [one] => one.name(),
            _ => format!("{} folders", group(shut.len())),
        };
        Some(format!(
            "This takes away your own right to enter {what}: nothing inside can be opened \
             until you give it back. Press again to do it."
        ))
    }

    /// The folders their owner could not enter any more.
    fn shut_out(&self) -> impl Iterator<Item = &Entry> {
        let removed = self.remove & OWNER_ENTER;
        self.targets()
            .filter(move |entry| entry.kind == Kind::Folder && entry.mode & removed != 0)
    }

    pub fn press(&mut self) -> Press {
        if !self.changed() {
            return Press::Nothing;
        }
        if !self.confirm && self.shut_out().next().is_some() {
            self.confirm = true;
            return Press::Confirm;
        }
        // The deepest first, while the folders above still let it be reached.
        let mut items: Vec<(PathBuf, Identity)> = self
            .targets()
            .map(|entry| (entry.path.clone(), entry.id))
            .collect();
        items.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
        let (add, remove) = (self.add, self.remove);
        (self.add, self.remove, self.confirm) = (0, 0, false);
        Press::Apply { items, add, remove }
    }

    pub fn title(&self) -> String {
        match self.entries.as_deref() {
            Some([one]) => one.name(),
            _ if self.paths.is_empty() => "Nothing is selected".into(),
            Some([]) => "Not there any more".into(),
            None => "Looking".into(),
            Some(all) => format!("{} items", group(all.len())),
        }
    }

    /// The lines of the panel, name and value. `when` writes a time.
    pub fn facts(&self, when: impl Fn(i64) -> String) -> Vec<(&'static str, String)> {
        let Some(entries) = &self.entries else {
            return Vec::new();
        };
        let tally = self.counting.as_ref().map(|counting| &counting.0);
        let load = |count: fn(&Tally) -> &AtomicU64| tally.map_or(0, |t| count(t).load(SeqCst));
        let going = if self.counting() {
            ", still counting"
        } else {
            ""
        };
        let unread = match load(|t| &t.unread) {
            0 => String::new(),
            1 => ", 1 folder could not be read".into(),
            count => format!(", {count} folders could not be read"),
        };
        // Folders are told by what is in them, not by their own size.
        let files = || entries.iter().filter(|entry| entry.kind != Kind::Folder);
        let size = files().map(|entry| entry.size).sum::<u64>() + load(|t| &t.bytes);
        let size = format!("{}{going}{unread}", format_size(size));
        let [one] = &entries[..] else {
            if entries.is_empty() {
                return Vec::new();
            }
            return vec![("Count", group(entries.len())), ("Total size", size)];
        };
        let mut facts = vec![
            ("Name", one.name()),
            ("Kind", one.kind_text()),
            ("Path", one.path.display().to_string()),
        ];
        if one.kind == Kind::Folder {
            let items = group(load(|t| &t.items) as usize);
            facts.push(("Items inside", format!("{items}{going}")));
        }
        facts.push(("Size", size));
        let on_disk = one.on_disk + load(|t| &t.on_disk);
        facts.push(("Size on disk", format!("{}{going}", format_size(on_disk))));
        facts.push(("Changed", when(one.modified)));
        facts.push(("Last read", when(one.accessed)));
        facts.extend(one.created.map(|created| ("Created", when(created))));
        facts.push(("Owner", one.owner.clone()));
        facts.push(("Group", one.group.clone()));
        facts.push(("Mode", format!("{} ({:03o})", words(one.mode), one.mode)));
        facts.extend(
            one.target
                .as_ref()
                .map(|target| ("Link to", target.display().to_string())),
        );
        facts
    }
}

/// A mode as words.
pub fn words(mode: u32) -> String {
    let who = [("owner", 6), ("group", 3), ("others", 0)];
    let mut all: Vec<String> = who
        .iter()
        .map(|&(who, shift)| {
            let may: Vec<&str> = [(4, "read"), (2, "write"), (1, "run")]
                .iter()
                .filter(|(bit, _)| (mode >> shift) & bit != 0)
                .map(|&(_, word)| word)
                .collect();
            let may = if may.is_empty() {
                "nothing".into()
            } else {
                may.join(", ")
            };
            format!("{who}: {may}")
        })
        .collect();
    let special = [(0o4000, "setuid"), (0o2000, "setgid"), (0o1000, "sticky")];
    let special = special.iter().filter(|(bit, _)| mode & bit != 0);
    all.extend(special.map(|&(_, word)| word.to_string()));
    all.join("; ")
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;

    fn entry_of<'a>(panel: &'a Panel, path: &Path) -> &'a Entry {
        let mut entries = panel.entries().unwrap().iter();
        entries.find(|entry| entry.path == path).unwrap()
    }

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dir(name: &str) -> Dir {
        let id = std::process::id();
        let path = std::env::temp_dir().join(format!("spine-props-{id}-{name}"));
        fs::create_dir_all(&path).unwrap();
        Dir(fs::canonicalize(path).unwrap())
    }

    fn file(path: &Path, mode: u32, text: &str) -> PathBuf {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        path.into()
    }

    fn me() -> u32 {
        fs::metadata("/proc/self").unwrap().uid()
    }

    fn panel(paths: Vec<PathBuf>, me: u32) -> Panel {
        let mut panel = Panel::new(paths.clone(), me);
        panel.arrived(read(&paths));
        panel
    }

    fn counted(panel: &Panel) {
        let start = Instant::now();
        while panel.counting() {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn fact(panel: &Panel, name: &str) -> String {
        let facts = panel.facts(|seconds| seconds.to_string());
        facts.into_iter().find(|f| f.0 == name).unwrap().1
    }

    #[test]
    fn props_one_file_tells_its_facts() {
        let dir = dir("one");
        let a = file(&dir.0.join("a.txt"), 0o640, "hello");
        let panel = panel(vec![a.clone()], me());
        assert_eq!(panel.title(), "a.txt");
        assert_eq!(fact(&panel, "Kind"), "TXT file");
        assert_eq!(fact(&panel, "Path"), a.display().to_string());
        assert_eq!(fact(&panel, "Size"), format_size(5));
        assert_eq!(
            fact(&panel, "Mode"),
            "owner: read, write; group: read; others: nothing (640)"
        );
        assert_eq!(entry_of(&panel, &a).owner, fact(&panel, "Owner"));
        assert!(panel.switches() && !panel.changed());
    }

    #[test]
    fn props_names_come_from_the_table_and_else_the_number() {
        let table = "root:x:0:0::/root:/bin/sh\nben:x:1000:1000::/home/ben:/bin/sh\n";
        assert_eq!(name_in(table, 1000), "ben");
        assert_eq!(name_in(table, 7), "7");
    }

    #[test]
    fn props_a_folder_counts_inside_without_following_links() {
        let dir = dir("folder");
        let (root, outside) = (dir.0.join("root"), dir.0.join("outside"));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        file(&outside.join("big"), 0o644, &"x".repeat(1000));
        file(&root.join("sub/a"), 0o644, "abc");
        symlink(&outside, root.join("way-out")).unwrap();
        let panel = panel(vec![root], me());
        counted(&panel);
        // sub, sub/a and the link itself.
        assert_eq!(fact(&panel, "Items inside"), "3");
        let link = outside.as_os_str().len() as u64;
        assert_eq!(fact(&panel, "Size"), format_size(3 + link));
    }

    #[test]
    fn props_a_folder_count_leaves_other_mounts_alone() {
        let dir = dir("mount");
        fs::create_dir_all(dir.0.join("other")).unwrap();
        file(&dir.0.join("other/a"), 0o644, "abc");
        let tally = Tally::default();
        let mounts = HashSet::from([dir.0.join("other")]);
        walk(vec![dir.0.clone()], &mounts, &tally);
        assert_eq!(tally.items.load(SeqCst), 1);
        assert_eq!(tally.bytes.load(SeqCst), 0);
    }

    #[test]
    fn props_a_folder_count_stops_when_closed() {
        let dir = dir("stop");
        file(&dir.0.join("a"), 0o644, "a");
        let panel = panel(vec![dir.0.clone()], me());
        let tally = panel.counting.as_ref().unwrap().0.clone();
        drop(panel);
        assert!(tally.stop.load(SeqCst));
        let stopped = Tally::default();
        stopped.stop.store(true, SeqCst);
        walk(vec![dir.0.clone()], &HashSet::new(), &stopped);
        assert_eq!(stopped.items.load(SeqCst), 0);
        assert!(!stopped.done.load(SeqCst));
    }

    #[test]
    fn props_several_items_show_count_size_and_what_differs() {
        let dir = dir("several");
        let a = file(&dir.0.join("a"), 0o600, "aa");
        let b = file(&dir.0.join("b"), 0o644, "b");
        let mut panel = panel(vec![a.clone(), b.clone()], me());
        assert_eq!(panel.title(), "2 items");
        assert_eq!(fact(&panel, "Count"), "2");
        assert_eq!(fact(&panel, "Total size"), format_size(3));
        assert_eq!(panel.switch(0o400), Switch::On);
        assert_eq!(panel.switch(0o040), Switch::Mixed);
        assert_eq!(panel.switch(0o100), Switch::Off);
        // On, off and untouched again.
        panel.touch(0o040);
        assert_eq!(panel.switch(0o040), Switch::On);
        panel.touch(0o040);
        assert_eq!(panel.switch(0o040), Switch::Off);
        panel.touch(0o040);
        assert_eq!(panel.switch(0o040), Switch::Mixed);
        assert!(!panel.changed());
        assert_eq!(panel.press(), Press::Nothing);
        // Only what was touched is asked for.
        panel.touch(0o100);
        let Press::Apply { items, add, remove } = panel.press() else {
            panic!("nothing to apply");
        };
        assert_eq!((items.len(), add, remove), (2, 0o100, 0));
        assert!(!panel.changed());
    }

    #[test]
    fn props_one_who_is_not_the_owner_gets_no_switches() {
        let dir = dir("owner");
        let a = file(&dir.0.join("a"), 0o644, "a");
        let mut panel = panel(vec![a.clone()], me() + 1);
        assert!(!panel.switches());
        let owner = entry_of(&panel, &a).owner.clone();
        assert_eq!(
            panel.refusal().unwrap(),
            format!("a belongs to {owner}: only they can change its permissions")
        );
        panel.touch(0o100);
        assert_eq!(panel.press(), Press::Nothing);
    }

    #[test]
    fn props_a_link_shows_its_target_and_has_no_switches() {
        let dir = dir("link");
        let link = dir.0.join("link");
        symlink("nowhere", &link).unwrap();
        let panel = panel(vec![link], me());
        assert_eq!(fact(&panel, "Link to"), "nowhere");
        assert!(!panel.switches());
        assert!(panel.refusal().is_some());
    }

    #[test]
    fn props_shutting_oneself_out_of_a_folder_asks_twice() {
        let dir = dir("shut");
        let folder = dir.0.join("d");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, Permissions::from_mode(0o755)).unwrap();
        let mut panel = panel(vec![folder], me());
        panel.touch(OWNER_ENTER);
        assert_eq!(panel.warning(), None);
        assert_eq!(panel.press(), Press::Confirm);
        assert!(panel.warning().unwrap().contains("right to enter d"));
        assert!(matches!(panel.press(), Press::Apply { remove: 0o100, .. }));
        // A touch in between asks anew.
        panel.touch(OWNER_ENTER);
        panel.press();
        panel.touch(0o004);
        assert_eq!(panel.press(), Press::Confirm);
    }

    #[test]
    fn props_special_bits_are_told_in_words() {
        assert_eq!(
            words(0o7000),
            "owner: nothing; group: nothing; others: nothing; setuid; setgid; sticky"
        );
    }
}
