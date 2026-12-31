//! The one way an outside program is run on a user's file: in `bwrap`, with a
//! read-only system, that one file and nothing else of the user's, no network,
//! and limits on memory, processor time, run time and output. `run_long` may
//! add one folder to write in, and limits only the memory then. No shell. It
//! blocks, so call it off the UI thread. No GPUI types.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, kill_process_group};

pub const BWRAP: &str = "/usr/bin/bwrap";
/// Where the program finds the one folder it may write in.
const OUTPUT: &str = "/out";
/// Where the program finds the input file.
pub const INPUT: &str = "/in/file";
/// Programs running at once.
const RUNNING: usize = 2;
const MEMORY: u64 = 1 << 30;
const CPU_SECONDS: u32 = 10;
/// How often a waiting run looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(20);
/// What is kept of what the program complains.
const COMPLAINT: usize = 4 << 10;
/// Characters of a complaint that go to the log.
const LOGGED: usize = 500;
/// Complaints remembered so as not to log them again.
const TOLD: usize = 64;

/// Tells a run whether its request is still wanted.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Held by whoever wants an answer; dropping it stops the run.
#[derive(Default)]
pub struct Ticket(Cancel);

impl Ticket {
    pub fn watch(&self) -> Cancel {
        self.0.clone()
    }

    pub fn cancel(&self) {
        self.0.0.store(true, Ordering::Relaxed);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Copy)]
pub struct Limits {
    /// Bytes of output.
    pub output: usize,
    /// Lines of output.
    pub lines: usize,
    /// Time on the clock: a program that only waits uses no processor.
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            output: 64 << 20,
            lines: usize::MAX,
            time: Duration::from_secs(20),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Error {
    /// There is no `bwrap`, so nothing is run.
    Missing,
    Cancelled,
    TooLong,
    TooMuch,
    /// The program failed, with what it complained.
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Missing => f.write_str("bwrap is not installed"),
            Error::Cancelled => f.write_str("no longer wanted"),
            Error::TooLong => f.write_str("it took too long"),
            Error::TooMuch => f.write_str("it gave too much"),
            Error::Failed(why) => f.write_str(why),
        }
    }
}

/// The places in use.
struct Places {
    running: usize,
    /// One of them is held by a spare run.
    spare: bool,
}

static SLOTS: (Mutex<Places>, Condvar) = (
    Mutex::new(Places {
        running: 0,
        spare: false,
    }),
    Condvar::new(),
);

/// One of the `RUNNING` places.
struct Slot {
    spare: bool,
}

