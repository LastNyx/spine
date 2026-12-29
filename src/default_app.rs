//! Spine as the program folders open in: asked and set with `xdg-mime`, with
//! the one before kept, the menu entry made fit for it, and what Spine is then
//! started with. No GPUI types; all of it blocks, so call it off the UI thread.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use crate::open::{self, System};
use crate::update::{self, Program};

const KIND: &str = "inode/directory";
/// The menu entry of Spine.
const OURS: &str = "spine.desktop";
/// The file of the state folder with the entry that had folders before.
/// `install.sh --remove` reads it too.
const KEPT: &str = "folders-before";
/// How long one press, or one look, has.
const LIMIT: Duration = Duration::from_secs(5);
const LOOK: Duration = Duration::from_millis(10);
/// The most that is kept of what `xdg-mime` answers.
const ANSWER: u64 = 4096;

const TOO_SLOW: &str = "Asking the system took too long";
const NEEDS_INSTALLED: &str = "This needs an installed Spine";
const NOT_TAKEN: &str = "The system did not take it";
const NOT_OURS: &str = "The menu entry is not this Spine's, so nothing was changed";
const NOT_WRITABLE: &str = "The menu entry cannot be written, so nothing was changed";
const NOT_SEEN: &str = "The desktop does not use the menu entry of this Spine; nothing was changed";
const UNREADABLE_PATH: &str =
    "The system cannot start a Spine whose path has spaces or signs; nothing was changed";
const GONE: &str = "The program from before is not there. Choose another in the system settings";

/// What Spine can say about folders.
#[derive(Clone, Debug, PartialEq)]
pub enum Folders {
    NotInstalled,
    /// Another program has them, or none.
    Other(Option<String>),
    /// Spine has them; the name of the one before, if it can be given back.
    Ours(Option<String>),
}

/// Where the default is asked and set: this PC's, or a test's.
pub struct Desktop {
    /// `xdg-mime` and what goes before its arguments.
    mime: Vec<OsString>,
    /// `update-desktop-database`, or nothing where there is none.
    update: Vec<OsString>,
    /// `XDG_DATA_HOME`, then `XDG_DATA_DIRS`.
    data: Vec<PathBuf>,
    language: String,
    state: PathBuf,
    /// The running program, if `install.sh` put it there.
    program: Option<PathBuf>,
    limit: Duration,
}

static STARTED: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Notes which file is running. For the start: after an update has taken its
/// place, the system no longer says.
pub fn default_app_remember() {
    STARTED.get_or_init(|| std::env::current_exe().ok());
}

/// `None` if there is no home folder.
pub fn default_app_here() -> Option<Desktop> {
    default_app_remember();
    let system = System::here();
    let updater = Path::new("/usr/bin/update-desktop-database");
    Some(Desktop {
        mime: vec!["/usr/bin/xdg-mime".into()],
        update: updater
            .is_file()
            .then(|| updater.into())
            .into_iter()
            .collect(),
        data: system.data,
        language: system.language,
        state: update::state_folder()?,
        program: STARTED
            .get()
            .cloned()
            .flatten()
            .filter(|path| Program::installed(path).is_some()),
        limit: LIMIT,
    })
}

/// What is so now.
pub fn default_app_look(desktop: &Desktop) -> Result<Folders, String> {
    if desktop.program.is_none() {
        return Ok(Folders::NotInstalled);
    }
    let current = desktop.current(Instant::now() + desktop.limit)?;
    Ok(desktop.folders(current))
}

/// "Open folders in Spine". Answers what is read back.
pub fn default_app_take(desktop: &Desktop) -> Result<Folders, String> {
    let program = desktop.program.as_deref().ok_or(NEEDS_INSTALLED)?;
    let deadline = Instant::now() + desktop.limit;
    let before = desktop.current(deadline)?;
    desktop.repair(program, deadline)?;
    if before.as_deref() != Some(OURS) {
        desktop
            .keep(before.as_deref())
            .map_err(|e| format!("The program from before could not be noted: {e}"))?;
    }
    desktop.set(OURS, deadline)
}

