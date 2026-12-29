//! The program log: one file per run, for tracing a fault afterwards. It
//! stays on this PC. No GPUI types.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Metadata, Record};
use rustix::fs::{FlockOperation, OFlags, flock};

use crate::listing::Date;
use crate::lock::Locked;

/// A log stops growing here.
const LIMIT: u64 = 5 << 20;
/// Of that, what only a panic and the last line may still take.
const RESERVE: u64 = 512 << 10;
/// Room left for the line that ends a run, and the one that says it is full.
const LAST: u64 = 256;
/// Runs whose logs are kept, this one too.
const KEPT: usize = 10;
/// Lines that can wait for the disk.
const QUEUE: usize = 1024;
/// The longest message, in bytes.
const LONGEST: usize = 16 << 10;
/// The longest the end of a run waits for the disk.
const PATIENCE: Duration = Duration::from_secs(2);
/// The level of the line that says a run is over.
const END: &str = "END";

static FILE: OnceLock<Program> = OnceLock::new();

/// Where `log` records go: warnings and errors of Spine to stderr too, and all
/// that is wanted to the file of this run, once there is one.
struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        wanted(metadata.level(), metadata.target())
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let ours = is_spine(record.target());
        let message = record.args().to_string();
        if ours && record.level() <= Level::Warn {
            // A closed stderr is no reason to panic.
            let _ = writeln!(io::stderr(), "{}", escape(&message));
        }
        if let Some(program) = FILE.get() {
            if ours {
                program.line(record.level(), &message);
            } else {
                let message = format!("{}: {message}", record.target());
                program.line(record.level(), &message);
            }
        }
    }

    fn flush(&self) {
        if let Some(program) = FILE.get() {
            program.flush();
        }
    }
}

fn is_spine(target: &str) -> bool {
    target == "spine" || target.starts_with("spine::")
}

/// Warnings and errors of every crate, and what Spine tells besides.
fn wanted(level: Level, target: &str) -> bool {
    level <= Level::Warn || (level == Level::Info && is_spine(target))
}

/// Takes the `log` records from here on; they go to stderr until `start`.
pub fn install() {
    if log::set_logger(&Logger).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

/// `$XDG_STATE_HOME/spine/log`.
pub fn folder() -> Option<PathBuf> {
    folder_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn folder_from(state: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute =
        |path: Option<OsString>| path.map(PathBuf::from).filter(|path| path.is_absolute());
    let state = absolute(state).or_else(|| Some(absolute(home)?.join(".local/state")))?;
    Some(state.join("spine/log"))
}

/// Opens the file of this run in `folder` and has panics written to it.
/// Without a file Spine runs as before.
pub fn start(folder: Option<PathBuf>) {
    let opened = folder
        .ok_or_else(|| io::Error::other("no home folder"))
        .and_then(|folder| Program::open(&folder, header()));
    let program = match opened {
        Ok(program) => program,
        Err(error) => {
            log::warn!("no log for this run: {error}");
            return;
        }
    };
    let sink = program.sink.clone();
    if FILE.set(program).is_err() {
        return;
    }
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("no message");
        let place = info.location().map(ToString::to_string);
        sink.panic(message, place.as_deref().unwrap_or("an unknown place"));
        before(info);
    }));
}

/// Writes the last line: the run ends as it should.
pub fn end() {
    if let Some(program) = FILE.get() {
        program.end();
    }
}

/// What a fault is read against: the program and the system, and nothing of
/// the rest of the environment.
fn header() -> Vec<String> {
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let of = |name| std::env::var(name).unwrap_or_else(|_| "unknown".into());
    vec![
        format!(
            "spine {} commit {} ({})",
            env!("CARGO_PKG_VERSION"),
            option_env!("SPINE_COMMIT").unwrap_or("unknown"),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
        ),
        format!("kernel {}", kernel.trim()),
        format!(
            "desktop {}, session {}",
            of("XDG_CURRENT_DESKTOP"),
            of("XDG_SESSION_TYPE")
        ),
    ]
}

