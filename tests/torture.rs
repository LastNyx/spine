//! Tries to lose a file: a child of the app runs random copies, moves, merges,
//! Trash, undo and redo on a random tree and is killed with SIGKILL, at a
//! random moment or before a random system call. Then every content of before
//! must still be somewhere, whole, and no other file may be half of one.
//!
//! `SPINE_TORTURE=300` runs that many rounds instead of 20. `SPINE_SEED=n`
//! starts at seed `n`. A failure prints the seed and keeps the tree.

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Set for the run of this test inside its own mount namespace.
const INSIDE: &str = "SPINE_TORTURE_INSIDE";

/// Rounds that ended inside a batch with circles.
static CUT_IN_A_CIRCLE: AtomicU64 = AtomicU64::new(0);

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as usize % limit
    }
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

fn temporary(what: &str, seed: u64) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "spine-torture-{what}-{}-{seed}",
        std::process::id()
    ));
    fs::create_dir(&path).unwrap();
    path
}

/// A file or link, as what must not be lost.
fn content(path: &Path) -> Vec<u8> {
    if fs::symlink_metadata(path).unwrap().is_symlink() {
        let to = fs::read_link(path).unwrap();
        [b"link to ", to.as_os_str().as_encoded_bytes()].concat()
    } else {
        fs::read(path).unwrap()
    }
}

/// Fills `folder` with names that often exist on the other sides too.
fn grow(
    folder: &Path,
    depth: usize,
    large: usize,
    random: &mut Random,
    made: &mut HashSet<Vec<u8>>,
) {
    for name in ["one", "two.txt", "dir", "sub", "three"] {
        if random.below(3) == 0 {
            continue;
        }
        let path = folder.join(name);
        if (name == "dir" || name == "sub") && depth < 2 && random.below(5) != 0 {
            fs::create_dir(&path).unwrap();
            grow(&path, depth + 1, large, random, made);
            continue;
        }
        let number = made.len();
        if random.below(8) == 0 {
            std::os::unix::fs::symlink(format!("nowhere-{number}"), &path).unwrap();
        } else {
            let mut bytes = format!("file {number}\n").into_bytes();
            let length = if random.below(6) == 0 {
                random.below(large)
            } else {
                random.below(5000)
            };
            bytes.extend((0..length).map(|at| (at % 251) as u8));
            fs::write(&path, bytes).unwrap();
        }
        made.insert(content(&path));
    }
}

/// Every file and link below `folder`, also those in a Trash or half made.
fn walk(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            walk(&path, found);
        } else {
            found.push(path);
        }
    }
}

fn journals(root: &Path) -> Vec<String> {
    fs::read_dir(root.join("state/journal"))
        .into_iter()
        .flatten()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap_or_default())
        .collect()
}

