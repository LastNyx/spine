//! Opens a file in its default program with `gio open`, or in a chosen one with
//! `gio launch`, never through a shell and never running it; and opens a
//! terminal in a folder. No GPUI types; all of it blocks, so call it off the UI
//! thread.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};

pub const NO_PROGRAMS: &str = "Spine does not run programs yet";
/// The most that is kept of what `gio` says.
const REASON: u64 = 4096;
/// How much of a file is looked at to tell whether it is a script of text.
const SCRIPT_HEAD: u64 = 64 * 1024;
/// Name endings of what runs when opened.
const PROGRAM_NAMES: [&str; 8] = [
    "desktop", "appimage", "jar", "msi", "bat", "cmd", "com", "lnk",
];

/// Opens `path`, or says why not.
pub fn open(path: &Path) -> Result<(), String> {
    open_with(Command::new("gio"), path)
}

fn open_with(mut gio: Command, path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let path = std::path::absolute(path).map_err(error)?;
    check(&path)?;
    gio.arg("open").arg(&path);
    start(gio, &path)
}

/// Runs a `gio` command that starts a program for `path`, and says why if it
/// does not.
fn start(mut gio: Command, path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut said = reason_file().map_err(error)?;
    // In a group of its own, so that what stops Spine does not stop it.
    let status = gio
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(said.try_clone().map_err(error)?)
        .process_group(0)
        .status()
        .map_err(|e| format!("gio: {e}"))?;
    if status.success() {
        return Ok(());
    }
    let mut bytes = Vec::new();
    said.rewind().map_err(error)?;
    said.take(REASON).read_to_end(&mut bytes).map_err(error)?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text
        .split(['\n', '\0'])
        .map(str::trim)
        .find(|line| !line.is_empty());
    Err(match line {
        Some(line) => line.strip_prefix("gio: ").unwrap_or(line).to_string(),
        None => format!("gio: {status}"),
    })
}

/// Refuses what would run, and what cannot be read to tell.
fn check(path: &Path) -> Result<(), String> {
    check_as(path, false)
}

/// As `check`, but with `named` for a program the user has picked: a script
/// that is text then goes through, so that it can be opened in an editor.
fn check_as(path: &Path, named: bool) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    if !fs::metadata(path).map_err(error)?.is_file() {
        return Err(format!("{}: not a file", path.display()));
    }
    if is_program(path, named).map_err(error)? {
        return Err(NO_PROGRAMS.into());
    }
    Ok(())
}