/// So that nothing in a message, a file name least, can start a line.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// The local time to the millisecond.
fn now() -> (Date, u32, u32) {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let unknown = Date {
        year: 0,
        month: 0,
        day: 0,
        hour: 0,
        minute: 0,
    };
    let (date, second) = i64::try_from(since.as_secs())
        .ok()
        .and_then(Date::local_to_the_second)
        .unwrap_or((unknown, 0));
    (date, second, since.subsec_millis())
}

/// One line: time, level, thread, message.
fn formatted(level: &str, message: &str) -> String {
    let mut cut = message.len().min(LONGEST);
    while !message.is_char_boundary(cut) {
        cut -= 1;
    }
    let (date, second, millis) = now();
    let thread = std::thread::current();
    let name = match thread.name() {
        Some(name) => escape(name),
        None => format!("{:?}", thread.id()),
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{second:02}.{millis:03} {level:5} [{name}] {}\n",
        date.year,
        date.month,
        date.day,
        date.hour,
        date.minute,
        escape(&message[..cut]),
    )
}

/// The file of this run, held with `flock` as long as this lives.
struct Sink {
    file: Locked,
    size: AtomicU64,
    full: AtomicBool,
}

impl Sink {
    /// Appends `text` if the file stays within `limit`; `false` if not.
    fn write(&self, text: &str, limit: u64) -> io::Result<bool> {
        let length = text.len() as u64;
        let fits = self
            .size
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |size| {
                (size + length <= limit).then_some(size + length)
            });
        if fits.is_err() {
            return Ok(false);
        }
        (&*self.file).write_all(text.as_bytes())?;
        Ok(true)
    }

    /// A line of the queue; the first that no longer fits says so.
    fn usual(&self, text: &str) -> io::Result<()> {
        if self.full.load(Ordering::SeqCst) || self.write(text, LIMIT - RESERVE)? {
            return Ok(());
        }
        self.full.store(true, Ordering::SeqCst);
        let full = formatted("WARN", "the log is full at 5 MB; no more lines are written");
        self.write(&full, LIMIT - RESERVE + LAST)?;
        Ok(())
    }

    /// Written at once, by the panicking thread: it takes no lock of ours and
    /// does not panic.
    fn panic(&self, message: &str, place: &str) {
        let head = formatted("ERROR", &format!("panic: {message} at {place}"));
        let _ = self.write(&head, LIMIT - LAST);
        let trace = std::backtrace::Backtrace::force_capture().to_string();
        let mut lines = String::new();
        for line in trace.lines() {
            let line = formatted("ERROR", &format!("backtrace: {line}"));
            if lines.len() + line.len() > RESERVE as usize / 4 {
                break;
            }
            let _ = lines.write_str(&line);
        }
        let _ = self.write(&lines, LIMIT - LAST);
        let _ = self.file.sync_data();
    }
}

enum Message {
    Line(String),
    End(String, SyncSender<()>),
    Flush(SyncSender<()>),
}

/// The queue to the one thread that writes the log.
struct Program {
    sender: SyncSender<Message>,
    sink: Arc<Sink>,
    dropped: Arc<AtomicUsize>,
    #[cfg(test)]
    writer: std::thread::JoinHandle<()>,
}