/// `text` with each `%XX` of a journal's paths as the byte it stands for.
fn decoded(text: &str) -> String {
    let mut parts = text.split('%');
    let mut bytes = parts.next().unwrap_or_default().as_bytes().to_vec();
    for part in parts {
        let byte = part
            .get(..2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match byte {
            Some(byte) => bytes.push(byte),
            None => bytes.push(b'%'),
        }
        let rest = if byte.is_some() { 2 } else { 0 };
        bytes.extend_from_slice(&part.as_bytes()[rest..]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// What is wrong with the tree left in `root`, if anything.
fn check(root: &Path, mut required: HashSet<Vec<u8>>) -> Vec<String> {
    let intruders = fs::read(root.join("state/intruders")).unwrap_or_default();
    required.extend(
        intruders
            .split_inclusive(|&b| b == b'\n')
            .map(<[u8]>::to_vec),
    );
    let mut found = Vec::new();
    walk(root, &mut found);
    let mut lost = required.clone();
    let mut wrong = Vec::new();
    let journals: String = decoded(&journals(root).concat());
    for path in found {
        // A temporary name of a batch is one a journal knows. The other program
        // may have put a file there, which can go to the Trash later: a kill
        // right after its info is written leaves that in no journal yet.
        for part in path.iter().filter_map(|part| part.to_str()) {
            let Some(rest) = part.strip_prefix(".spine-hop-") else {
                continue;
            };
            // The Trash may have put a number behind the name: `….2.trashinfo`.
            let known = match rest.strip_suffix(".trashinfo") {
                Some(rest) => rest.split('.').next().unwrap_or(rest),
                None => rest,
            };
            if !journals.contains(&format!(".spine-hop-{known}")) {
                wrong.push(format!("in no journal: {}", path.display()));
            }
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.starts_with(root.join("state"))
            || name.ends_with(".trashinfo")
            || [".spine-torture", ".ballast"].contains(&name.as_str())
            // Of the other program, which a kill can cut short.
            || name.starts_with(".intruder-tmp")
        {
            continue;
        }
        let bytes = content(&path);
        lost.remove(&bytes);
        let temporary = name.starts_with(".spine-") && name.ends_with(".part");
        // An intruder killed before it was noted is whole all the same.
        if !temporary && !required.contains(&bytes) && !bytes.starts_with(b"intruder ") {
            wrong.push(format!(
                "half or unknown file: {} ({} bytes)",
                path.display(),
                bytes.len()
            ));
        }
    }
    for bytes in lost {
        let start = String::from_utf8_lossy(&bytes[..bytes.len().min(40)]).into_owned();
        wrong.push(format!("lost: {:?} ({} bytes)", start, bytes.len()));
    }
    wrong
}

/// One tree, one child, one kill. True if the child was killed. `marker` says
/// which steps the child is to run.
fn round(seed: u64, full: bool, mounted: Option<&Path>, marker: &str) -> bool {
    let mut random = Random(seed.wrapping_mul(0xd129_0a53_96dd_2fa5) | 1);
    let root = match mounted {
        Some(root) => root.to_path_buf(),
        // Apart by the marker: the tests run side by side with the same seeds.
        None => temporary(if marker.is_empty() { "tree" } else { marker }, seed),
    };
    let mut made = HashSet::new();
    for side in ["a", "b"] {
        fs::create_dir(root.join(side)).unwrap();
        let large = if full { 300_000 } else { 3_000_000 };
        grow(&root.join(side), 0, large, &mut random, &mut made);
    }
    if full {
        grow(&root.join("t"), 1, 100_000, &mut random, &mut made);
    }
    fs::create_dir(root.join("state")).unwrap();
    fs::write(root.join(".spine-torture"), marker).unwrap();

    // Half the rounds stop at a chosen call, half are killed at any moment.
    let at_call = seed % 2 == 0;
    let hold = if at_call { 1 + random.below(1200) } else { 0 };
    let mut child = Command::new(env!("CARGO_BIN_EXE_spine"))
        .arg("--torture")
        .arg(&root)
        .args([seed.to_string(), hold.to_string(), full.to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    let (tell, told) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in out.lines() {
            if tell.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let minute = Duration::from_secs(60);
    assert_eq!(
        told.recv_timeout(minute).as_deref(),
        Ok("ready"),
        "seed {seed}"
    );
    let waited = if at_call {
        // It says "hold", or ends and closes the pipe.
        told.recv_timeout(minute).map(drop)
    } else {
        // Spread over scales: a child takes milliseconds in memory and
        // seconds on a disk.
        let limit = 8 << random.below(8);
        told.recv_timeout(Duration::from_millis(random.below(limit) as u64))
            .map(drop)
    };
    let stuck = at_call && waited == Err(mpsc::RecvTimeoutError::Timeout);
    child.kill().unwrap();
    let status = child.wait().unwrap();
    reader.join().unwrap();
    let killed = status.signal() == Some(9);
    let mut wrong = check(&root, made);
    let in_a_circle = journals(&root)
        .iter()
        .any(|text| text.contains("\nhop\t") && !text.contains("\nend\t"));
    CUT_IN_A_CIRCLE.fetch_add(u64::from(in_a_circle), SeqCst);
    if stuck {
        wrong.push("the child neither ended nor came to its call".into());
    }
    if !killed && !status.success() {
        wrong.push(format!("the child failed: {status}"));
    }
    // The mount ends with this process, so what is on it is copied off first.
    if !wrong.is_empty() && mounted.is_some() {
        let copied = Command::new("cp")
            .arg("-a")
            .args([root.join("t"), root.join("t-kept")])
            .status();
        wrong.push(format!("t copied to t-kept: {copied:?}"));
    }
    assert!(
        wrong.is_empty(),
        "seed {seed} (SPINE_SEED={seed} SPINE_TORTURE=1), tree kept at {}:\n{}",
        root.display(),
        wrong.join("\n")
    );
    if mounted.is_none() {
        fs::remove_dir_all(&root).unwrap();
    }
    killed
}

fn rounds() -> (u64, u64) {
    let count = number("SPINE_TORTURE").unwrap_or(20);
    (number("SPINE_SEED").unwrap_or(1), count)
}

fn report(what: &str, first: u64, count: u64, killed: u64, start: Instant) {
    println!(
        "torture {what}: {count} rounds, seeds {first}..={}, {killed} killed, {:.1} s",
        first + count - 1,
        start.elapsed().as_secs_f64()
    );
}

#[test]
fn nothing_is_lost_when_killed() {
    let (first, count) = rounds();
    let start = Instant::now();
    let killed = (first..first + count)
        .filter(|&seed| round(seed, false, None, ""))
        .count();
    report("plain", first, count, killed as u64, start);
}

#[test]
fn rename_many_nothing_is_lost_when_killed_in_a_batch() {
    let first = number("SPINE_SEED").unwrap_or(1);
    let count = number("SPINE_TORTURE").unwrap_or(30);
    let start = Instant::now();
    let killed = (first..first + count)
        .filter(|&seed| round(seed, false, None, "batch"))
        .count();
    report("batches", first, count, killed as u64, start);
    let in_a_circle = CUT_IN_A_CIRCLE.load(SeqCst);
    println!("torture batches: {in_a_circle} rounds ended inside a circle");
    // Or the rounds do not try what they are for.
    assert!(count < 30 || in_a_circle > 0);
}

/// Mounts a 2 MB tmpfs on `$1` and runs what follows. Exit 77 is "cannot".
const MOUNT: &str = r#"mount -t tmpfs -o size=2m spine-torture "$1" || exit 77; shift; exec "$@""#;

fn in_namespace(folder: &Path) -> Command {
    let mut command = Command::new("unshare");
    command.args(["-Urm", "sh", "-c", MOUNT, "sh"]).arg(folder);
    command
}

#[test]
fn nothing_is_lost_onto_a_full_filesystem() {
    let (first, count) = rounds();
    // Inside the namespace: one round, on the filesystem mounted for it.
    if let Some(root) = std::env::var_os(INSIDE) {
        let killed = round(first, true, Some(Path::new(&root)), "");
        println!("killed={killed}");
        return;
    }
    let probe = temporary("probe", 0);
    let can = in_namespace(&probe)
        .arg("true")
        .output()
        .is_ok_and(|out| out.status.success());
    fs::remove_dir(&probe).unwrap();
    if !can {
        eprintln!("torture full: skipped, no tmpfs without root (unshare -Urm)");
        return;
    }
    let start = Instant::now();
    let mut killed = 0;
    for seed in first..first + count {
        let root = temporary("full", seed);
        fs::create_dir(root.join("t")).unwrap();
        // The tmpfs lives as long as this run, so the check is made inside.
        let out = in_namespace(&root.join("t"))
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "nothing_is_lost_onto_a_full_filesystem"])
            .arg("--nocapture")
            .env(INSIDE, &root)
            .env("SPINE_SEED", seed.to_string())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        // What was on the tmpfs is gone; the rest of the tree is kept.
        assert!(
            out.status.success(),
            "seed {seed}, tree kept at {}:\n{said}{}",
            root.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        killed += u64::from(said.contains("killed=true"));
        fs::remove_dir_all(&root).unwrap();
    }
    report("full", first, count, killed, start);
}