/// "Use ... again".
pub fn default_app_give_back(desktop: &Desktop) -> Result<Folders, String> {
    let deadline = Instant::now() + desktop.limit;
    let current = desktop.current(deadline)?;
    // Changed elsewhere in the meantime: that stays.
    if current.as_deref() != Some(OURS) {
        return Ok(desktop.folders(current));
    }
    let before = desktop.kept().ok_or(GONE)?;
    desktop.set(&before, deadline)
}

/// Whether `id` can be the name of a menu entry, and no option.
fn is_id(id: &str) -> bool {
    id.ends_with(".desktop")
        && !id.starts_with('-')
        && !id.contains('/')
        && !id.contains(char::is_control)
}

impl Desktop {
    /// Runs `command` with `args` until `deadline` and answers its output.
    fn run(
        &self,
        command: &[OsString],
        args: &[&OsStr],
        deadline: Instant,
    ) -> Result<String, String> {
        let (program, first) = command.split_first().ok_or("no program to run")?;
        let name = Path::new(program).display();
        let error = |e: io::Error| format!("{name}: {e}");
        // A file in memory: what the program starts may hold on to a pipe.
        let mut answer = open::memory_file(ANSWER).map_err(error)?;
        let mut child = Command::new(program)
            .args(first)
            .args(args)
            .stdin(Stdio::null())
            .stdout(answer.try_clone().map_err(error)?)
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(error)?;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(error)? {
                break status;
            }
            if Instant::now() >= deadline {
                // `xdg-mime` is a script: what it started goes with it.
                let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
                thread::spawn(move || child.wait());
                return Err(TOO_SLOW.into());
            }
            thread::sleep(LOOK);
        };
        if !status.success() {
            return Err(format!("{name}: {status}"));
        }
        let mut bytes = Vec::new();
        answer.rewind().map_err(error)?;
        answer.read_to_end(&mut bytes).map_err(error)?;
        let written = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
        Ok(String::from_utf8_lossy(written).into_owned())
    }

    /// The entry that has folders.
    fn current(&self, deadline: Instant) -> Result<Option<String>, String> {
        let args = ["query", "default", KIND].map(OsStr::new);
        let answer = self.run(&self.mime, &args, deadline)?;
        let first = answer.lines().map(str::trim).find(|line| !line.is_empty());
        Ok(first.filter(|id| is_id(id)).map(str::to_string))
    }

    /// Sets `id`, and believes only what is read back.
    fn set(&self, id: &str, deadline: Instant) -> Result<Folders, String> {
        let args = ["default", id, KIND].map(OsStr::new);
        let set = self.run(&self.mime, &args, deadline);
        let now = self.current(deadline)?;
        if now.as_deref() != Some(id) {
            return Err(set.err().unwrap_or_else(|| NOT_TAKEN.into()));
        }
        Ok(self.folders(now))
    }

    fn folders(&self, current: Option<String>) -> Folders {
        match current {
            Some(id) if id == OURS => Folders::Ours(self.kept().map(|id| self.name(&id))),
            current => Folders::Other(current.map(|id| self.name(&id))),
        }
    }

    fn entry(&self, id: &str) -> Option<PathBuf> {
        self.data
            .iter()
            .find_map(|folder| open::desktop_file(&folder.join("applications"), id))
    }

    /// The name of the program of `id`, or else the name of its entry.
    fn name(&self, id: &str) -> String {
        self.entry(id)
            .and_then(|path| open::read_settings(&path))
            .and_then(|text| {
                // A program kept out of the menus has its name all the same.
                let shown: Vec<&str> = text
                    .lines()
                    .filter(|line| !line.starts_with("NoDisplay"))
                    .collect();
                open::shown_name(&shown.join("\n"), &self.language)
            })
            .unwrap_or_else(|| id.trim_end_matches(".desktop").to_string())
    }

    /// The kept entry, if it is still installed.
    fn kept(&self) -> Option<String> {
        let text = open::read_settings(&self.state.join(KEPT))?;
        let id = text.trim();
        (is_id(id) && id != OURS && self.entry(id).is_some()).then(|| id.to_string())
    }

    fn keep(&self, before: Option<&str>) -> io::Result<()> {
        let file = self.state.join(KEPT);
        match before {
            Some(id) => crate::theme::write_word(&file, &format!("{id}\n")),
            // Nothing had folders: an older note would give them to the wrong one.
            None => match fs::remove_file(file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// Writes what the menu entry beside `program` lacks. An update replaces
    /// only the program, so the entry may be that of an older Spine.
    fn repair(&self, program: &Path, deadline: Instant) -> Result<(), String> {
        let prefix = program.parent().and_then(Path::parent).ok_or(NOT_OURS)?;
        let folder = prefix.join("share/applications");
        let file = folder.join(OURS);
        let found = fs::symlink_metadata(&file).map_err(|_| NOT_OURS)?;
        if !found.is_file() {
            return Err(NOT_OURS.into());
        }
        let text = fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let fixed = repaired(&text, program).ok_or(NOT_OURS)?;
        // `xdg-mime` does not take the quotes off a program path, and so does
        // not see an entry that needs them.
        if program.to_str().is_none_or(needs_quotes) {
            return Err(UNREADABLE_PATH.into());
        }
        let same = |a: &Path, b: &Path| matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b);
        if !self.entry(OURS).is_some_and(|seen| same(&seen, &file)) {
            return Err(NOT_SEEN.into());
        }
        if fixed == text {
            return Ok(());
        }
        let writable = |path: &Path| rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok();
        if !writable(&file) || !writable(&folder) {
            return Err(NOT_WRITABLE.into());
        }
        let new = folder.join(format!(".{OURS}.new-{}", std::process::id()));
        let written = fs::File::create_new(&new)
            .and_then(|mut made| {
                made.write_all(fixed.as_bytes())?;
                made.set_permissions(fs::Permissions::from_mode(found.permissions().mode()))
            })
            .and_then(|()| fs::rename(&new, &file));
        if let Err(error) = written {
            let _ = fs::remove_file(&new);
            log::warn!("{}: {error}", file.display());
            return Err(NOT_WRITABLE.into());
        }
        if !self.update.is_empty()
            && let Err(error) = self.run(&self.update, &[folder.as_os_str()], deadline)
        {
            log::warn!("default program: {error}");
        }
        Ok(())
    }
}

/// Whether a program path has to be quoted on an `Exec` line.
fn needs_quotes(path: &str) -> bool {
    path.contains(|c: char| c.is_whitespace() || "\"'\\><~|&;$*?#()`".contains(c))
}

/// A string value of a desktop file, without its escapes.
fn unescaped(value: &str) -> String {
    let mut plain = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            plain.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => plain.push(' '),
            Some('n') => plain.push('\n'),
            Some('t') => plain.push('\t'),
            Some('r') => plain.push('\r'),
            Some(other) => plain.push(other),
            None => plain.push('\\'),
        }
    }
    plain
}

