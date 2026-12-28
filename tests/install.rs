//! `packaging/install.sh`, run on copies in a temp folder with a throwaway
//! home. The "program" it installs is a stand-in; nothing is built or started
//! but that.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const INSTALLED: [&str; 3] = [
    "bin/spine",
    "share/applications/spine.desktop",
    "share/icons/hicolor/scalable/apps/spine.svg",
];

/// A temp folder of one test, with `home` and an unpacked release `archive`.
struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn copy(from: &str, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(source(from), to).unwrap_or_else(|error| panic!("{from}: {error}"));
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every file and link below `folder`, relative to it.
fn files(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting = vec![folder.to_path_buf()];
    while let Some(next) = waiting.pop() {
        for entry in fs::read_dir(next).into_iter().flatten() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                waiting.push(entry.path());
            } else {
                let path = entry.path();
                let below = path.strip_prefix(folder).unwrap();
                found.push(below.to_str().unwrap().to_owned());
            }
        }
    }
    found.sort();
    found
}

/// The program path of the `Exec` line, unquoted as the Desktop Entry
/// Specification says: first as a string value, then as a quoted argument.
fn program(desktop: &Path) -> String {
    let text = read(desktop);
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .expect("an Exec line");
    let unescape = |text: &str| {
        let mut plain = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            plain.push(if c == '\\' { chars.next().unwrap() } else { c });
        }
        plain
    };
    let argument = unescape(value);
    let quoted = argument
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("a quoted program");
    unescape(quoted)
}

fn validate(desktop: &Path) {
    let output = Command::new("desktop-file-validate")
        .arg(desktop)
        .output()
        .expect("desktop-file-validate (desktop-file-utils)");
    assert!(output.status.success(), "{output:?}");
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&[&output.stdout[..], &output.stderr[..]].concat()).into_owned()
}

fn ok(output: Output) -> String {
    assert!(output.status.success(), "{}", said(&output));
    said(&output)
}

fn refused(output: Output) -> String {
    assert!(!output.status.success(), "{}", said(&output));
    said(&output)
}

impl Sandbox {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let folder = std::env::temp_dir().join(format!(
            "spine-install-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&folder).unwrap();
        let sandbox = Sandbox(folder);
        fs::create_dir(sandbox.home()).unwrap();
        let archive = sandbox.archive();
        copy("packaging/install.sh", &archive.join("install.sh"));
        copy("packaging/spine.desktop", &archive.join("spine.desktop"));
        copy("assets/brand/spine.svg", &archive.join("spine.svg"));
        write(&archive.join("spine"), "first");
        sandbox
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn archive(&self) -> PathBuf {
        self.0.join("archive")
    }

    fn command(&self, script: &Path) -> Command {
        let mut command = Command::new("/usr/bin/bash");
        command
            .arg(script)
            .current_dir(&self.0)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.home());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(&self.archive().join("install.sh"))
            .args(args)
            .output()
            .unwrap()
    }
}

#[test]
fn install_puts_three_files_below_the_home_folder() {
    let sandbox = Sandbox::new();
    ok(sandbox.run(&[]));
    let prefix = sandbox.home().join(".local");
    assert_eq!(files(&prefix), INSTALLED);
    let binary = prefix.join("bin/spine");
    assert_eq!(read(&binary), "first");
    assert_eq!(
        fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
        0o755
    );
    for file in &INSTALLED[1..] {
        let mode = fs::metadata(prefix.join(file))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644, "{file}");
    }
    assert_eq!(
        read(&prefix.join(INSTALLED[2])),
        read(&source("assets/brand/spine.svg"))
    );
    let desktop = prefix.join(INSTALLED[1]);
    assert_eq!(program(&desktop), binary.to_str().unwrap());
    assert!(!read(&desktop).contains("MimeType"));
    validate(&desktop);
}

#[test]
fn install_from_a_source_tree_takes_the_release_build() {
    let sandbox = Sandbox::new();
    let tree = sandbox.0.join("tree");
    copy("packaging/install.sh", &tree.join("packaging/install.sh"));
    copy(
        "packaging/spine.desktop",
        &tree.join("packaging/spine.desktop"),
    );
    copy(
        "assets/brand/spine.svg",
        &tree.join("assets/brand/spine.svg"),
    );
    write(&tree.join("target/release/spine"), "built");
    ok(sandbox
        .command(&tree.join("packaging/install.sh"))
        .output()
        .unwrap());
    let prefix = sandbox.home().join(".local");
    assert_eq!(files(&prefix), INSTALLED);
    assert_eq!(read(&prefix.join("bin/spine")), "built");
}

#[test]
fn install_without_a_binary_writes_nothing() {
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.archive().join("spine")).unwrap();
    let text = refused(sandbox.run(&[]));
    assert!(text.contains("cargo build --release"), "{text}");
    assert_eq!(files(&sandbox.home()), [""; 0]);
}

#[test]
fn install_over_a_running_program_leaves_it_running() {
    let sandbox = Sandbox::new();
    // A real program, which cannot be written over while it runs. `bash` does
    // not mind the name it is copied to.
    fs::copy("/usr/bin/bash", sandbox.archive().join("spine")).unwrap();
    ok(sandbox.run(&[]));
    let binary = sandbox.home().join(".local/bin/spine");
    let old = fs::metadata(&binary).unwrap().ino();
    let mut running = Command::new(&binary)
        .args(["-c", "echo up; read -r line; echo \"$line\""])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    write(&sandbox.archive().join("spine"), "second");
    let output = sandbox.run(&[]);
    // It is still there to answer.
    let answered = running
        .stdin
        .take()
        .unwrap()
        .write_all(b"still here\n")
        .and_then(|()| running.wait_with_output());

    ok(output);
    assert_eq!(answered.unwrap().stdout, b"up\nstill here\n");
    assert_eq!(read(&binary), "second");
    assert_ne!(fs::metadata(&binary).unwrap().ino(), old);
    assert_eq!(files(&sandbox.home().join(".local")), INSTALLED);
}