/// Whether the file at `path` would run when opened: told by its first bytes,
/// or by its name or that of what a link leads to. The executable bit alone
/// says nothing, as every file on an NTFS drive has it. With `scripts`, a
/// script whose start is text is not one.
fn is_program(path: &Path, scripts: bool) -> std::io::Result<bool> {
    let real = fs::canonicalize(path)?;
    let named = |path: &Path| {
        path.extension().is_some_and(|extension| {
            PROGRAM_NAMES
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
    };
    if named(path) || named(&real) {
        return Ok(true);
    }
    // Should a pipe have taken the file's place, do not wait for it.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(&real)?;
    let executable = file.metadata()?.mode() & 0o111 != 0;
    let mut head = Vec::new();
    file.take(SCRIPT_HEAD).read_to_end(&mut head)?;
    // An installer that carries its payload behind a script is not text.
    let script = executable && head.starts_with(b"#!") && !(scripts && !head.contains(&0));
    Ok(head.starts_with(b"\x7fELF") || head.starts_with(b"MZ") || script)
}

/// A file in memory for stderr. The program `gio` starts inherits it, so a pipe
/// would be read until that quits, and would break when Spine does. It cannot
/// grow, however much is written.
fn reason_file() -> std::io::Result<fs::File> {
    memory_file(REASON)
}

/// A file in memory of `size` zeros that cannot grow.
pub(crate) fn memory_file(size: u64) -> std::io::Result<fs::File> {
    let file = memfd_create(
        "spine-open",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    ftruncate(&file, size)?;
    fcntl_add_seals(&file, SealFlags::GROW)?;
    Ok(file.into())
}

pub const NO_TERMINAL: &str = "No terminal program was found";
const TOO_SLOW: &str = "Looking for programs took too long";
/// The most that is kept of what `gio` answers.
const ANSWER: u64 = 64 * 1024;
/// The most that is read of a desktop file or of `kdeglobals`.
const SETTINGS: u64 = 256 * 1024;
/// How long `gio` has to say which programs there are.
const LIST_TIME: Duration = Duration::from_secs(3);
/// How often it is looked whether `gio` has answered.
const LOOK: Duration = Duration::from_millis(10);
/// What is tried when nothing says which terminal to use.
const TERMINALS: [&str; 9] = [
    "konsole",
    "ptyxis",
    "kgx",
    "gnome-terminal",
    "xfce4-terminal",
    "kitty",
    "alacritty",
    "foot",
    "xterm",
];

/// Where programs and their settings are looked for: this PC's, or a test's.
pub struct System {
    /// `PATH`.
    path: OsString,
    /// `XDG_DATA_HOME`, then `XDG_DATA_DIRS`.
    pub(crate) data: Vec<PathBuf>,
    /// `XDG_CONFIG_HOME`, then `XDG_CONFIG_DIRS`.
    config: Vec<PathBuf>,
    /// `$TERMINAL`.
    terminal: Option<OsString>,
    /// The locale of messages, as "de_DE.UTF-8".
    pub(crate) language: String,
    limit: Duration,
}

/// A program that opens a kind of file.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub name: String,
    pub desktop: PathBuf,
}

/// The programs for a file: the default first, the others by name.
#[derive(Debug, Default, PartialEq)]
pub struct Programs {
    pub list: Vec<Program>,
    /// Whether the first of them is the default.
    pub default: bool,
    /// The one of `list` the cursor starts on, if any.
    pub start: Option<usize>,
}

impl System {
    pub fn here() -> System {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let home = var("HOME").map(PathBuf::from);
        let folders = |own: &str, under: &str, rest: &str, standard: &str| -> Vec<PathBuf> {
            let own = var(own).map(PathBuf::from);
            let own = own.or_else(|| Some(home.as_ref()?.join(under)));
            let rest = var(rest).unwrap_or_else(|| standard.into());
            own.into_iter()
                .chain(std::env::split_paths(&rest))
                .filter(|folder| folder.is_absolute())
                .collect()
        };
        let language = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(var);
        System {
            path: var("PATH").unwrap_or_default(),
            data: folders(
                "XDG_DATA_HOME",
                ".local/share",
                "XDG_DATA_DIRS",
                "/usr/local/share:/usr/share",
            ),
            config: folders("XDG_CONFIG_HOME", ".config", "XDG_CONFIG_DIRS", "/etc/xdg"),
            terminal: var("TERMINAL"),
            language: language.map_or_else(String::new, |it| it.to_string_lossy().into_owned()),
            limit: LIST_TIME,
        }
    }

    /// The file that runs as `program`: an absolute path, or a name on `PATH`.
    fn find(&self, program: &OsStr) -> Option<PathBuf> {
        let runs = |path: &Path| {
            fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
        };
        if program.as_bytes().contains(&b'/') {
            let path = PathBuf::from(program);
            return (path.is_absolute() && runs(&path)).then_some(path);
        }
        std::env::split_paths(&self.path)
            .filter(|folder| folder.is_absolute())
            .map(|folder| folder.join(program))
            .find(|path| runs(path))
    }

    fn gio(&self) -> Result<Command, String> {
        let gio = self.find(OsStr::new("gio")).ok_or("gio was not found")?;
        Ok(Command::new(gio))
    }

    /// What `gio` answers, if it does so before `deadline`.
    fn ask(&self, args: &[&OsStr], deadline: Instant) -> Result<String, String> {
        let error = |e: std::io::Error| format!("gio: {e}");
        let mut answer = memory_file(ANSWER).map_err(error)?;
        let mut child = self
            .gio()?
            .args(args)
            // The answer is read by its words.
            .env("LC_ALL", "C")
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
                let _ = child.kill();
                // One stuck on a dead drive ends later; it is not waited for.
                thread::spawn(move || child.wait());
                return Err(TOO_SLOW.into());
            }
            thread::sleep(LOOK);
        };
        if !status.success() {
            return Err(format!("gio: {status}"));
        }
        let mut bytes = Vec::new();
        answer.rewind().map_err(error)?;
        answer.read_to_end(&mut bytes).map_err(error)?;
        let written = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
        Ok(String::from_utf8_lossy(written).into_owned())
    }

    /// The program `id` names. `None` if it is not there or not to be shown.
    fn program(&self, id: &str) -> Option<Program> {
        let desktop = self
            .data
            .iter()
            .find_map(|folder| desktop_file(&folder.join("applications"), id))?;
        let name = shown_name(&read_settings(&desktop)?, &self.language)?;
        Some(Program { name, desktop })
    }

    /// The terminal to start, with what its setting adds to it.
    fn terminal_program(&self) -> Option<(PathBuf, Vec<OsString>)> {
        let set = |value: OsString| {
            // A path with spaces in it is one program.
            if let Some(program) = self.find(&value) {
                return Some((program, Vec::new()));
            }
            let mut words = value
                .as_bytes()
                .split(u8::is_ascii_whitespace)
                .filter(|word| !word.is_empty())
                .map(|word| OsStr::from_bytes(word).to_os_string());
            let program = self.find(&words.next()?)?;
            Some((program, words.collect()))
        };
        let named = |name: &str| Some((self.find(OsStr::new(name))?, Vec::new()));
        named("xdg-terminal-exec")
            .or_else(|| set(self.terminal.clone()?))
            .or_else(|| set(self.kde_terminal()?))
            .or_else(|| TERMINALS.into_iter().find_map(named))
    }

    /// `TerminalApplication` of `kdeglobals`.
    fn kde_terminal(&self) -> Option<OsString> {
        self.config.iter().find_map(|folder| {
            let text = read_settings(&folder.join("kdeglobals"))?;
            let value = group(&text, "[General]")
                .find(|(key, _)| key.split('[').next() == Some("TerminalApplication"))?
                .1;
            (!value.is_empty()).then(|| value.into())
        })
    }
}