/// The program of an `Exec` value, and what follows it.
fn split_exec(command: &str) -> Option<(String, &str)> {
    let Some(quoted) = command.strip_prefix('"') else {
        let end = command.find(' ').unwrap_or(command.len());
        return Some((command[..end].to_string(), &command[end..]));
    };
    let mut program = String::new();
    let mut chars = quoted.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((program, &quoted[at + 1..])),
            '\\' => program.push(chars.next()?.1),
            _ => program.push(c),
        }
    }
    None
}

/// The entry `text` with `%U` and the kind of folders, its other lines kept.
/// `None` if its `Exec` does not start `program`.
fn repaired(text: &str, program: &Path) -> Option<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
    let (mut exec, mut kinds, mut inside) = (None, None, false);
    for (ix, line) in lines.iter().enumerate() {
        let line = line.trim_end();
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
        } else if inside && let Some((key, _)) = line.split_once('=') {
            match key.trim_end() {
                "Exec" => exec = Some(ix),
                "MimeType" => kinds = Some(ix),
                _ => {}
            }
        }
    }
    let exec = exec?;
    let ending = |line: &str| line[line.trim_end_matches(['\n', '\r']).len()..].to_string();

    let value = lines[exec].split_once('=')?.1.trim();
    let command = unescaped(value);
    let (started, rest) = split_exec(&command)?;
    let started = Path::new(&started);
    if fs::canonicalize(started).ok()? != fs::canonicalize(program).ok()? {
        return None;
    }
    let path = started.to_str()?;
    let unquoted = !command.starts_with('"');
    let takes = rest.split_whitespace().any(|word| word == "%U");
    // A path that needs quotes is refused by the caller.
    if !needs_quotes(path) && !(unquoted && takes) {
        let mut words: Vec<&str> = rest
            .split_whitespace()
            .filter(|word| !matches!(*word, "%f" | "%F" | "%u" | "%U"))
            .collect();
        words.push("%U");
        let args = words.join(" ").replace('\\', "\\\\");
        let end = ending(&lines[exec]);
        lines[exec] = format!("Exec={path} {args}{end}");
    }

    match kinds {
        Some(ix) => {
            let line = lines[ix].trim_end_matches(['\n', '\r']);
            let value = line.split_once('=')?.1.trim();
            if !value.split(';').any(|kind| kind == KIND) {
                let joint = if value.is_empty() || value.ends_with(';') {
                    ""
                } else {
                    ";"
                };
                let end = ending(&lines[ix]);
                lines[ix] = format!("MimeType={value}{joint}{KIND};{end}");
            }
        }
        None => {
            if !lines[exec].ends_with('\n') {
                lines[exec].push('\n');
            }
            lines.insert(exec + 1, format!("MimeType={KIND};\n"));
        }
    }
    Some(lines.concat())
}

