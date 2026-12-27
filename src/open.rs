//! Opens a file in its default program with `gio open`, never through a shell
//! and never running it. No GPUI types; `open` blocks, so call it off the UI
//! thread.

use std::fs;
use std::io::{Read, Seek};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};

pub const NO_PROGRAMS: &str = "Spine does not run programs yet";
/// The most that is kept of what `gio` says.
const REASON: u64 = 4096;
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

/// Refuses what would run, and what cannot be read to tell.
fn check(path: &Path) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    if !fs::metadata(path).map_err(error)?.is_file() {
        return Err(format!("{}: not a file", path.display()));
    }
    if is_program(path).map_err(error)? {
        return Err(NO_PROGRAMS.into());
    }
    Ok(())
}

/// Whether the file at `path` would run when opened: told by its first bytes,
/// or by its name or that of what a link leads to. The executable bit alone
/// says nothing, as every file on an NTFS drive has it.
fn is_program(path: &Path) -> std::io::Result<bool> {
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
    file.take(4).read_to_end(&mut head)?;
    Ok(head.starts_with(b"\x7fELF")
        || head.starts_with(b"MZ")
        || executable && head.starts_with(b"#!"))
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