/// The keys and values of the group `name` of a settings file.
fn group<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    text.lines()
        .map(str::trim)
        .skip_while(move |line| *line != name)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim_end(), value.trim_start()))
}

/// The start of the settings file at `path`, if it is a file.
pub(crate) fn read_settings(path: &Path) -> Option<String> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let file = fs::File::open(path).ok()?;
    file.take(SETTINGS).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The desktop file of `id` in `folder`; a "-" in it may stand for a folder.
pub(crate) fn desktop_file(folder: &Path, id: &str) -> Option<PathBuf> {
    let direct = folder.join(id);
    if direct.is_file() {
        return Some(direct);
    }
    id.match_indices('-')
        .find_map(|(at, _)| desktop_file(&folder.join(&id[..at]), &id[at + 1..]))
}

/// The name to list a desktop file under, in `language` if it has it; `None`
/// if it is not to be shown.
pub(crate) fn shown_name(text: &str, language: &str) -> Option<String> {
    let entry: Vec<(&str, &str)> = group(text, "[Desktop Entry]").collect();
    let value = |wanted: &str| {
        let found = entry.iter().find(|(key, _)| *key == wanted);
        found.map(|(_, value)| *value)
    };
    if value("NoDisplay") == Some("true") || value("Hidden") == Some("true") {
        return None;
    }
    languages(language)
        .iter()
        .find_map(|language| value(&format!("Name[{language}]")))
        .or_else(|| value("Name"))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The keys a locale such as "sr_RS.UTF-8@latin" matches, the closest first.
fn languages(locale: &str) -> Vec<String> {
    let (rest, modifier) = match locale.split_once('@') {
        Some((rest, modifier)) => (rest, Some(modifier)),
        None => (locale, None),
    };
    let full = rest.split('.').next().unwrap_or_default();
    let short = full.split('_').next().unwrap_or_default();
    let mut all = Vec::new();
    for name in [full, short] {
        if let Some(modifier) = modifier {
            all.push(format!("{name}@{modifier}"));
        }
        all.push(name.to_string());
    }
    all.dedup();
    all
}

/// The default of `gio mime`'s answer, and all the programs it names.
fn parse_mime(answer: &str) -> (Option<&str>, Vec<&str>) {
    let is_id = |id: &&str| id.ends_with(".desktop") && !id.contains('/');
    let default = answer
        .lines()
        .find(|line| line.starts_with("Default application for "))
        .and_then(|line| line.rsplit_once(": "))
        .map(|(_, id)| id.trim())
        .filter(is_id);
    let mut ids: Vec<&str> = Vec::new();
    let listed = answer.lines().filter(|line| line.starts_with('\t'));
    for id in default.into_iter().chain(listed.map(str::trim)) {
        if is_id(&id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    (default, ids)
}

/// The programs that open the file at `path`. What `open` refuses is refused
/// here too, as a program for its kind may well run it; only a script of text
/// is let through, for the user names the program.
pub fn programs(system: &System, path: &Path) -> Result<Programs, String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let path = std::path::absolute(path).map_err(error)?;
    check_as(&path, true)?;
    let deadline = Instant::now() + system.limit;
    let asked = ["info", "-a", "standard::content-type"].map(OsStr::new);
    let info = system.ask(&[asked[0], asked[1], asked[2], path.as_os_str()], deadline)?;
    // The last one: a file name above it may hold such a line of its own.
    let kind = info
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("  standard::content-type: "))
        .filter(|kind| kind.contains('/') && !kind.starts_with('-'))
        .ok_or_else(|| format!("{}: its kind of file is not known", path.display()))?;
    let answer = system.ask(&[OsStr::new("mime"), OsStr::new(kind)], deadline)?;
    let (default, ids) = parse_mime(&answer);
    let mut found = Programs::default();
    for id in ids {
        if let Some(program) = system.program(id) {
            found.default |= default == Some(id);
            found.list.push(program);
        }
    }
    // Enter on its interpreter would run a script, so that starts on an editor.
    // `check_as` let it through above: only a script fails `check`.
    let script = check(&path).is_err();
    if script && editor_at(&found.list).is_none() {
        let plain = system.ask(&[OsStr::new("mime"), OsStr::new("text/plain")], deadline);
        // Without an answer the list is still good, with no entry to start on.
        let editor = plain
            .ok()
            .and_then(|answer| system.program(parse_mime(&answer).0?))
            .filter(|program| editor_rank(&program.desktop).is_some());
        found.list.extend(editor);
    }
    // A default that is shown is the first of them.
    let others = usize::from(found.default);
    found.list[others..].sort_by_cached_key(|program| program.name.to_lowercase());
    found.start = if script {
        editor_at(&found.list)
    } else {
        (!found.list.is_empty()).then_some(0)
    };
    Ok(found)
}

/// The first text editor of `list`: one by its category before one that only
/// takes plain text.
fn editor_at(list: &[Program]) -> Option<usize> {
    let ranked = list.iter().enumerate();
    let ranked = ranked.filter_map(|(ix, program)| Some((editor_rank(&program.desktop)?, ix)));
    ranked.min().map(|(_, ix)| ix)
}

/// 0 if the desktop file calls its program a text editor, 1 if that takes
/// plain text outside a terminal; `None` if it is neither.
fn editor_rank(desktop: &Path) -> Option<u8> {
    let text = read_settings(desktop)?;
    let has = |wanted: &str, item: &str| {
        group(&text, "[Desktop Entry]")
            .any(|(key, value)| key == wanted && value.split(';').any(|one| one == item))
    };
    if has("Categories", "TextEditor") {
        return Some(0);
    }
    let console = has("Categories", "ConsoleOnly") || has("Terminal", "true");
    (!console && has("MimeType", "text/plain")).then_some(1)
}

/// Opens `path` with the program of `desktop`. The default stays as it is.
pub fn launch(system: &System, desktop: &Path, path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let path = std::path::absolute(path).map_err(error)?;
    check_as(&path, true)?;
    let mut gio = system.gio()?;
    gio.arg("launch").arg(desktop).arg(&path);
    start(gio, &path)
}

/// Starts a terminal in `folder`. It goes on when Spine ends.
pub fn terminal(system: &System, folder: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", folder.display());
    let folder = std::path::absolute(folder).map_err(error)?;
    if !fs::metadata(&folder).map_err(error)?.is_dir() {
        return Err(format!("{}: not a folder", folder.display()));
    }
    let (program, args) = system.terminal_program().ok_or(NO_TERMINAL)?;
    let mut command = Command::new(&program);
    // Some are started by a server of theirs, which has a folder of its own.
    let told = |option: &str| {
        let mut told = OsString::from(option);
        told.push(&folder);
        told
    };
    match program.file_name().and_then(OsStr::to_str) {
        Some("konsole") => {
            command.arg("--workdir").arg(&folder);
        }
        Some("gnome-terminal" | "kgx") => {
            command.arg(told("--working-directory="));
        }
        Some("ptyxis") => {
            command
                .arg("--new-window")
                .arg(told("--working-directory="));
        }
        _ => {}
    }
    let mut child = command
        .args(args)
        .current_dir(&folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    // Waited for, so that it leaves no zombie.
    thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A program on the test's `PATH`. Written by another process: a file that
    /// this one has open for writing cannot be run.
    fn stand_in(dir: &Path, name: &str, script: &str) {
        fs::create_dir_all(dir.join("bin")).unwrap();
        let status = Command::new("sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(format!("#!/bin/sh\n{script}"))
            .arg(dir.join("bin").join(name))
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn system(dir: &Path) -> System {
        System {
            path: dir.join("bin").into(),
            data: vec![dir.join("data"), dir.join("share")],
            config: vec![dir.join("config")],
            terminal: None,
            language: "de_DE.UTF-8".into(),
            limit: Duration::from_secs(20),
        }
    }

    /// A `gio` that answers for a PNG and writes down what it launches.
    const GIO: &str = r#"case "$1" in
info) printf 'attributes:\n  standard::content-type: image/png\n';;
mime) [ "$LC_ALL" = C ] && cat "$0.mime";;
launch) printf '%s\0' "$@" > "$0.args";;
esac
"#;

    fn mime(dir: &Path, answer: &str) {
        stand_in(dir, "gio", GIO);
        fs::write(dir.join("bin/gio.mime"), answer).unwrap();
    }

    fn desktop(dir: &Path, place: &str, keys: &str) -> PathBuf {
        let file = dir.join(place);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, format!("[Desktop Entry]\n{keys}\n")).unwrap();
        file
    }

    fn names(programs: &Programs) -> Vec<&str> {
        let list = programs.list.iter();
        list.map(|program| program.name.as_str()).collect()
    }

    #[test]
    fn open_with_reads_what_gio_says() {
        let answer = "Default application for \u{201c}image/png\u{201d}: b.desktop\n\
            Registered applications:\n\ta.desktop\n\tb.desktop\n\t../x.desktop\n\
            Recommended applications:\n\ta.desktop\n\tc.desktop\n";
        let all = vec!["b.desktop", "a.desktop", "c.desktop"];
        assert_eq!(parse_mime(answer), (Some("b.desktop"), all));
        let none = "No default applications for \u{201c}x/y\u{201d}\n";
        assert_eq!(parse_mime(none), (None, Vec::new()));
    }

    #[test]
    fn open_with_lists_the_default_first_and_the_others_by_name() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        mime(
            dir,
            "Default application for x: z.desktop\nRegistered applications:\n\
             \tz.desktop\n\tb.desktop\n\ta.desktop\n\thidden.desktop\n\tunshown.desktop\n\
             \tgone.desktop\n\tsub-c.desktop\n",
        );
        desktop(dir, "share/applications/z.desktop", "Name=Zed");
        desktop(dir, "share/applications/b.desktop", "Name=beta");
        // The user's own comes before the system's.
        let own = "Name=Alpha\nName[de]=Ymir\n[Desktop Action new]\nName=Other";
        let own = desktop(dir, "data/applications/a.desktop", own);
        desktop(dir, "share/applications/a.desktop", "Name=Not this");
        desktop(
            dir,
            "data/applications/hidden.desktop",
            "Name=H\nNoDisplay=true",
        );
        desktop(
            dir,
            "data/applications/unshown.desktop",
            "Name=U\nHidden=true",
        );
        desktop(dir, "share/applications/unshown.desktop", "Name=U");
        desktop(dir, "share/applications/sub/c.desktop", "Name=Gamma");
        let file = dir.join("-a.png");
        fs::write(&file, "png").unwrap();
        let found = programs(&system(dir), &file).unwrap();
        assert!(found.default);
        assert_eq!(names(&found), ["Zed", "beta", "Gamma", "Ymir"]);
        assert_eq!(found.list[3].desktop, own);
        // A default that is not shown leaves none marked.
        desktop(
            dir,
            "data/applications/z.desktop",
            "Name=Zed\nNoDisplay=true",
        );
        let found = programs(&system(dir), &file).unwrap();
        assert!(!found.default);
        assert_eq!(names(&found), ["beta", "Gamma", "Ymir"]);
    }

    #[test]
    fn open_with_takes_the_name_of_the_language() {
        let all = "sr_RS@latin sr_RS sr@latin sr";
        assert_eq!(languages("sr_RS.UTF-8@latin").join(" "), all);
        let text = "[Desktop Entry]\nName=A\nName[pt]=B\nName[pt_BR]=C\n";
        for (locale, name) in [("pt_BR.UTF-8", "C"), ("pt_PT", "B"), ("C", "A"), ("", "A")] {
            assert_eq!(shown_name(text, locale).as_deref(), Some(name), "{locale}");
        }
    }

    #[test]
    fn open_with_finds_no_program() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        mime(dir, "No default applications for x\n");
        let file = dir.join("a.png");
        fs::write(&file, "png").unwrap();
        assert_eq!(programs(&system(dir), &file), Ok(Programs::default()));
    }

    #[test]
    fn open_with_gives_up_on_a_gio_that_does_not_answer() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        stand_in(dir, "gio", "exec sleep 20\n");
        let file = dir.join("a.png");
        fs::write(&file, "png").unwrap();
        let mut system = system(dir);
        system.limit = Duration::from_millis(200);
        let started = Instant::now();
        assert_eq!(programs(&system, &file), Err(TOO_SLOW.to_string()));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn open_with_refuses_what_open_refuses() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        mime(dir, "");
        let program = file(dir, "a.jar", b"text", 0o644);
        let refused = Err(NO_PROGRAMS.to_string());
        assert_eq!(programs(&system(dir), &program).map(drop), refused);
        assert_eq!(
            launch(&system(dir), Path::new("/x.desktop"), &program),
            refused
        );
        assert!(!dir.join("bin/gio.args").exists());
    }

    #[test]
    fn open_with_takes_an_executable_script_that_is_text() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        mime(dir, "");
        let entry = dir.join("an editor.desktop");
        for (name, bytes) in [
            ("build.sh", &b"#!/bin/sh\necho\n"[..]),
            ("tool.py", "#!/usr/bin/env python3\n# ü\n".as_bytes()),
        ] {
            let script = file(dir, name, bytes, 0o755);
            assert!(programs(&system(dir), &script).is_ok(), "{name}");
            launch(&system(dir), &entry, &script).unwrap();
            assert!(dir.join("bin/gio.args").exists());
            fs::remove_file(dir.join("bin/gio.args")).unwrap();
            // Plain Open still refuses it.
            let asked = open_with(fake(dir, RECORD), &script);
            assert_eq!(asked, Err(NO_PROGRAMS.to_string()), "{name}");
        }
        // What is not text, and the other kinds, stay refused.
        for (name, bytes) in [
            ("elf", &b"\x7fELF\x02\x01"[..]),
            ("windows.txt", b"MZ\x90\0"),
            ("payload.run", b"#!/bin/sh\nexit\n\x1f\x8b\0\0"),
            ("a.desktop", b"#!/bin/sh\n"),
            ("a.jar", b"#!/bin/sh\n"),
        ] {
            let program = file(dir, name, bytes, 0o755);
            let refused = Err(NO_PROGRAMS.to_string());
            assert_eq!(
                programs(&system(dir), &program).map(drop),
                refused,
                "{name}"
            );
            assert_eq!(launch(&system(dir), &entry, &program), refused, "{name}");
        }
        assert!(!dir.join("bin/gio.args").exists());
    }

    /// A `gio` that answers for a Python file, and for plain text by itself.
    const SCRIPT_GIO: &str = r#"case "$1" in