#[test]
fn a_failed_install_leaves_no_temporary_file() {
    let sandbox = Sandbox::new();
    let in_the_way = sandbox.home().join(".local/bin/spine/mine");
    write(&in_the_way, "mine");
    refused(sandbox.run(&[]));
    assert_eq!(files(&sandbox.home()), [".local/bin/spine/mine"]);
}

#[test]
fn remove_takes_the_three_files_and_leaves_the_rest() {
    let sandbox = Sandbox::new();
    let kept = [
        ".local/bin/other",
        ".local/share/applications/other.desktop",
        ".local/share/icons/hicolor/scalable/apps/other.svg",
        ".local/state/spine/theme",
    ];
    for file in kept {
        write(&sandbox.home().join(file), "mine");
    }
    ok(sandbox.run(&[]));
    let text = ok(sandbox.run(&["--remove"]));
    assert_eq!(files(&sandbox.home()), kept);
    let state = sandbox.home().join(".local/state/spine");
    assert!(text.contains(state.to_str().unwrap()), "{text}");
    // Once more, with nothing left to take.
    ok(sandbox.run(&["--remove"]));
    assert_eq!(files(&sandbox.home()), kept);
}

#[test]
fn remove_takes_the_program_an_update_has_kept() {
    let sandbox = Sandbox::new();
    ok(sandbox.run(&[]));
    write(&sandbox.home().join(".local/bin/spine.previous"), "old");
    ok(sandbox.run(&["--remove"]));
    assert_eq!(files(&sandbox.home()), [""; 0]);
}

/// An update starts the new program this way before it takes the old one's
/// place.
#[test]
fn update_the_program_says_its_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_spine"))
        .arg("--version")
        .output()
        .unwrap();
    let said = format!("spine {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(ok(output), said);
}

#[test]
fn remove_names_the_state_folder_that_spine_uses() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&sandbox.archive().join("install.sh"))
        .arg("--remove")
        .env("XDG_STATE_HOME", "/elsewhere/state")
        .output()
        .unwrap();
    let text = ok(output);
    assert!(text.contains("/elsewhere/state/spine"), "{text}");
}

#[test]
fn a_prefix_with_a_space_and_other_signs() {
    for name in ["with space", r#"a "b" $HOME `c` d\e & 'f'; #g"#] {
        let sandbox = Sandbox::new();
        let prefix = sandbox.0.join(name);
        // Given relative to the folder it is run from, with a slash at the end.
        ok(sandbox.run(&["--prefix", &format!("{name}/")]));
        assert_eq!(files(&prefix), INSTALLED, "{name}");
        assert_eq!(files(&sandbox.home()), [""; 0]);
        let desktop = prefix.join(INSTALLED[1]);
        assert_eq!(
            program(&desktop),
            prefix.join("bin/spine").to_str().unwrap()
        );
        validate(&desktop);
        ok(sandbox.run(&["--remove", "--prefix", prefix.to_str().unwrap()]));
        assert_eq!(files(&prefix), [""; 0], "{name}");
    }
}

#[test]
fn a_prefix_that_no_desktop_file_can_hold_is_refused() {
    let sandbox = Sandbox::new();
    for name in ["a=b", "100%", "a\nb"] {
        refused(sandbox.run(&["--prefix", name]));
        assert!(!sandbox.0.join(name).exists(), "{name:?}");
    }
}

#[test]
fn a_wrong_command_line_changes_nothing() {
    let sandbox = Sandbox::new();
    for args in [
        &["--prefix"][..],
        &["--prefix", ""],
        &["--prefix", "--remove"],
        &["--nope"],
        &["somewhere"],
    ] {
        let text = refused(sandbox.run(args));
        assert!(text.contains("usage:"), "{args:?}: {text}");
    }
    assert_eq!(files(&sandbox.home()), [""; 0]);
}

#[test]
fn as_root_it_needs_a_prefix() {
    let sandbox = Sandbox::new();
    let tools = sandbox.0.join("tools");
    write(&tools.join("id"), "#!/usr/bin/bash\necho 0\n");
    fs::set_permissions(tools.join("id"), fs::Permissions::from_mode(0o755)).unwrap();
    let as_root = |args: &[&str]| {
        sandbox
            .command(&sandbox.archive().join("install.sh"))
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
            .output()
            .unwrap()
    };
    for args in [&[][..], &["--remove"]] {
        let text = refused(as_root(args));
        assert!(text.contains("--prefix"), "{text}");
    }
    assert_eq!(files(&sandbox.home()), [""; 0]);
    ok(as_root(&["--prefix", "system"]));
    assert_eq!(files(&sandbox.0.join("system")), INSTALLED);
}

#[test]
fn a_missing_tool_is_named_and_does_not_stop_it() {
    let sandbox = Sandbox::new();
    let tools = sandbox.0.join("tools");
    fs::create_dir(&tools).unwrap();
    let install = || {
        ok(sandbox
            .command(&sandbox.archive().join("install.sh"))
            .env("SPINE_TOOLS", &tools)
            .output()
            .unwrap())
    };
    let names = ["bwrap", "pdftoppm", "ffmpeg", "bsdtar"];
    let text = install();
    for name in names {
        assert!(text.contains(&format!("{name} is missing: no ")), "{text}");
    }
    assert_eq!(files(&sandbox.home().join(".local")), INSTALLED);
    for name in names {
        write(&tools.join(name), "");
        fs::set_permissions(tools.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let text = install();
    assert!(!text.contains("missing"), "{text}");
}