impl Program {
    fn open(folder: &Path, header: Vec<String>) -> io::Result<Program> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        let (name, file) = create(folder)?;
        // A file system without locks only means that nothing is removed.
        let _ = flock(&file, FlockOperation::NonBlockingLockExclusive);
        let sink = Arc::new(Sink {
            file: Locked::new(file),
            size: AtomicU64::new(0),
            full: AtomicBool::new(false),
        });
        let dropped = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = sync_channel(QUEUE);
        let header: Vec<String> = header.iter().map(|line| formatted("INFO", line)).collect();
        let writer = std::thread::Builder::new().name("log".into()).spawn({
            let (folder, sink, dropped) = (folder.to_path_buf(), sink.clone(), dropped.clone());
            move || {
                for line in &header {
                    let _ = sink.usual(line);
                }
                sweep(&folder, &name, &sink);
                write_all(&receiver, &sink, &dropped);
            }
        })?;
        #[cfg(not(test))]
        drop(writer);
        Ok(Program {
            sender,
            sink,
            dropped,
            #[cfg(test)]
            writer,
        })
    }

    /// Never waits: a line that finds the queue full is counted instead.
    fn line(&self, level: Level, message: &str) {
        let line = formatted(level.as_str(), message);
        if self.sender.try_send(Message::Line(line)).is_err() {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Sends and waits for the answer, but not for ever.
    fn ask(&self, message: impl FnOnce(SyncSender<()>) -> Message) {
        let (answer, answered) = sync_channel(1);
        let mut message = message(answer);
        let since = Instant::now();
        while let Err(TrySendError::Full(back)) = self.sender.try_send(message) {
            if since.elapsed() > PATIENCE {
                return;
            }
            message = back;
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = answered.recv_timeout(PATIENCE);
    }

    fn flush(&self) {
        self.ask(Message::Flush);
    }

    fn end(&self) {
        let line = formatted(END, "the run ended");
        self.ask(|answer| Message::End(line, answer));
    }

    /// Waits for the writer and lets the file go.
    #[cfg(test)]
    fn close(self) {
        drop(self.sender);
        self.writer.join().unwrap();
    }
}

/// What is told of the lines that did not fit in the queue.
fn dropped_lines(count: usize) -> String {
    match count {
        1 => "1 line was dropped".into(),
        _ => format!("{count} lines were dropped"),
    }
}

/// The writer thread: the queue to the file, until the queue is gone.
fn write_all(receiver: &Receiver<Message>, sink: &Sink, dropped: &AtomicUsize) {
    let tell_dropped = || {
        let count = dropped.swap(0, Ordering::SeqCst);
        if count > 0 {
            let line = formatted("WARN", &dropped_lines(count));
            if sink.usual(&line).is_err() {
                dropped.fetch_add(count, Ordering::SeqCst);
            }
        }
    };
    let mut ended = false;
    for message in receiver {
        match message {
            Message::Line(line) => {
                if !ended && sink.usual(&line).is_err() {
                    dropped.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                tell_dropped();
            }
            Message::Flush(answer) => {
                tell_dropped();
                let _ = answer.send(());
            }
            Message::End(line, answer) => {
                tell_dropped();
                let _ = sink.write(&line, LIMIT);
                let _ = sink.file.sync_data();
                ended = true;
                let _ = answer.send(());
            }
        }
    }
}

/// A new file in `folder`, whose name starts with the date and time.
fn create(folder: &Path) -> io::Result<(String, File)> {
    let (date, second, millis) = now();
    let process = std::process::id();
    for millis in millis.. {
        let name = format!(
            "{:04}{:02}{:02}-{:02}{:02}{second:02}.{millis:03}-{process}.log",
            date.year, date.month, date.day, date.hour, date.minute
        );
        let created = File::options()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(folder.join(&name));
        match created {
            Ok(file) => return Ok((name, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    unreachable!("a free name is found or an error returned")
}

/// Whether `name` is one that `create` makes.
fn ours(name: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let Some(stem) = name.strip_suffix(".log") else {
        return false;
    };
    let mut parts = stem.split(['-', '.']);
    let fixed = [8, 6, 3]
        .iter()
        .all(|&length| parts.next().is_some_and(|p| p.len() == length && digits(p)));
    fixed && parts.next().is_some_and(digits) && parts.next().is_none()
}

/// The log at `path`, if it is a file of its own that no running Spine holds.
/// It is held until dropped.
fn take(path: &Path) -> Option<Locked> {
    let file = File::options()
        .read(true)
        .append(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    flock(&file, FlockOperation::NonBlockingLockExclusive).ok()?;
    let file = Locked::new(file);
    file.metadata().ok()?.is_file().then_some(file)
}

/// Names the earlier runs that stopped without their last line, each once, and
/// removes the logs beyond the newest `KEPT`.
fn sweep(folder: &Path, own: &str, sink: &Sink) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    // Of the entry itself: a symlink is no file here.
    let mut logs: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| ours(name) && name != own)
        .collect();
    logs.sort();
    for name in &logs {
        let _ = note_unended(&folder.join(name), name, sink);
    }
    let linked = folder
        .symlink_metadata()
        .map_or(true, |data| data.is_symlink());
    if linked {
        return;
    }
    let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
    for name in &logs[..logs.len().saturating_sub(KEPT - 1)] {
        let path = folder.join(name);
        if let Some(_held) = take(&path) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn note_unended(path: &Path, name: &str, sink: &Sink) -> Option<()> {
    let file = take(path)?;
    let length = file.metadata().ok()?.len();
    (&*file)
        .seek(SeekFrom::Start(length.saturating_sub(64 << 10)))
        .ok()?;
    let mut tail = Vec::new();
    (&*file).take(64 << 10).read_to_end(&mut tail).ok()?;
    let ended = tail
        .split(|&b| b == b'\n')
        .any(|line| String::from_utf8_lossy(line).split_whitespace().nth(2) == Some(END));
    // An empty one is of a run that has only just made it.
    if ended || length == 0 {
        return Some(());
    }
    let said = format!("the run of {name} was stopped or crashed");
    sink.usual(&formatted("WARN", &said)).ok()?;
    let mut mark = formatted(
        END,
        "a later run noted that this one was stopped or crashed",
    );
    if tail.last() != Some(&b'\n') {
        mark.insert(0, '\n');
    }
    (&*file).write_all(mark.as_bytes()).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    pub(crate) struct Temp(pub PathBuf);

    impl Temp {
        pub(crate) fn new(label: &str) -> Temp {
            let name = format!("spine-log-{label}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    const CHILD: &str = "SPINE_LOG_CHILD";
    const FOLDER: &str = "SPINE_LOG_FOLDER";

    /// What a child process is to do, and in which folder.
    pub(crate) fn child_task() -> Option<(String, PathBuf)> {
        Some((std::env::var(CHILD).ok()?, std::env::var_os(FOLDER)?.into()))
    }

    /// This test binary again, running only the test `name`.
    pub(crate) fn child(name: &str, task: &str, folder: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([name, "--exact", "--nocapture"])
            .env(CHILD, task)
            .env(FOLDER, folder)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// The names of the logs in `folder`, oldest first.
    fn names(folder: &Path) -> Vec<String> {
        let mut all: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        all.sort();
        all
    }

    /// What the logs in `folder` hold, oldest first.
    pub(crate) fn texts(folder: &Path) -> Vec<String> {
        names(folder)
            .iter()
            .map(|name| fs::read_to_string(folder.join(name)).unwrap())
            .collect()
    }

    fn open(folder: &Path) -> Program {
        let program = Program::open(folder, vec!["spine test".into()]).unwrap();
        program.flush();
        program
    }

    const UNENDED: &str = "was stopped or crashed";

    #[test]
    fn lock_ends_of_a_log_with_its_run() {
        let temp = Temp::new("lock-run");
        let program = open(&temp.0);
        let path = temp.0.join(&names(&temp.0)[0]);
        let copy = program.sink.file.try_clone().unwrap();
        assert!(take(&path).is_none());
        program.close();
        assert!(take(&path).is_some());
        drop(copy);
    }

    #[test]
    fn lock_ends_of_an_old_log_after_the_look_at_it() {
        let temp = Temp::new("lock-old");
        let path = temp.0.join("old.log");
        fs::write(&path, "x").unwrap();
        let held = take(&path).unwrap();
        let copy = held.try_clone().unwrap();
        assert!(take(&path).is_none());
        drop(held);
        assert!(take(&path).is_some());
        drop(copy);
    }

    #[test]
    fn log_child_process() {
        let Some((task, folder)) = child_task() else {
            return;
        };
        if !matches!(task.as_str(), "panic" | "wait" | "no-folder") {
            return;
        }
        install();
        start(Some(folder.clone()));
        match task.as_str() {
            "panic" => {
                let caught = std::panic::catch_unwind(|| panic!("caught\nfake line"));
                assert!(caught.is_err());
                let thread = std::thread::Builder::new().name("worker".into());
                let lost = thread.spawn(|| panic!("boom")).unwrap().join();
                assert!(lost.is_err());
                std::process::abort();
            }
            "wait" => {
                log::logger().flush();
                fs::write(folder.join("../ready"), "").unwrap();
                std::thread::sleep(Duration::from_secs(60));
            }
            _ => {
                log::error!("still running");
                end();
            }
        }
    }

    const HERE: &str = "log_file::tests::log_child_process";

    #[test]
    fn log_panic_leaves_message_place_and_backtrace() {
        let temp = Temp::new("panic");
        let folder = temp.0.join("log");
        let status = child(HERE, "panic", &folder).status().unwrap();
        assert!(!status.success());
        let text = &texts(&folder)[0];
        let line = |part: &str| text.lines().find(|line| line.contains(part)).unwrap();
        let boom = line("panic: boom");
        assert!(boom.contains("ERROR [worker] ") && boom.contains("src/log_file.rs:"));
        // Also one that was caught, on one line.
        line("panic: caught\\nfake line");
        assert!(text.contains("ERROR [worker] backtrace:    0: "), "{text}");
        let next = open(&folder);
        next.close();
        assert!(texts(&folder)[1].contains(UNENDED));
    }

    #[test]
    fn log_killed_run_is_named_by_the_next_one_once() {
        let temp = Temp::new("killed");
        let folder = temp.0.join("log");
        let mut running = child(HERE, "wait", &folder).spawn().unwrap();
        for _ in 0..2000 {
            if temp.0.join("ready").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = names(&folder)[0].clone();
        // While it runs it is held, and not named.
        let during = open(&folder);
        during.end();
        during.close();
        assert!(!texts(&folder)[1].contains(UNENDED));
        running.kill().unwrap();
        running.wait().unwrap();
        let next = open(&folder);
        next.end();
        next.close();
        let said = format!("the run of {first} {UNENDED}");
        assert!(texts(&folder)[2].contains(&said));
        open(&folder).close();
        assert!(!texts(&folder)[3].contains(UNENDED));
    }

    #[test]
    fn log_normal_end_is_not_named() {
        let temp = Temp::new("ended");
        let first = open(&temp.0);
        // A message cannot pass for the end.
        first.line(Level::Info, "x\n2026 12 END [main] the run ended");
        first.end();
        first.line(Level::Error, "after the end");
        first.close();
        open(&temp.0).close();
        let texts = texts(&temp.0);
        assert!(texts[0].lines().last().unwrap().contains(" END "));
        assert!(!texts[1].contains(UNENDED));
    }

    #[test]
    fn log_eleventh_run_removes_the_oldest_and_nothing_else() {
        let temp = Temp::new("old");
        let folder = temp.0.join("log");
        fs::create_dir(&folder).unwrap();
        let old = |day: u32| format!("200001{day:02}-000000.000-1.log");
        for day in 3..=12 {
            fs::write(folder.join(old(day)), "x x END [main] the run ended\n").unwrap();
        }
        // Older than all: a held log, a symlink and two foreign things.
        let held = File::create(folder.join(old(1))).unwrap();
        flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
        let target = temp.0.join("target");
        fs::write(&target, "mine").unwrap();
        std::os::unix::fs::symlink(&target, folder.join(old(2))).unwrap();
        fs::write(folder.join("notes.log"), "mine").unwrap();
        fs::create_dir(folder.join(old(0))).unwrap();
        open(&folder).close();
        let left = names(&folder);
        for kept in [old(0), old(1), old(2), "notes.log".into()] {
            assert!(left.contains(&kept), "{kept}");
        }
        // Nine old ones and the new one.
        assert!(!left.contains(&old(3)));
        assert!(left.contains(&old(4)) && left.len() == 14, "{left:?}");
        assert_eq!(fs::read_to_string(target).unwrap(), "mine");
    }

    #[test]
    fn log_stops_growing_at_the_cap() {
        let temp = Temp::new("cap");
        let program = open(&temp.0);
        let long = "a".repeat(10_000);
        for _ in 0..700 {
            program.line(Level::Error, &long);
            program.flush();
        }
        program.end();
        program.close();
        let text = &texts(&temp.0)[0];
        assert!(text.len() as u64 <= LIMIT && text.len() as u64 > LIMIT / 2);
        assert_eq!(text.matches("the log is full").count(), 1);
        assert!(text.lines().last().unwrap().contains(" END "));
    }

    #[test]
    fn log_dropped_lines_are_counted_and_told() {
        let temp = Temp::new("dropped");
        let program = open(&temp.0);
        for _ in 0..20_000 {
            program.line(Level::Error, "flood");
        }
        program.end();
        program.close();
        let text = &texts(&temp.0)[0];
        let written = text.matches(" flood").count();
        let dropped: usize = text
            .lines()
            .filter_map(|line| {
                line.strip_suffix(" lines were dropped")
                    .or_else(|| line.strip_suffix(" line was dropped"))
            })
            .map(|line| line.rsplit(' ').next().unwrap().parse::<usize>().unwrap())
            .sum();
        assert_eq!(written + dropped, 20_000);
    }

    #[test]
    fn log_one_dropped_line_is_singular() {
        assert_eq!(dropped_lines(1), "1 line was dropped");
        assert_eq!(dropped_lines(2), "2 lines were dropped");
    }

    #[test]
    fn log_file_name_with_a_newline_is_one_line() {
        let temp = Temp::new("newline");
        let program = open(&temp.0);
        program.line(Level::Error, "a\nb\r\t\u{1b}[2J\u{2028}c: no");
        program.close();
        let text = &texts(&temp.0)[0];
        assert!(text.contains("a\\nb\\r\\t\\u{1b}[2J\\u{2028}c: no\n"));
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn log_is_private() {
        let temp = Temp::new("private");
        let folder = temp.0.join("state/spine/log");
        open(&folder).close();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&folder.join(&names(&folder)[0])), 0o600);
    }

    #[test]
    fn log_folder_that_cannot_be_made_still_starts() {
        let temp = Temp::new("impossible");
        let file = temp.0.join("file");
        fs::write(&file, "").unwrap();
        assert!(Program::open(&file.join("log"), Vec::new()).is_err());
        let status = child(HERE, "no-folder", &file.join("log"))
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn log_folder_is_in_the_state_folder() {
        let of = |state: Option<&str>, home: Option<&str>| {
            folder_from(state.map(Into::into), home.map(Into::into))
        };
        assert_eq!(of(Some("/s"), Some("/h")), Some("/s/spine/log".into()));
        let usual = Some("/h/.local/state/spine/log".into());
        assert_eq!(of(None, Some("/h")), usual);
        assert_eq!(of(Some("relative"), Some("/h")), usual);
        assert_eq!(of(None, None), None);
    }

    #[test]
    fn log_takes_warnings_of_all_and_info_of_spine() {
        assert!(wanted(Level::Warn, "gpui"));
        assert!(wanted(Level::Info, "spine::jobs") && wanted(Level::Info, "spine"));
        assert!(!wanted(Level::Info, "gpui") && !wanted(Level::Info, "spineless"));
        assert!(!wanted(Level::Debug, "spine"));
    }
}