info) printf 'attributes:\n  standard::content-type: text/x-python\n';;
mime) if [ "$2" = text/plain ]; then cat "$0.plain"; else cat "$0.mime"; fi;;
esac
"#;

    /// The programs for an executable script, with `kind` and `plain` as what
    /// `gio mime` says of its kind and of plain text.
    fn for_script(dir: &Path, kind: &str, plain: &str) -> Programs {
        stand_in(dir, "gio", SCRIPT_GIO);
        fs::write(dir.join("bin/gio.mime"), kind).unwrap();
        fs::write(dir.join("bin/gio.plain"), plain).unwrap();
        let script = file(dir, "a.py", b"#!/usr/bin/env python3\n", 0o755);
        programs(&system(dir), &script).unwrap()
    }

    fn entry(dir: &Path, id: &str, keys: &str) {
        desktop(dir, &format!("share/applications/{id}.desktop"), keys);
    }

    #[test]
    fn open_with_script_starts_past_the_interpreter() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        entry(
            dir,
            "py",
            "Name=Python\nTerminal=true\nMimeType=text/x-python;",
        );
        entry(dir, "a", "Name=Alpha\nMimeType=text/plain;\nTerminal=true");
        entry(
            dir,
            "b",
            "Name=Beta\nMimeType=text/plain;\nCategories=ConsoleOnly;",
        );
        entry(dir, "c", "Name=Gamma\nMimeType=text/x-python;text/plain;");
        entry(
            dir,
            "d",
            "Name=Vim\nTerminal=true\nCategories=Utility;TextEditor;",
        );
        let kind = "Default application for x: py.desktop\nRegistered applications:\n\
                    \tpy.desktop\n\ta.desktop\n\tb.desktop\n\tc.desktop\n";
        // Only what takes plain text in a window of its own.
        let found = for_script(dir, kind, "");
        assert!(found.default);
        assert_eq!(names(&found), ["Python", "Alpha", "Beta", "Gamma"]);
        assert_eq!(found.start, Some(3));
        // A text editor by its category comes before that.
        let kind = format!("{kind}\td.desktop\n");
        let found = for_script(dir, &kind, "");
        assert_eq!(names(&found), ["Python", "Alpha", "Beta", "Gamma", "Vim"]);
        assert_eq!(found.start, Some(4));
    }

    #[test]
    fn open_with_script_starts_on_a_default_that_is_an_editor() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        entry(dir, "a", "Name=Alpha\nCategories=TextEditor;");
        entry(dir, "z", "Name=Zed\nCategories=TextEditor;");
        let kind = "Default application for x: z.desktop\nRegistered applications:\n\
                    \ta.desktop\n\tz.desktop\n";
        let found = for_script(dir, kind, "");
        assert_eq!(names(&found), ["Zed", "Alpha"]);
        assert_eq!(found.start, Some(0));
        // With no default, the first in the shown order.
        let kind = "Registered applications:\n\tz.desktop\n\ta.desktop\n";
        let found = for_script(dir, kind, "");
        assert_eq!(names(&found), ["Alpha", "Zed"]);
        assert_eq!(found.start, Some(0));
    }

    #[test]
    fn open_with_script_adds_the_editor_of_plain_text() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        entry(dir, "py", "Name=Python\nMimeType=text/x-python;");
        entry(dir, "z", "Name=Zed\nMimeType=text/x-python;");
        entry(dir, "ed", "Name=Editor\nCategories=TextEditor;");
        let kind = "Default application for x: py.desktop\nRegistered applications:\n\
                    \tpy.desktop\n\tz.desktop\n";
        let found = for_script(dir, kind, "Default application for y: ed.desktop\n");
        assert!(found.default);
        assert_eq!(names(&found), ["Python", "Editor", "Zed"]);
        assert_eq!(found.start, Some(1));
        // Also when the kind of the script has no program at all.
        let found = for_script(dir, "", "Default application for y: ed.desktop\n");
        assert!(!found.default);
        assert_eq!(names(&found), ["Editor"]);
        assert_eq!(found.start, Some(0));
    }

    #[test]
    fn open_with_script_has_no_start_without_an_editor() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        entry(dir, "py", "Name=Python\nMimeType=text/x-python;");
        entry(dir, "view", "Name=Viewer");
        let kind = "Default application for x: py.desktop\n";
        // A default of plain text that is no editor is not added.
        let found = for_script(dir, kind, "Default application for y: view.desktop\n");
        assert_eq!(names(&found), ["Python"]);
        assert_eq!(found.start, None);
        let found = for_script(dir, "", "");
        assert_eq!(found, Programs::default());
    }

    #[test]
    fn open_with_script_rule_leaves_other_files_as_they_were() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        mime(
            dir,
            "Default application for x: view.desktop\nRegistered applications:\n\
             \tview.desktop\n\ted.desktop\n",
        );
        entry(dir, "view", "Name=Viewer");
        entry(dir, "ed", "Name=Editor\nCategories=TextEditor;");
        for (name, bytes, mode) in [
            ("a.png", &b"\x89PNG\r\n"[..], 0o755),
            ("a.txt", b"words\n", 0o755),
            // Without the executable bit it is no script.
            ("a.sh", b"#!/bin/sh\n", 0o644),
        ] {
            let path = file(dir, name, bytes, mode);
            let found = programs(&system(dir), &path).unwrap();
            assert_eq!(names(&found), ["Viewer", "Editor"], "{name}");
            assert_eq!(found.start, Some(0), "{name}");
        }
    }

    #[test]
    fn open_with_hands_a_strange_name_over_as_one_argument() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        mime(dir, "");
        let entry = dir.join("an editor.desktop");
        for name in ["-rf", "$(touch x)", "a b;c", "two\nlines"] {
            let path = dir.join(name);
            fs::write(&path, "text").unwrap();
            launch(&system(dir), &entry, &path).unwrap();
            let mut want = b"launch\0".to_vec();
            for part in [&entry, &path] {
                want.extend(part.as_os_str().as_bytes());
                want.push(0);
            }
            assert_eq!(
                fs::read(dir.join("bin/gio.args")).unwrap(),
                want,
                "{name:?}"
            );
        }
    }

    /// Writes down its folder and arguments, each ended by NUL.
    const TERMINAL: &str =
        "printf '%s\\0' \"$PWD\" \"$@\" > \"$0.new\"\nmv \"$0.new\" \"$0.ran\"\n";

    /// What the stand-in `name` wrote; it is not waited for by `terminal`.
    fn ran(dir: &Path, name: &str) -> Vec<String> {
        let record = dir.join("bin").join(format!("{name}.ran"));
        let started = Instant::now();
        while !record.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{name} did not run"
            );
            thread::sleep(LOOK);
        }
        let text = fs::read_to_string(&record).unwrap();
        fs::remove_file(record).unwrap();
        let parts = text.strip_suffix('\0').unwrap().split('\0');
        parts.map(str::to_string).collect()
    }

    #[test]
    fn open_with_terminal_tries_them_in_order() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        let folder = dir.join("a folder");
        fs::create_dir(&folder).unwrap();
        let mut system = system(dir);
        assert_eq!(terminal(&system, &folder), Err(NO_TERMINAL.to_string()));
        let next = |system: &System, name: &str| {
            stand_in(dir, name, TERMINAL);
            terminal(system, &folder).unwrap();
            ran(dir, name)
        };
        next(&system, "xterm");
        next(&system, "foot");
        next(&system, "konsole");
        fs::create_dir(dir.join("config")).unwrap();
        let globals =
            "[Other]\nTerminalApplication=no\n[General]\nTerminalApplication=kde-one -x\n";
        fs::write(dir.join("config/kdeglobals"), globals).unwrap();
        assert_eq!(next(&system, "kde-one")[1..], ["-x"]);
        system.terminal = Some("mine".into());
        next(&system, "mine");
        next(&system, "xdg-terminal-exec");
    }

    #[test]
    fn open_with_terminal_starts_in_the_folder() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        let folder = dir.join("-a $(folder); here");
        fs::create_dir(&folder).unwrap();
        let at = folder.to_str().unwrap();
        let option = format!("--working-directory={at}");
        for (name, args) in [
            ("konsole", vec!["--workdir", at]),
            ("gnome-terminal", vec![option.as_str()]),
            ("kgx", vec![option.as_str()]),
            ("ptyxis", vec!["--new-window", option.as_str()]),
            ("xterm", vec![]),
        ] {
            stand_in(dir, name, TERMINAL);
            let mut system = system(dir);
            system.terminal = Some(name.into());
            terminal(&system, &folder).unwrap();
            let got = ran(dir, name);
            assert_eq!(got[0], at, "{name}");
            assert_eq!(got[1..], args, "{name}");
        }
        assert!(terminal(&system(dir), &dir.join("gone")).is_err());
    }

    /// A stand-in for `gio` that writes down its arguments, each ended by NUL.
    /// Run through `sh`, so no freshly written file is executed.
    fn fake(dir: &Path, script: &str) -> Command {
        let file = dir.join("fake-gio");
        fs::write(&file, script).unwrap();
        let mut command = Command::new("sh");
        command.arg(file).current_dir(dir);
        command
    }

    const RECORD: &str = "printf '%s\\0' \"$@\" > \"$0.args\"\n";

    #[test]
    fn a_strange_name_reaches_gio_as_one_absolute_argument() {
        let temp = Sample::create().unwrap();
        for name in ["-rf", "$(touch x)", "a b;c", "two\nlines"] {
            let path = temp.dir().join(name);
            fs::write(&path, "text").unwrap();
            open_with(fake(temp.dir(), RECORD), &path).unwrap();
            let got = fs::read(temp.dir().join("fake-gio.args")).unwrap();
            let mut want = b"open\0".to_vec();
            want.extend(path.as_os_str().as_bytes());
            want.push(0);
            assert_eq!(got, want, "{name:?}");
        }
        assert!(!temp.dir().join("x").exists());
    }

    #[test]
    fn a_relative_path_is_made_absolute() {
        let here = std::env::current_dir().unwrap();
        let temp = Sample::create().unwrap();
        open_with(fake(temp.dir(), RECORD), Path::new("Cargo.toml")).unwrap();
        let got = fs::read(temp.dir().join("fake-gio.args")).unwrap();
        let path = here.join("Cargo.toml");
        assert_eq!(
            got.split(|&b| b == 0).nth(1),
            Some(path.as_os_str().as_bytes())
        );
    }

    fn file(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn programs_are_refused_also_through_links() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        let mut programs = vec![
            file(dir, "elf", b"\x7fELF\x02\x01", 0o644),
            file(dir, "windows.txt", b"MZ\x90\0", 0o644),
            file(dir, "script", b"#!/bin/sh\n", 0o755),
        ];
        for name in [
            "start.desktop",
            "START.DESKTOP",
            "a.AppImage",
            "a.appimage",
            "a.jar",
            "a.MSI",
            "a.bat",
            "a.Cmd",
            "a.com",
            "a.lnk",
        ] {
            programs.push(file(dir, name, b"text", 0o644));
        }
        let plain = file(dir, "plain", b"text", 0o644);
        let mut paths = Vec::new();
        for (ix, program) in programs.iter().enumerate() {
            let link = dir.join(format!("link-{ix}.jpg"));
            symlink(program, &link).unwrap();
            paths.push(link);
        }
        // Named like an entry, whatever it leads to.
        let named = dir.join("link.desktop");
        symlink(&plain, &named).unwrap();
        paths.push(named);
        paths.extend(programs);
        for path in paths {
            let asked = open_with(fake(dir, RECORD), &path);
            assert_eq!(asked, Err(NO_PROGRAMS.to_string()), "{}", path.display());
        }
        assert!(!dir.join("fake-gio.args").exists());
    }

    #[test]
    fn other_files_open_with_or_without_the_executable_bit() {
        let temp = Sample::create().unwrap();
        let dir = temp.dir();
        for path in [
            file(dir, "a.pdf", b"%PDF-1.7\n", 0o755),
            file(dir, "a.png", b"\x89PNG\r\n\x1a\n", 0o755),
            file(dir, "a.txt", b"words\n", 0o755),
            file(dir, "script.sh", b"#!/bin/sh\n", 0o644),
            file(dir, "empty", b"", 0o755),
            file(dir, "short", b"M", 0o644),
        ] {
            let asked = open_with(fake(dir, RECORD), &path);
            assert_eq!(asked, Ok(()), "{}", path.display());
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_opened_and_says_why() {
        let temp = Sample::create().unwrap();
        let path = file(temp.dir(), "locked.txt", b"words", 0o000);
        // Root reads it all the same.
        if fs::File::open(&path).is_ok() {
            return;
        }
        let reason = open_with(fake(temp.dir(), RECORD), &path).unwrap_err();
        assert!(reason.contains("locked.txt"), "{reason}");
        assert!(reason.contains("ermission denied"), "{reason}");
        assert!(!temp.dir().join("fake-gio.args").exists());
    }

    #[test]
    fn a_failed_open_tells_why() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("moon.webp");
        let failing = "echo 'gio: file:///x: No application' >&2\nexit 2\n";
        assert_eq!(
            open_with(fake(temp.dir(), failing), &path),
            Err("file:///x: No application".to_string())
        );
        let silent = open_with(fake(temp.dir(), "exit 3\n"), &path).unwrap_err();
        assert!(silent.contains('3'), "{silent}");
        let missing = open_with(Command::new(temp.dir().join("no-gio")), &path);
        assert!(missing.unwrap_err().contains("gio"));
        for path in [
            temp.dir().to_path_buf(),
            temp.dir().join(OsStr::new("gone")),
        ] {
            assert!(open_with(fake(temp.dir(), RECORD), &path).is_err());
        }
    }

    #[test]
    fn a_program_that_keeps_running_is_not_waited_for() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("moon.webp");
        // What `gio` starts holds on to its stderr.
        let started = std::time::Instant::now();
        open_with(fake(temp.dir(), "sleep 5 &\n"), &path).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
    }
}