/// A folder to show in a tab, with the name to select in it.
#[derive(Debug, PartialEq)]
pub struct Opened {
    pub folder: PathBuf,
    pub select: Option<OsString>,
}

/// What Spine was started with: a tab for each.
#[derive(Debug, Default, PartialEq)]
pub struct Start {
    pub tabs: Vec<Opened>,
    /// Something was neither a file nor a folder of this PC.
    pub refused: bool,
}

pub const NOT_HERE: &str = "Spine opens only files and folders of this PC";

/// Reads paths and `file://` addresses. If there are arguments and none of
/// them is either, the home folder is shown.
pub fn default_app_start(given: &[OsString], home: &Path) -> Start {
    let mut start = Start::default();
    for argument in given.iter().filter(|argument| !argument.is_empty()) {
        match local_path(argument) {
            Some(path) => start.tabs.push(opened(path)),
            None => start.refused = true,
        }
    }
    if start.refused && start.tabs.is_empty() {
        start.tabs.push(Opened {
            folder: home.to_path_buf(),
            select: None,
        });
    }
    start
}

/// A folder is shown; anything else that is there is selected in its folder.
/// What is not there is shown as it is, and the list says so.
fn opened(path: PathBuf) -> Opened {
    let path = std::path::absolute(&path).unwrap_or(path);
    if !path.is_dir()
        && path.symlink_metadata().is_ok()
        && let (Some(folder), Some(name)) = (path.parent(), path.file_name())
    {
        return Opened {
            folder: folder.to_path_buf(),
            select: Some(name.to_os_string()),
        };
    }
    Opened {
        folder: path,
        select: None,
    }
}

