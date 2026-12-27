//! Opens a file in its default program with `gio open`, never through a shell
//! and never running it. No GPUI types; `open` blocks, so call it off the UI
//! thread.

use std::fs;
use std::io::{Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};

pub const NO_PROGRAMS: &str = "Spine does not run programs yet";
/// The most that is kept of what `gio` says.
const REASON: u64 = 4096;

/// Opens `path`, or says why not.
pub fn open(path: &Path) -> Result<(), String> {
    open_with(Command::new("gio"), path)
}

fn open_with(mut gio: Command, path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let path = std::path::absolute(path).map_err(error)?;
    check(&path)?;
    let mut said = reason_file().map_err(error)?;
    // In a group of its own, so that what stops Spine does not stop it.
    let status = gio
        .arg("open")
        .arg(&path)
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

/// Refuses what could be run: anything with an executable bit and desktop
/// entries, by the name given or the one a link leads to.
fn check(path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    let real = fs::canonicalize(path).map_err(error)?;
    let metadata = fs::metadata(&real).map_err(error)?;
    if !metadata.is_file() {
        return Err(format!("{}: not a file", path.display()));
    }
    let entry = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("desktop"))
    };
    if metadata.mode() & 0o111 != 0 || entry(path) || entry(&real) {
        return Err(NO_PROGRAMS.into());
    }
    Ok(())
}

/// A file in memory for stderr. The program `gio` starts inherits it, so a pipe
/// would be read until that quits, and would break when Spine does. It cannot
/// grow, however much is written.
fn reason_file() -> std::io::Result<fs::File> {
    let file = memfd_create(
        "spine-open",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    ftruncate(&file, REASON)?;
    fcntl_add_seals(&file, SealFlags::GROW)?;
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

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

    #[test]
    fn programs_and_desktop_entries_are_refused_also_through_links() {
        let temp = Sample::create().unwrap();
        let file = |name: &str, mode: u32| {
            let path = temp.dir().join(name);
            fs::write(&path, "[Desktop Entry]\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let program = file("program", 0o755);
        let entry = file("start.desktop", 0o644);
        let shouting = file("START.DESKTOP", 0o644);
        let plain = file("plain", 0o644);
        let link = |to: &Path, name: &str| {
            let path = temp.dir().join(name);
            symlink(to, &path).unwrap();
            path
        };
        for path in [
            link(&program, "photo.jpg"),
            link(&entry, "notes.txt"),
            // Named like an entry, whatever it leads to.
            link(&plain, "link.desktop"),
            program,
            entry,
            shouting,
        ] {
            let asked = open_with(fake(temp.dir(), RECORD), &path);
            assert_eq!(asked, Err(NO_PROGRAMS.to_string()), "{}", path.display());
        }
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
