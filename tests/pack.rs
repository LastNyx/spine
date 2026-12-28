//! `packaging/pack.sh`, run with a stand-in program and an output folder in a
//! temp folder; nothing is built.

use std::fs::{self, File, FileTimes, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MANIFEST: &str = "spine-x86_64-linux.manifest";
/// Name in the archive, its source in the repository, its mode.
const PACKED: [(&str, Option<&str>, u32); 6] = [
    ("LICENSE", Some("LICENSE"), 0o644),
    ("OFL.txt", Some("assets/fonts/OFL.txt"), 0o644),
    ("install.sh", Some("packaging/install.sh"), 0o755),
    ("spine", None, 0o755),
    ("spine.desktop", Some("packaging/spine.desktop"), 0o644),
    ("spine.svg", Some("assets/brand/spine.svg"), 0o644),
];
const PROGRAM: &str = "#!/bin/sh\necho stand-in\n";

/// A temp folder of one test, with the stand-in program.
struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder =
            std::env::temp_dir().join(format!("spine-pack-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("program"), PROGRAM).unwrap();
        Sandbox(folder)
    }

    fn pack(&self, out: &str) -> Output {
        Command::new("/usr/bin/bash")
            .arg(source("packaging/pack.sh"))
            .arg(self.0.join(out))
            .env("SPINE_BINARY", self.0.join("program"))
            .env("SOURCE_DATE_EPOCH", "1700000000")
            .env("TMPDIR", &self.0)
            .output()
            .unwrap()
    }

    fn packed(&self, out: &str) -> PathBuf {
        let output = self.pack(out);
        assert!(output.status.success(), "{output:?}");
        self.0.join(out)
    }
}

fn source(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn archive() -> String {
    format!("spine-{VERSION}-x86_64-linux.tar.gz")
}

fn run(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn names(folder: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    found.sort();
    found
}

fn unpack(out: &Path, into: &Path) {
    fs::create_dir_all(into).unwrap();
    run(Command::new("tar")
        .arg("-xzpf")
        .arg(out.join(archive()))
        .arg("-C")
        .arg(into));
}

#[test]
fn the_same_input_gives_the_same_bytes() {
    let sandbox = Sandbox::new();
    let first = sandbox.packed("first");
    // Neither the date nor the mode of a checkout is part of the input.
    let program = sandbox.0.join("program");
    let later = SystemTime::now() + Duration::from_secs(3600);
    File::options()
        .write(true)
        .open(&program)
        .unwrap()
        .set_times(FileTimes::new().set_modified(later))
        .unwrap();
    fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
    let second = sandbox.packed("second");
    for name in [archive(), MANIFEST.to_owned()] {
        assert!(
            fs::read(first.join(&name)).unwrap() == fs::read(second.join(&name)).unwrap(),
            "{name} differs"
        );
    }
}

#[test]
fn the_archive_is_flat_and_holds_these_files_only() {
    let sandbox = Sandbox::new();
    let out = sandbox.packed("out");
    assert_eq!(names(&out), [archive(), MANIFEST.to_owned()]);
    let listed = run(Command::new("tar").arg("-tzf").arg(out.join(archive())));
    assert_eq!(
        listed.lines().collect::<Vec<_>>(),
        PACKED.map(|(name, ..)| name)
    );
    let unpacked = sandbox.0.join("unpacked");
    unpack(&out, &unpacked);
    for (name, from, mode) in PACKED {
        let file = unpacked.join(name);
        let expected = from.map_or_else(
            || PROGRAM.as_bytes().to_vec(),
            |from| fs::read(source(from)).unwrap(),
        );
        assert!(fs::read(&file).unwrap() == expected, "{name}");
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, mode, "{name}");
    }
}

#[test]
fn the_manifest_tells_version_name_size_and_hash() {
    let sandbox = Sandbox::new();
    let out = sandbox.packed("out");
    let sum = run(Command::new("sha256sum").arg(out.join(archive())));
    let expected = format!(
        "version={VERSION}\nfile={}\nsize={}\nsha256={}\n",
        archive(),
        fs::metadata(out.join(archive())).unwrap().len(),
        sum.split_whitespace().next().unwrap()
    );
    assert_eq!(fs::read_to_string(out.join(MANIFEST)).unwrap(), expected);
}

#[test]
fn the_unpacked_archive_installs_itself() {
    let sandbox = Sandbox::new();
    let out = sandbox.packed("out");
    let unpacked = sandbox.0.join("unpacked");
    unpack(&out, &unpacked);
    let prefix = sandbox.0.join("prefix");
    run(Command::new(unpacked.join("install.sh"))
        .arg("--prefix")
        .arg(&prefix)
        .env("HOME", &sandbox.0));
    assert_eq!(
        fs::read_to_string(prefix.join("bin/spine")).unwrap(),
        PROGRAM
    );
}

#[test]
fn without_a_program_nothing_is_written() {
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.0.join("program")).unwrap();
    let output = sandbox.pack("out");
    assert!(!output.status.success(), "{output:?}");
    let told = String::from_utf8_lossy(&output.stderr);
    assert!(told.contains("cargo build --release"), "{told}");
    assert!(!sandbox.0.join("out").exists());
}