/// The path `argument` names, if it is one of this PC.
fn local_path(argument: &OsStr) -> Option<PathBuf> {
    let bytes = argument.as_bytes();
    let scheme = bytes.iter().position(|&b| b == b':').filter(|&end| {
        end > 1
            && bytes[0].is_ascii_alphabetic()
            && bytes[..end]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(b))
    });
    let Some(end) = scheme else {
        return Some(argument.into());
    };
    if !bytes[..end].eq_ignore_ascii_case(b"file") {
        // A file may well have a colon in its name.
        let there = Path::new(argument).symlink_metadata().is_ok();
        return there.then(|| argument.into());
    }
    let mut rest = &bytes[end + 1..];
    if let Some(after) = rest.strip_prefix(b"//") {
        let slash = after.iter().position(|&b| b == b'/')?;
        let host = &after[..slash];
        if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
            return None;
        }
        rest = &after[slash..];
    }
    if !rest.starts_with(b"/") {
        return None;
    }
    let decoded = percent_decoded(rest);
    (!decoded.contains(&0)).then(|| OsString::from_vec(decoded).into())
}

/// `%XX` as the byte it names; a `%` with no two digits after it stays.
fn percent_decoded(bytes: &[u8]) -> Vec<u8> {
    let digit = |b: u8| (b as char).to_digit(16);
    let mut plain = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(&[high, low]) = bytes.get(at + 1..at + 3)
            && let (Some(high), Some(low)) = (digit(high), digit(low))
        {
            plain.push((high * 16 + low) as u8);
            at += 3;
        } else {
            plain.push(bytes[at]);
            at += 1;
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;

    /// Keeps the default in a file beside itself. Run through `sh`, so no
    /// freshly written file is executed. Never the real `xdg-mime`.
    const MIME: &str = r#"here=${0%/*}
case "$1" in
query) if [ -f "$here/default" ]; then cat "$here/default"; fi ;;
default) if [ ! -e "$here/refuse" ]; then printf '%s\n' "$2" > "$here/default"; fi ;;
esac
"#;
    const UPDATE: &str = "printf '%s' \"$1\" > \"${0%/*}/updated\"\n";
    const DOLPHIN: &str = "org.kde.dolphin.desktop";

    struct World {
        temp: Temp,
        desktop: Desktop,
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    impl World {
        /// An installed Spine with the menu entry of 0.1.1, and Dolphin.
        fn new(label: &str) -> World {
            let temp = Temp::new(&format!("default-app-{label}"));
            let at = |name: &str| temp.0.join(name);
            write(&at("mime.sh"), MIME);
            write(&at("update.sh"), UPDATE);
            write(&at("default"), &format!("{DOLPHIN}\n"));
            write(&at("local/bin/spine"), "spine");
            write(
                &at("system/applications/org.kde.dolphin.desktop"),
                "[Desktop Entry]\nName=Dolphin\nExec=dolphin %u\n",
            );
            let program = at("local/bin/spine");
            let run = |script: &str| vec!["/bin/sh".into(), at(script).into_os_string()];
            let desktop = Desktop {
                mime: run("mime.sh"),
                update: run("update.sh"),
                data: vec![at("local/share"), at("system")],
                language: String::new(),
                state: at("state"),
                program: Some(program.clone()),
                limit: Duration::from_secs(20),
            };
            let world = World { temp, desktop };
            world.entry(&format!(
                "[Desktop Entry]\nName=Spine\nExec=\"{}\"\nIcon=spine\n",
                program.display()
            ));
            world
        }

        fn at(&self, name: &str) -> PathBuf {
            self.temp.0.join(name)
        }

        fn entry(&self, text: &str) {
            write(&self.at("local/share/applications/spine.desktop"), text);
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.at(name)).unwrap()
        }

        fn entry_now(&self) -> String {
            self.read("local/share/applications/spine.desktop")
        }
    }

    fn dolphin() -> Option<String> {
        Some("Dolphin".into())
    }

    #[test]
    fn default_app_is_set_read_back_and_given_back() {
        let world = World::new("set");
        let desktop = &world.desktop;
        assert_eq!(default_app_look(desktop), Ok(Folders::Other(dolphin())));
        // Looking changes nothing.
        assert!(!world.entry_now().contains("MimeType"));
        assert_eq!(default_app_take(desktop), Ok(Folders::Ours(dolphin())));
        assert_eq!(world.read("default"), "spine.desktop\n");
        assert_eq!(world.read("state/folders-before").trim(), DOLPHIN);
        // Pressed again, the one before stays.
        assert_eq!(default_app_take(desktop), Ok(Folders::Ours(dolphin())));
        assert_eq!(world.read("state/folders-before").trim(), DOLPHIN);
        assert_eq!(
            default_app_give_back(desktop),
            Ok(Folders::Other(dolphin()))
        );
        assert_eq!(world.read("default"), format!("{DOLPHIN}\n"));
    }

    #[test]
    fn default_app_refused_is_not_shown_as_set() {
        let world = World::new("refused");
        write(&world.at("refuse"), "");
        assert_eq!(default_app_take(&world.desktop), Err(NOT_TAKEN.into()));
        assert_eq!(
            default_app_look(&world.desktop),
            Ok(Folders::Other(dolphin()))
        );
    }

    #[test]
    fn default_app_previous_gone_is_not_offered() {
        let world = World::new("gone");
        default_app_take(&world.desktop).unwrap();
        fs::remove_file(world.at("system/applications/org.kde.dolphin.desktop")).unwrap();
        assert_eq!(default_app_look(&world.desktop), Ok(Folders::Ours(None)));
        assert_eq!(default_app_give_back(&world.desktop), Err(GONE.into()));
        assert_eq!(world.read("default"), "spine.desktop\n");
    }

    #[test]
    fn default_app_nothing_before_drops_an_older_note() {
        let world = World::new("nothing");
        write(&world.at("state/folders-before"), DOLPHIN);
        fs::remove_file(world.at("default")).unwrap();
        assert_eq!(default_app_take(&world.desktop), Ok(Folders::Ours(None)));
        assert!(!world.at("state/folders-before").exists());
    }

    #[test]
    fn default_app_old_entry_is_repaired_and_keeps_its_lines() {
        let world = World::new("repair");
        let program = world.at("local/bin/spine");
        world.entry(&format!(
            "# mine\n[Desktop Entry]\nName=My Spine\nExec=\"{}\"\nMimeType=text/x-a\n\
             [Desktop Action x]\nExec=other\n",
            program.display()
        ));
        default_app_take(&world.desktop).unwrap();
        assert_eq!(
            world.entry_now(),
            format!(
                "# mine\n[Desktop Entry]\nName=My Spine\nExec={} %U\n\
                 MimeType=text/x-a;inode/directory;\n[Desktop Action x]\nExec=other\n",
                program.display()
            )
        );
        let applications = world.at("local/share/applications");
        assert_eq!(world.read("updated"), applications.to_str().unwrap());
        assert_eq!(fs::read_dir(applications).unwrap().count(), 1);
        // A good one is left, and the database with it.
        fs::remove_file(world.at("updated")).unwrap();
        default_app_take(&world.desktop).unwrap();
        assert!(!world.at("updated").exists());
    }

    #[test]
    fn default_app_button_adds_the_line_install_leaves_out() {
        let world = World::new("line");
        let program = world.at("local/bin/spine");
        // The entry as `install.sh` writes it.
        let installed = include_str!("../packaging/spine.desktop")
            .replace("Exec=spine %U", &format!("Exec={} %U", program.display()));
        assert!(!installed.contains("MimeType"));
        world.entry(&installed);
        default_app_take(&world.desktop).unwrap();
        assert_eq!(
            world.entry_now(),
            installed.replace("%U\n", "%U\nMimeType=inode/directory;\n")
        );
    }

    #[test]
    fn default_app_foreign_entry_is_untouched() {
        let world = World::new("foreign");
        let foreign = "[Desktop Entry]\nName=Spine\nExec=/usr/bin/true\n";
        world.entry(foreign);
        assert_eq!(default_app_take(&world.desktop), Err(NOT_OURS.into()));
        assert_eq!(world.entry_now(), foreign);
        assert_eq!(world.read("default"), format!("{DOLPHIN}\n"));
        assert!(!world.at("state/folders-before").exists());
    }

    #[test]
    fn default_app_entry_the_desktop_does_not_use_is_untouched() {
        let mut world = World::new("unseen");
        world.desktop.data.remove(0);
        let before = world.entry_now();
        assert_eq!(default_app_take(&world.desktop), Err(NOT_SEEN.into()));
        assert_eq!(world.entry_now(), before);
    }

    #[test]
    fn default_app_needs_an_installed_spine() {
        let mut world = World::new("not-installed");
        world.desktop.program = None;
        assert_eq!(default_app_look(&world.desktop), Ok(Folders::NotInstalled));
        assert_eq!(
            default_app_take(&world.desktop),
            Err(NEEDS_INSTALLED.into())
        );
        assert_eq!(world.read("default"), format!("{DOLPHIN}\n"));
    }

    #[test]
    fn default_app_gives_up_on_a_system_that_does_not_answer() {
        let mut world = World::new("slow");
        write(&world.at("mime.sh"), "sleep 20\n");
        world.desktop.limit = Duration::from_millis(200);
        let started = Instant::now();
        assert_eq!(default_app_look(&world.desktop), Err(TOO_SLOW.into()));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn default_app_path_that_needs_quotes() {
        assert!(!needs_quotes("/home/jürgen/.local/bin/spine"));
        for path in ["/a b/spine", "/a$/spine", "/a'/spine", "/a(1)/spine"] {
            assert!(needs_quotes(path), "{path}");
        }
    }

    #[test]
    fn default_app_addresses_are_decoded() {
        let path = |text: &str| local_path(OsStr::new(text));
        for (given, wanted) in [
            ("file:///srv/a%20b", "/srv/a b"),
            ("file://localhost/srv/100%25", "/srv/100%"),
            ("file:/srv/%C3%BC%23%3F", "/srv/ü#?"),
            ("file:///srv/ü%zz%2", "/srv/ü%zz%2"),
            ("/srv/a%20b", "/srv/a%20b"),
        ] {
            assert_eq!(path(given), Some(wanted.into()), "{given}");
        }
        for bad in [
            "trash:///",
            "smb://pc/share",
            "file://pc/share",
            "file:relative",
            "file:///a%00b",
        ] {
            assert_eq!(path(bad), None, "{bad}");
        }
    }

    #[test]
    fn default_app_opens_a_tab_each_and_selects_files() {
        let temp = Temp::new("default-app-start");
        let folder = temp.0.join("a b");
        write(&folder.join("100% ü.txt"), "words");
        let home = Path::new("/home/someone");
        let mut address = OsString::from("file://");
        address.push(temp.0.join("a%20b/100%25%20%C3%BC.txt"));
        let start = default_app_start(&[folder.clone().into(), address, "trash:/".into()], home);
        let tab = |select: Option<&str>| Opened {
            folder: folder.clone(),
            select: select.map(OsString::from),
        };
        assert_eq!(start.tabs, [tab(None), tab(Some("100% ü.txt"))]);
        assert!(start.refused);
        let start = default_app_start(&["smb://pc/x".into()], home);
        assert_eq!(start.tabs[0].folder, home);
        assert!(start.refused);
        assert_eq!(default_app_start(&[], home), Start::default());
    }
}