impl Slot {
    /// A `spare` run is one in the background: only one of those has a place
    /// at a time, so the others are never all held up by them.
    fn take(cancel: &Cancel, spare: bool) -> Result<Slot, Error> {
        let (places, freed) = &SLOTS;
        let mut held = places.lock().unwrap_or_else(PoisonError::into_inner);
        while held.running >= RUNNING || (spare && held.spare) {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            held = freed
                .wait_timeout(held, LOOK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        held.running += 1;
        held.spare |= spare;
        Ok(Slot { spare })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (places, freed) = &SLOTS;
        let mut held = places.lock().unwrap_or_else(PoisonError::into_inner);
        held.running -= 1;
        if self.spare {
            held.spare = false;
        }
        // The one woken alone might be a spare run that may not go yet.
        freed.notify_all();
    }
}

/// The line for the log about a failed `program`, if it was not told before: a
/// missing library must not pass for a broken file.
fn news(
    told: &mut BTreeSet<String>,
    program: &str,
    complaint: &str,
    input: &Path,
) -> Option<String> {
    let complaint = complaint.replace(&*input.to_string_lossy(), "the file");
    let lines: Vec<&str> = complaint
        .split(char::is_control)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    // Addresses differ from run to run.
    let mut parts = lines.join("; ");
    let mut from = 0;
    while let Some(at) = parts[from..].find("0x").map(|at| from + at + 2) {
        let digits = parts[at..]
            .find(|c: char| !c.is_ascii_hexdigit())
            .unwrap_or(parts.len() - at);
        parts.replace_range(at..at + digits, "…");
        from = at;
    }
    let said: String = parts.chars().take(LOGGED).collect();
    let line = format!("{program} failed: {said}");
    if told.contains(&line) {
        return None;
    }
    if told.len() >= TOLD {
        told.clear();
    }
    told.insert(line.clone());
    Some(line)
}

static TOLD_LINES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Killed and reaped however the run ends, with its whole process group:
/// while `bwrap` is still setting up, `--die-with-parent` does not hold yet.
struct Running {
    child: Child,
    reaped: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        // The leader first, so that it starts nothing more. Until it is waited
        // for, its number names no other group.
        let _ = self.child.kill();
        let _ = kill_process_group(Pid::from_child(&self.child), Signal::KILL);
        let _ = self.child.wait();
    }
}

/// The command for `program` in the box. With `writable`, it works in that
/// folder, the only one it can change, and has no limit on processor time.
fn boxed<A: AsRef<OsStr>>(
    program: &str,
    args: &[A],
    input: &Path,
    writable: Option<&Path>,
) -> Command {
    // A session of its own: no terminal to reach, and one group to kill.
    let mut command = Command::new("/usr/bin/setsid");
    command
        .arg(BWRAP)
        .args(["--unshare-all", "--die-with-parent"])
        .args(["--clearenv", "--setenv", "PATH", "/usr/bin"])
        .args(["--setenv", "HOME", "/tmp"])
        .args(["--ro-bind", "/usr", "/usr"])
        .args(["--ro-bind-try", "/etc/fonts", "/etc/fonts"])
        // Without it, fontconfig reads every font of the system anew each time.
        .args([
            "--ro-bind-try",
            "/var/cache/fontconfig",
            "/var/cache/fontconfig",
        ])
        // Where Debian and Ubuntu point some libraries through.
        .args(["--ro-bind-try", "/etc/alternatives", "/etc/alternatives"])
        .args(["--symlink", "usr/lib", "/lib"])
        .args(["--symlink", "usr/lib64", "/lib64"])
        .args(["--symlink", "usr/bin", "/bin"])
        .args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"])
        .arg("--ro-bind")
        .arg(input)
        .arg(INPUT);
    match writable {
        Some(folder) => command
            .arg("--bind")
            .arg(folder)
            .args([OUTPUT, "--chdir", OUTPUT]),
        None => command.args(["--chdir", "/tmp"]),
    };
    command
        .args(["--", "/usr/bin/prlimit"])
        .arg(format!("--as={MEMORY}"));
    if writable.is_none() {
        command.arg(format!("--cpu={CPU_SECONDS}"));
    }
    command
        .args(["--core=0", "--"])
        .arg(Path::new("/usr/bin").join(program))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Why `run_long` ended before the program did.
#[derive(Debug)]
pub enum Stop<E> {
    /// It could not be run or followed.
    Box(Error),
    /// The caller ended it.
    Asked(E),
}

/// Takes a piece of what a program printed, with whether it was a complaint.
pub type Heard<'a, E> = dyn FnMut(bool, &[u8]) -> Result<(), E> + 'a;

/// Runs a program for as long as it takes: it takes none of the places of the
/// short runs and has no deadline. `heard` gets each piece it prints, with
/// whether that was a complaint. `watch` is called at its start and then at
/// least every `LOOK` or so; an error of either kills the program. With
/// `writable` it can change that folder and nothing else. Answers the exit
/// code, `None` if a signal ended it.
///
/// With `typed`, the program reads that and a newline on its stdin, which is
/// then closed; without, its stdin is null. It is written before the program
/// is followed, so it must be short enough to fit a pipe (4 KB).
pub fn run_long<A: AsRef<OsStr>, E>(
    program: &str,
    args: &[A],
    input: &Path,
    writable: Option<&Path>,
    typed: Option<&[u8]>,
    heard: &mut Heard<E>,
    watch: &mut dyn FnMut() -> Result<(), E>,
) -> Result<Option<i32>, Stop<E>> {
    let failed = |why: io::Error| Stop::Box(Error::Failed(why.to_string()));
    let input = std::path::absolute(input).map_err(failed)?;
    if !Path::new(BWRAP).exists() {
        return Err(Stop::Box(Error::Missing));
    }
    let mut command = boxed(program, args, &input, writable);
    if typed.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = Running {
        child: command.spawn().map_err(failed)?,
        reaped: false,
    };
    if let Some(typed) = typed
        && let Some(mut pipe) = child.child.stdin.take()
    {
        // A program that ended already did not want it.
        let _ = pipe.write_all(typed).and_then(|()| pipe.write_all(b"\n"));
    }
    let mut out = child.child.stdout.take();
    let mut err = child.child.stderr.take();
    let mut chunk = [0; 16 << 10];
    let wait = Timespec {
        tv_sec: 0,
        tv_nsec: LOOK.subsec_nanos().into(),
    };
    let mut looked: Option<Instant> = None;
    loop {
        if looked.is_none_or(|at| at.elapsed() >= LOOK) {
            watch().map_err(Stop::Asked)?;
            looked = Some(Instant::now());
        }
        if out.is_none() && err.is_none() {
            // Both pipes are closed; it may still take its time to leave.
            if let Some(status) = child.child.try_wait().map_err(failed)? {
                child.reaped = true;
                return Ok(status.code());
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let (out_ready, err_ready) = {
            let mut fds = Vec::new();
            if let Some(out) = &out {
                fds.push(PollFd::new(out, PollFlags::IN));
            }
            if let Some(err) = &err {
                fds.push(PollFd::new(err, PollFlags::IN));
            }
            match poll(&mut fds, Some(&wait)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(failed(e.into())),
            }
            let mut ready = fds.iter().map(|fd| !fd.revents().is_empty());
            let first = out.is_some() && ready.next() == Some(true);
            (first, ready.next() == Some(true))
        };
        if out_ready && let Some(pipe) = &mut out {
            match pipe.read(&mut chunk).map_err(failed)? {
                0 => out = None,
                read => heard(false, &chunk[..read]).map_err(Stop::Asked)?,
            }
        }
        if err_ready && let Some(pipe) = &mut err {
            match pipe.read(&mut chunk).map_err(failed)? {
                0 => err = None,
                read => heard(true, &chunk[..read]).map_err(Stop::Asked)?,
            }
        }
    }
}

/// Runs `/usr/bin/<program>` with `args`, the file `input` at `INPUT`, and
/// returns what it printed.
pub fn run<A: AsRef<OsStr>>(
    program: &str,
    args: &[A],
    input: &Path,
    limits: Limits,
    cancel: &Cancel,
) -> Result<Vec<u8>, Error> {
    let (output, ended) = run_partial(program, args, input, limits, cancel);
    ended.map(|()| output)
}

/// `run`, which also returns what was printed before it went wrong. Output is
/// `TooMuch` past either limit.
pub fn run_partial<A: AsRef<OsStr>>(
    program: &str,
    args: &[A],
    input: &Path,
    limits: Limits,
    cancel: &Cancel,
) -> (Vec<u8>, Result<(), Error>) {
    let mut output = Vec::new();
    let ended = collect(program, args, input, limits, cancel, false, &mut output);
    (output, ended)
}

/// `run_partial` for work in the background, which leaves a place free for
/// what is on show.
pub fn run_spare<A: AsRef<OsStr>>(
    program: &str,
    args: &[A],
    input: &Path,
    limits: Limits,
    cancel: &Cancel,
) -> (Vec<u8>, Result<(), Error>) {
    let mut output = Vec::new();
    let ended = collect(program, args, input, limits, cancel, true, &mut output);
    (output, ended)
}

fn collect<A: AsRef<OsStr>>(
    program: &str,
    args: &[A],
    input: &Path,
    limits: Limits,
    cancel: &Cancel,
    spare: bool,
    output: &mut Vec<u8>,
) -> Result<(), Error> {
    let failed = |why: io::Error| Error::Failed(why.to_string());
    // Binding a folder would show all that is in it.
    if !std::fs::metadata(input).map_err(failed)?.is_file() {
        return Err(Error::Failed("not a file".into()));
    }
    let input = std::path::absolute(input).map_err(failed)?;
    let _slot = Slot::take(cancel, spare)?;
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if !Path::new(BWRAP).exists() {
        return Err(Error::Missing);
    }
    let mut child = Running {
        child: boxed(program, args, &input, None).spawn().map_err(failed)?,
        reaped: false,
    };
    let mut out = child.child.stdout.take();
    let mut err = child.child.stderr.take();
    let (mut lines, mut complaint) = (0, Vec::new());
    let deadline = Instant::now() + limits.time;
    let mut chunk = [0; 16 << 10];
    let wait = Timespec {
        tv_sec: 0,
        tv_nsec: LOOK.subsec_nanos().into(),
    };
    while out.is_some() || err.is_some() {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if Instant::now() > deadline {
            return Err(Error::TooLong);
        }
        let (out_ready, err_ready) = {
            let mut fds = Vec::new();
            if let Some(out) = &out {
                fds.push(PollFd::new(out, PollFlags::IN));
            }
            if let Some(err) = &err {
                fds.push(PollFd::new(err, PollFlags::IN));
            }
            match poll(&mut fds, Some(&wait)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(failed(e.into())),
            }
            let mut ready = fds.iter().map(|fd| !fd.revents().is_empty());
            let first = out.is_some() && ready.next() == Some(true);
            (first, ready.next() == Some(true))
        };
        if out_ready && let Some(pipe) = &mut out {
            match pipe.read(&mut chunk).map_err(failed)? {
                0 => out = None,
                read if output.len() + read > limits.output => return Err(Error::TooMuch),
                read => {
                    output.extend_from_slice(&chunk[..read]);
                    lines += chunk[..read].iter().filter(|&&b| b == b'\n').count();
                    if lines > limits.lines {
                        return Err(Error::TooMuch);
                    }
                }
            }
        }
        if err_ready && let Some(pipe) = &mut err {
            match pipe.read(&mut chunk).map_err(failed)? {
                0 => err = None,
                read => {
                    let room = COMPLAINT - complaint.len();
                    complaint.extend_from_slice(&chunk[..read.min(room)]);
                }
            }
        }
    }
    // Both pipes are closed; it may still take its time to leave.
    loop {
        if let Some(status) = child.child.try_wait().map_err(failed)? {
            child.reaped = true;
            if status.success() {
                return Ok(());
            }
            let complaint = String::from_utf8_lossy(&complaint).trim().to_string();
            let ended = status.to_string();
            let said = if complaint.is_empty() {
                &ended
            } else {
                &complaint
            };
            let mut told = TOLD_LINES.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(line) = news(&mut told, program, said, &input) {
                log::warn!("{line}");
            }
            return Err(Error::Failed(complaint));
        }
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if Instant::now() > deadline {
            return Err(Error::TooLong);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::fs;

    fn sample() -> (Sample, std::path::PathBuf) {
        let temp = Sample::create().unwrap();
        let input = temp.dir().join("input.txt");
        fs::write(&input, "hello").unwrap();
        (temp, input)
    }

    fn call(program: &str, args: &[&str], input: &Path, limits: Limits) -> Result<Vec<u8>, Error> {
        run(program, args, input, limits, &Cancel::default())
    }

    #[test]
    fn only_the_input_is_visible_and_there_is_no_network() {
        let (temp, input) = sample();
        let read = |program, args: &[&str]| call(program, args, &input, Limits::default());
        assert_eq!(read("cat", &[INPUT]).unwrap(), b"hello");
        // Neither the file's folder, nor the file under its own name.
        let folder = temp.dir().to_str().unwrap();
        assert!(matches!(read("ls", &[folder]), Err(Error::Failed(_))));
        assert_eq!(read("ls", &["/in"]).unwrap(), b"file\n");
        // Only the loopback of its own.
        let devices = String::from_utf8(read("cat", &["/proc/net/dev"]).unwrap()).unwrap();
        let names: Vec<&str> = devices
            .lines()
            .skip(2)
            .filter_map(|line| Some(line.split_once(':')?.0.trim()))
            .collect();
        assert_eq!(names, ["lo"]);
        // Nothing can be written to it.
        assert!(read("cp", &["/proc/net/dev", INPUT]).is_err());
        assert_eq!(fs::read(&input).unwrap(), b"hello");
        assert!(matches!(
            call("ls", &[INPUT], temp.dir(), Limits::default()),
            Err(Error::Failed(_))
        ));
    }

    #[test]
    fn of_etc_only_the_fonts_and_the_alternatives_are_seen() {
        let (_temp, input) = sample();
        let list = |folder| call("ls", &["-A", folder], &input, Limits::default()).unwrap();
        let there: String = ["alternatives", "fonts"]
            .into_iter()
            .filter(|name| Path::new("/etc").join(name).exists())
            .map(|name| format!("{name}\n"))
            .collect();
        assert_eq!(String::from_utf8(list("/etc")).unwrap(), there);
        // Not on every system.
        if let Ok(links) = fs::read_dir("/etc/alternatives") {
            let seen = String::from_utf8(list("/etc/alternatives")).unwrap();
            assert_eq!(seen.lines().count(), links.count());
        }
    }

    #[test]
    fn the_font_cache_can_be_read_and_not_written() {
        let folder = "/var/cache/fontconfig";
        let Ok(files) = fs::read_dir(folder) else {
            eprintln!("skipped: there is no {folder} on this system");
            return;
        };
        let (_temp, input) = sample();
        let read = |program, args: &[&str]| {
            String::from_utf8(call(program, args, &input, Limits::default()).unwrap()).unwrap()
        };
        assert_eq!(read("ls", &["-A", folder]).lines().count(), files.count());
        // Bound for reading only, whoever owns it.
        let mounts = read("cat", &["/proc/self/mountinfo"]);
        let options = mounts.lines().find_map(|line| {
            let mut fields = line.split(' ').skip(4);
            (fields.next() == Some(folder)).then(|| fields.next())?
        });
        assert!(options.is_some_and(|options| options.split(',').any(|o| o == "ro")));
    }

    #[test]
    fn a_complaint_is_told_once_in_one_line_without_the_path_of_the_file() {
        let mut told = BTreeSet::new();
        let input = Path::new("/home/someone/a film.mp4");
        let said = "bwrap: Can't find source path /home/someone/a film.mp4\n\n  gone\r\n";
        let line = "ffprobe failed: bwrap: Can't find source path the file; gone";
        assert_eq!(
            news(&mut told, "ffprobe", said, input).as_deref(),
            Some(line)
        );
        assert_eq!(news(&mut told, "ffprobe", said, input), None);
        // The same words from another program are news.
        assert!(news(&mut told, "ffmpeg", said, input).is_some());
        // An address differs each run and does not make it news.
        let at = |address| format!("[mov @ {address}] moov atom not found");
        let first = news(&mut told, "ffprobe", &at("0x55d0c1a2"), input);
        assert_eq!(
            first.as_deref(),
            Some("ffprobe failed: [mov @ 0x…] moov atom not found")
        );
        assert_eq!(news(&mut told, "ffprobe", &at("0x7f00ffee"), input), None);
    }

    #[test]
    fn what_is_told_stays_small() {
        let mut told = BTreeSet::new();
        let input = Path::new("/home/someone/file");
        let long = "é".repeat(COMPLAINT);
        let line = news(&mut told, "ffprobe", &long, input).unwrap();
        assert!(line.chars().count() < 600);
        for number in 0..2 * TOLD {
            news(&mut told, "ffprobe", &format!("number {number}"), input);
        }
        assert!(told.len() <= TOLD);
        // Full or not, something new is still told.
        assert!(news(&mut told, "ffmpeg", "libblas.so.3: missing", input).is_some());
    }

    #[test]
    fn a_program_that_runs_too_long_or_prints_too_much_is_stopped() {
        let (_temp, input) = sample();
        let short = Limits {
            time: Duration::from_millis(300),
            ..Limits::default()
        };
        let started = Instant::now();
        assert_eq!(call("sleep", &["30"], &input, short), Err(Error::TooLong));
        let small = Limits {
            output: 1 << 20,
            ..Limits::default()
        };
        let none: [&str; 0] = [];
        assert_eq!(call("yes", &none, &input, small), Err(Error::TooMuch));
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn a_listing_cut_at_its_line_limit_keeps_what_was_read() {
        let (_temp, input) = sample();
        let few = Limits {
            lines: 3,
            ..Limits::default()
        };
        let none: [&str; 0] = [];
        let (said, ended) = run_partial("yes", &none, &input, few, &Cancel::default());
        assert_eq!(ended, Err(Error::TooMuch));
        assert!(said.starts_with(b"y\ny\ny\ny\n"));
    }

    /// Whether a process has `argument` on its command line.
    fn running(argument: &str) -> bool {
        fs::read_dir("/proc").unwrap().flatten().any(|process| {
            fs::read(process.path().join("cmdline"))
                .is_ok_and(|line| line.split(|&b| b == 0).any(|a| a == argument.as_bytes()))
        })
    }

    /// Also while `bwrap` is still setting up, when nothing inside has asked to
    /// die with it yet.
    #[test]
    fn a_request_dropped_at_once_leaves_nothing_running() {
        let (_temp, input) = sample();
        for micros in (0..60).map(|step| step * 150) {
            let seconds = format!("28.{}{micros:05}", std::process::id());
            let ticket = Ticket::default();
            let cancel = ticket.watch();
            let (argument, input) = (seconds.clone(), input.clone());
            let run = std::thread::spawn(move || {
                run("sleep", &[argument], &input, Limits::default(), &cancel)
            });
            let started = Instant::now();
            while !running(&seconds) && !run.is_finished() {
                assert!(started.elapsed() < Duration::from_secs(10), "never ran");
            }
            std::thread::sleep(Duration::from_micros(micros));
            drop(ticket);
            assert_eq!(run.join().unwrap(), Err(Error::Cancelled));
            let ended = Instant::now();
            while running(&seconds) {
                assert!(
                    ended.elapsed() < Duration::from_secs(5),
                    "still alive, dropped after {micros} µs"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn the_child_dies_when_the_request_is_dropped() {
        let (_temp, input) = sample();
        let seconds = format!("29.{}", std::process::id());
        let ticket = Ticket::default();
        let cancel = ticket.watch();
        let argument = seconds.clone();
        let run = std::thread::spawn(move || {
            run("sleep", &[argument], &input, Limits::default(), &cancel)
        });
        let started = Instant::now();
        while !running(&seconds) {
            assert!(started.elapsed() < Duration::from_secs(10), "never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(ticket);
        assert_eq!(run.join().unwrap(), Err(Error::Cancelled));
        while running(&seconds) {
            assert!(started.elapsed() < Duration::from_secs(10), "still alive");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
