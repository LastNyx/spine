//! Files on the clipboard, to and from other programs: a client of
//! `ext_data_control_v1` on its own connection and thread, since GPUI reads and
//! writes only text and images. No GPUI types, and nothing here logs what is on
//! the clipboard.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{ErrorKind, PipeReader, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self as device, ExtDataControlDeviceV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{
    self as offer, ExtDataControlOfferV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
    self as source, ExtDataControlSourceV1,
};

use crate::ops::plan::Mode;
use crate::shelf::{local_file, uri_list};

const URI_LIST: &str = "text/uri-list";
const KDE_CUT: &str = "application/x-kde-cutselection";
const GNOME: &str = "x-special/gnome-copied-files";
/// The names a list is offered under as text.
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// Names the client that set the clipboard, and which time it did.
const MARK: &str = "application/x-spine-source;";
/// The longest list that is read.
const LIMIT: usize = 8 << 20;
/// How long another program has to give its list.
const WAIT: Duration = Duration::from_secs(2);
/// Readers of our list kept waiting at once; the oldest is dropped.
const READERS: usize = 64;

/// Why a list of files is not pasted.
#[derive(Debug, PartialEq)]
pub enum Refused {
    NotLocal,
    TooLarge,
}

impl Refused {
    pub fn message(&self) -> &'static str {
        match self {
            Refused::NotLocal => "Only files on this PC can be pasted",
            Refused::TooLarge => "The list of files is too long to paste",
        }
    }
}

/// What a paste finds.
#[derive(Debug, PartialEq)]
pub enum Content {
    /// Nothing newer than the shelf.
    Shelf,
    /// Files another program put there; `id` names that time it did.
    Files {
        paths: Vec<PathBuf>,
        mode: Mode,
        id: u64,
    },
    Refused(Refused),
    /// The other program did not give its list in time.
    Late,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// Another program took the clipboard, after this client had set it
    /// `after` times.
    Taken { after: u64 },
    /// The answer to `Clipboard::read`.
    Read(Content),
    /// There is no data control, or no longer.
    Off,
}

/// Who set what is on the clipboard.
#[derive(Debug, PartialEq)]
enum Owner {
    /// This client, with the number of the time it did.
    Ours(u64),
    /// A text field of this program, through GPUI.
    App,
    Theirs,
}

type Files = Option<(Vec<PathBuf>, Mode)>;
type Offers = Vec<(&'static str, Vec<u8>)>;

/// What a copy or a cut of `paths` puts on the clipboard.
fn offers(paths: &[PathBuf], mode: Mode) -> Offers {
    let list = uri_list(paths);
    let word = if mode == Mode::Move { "cut" } else { "copy" };
    let lines: Vec<&str> = std::iter::once(word).chain(list.lines()).collect();
    let mut offers: Offers = vec![(GNOME, lines.join("\n").into_bytes())];
    if mode == Mode::Move {
        offers.push((KDE_CUT, b"1".to_vec()));
    }
    for mime in std::iter::once(URI_LIST).chain(TEXT) {
        offers.push((mime, list.clone().into_bytes()));
    }
    offers
}

/// The files of the lines of a list, each a local file on `host`.
fn local_files<'a>(
    lines: impl Iterator<Item = &'a str>,
    host: &str,
) -> Result<Vec<PathBuf>, Refused> {
    let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    let mut paths = Vec::new();
    for line in lines {
        paths.push(local_file(line, host).ok_or(Refused::NotLocal)?);
    }
    Ok(paths)
}

/// The files of another program's list, and whether it cut them: only if a mark
/// says so and none says otherwise.
fn read_list(
    uris: &[u8],
    kde: Option<&[u8]>,
    gnome: Option<&[u8]>,
    host: &str,
) -> Result<Files, Refused> {
    if uris.len() > LIMIT {
        return Err(Refused::TooLarge);
    }
    let text = std::str::from_utf8(uris).map_err(|_| Refused::NotLocal)?;
    let mut paths = local_files(text.trim_end_matches('\0').lines(), host)?;
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    if paths.is_empty() {
        return Ok(None);
    }
    let kde = kde.map(|mark| mark == b"1");
    let gnome = gnome.map(|mark| {
        let text = std::str::from_utf8(mark).unwrap_or_default();
        let mut lines = text.trim_end_matches('\0').lines();
        lines.next() == Some("cut")
            && local_files(lines, host).is_ok_and(|mut theirs| {
                let mut seen = std::collections::HashSet::new();
                theirs.retain(|path| seen.insert(path.clone()));
                theirs == paths
            })
    });
    let marks = [kde, gnome];
    let cut = marks.contains(&Some(true)) && !marks.contains(&Some(false));
    Ok(Some((paths, if cut { Mode::Move } else { Mode::Copy })))
}

fn owner(mimes: &[String], token: &str, pid: u32) -> Owner {
    let ours = mimes.iter().find_map(|mime| {
        let (by, time) = mime.strip_prefix(MARK)?.split_once(';')?;
        (by == token).then(|| time.parse().ok())?
    });
    // GPUI names its own process on what its text fields copy.
    let app = format!("pid/{pid}");
    match ours {
        Some(time) => Owner::Ours(time),
        None if mimes.contains(&app) => Owner::App,
        None => Owner::Theirs,
    }
}

fn nonblocking(fd: impl AsFd) -> std::io::Result<()> {
    let flags = fcntl_getfl(&fd)?;
    Ok(fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?)
}

/// One form of a list on its way in.
struct Incoming {
    /// `None` once all of it is here.
    pipe: Option<PipeReader>,
    bytes: Vec<u8>,
}

impl Incoming {
    fn new(pipe: PipeReader) -> std::io::Result<Incoming> {
        nonblocking(&pipe)?;
        Ok(Incoming {
            pipe: Some(pipe),
            bytes: Vec::new(),
        })
    }

    /// Takes what is there, without waiting for more.
    fn take(&mut self) -> Result<(), Refused> {
        let mut part = [0; 1 << 16];
        while let Some(pipe) = &mut self.pipe {
            match pipe.read(&mut part) {
                Ok(0) => self.pipe = None,
                Ok(count) => {
                    self.bytes.extend_from_slice(&part[..count]);
                    if self.bytes.len() > LIMIT {
                        return Err(Refused::TooLarge);
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                // What is cut short cannot be told from what is whole.
                Err(_) => return Err(Refused::NotLocal),
            }
        }
        Ok(())
    }
}

/// Another program's list while it is read.
struct Reading {
    id: u64,
    /// The list, the KDE mark and the GNOME mark.
    parts: [Option<Incoming>; 3],
    deadline: Instant,
}

impl Reading {
    /// The answer, once there is one.
    fn answer(&mut self, now: Instant, host: &str) -> Option<Content> {
        for part in self.parts.iter_mut().flatten() {
            if let Err(refused) = part.take() {
                return Some(Content::Refused(refused));
            }
        }
        if self.parts.iter().flatten().any(|part| part.pipe.is_some()) {
            return (now >= self.deadline).then_some(Content::Late);
        }
        let [uris, kde, gnome] = &self.parts;
        let bytes = |part: &'_ Option<Incoming>| part.as_ref().map(|part| part.bytes.clone());
        let (kde, gnome) = (bytes(kde), bytes(gnome));
        let uris = bytes(uris).unwrap_or_default();
        Some(
            match read_list(&uris, kde.as_deref(), gnome.as_deref(), host) {
                Ok(Some((paths, mode))) => Content::Files {
                    paths,
                    mode,
                    id: self.id,
                },
                Ok(None) => Content::Shelf,
                Err(refused) => Content::Refused(refused),
            },
        )
    }
}

/// Our list on its way to a program that asked for it.
struct Outgoing {
    pipe: File,
    offers: Arc<Offers>,
    which: usize,
    written: usize,
}

impl Outgoing {
    /// Writes what the pipe takes now. True once there is nothing left to do.
    fn push(&mut self) -> bool {
        let bytes = &self.offers[self.which].1;
        while self.written < bytes.len() {
            match self.pipe.write(&bytes[self.written..]) {
                Ok(0) => return true,
                Ok(count) => self.written += count,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => return false,
                // The reader has gone.
                Err(_) => return true,
            }
        }
        true
    }
}

enum Command {
    Set { time: u64, offers: Offers },
    Read,
    Clear(u64),
}

/// The events that have not been taken yet.
#[derive(Default)]
pub struct Events(Mutex<(VecDeque<Event>, Option<Waker>)>);

impl Events {
    fn held(&self) -> MutexGuard<'_, (VecDeque<Event>, Option<Waker>)> {
        self.0.lock().unwrap_or_else(|held| held.into_inner())
    }

    fn put(&self, event: Event) {
        let mut held = self.held();
        held.0.push_back(event);
        if let Some(waker) = held.1.take() {
            waker.wake();
        }
    }

    pub async fn next(&self) -> Event {
        std::future::poll_fn(|context| {
            let mut held = self.held();
            match held.0.pop_front() {
                Some(event) => Poll::Ready(event),
                None => {
                    held.1 = Some(context.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

struct State {
    token: String,
    host: String,
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    handle: QueueHandle<State>,
    events: Arc<Events>,
    selection: Option<ExtDataControlOfferV1>,
    /// Counts the changes of the clipboard.
    changes: u64,
    /// How often it was set here, and the last of those heard back.
    sent: u64,
    heard: u64,
    reading: Option<Reading>,
    writing: Vec<Outgoing>,
    finished: bool,
}

impl State {
    fn owner(&self) -> Option<Owner> {
        let mimes = self.selection.as_ref()?.data::<Mutex<Vec<String>>>()?;
        let mimes = mimes.lock().unwrap_or_else(|held| held.into_inner());
        Some(owner(&mimes, &self.token, std::process::id()))
    }

    fn run(&mut self, command: Command) {
        match command {
            Command::Set { time, offers } => {
                let offers = Arc::new(offers);
                let source = self
                    .manager
                    .create_data_source(&self.handle, offers.clone());
                for (mime, _) in offers.iter() {
                    source.offer(mime.to_string());
                }
                source.offer(format!("{MARK}{};{time}", self.token));
                self.device.set_selection(Some(&source));
                self.sent = time;
            }
            Command::Read => match self.read() {
                Ok(Some(reading)) => self.reading = Some(reading),
                Ok(None) => self.events.put(Event::Read(Content::Shelf)),
                Err(_) => self.events.put(Event::Read(Content::Late)),
            },
            Command::Clear(id) => {
                // Only the very list that was moved.
                if id == self.changes && self.sent == self.heard && self.selection.is_some() {
                    self.device.set_selection(None);
                }
            }
        }
    }

    /// Asks for another program's list. `None` if the shelf is as new.
    fn read(&self) -> std::io::Result<Option<Reading>> {
        // What was just set here is not heard back yet, and is the newest.
        if self.sent != self.heard || self.owner() != Some(Owner::Theirs) {
            return Ok(None);
        }
        let Some(offer) = &self.selection else {
            return Ok(None);
        };
        let Some(mimes) = offer.data::<Mutex<Vec<String>>>() else {
            return Ok(None);
        };
        let mimes = mimes.lock().unwrap_or_else(|held| held.into_inner());
        let ask = |mime: &str| -> std::io::Result<Option<Incoming>> {
            if !mimes.iter().any(|offered| offered == mime) {
                return Ok(None);
            }
            let (read, write) = std::io::pipe()?;
            offer.receive(mime.into(), write.as_fd());
            // Sent before our end of the pipe is closed, with the fd copied.
            Ok(Some(Incoming::new(read)?))
        };
        let Some(list) = ask(URI_LIST)? else {
            return Ok(None);
        };
        Ok(Some(Reading {
            id: self.changes,
            parts: [Some(list), ask(KDE_CUT)?, ask(GNOME)?],
            deadline: Instant::now() + WAIT,
        }))
    }

    /// Moves every read and write on as far as it goes without waiting.
    fn advance(&mut self) {
        self.writing.retain_mut(|outgoing| !outgoing.push());
        if let Some(reading) = &mut self.reading
            && let Some(content) = reading.answer(Instant::now(), &self.host)
        {
            self.reading = None;
            self.events.put(Event::Read(content));
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut State,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ExtDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut State,
        _: &ExtDataControlDeviceV1,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match event {
            device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.selection, id) {
                    old.destroy();
                }
                state.changes += 1;
                match state.owner() {
                    Some(Owner::Ours(time)) => state.heard = time,
                    // One from before our own was taken up does not count.
                    Some(Owner::Theirs) if state.sent == state.heard => {
                        state.events.put(Event::Taken { after: state.sent });
                    }
                    _ => {}
                }
            }
            device::Event::PrimarySelection { id: Some(id) } => id.destroy(),
            device::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ExtDataControlDeviceV1, [
        device::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, Mutex::new(Vec::new())),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, Mutex<Vec<String>>> for State {
    fn event(
        _: &mut State,
        _: &ExtDataControlOfferV1,
        event: offer::Event,
        mimes: &Mutex<Vec<String>>,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let offer::Event::Offer { mime_type } = event {
            let mut mimes = mimes.lock().unwrap_or_else(|held| held.into_inner());
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<Offers>> for State {
    fn event(
        state: &mut State,
        source: &ExtDataControlSourceV1,
        event: source::Event,
        offers: &Arc<Offers>,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } => {
                let which = offers.iter().position(|(mime, _)| *mime == mime_type);
                let fd: OwnedFd = fd;
                if let Some(which) = which
                    && nonblocking(&fd).is_ok()
                {
                    if state.writing.len() == READERS {
                        state.writing.remove(0);
                    }
                    state.writing.push(Outgoing {
                        pipe: fd.into(),
                        offers: offers.clone(),
                        which,
                        written: 0,
                    });
                }
            }
            source::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
}

fn connect(
    connection: &Connection,
    events: &Arc<Events>,
) -> Result<(EventQueue<State>, State), String> {
    let (globals, mut queue) =
        registry_queue_init::<State>(connection).map_err(|error| error.to_string())?;
    let handle = queue.handle();
    let manager: ExtDataControlManagerV1 = globals
        .bind(&handle, 1..=1, ())
        .map_err(|_| "no ext_data_control_manager_v1")?;
    let seat: WlSeat = globals.bind(&handle, 1..=1, ()).map_err(|_| "no seat")?;
    let device = manager.get_data_device(&seat, &handle, ());
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let started = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let mut state = State {
        token: format!("{}-{}", std::process::id(), started.as_nanos()),
        host: host.trim().into(),
        manager,
        device,
        handle,
        events: events.clone(),
        selection: None,
        changes: 0,
        sent: 0,
        heard: 0,
        reading: None,
        writing: Vec::new(),
        finished: false,
    };
    // What is on the clipboard already.
    queue
        .roundtrip(&mut state)
        .map_err(|error| error.to_string())?;
    Ok((queue, state))
}

/// Serves until the window's side is gone, or the connection.
fn serve(
    mut queue: EventQueue<State>,
    mut state: State,
    commands: &Receiver<Command>,
    mut woken: UnixStream,
) -> Result<(), String> {
    let failed = |error: &dyn std::fmt::Display| error.to_string();
    loop {
        queue
            .dispatch_pending(&mut state)
            .map_err(|error| failed(&error))?;
        if state.finished {
            return Err("the compositor ended it".into());
        }
        loop {
            match commands.try_recv() {
                Ok(command) => state.run(command),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let full = match queue.flush() {
            Ok(()) => false,
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => true,
            Err(error) => return Err(failed(&error)),
        };
        state.advance();
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut wayland = PollFlags::IN;
        if full {
            wayland |= PollFlags::OUT;
        }
        let socket: BorrowedFd = guard.connection_fd();
        let mut fds = vec![
            PollFd::new(&socket, wayland),
            PollFd::new(&woken, PollFlags::IN),
        ];
        for outgoing in &state.writing {
            fds.push(PollFd::new(&outgoing.pipe, PollFlags::OUT));
        }
        let mut wait = None;
        if let Some(reading) = &state.reading {
            let pipes = reading
                .parts
                .iter()
                .flatten()
                .filter_map(|p| p.pipe.as_ref());
            fds.extend(pipes.map(|pipe| PollFd::new(pipe, PollFlags::IN)));
            let left = reading.deadline.saturating_duration_since(Instant::now());
            wait = Timespec::try_from(left).ok();
        }
        match poll(&mut fds, wait.as_ref()) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(failed(&error)),
        }
        let came = fds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP);
        drop(fds);
        if came {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(failed(&error)),
            }
        }
        let mut bytes = [0; 64];
        while woken.read(&mut bytes).is_ok_and(|count| count > 0) {}
    }
}

/// The window's end of the client.
pub struct Clipboard {
    commands: Sender<Command>,
    wake: UnixStream,
    events: Arc<Events>,
    on: Arc<AtomicBool>,
    /// How often the clipboard was set.
    set: u64,
}

impl Clipboard {
    /// Connects on a thread of its own. `None` if that cannot be started.
    pub fn start() -> Option<Clipboard> {
        Self::start_with(|| Connection::connect_to_env().map_err(|error| error.to_string()))
    }

    fn start_with(
        open: impl FnOnce() -> Result<Connection, String> + Send + 'static,
    ) -> Option<Clipboard> {
        let (wake, woken) = UnixStream::pair().ok()?;
        wake.set_nonblocking(true).ok()?;
        woken.set_nonblocking(true).ok()?;
        let (commands, received) = mpsc::channel();
        let events = Arc::new(Events::default());
        let on = Arc::new(AtomicBool::new(false));
        let (told, ready) = (events.clone(), on.clone());
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let done = open().and_then(|connection| {
                    let (queue, state) = connect(&connection, &told)?;
                    ready.store(true, Ordering::SeqCst);
                    serve(queue, state, &received, woken)
                });
                // In this order, so that whatever was asked is answered by `Off`.
                ready.store(false, Ordering::SeqCst);
                drop(received);
                if let Err(why) = done {
                    log::info!("clipboard: files are not shared with other programs: {why}");
                }
                told.put(Event::Off);
            })
            .ok()?;
        Some(Clipboard {
            commands,
            wake,
            events,
            on,
            set: 0,
        })
    }

    /// Whether there is data control. If not, GPUI's clipboard is used.
    pub fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    pub fn events(&self) -> Arc<Events> {
        self.events.clone()
    }

    fn send(&self, command: Command) -> bool {
        let sent = self.commands.send(command).is_ok();
        // A full wake pipe wakes the thread just as well.
        let _ = (&self.wake).write(&[0]);
        sent
    }

    /// Puts a copy or a cut of `paths` on the clipboard.
    pub fn put(&mut self, paths: &[PathBuf], mode: Mode) -> bool {
        self.set += 1;
        let (time, offers) = (self.set, offers(paths, mode));
        self.send(Command::Set { time, offers })
    }

    /// Asks what there is to paste; the answer is an `Event::Read`.
    pub fn read(&self) -> bool {
        self.send(Command::Read)
    }

    /// Empties the clipboard if it still holds the list `id`.
    pub fn clear(&self, id: u64) {
        self.send(Command::Clear(id));
    }

    /// Whether an `Event::Taken` is newer than all that was put here.
    pub fn newest(&self, after: u64) -> bool {
        after == self.set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(all: &[&str]) -> Vec<PathBuf> {
        all.iter().map(PathBuf::from).collect()
    }

    fn read(uris: &str, kde: Option<&str>, gnome: Option<&str>) -> Result<Files, Refused> {
        let bytes = |text: Option<&str>| text.map(|text| text.as_bytes().to_vec());
        let (kde, gnome) = (bytes(kde), bytes(gnome));
        read_list(uris.as_bytes(), kde.as_deref(), gnome.as_deref(), "box")
    }

    #[test]
    fn clip_a_copy_and_a_cut_are_offered_with_their_marks() {
        let all = paths(&["/a/x y", "/a/z"]);
        let list = b"file:///a/x%20y\r\nfile:///a/z\r\n".to_vec();
        let plain = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
        for (mode, word) in [(Mode::Copy, "copy"), (Mode::Move, "cut")] {
            let offered = offers(&all, mode);
            let get = |mime: &str| {
                let found = offered.iter().find(|(offered, _)| *offered == mime);
                found.map(|(_, bytes)| bytes.clone())
            };
            assert_eq!(get(URI_LIST), Some(list.clone()));
            for mime in plain {
                assert_eq!(get(mime), Some(list.clone()), "{mime}");
            }
            let gnome = format!("{word}\nfile:///a/x%20y\nfile:///a/z");
            assert_eq!(get(GNOME), Some(gnome.into_bytes()));
            let cut = (mode == Mode::Move).then(|| b"1".to_vec());
            assert_eq!(get(KDE_CUT), cut);
        }
    }

    #[test]
    fn clip_a_cut_is_known_by_either_mark_and_doubt_is_a_copy() {
        let list = "file:///a/x\r\n";
        let cut = "cut\nfile:///a/x";
        let copy = "copy\nfile:///a/x";
        let mode = |kde, gnome| read(list, kde, gnome).unwrap().unwrap().1;
        assert_eq!(mode(None, None), Mode::Copy);
        assert_eq!(mode(Some("1"), None), Mode::Move);
        assert_eq!(mode(None, Some(cut)), Mode::Move);
        assert_eq!(mode(Some("1"), Some(cut)), Mode::Move);
        for (kde, gnome) in [
            (Some("0"), None),
            (Some(""), None),
            (Some("yes"), Some(cut)),
            (Some("1"), Some(copy)),
            (Some("0"), Some(cut)),
            (None, Some(copy)),
            (None, Some("move\nfile:///a/x")),
            // The mark speaks of other files.
            (None, Some("cut\nfile:///a/other")),
            (Some("1"), Some("cut")),
        ] {
            assert_eq!(mode(kde, gnome), Mode::Copy, "{kde:?} {gnome:?}");
        }
    }

    #[test]
    fn clip_only_plain_local_files_are_read() {
        let read = |uris: &str| read(uris, Some("1"), None);
        let all = read("# c\r\nfile:///a/x\r\nfile://localhost/a/y\r\nfile://BOX/a/z/\r\n\0");
        let want = paths(&["/a/x", "/a/y", "/a/z"]);
        assert_eq!(all, Ok(Some((want, Mode::Move))));
        assert_eq!(read(""), Ok(None));
        assert_eq!(read("# nothing\r\n"), Ok(None));
        for no in [
            "file://other/a",
            "https://a/b",
            "trash:/a",
            "/a/b",
            "file:a",
            "file://a",
            "file:///a/../b",
            "file:///a/%2E./b",
            "file:///a%2",
            "file:///a%zz",
            "file:///a%00",
            "file:///",
            "file:///a\r\nwords",
        ] {
            assert_eq!(read(no), Err(Refused::NotLocal), "{no}");
        }
        let bad = read_list(b"file:///\xff", None, None, "box");
        assert_eq!(bad, Err(Refused::NotLocal));
        let long = format!("file:///{}", "a".repeat(LIMIT));
        assert_eq!(read(&long), Err(Refused::TooLarge));
    }

    #[test]
    fn clip_the_same_list_set_by_another_program_is_theirs() {
        let mimes = |all: &[&str]| all.iter().map(|m| m.to_string()).collect::<Vec<_>>();
        let who = |all: &[&str]| owner(&mimes(all), "7-1", 7);
        let mark = "application/x-spine-source;7-1;3";
        assert_eq!(who(&[URI_LIST, mark]), Owner::Ours(3));
        assert_eq!(who(&["text/plain", "pid/7"]), Owner::App);
        assert_eq!(who(&[URI_LIST, KDE_CUT, GNOME]), Owner::Theirs);
        // Another Spine, and another program's text.
        assert_eq!(who(&["application/x-spine-source;8-1;3"]), Owner::Theirs);
        assert_eq!(who(&["pid/8"]), Owner::Theirs);
    }

    fn reading(list: std::io::PipeReader, deadline: Instant) -> Reading {
        let list = Incoming::new(list).unwrap();
        Reading {
            id: 4,
            parts: [Some(list), None, None],
            deadline,
        }
    }

    #[test]
    fn clip_a_program_that_never_answers_is_given_up_at_the_time_limit() {
        let (read, mut write) = std::io::pipe().unwrap();
        let start = Instant::now();
        let mut reading = reading(read, start + WAIT);
        write.write_all(b"file:///a/x\r\n").unwrap();
        assert_eq!(reading.answer(start, "box"), None);
        assert_eq!(reading.answer(start + WAIT, "box"), Some(Content::Late));
        assert_eq!(WAIT, Duration::from_secs(2));
        drop(write);
        let want = Content::Files {
            paths: paths(&["/a/x"]),
            mode: Mode::Copy,
            id: 4,
        };
        // A child that another test is starting may hold the pipe open a while.
        let end = Instant::now() + Duration::from_secs(10);
        let content = loop {
            if let Some(content) = reading.answer(start, "box") {
                break content;
            }
            assert!(Instant::now() < end, "no end of the list");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(content, want);
    }

    #[test]
    fn clip_a_list_that_does_not_end_is_refused_at_the_limit() {
        let (read, mut write) = std::io::pipe().unwrap();
        let mut reading = reading(read, Instant::now() + Duration::from_secs(60));
        let writer = std::thread::spawn(move || while write.write_all(&[b'a'; 4096]).is_ok() {});
        let content = loop {
            if let Some(content) = reading.answer(Instant::now(), "box") {
                break content;
            }
        };
        assert_eq!(content, Content::Refused(Refused::TooLarge));
        drop(reading);
        writer.join().unwrap();
    }

    #[test]
    fn clip_a_slow_reader_gets_all_of_the_list_without_a_wait() {
        let (mut read, write) = std::io::pipe().unwrap();
        let fd = OwnedFd::from(write);
        nonblocking(&fd).unwrap();
        let bytes = vec![b'x'; 1 << 20];
        let mut outgoing = Outgoing {
            pipe: fd.into(),
            offers: Arc::new(vec![(URI_LIST, bytes.clone())]),
            which: 0,
            written: 0,
        };
        // Nobody reads: the call comes back with the rest still to write.
        assert!(!outgoing.push());
        let reader = std::thread::spawn(move || {
            let mut all = Vec::new();
            read.read_to_end(&mut all).unwrap();
            all
        });
        while !outgoing.push() {
            std::thread::yield_now();
        }
        drop(outgoing);
        assert_eq!(reader.join().unwrap(), bytes);
    }

    /// A compositor that has no globals at all.
    fn bare(mut stream: UnixStream) {
        let word = |bytes: &[u8]| u32::from_ne_bytes(bytes[..4].try_into().unwrap());
        let mut head = [0; 8];
        while stream.read_exact(&mut head).is_ok() {
            let (object, size) = (word(&head), word(&head[4..]) >> 16);
            let mut body = vec![0; size as usize - 8];
            stream.read_exact(&mut body).unwrap();
            // `wl_display.sync`: its callback is done, and its id free again.
            if object == 1 && word(&head[4..]) & 0xffff == 0 {
                let callback = word(&body);
                let done = [callback, 12 << 16, 0, 1, (12 << 16) | 1, callback];
                let done: Vec<u8> = done.iter().flat_map(|w| w.to_ne_bytes()).collect();
                if stream.write_all(&done).is_err() {
                    break;
                }
            }
        }
    }

    fn next(events: &Events) -> Event {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(event) = events.held().0.pop_front() {
                return event;
            }
            assert!(Instant::now() < end, "no event");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn clip_without_data_control_it_stays_off() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || bare(theirs));
        let clipboard = Clipboard::start_with(move || {
            Connection::from_socket(ours).map_err(|error| error.to_string())
        })
        .unwrap();
        assert_eq!(next(&clipboard.events()), Event::Off);
        assert!(!clipboard.on());
        assert!(!clipboard.read());
        server.join().unwrap();
        let none = Clipboard::start_with(|| Err("no compositor".into())).unwrap();
        assert_eq!(next(&none.events()), Event::Off);
        assert!(!none.on());
    }

    /// Two clients of one private compositor, each another program to the
    /// other. `SPINE_CLIP_SOCKET` is the path of its socket; the running
    /// desktop's variables are not looked at.
    #[test]
    #[ignore = "needs a private compositor in SPINE_CLIP_SOCKET"]
    fn clip_private_compositor() {
        let socket = std::env::var_os("SPINE_CLIP_SOCKET").expect("SPINE_CLIP_SOCKET");
        let client = || {
            let socket = socket.clone();
            let clipboard = Clipboard::start_with(move || {
                let stream = UnixStream::connect(socket).map_err(|error| error.to_string())?;
                Connection::from_socket(stream).map_err(|error| error.to_string())
            })
            .unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            while !clipboard.on() {
                assert!(Instant::now() < end, "no data control");
                std::thread::sleep(Duration::from_millis(1));
            }
            clipboard
        };
        // The next event that is not about who took the clipboard.
        let answer = |clipboard: &Clipboard| loop {
            match next(&clipboard.events()) {
                Event::Read(content) => return content,
                Event::Taken { .. } => {}
                Event::Off => panic!("off"),
            }
        };
        let settle = || std::thread::sleep(Duration::from_millis(300));
        let (mut spine, mut other) = (client(), client());
        let all = paths(&["/a/x y", "/a/z"]);

        assert!(spine.put(&all, Mode::Move));
        // Asked at once, before the compositor has said anything.
        assert!(spine.read());
        assert_eq!(answer(&spine), Content::Shelf);
        settle();
        assert!(other.read());
        let Content::Files { paths, mode, id } = answer(&other) else {
            panic!("no files");
        };
        assert_eq!((&paths, mode), (&all, Mode::Move));

        // Another list since: the old one's id no longer clears it.
        assert!(spine.put(&all, Mode::Copy));
        settle();
        other.clear(id);
        settle();
        assert!(other.read());
        let Content::Files { mode, id, .. } = answer(&other) else {
            panic!("cleared");
        };
        assert_eq!(mode, Mode::Copy);
        other.clear(id);
        settle();
        assert!(other.read());
        assert_eq!(answer(&other), Content::Shelf);

        // The same list set by the other one is theirs, and Spine is told.
        assert!(spine.put(&all, Mode::Move));
        settle();
        while spine.events().held().0.pop_front().is_some() {}
        assert!(other.put(&all, Mode::Copy));
        let Event::Taken { after } = next(&spine.events()) else {
            panic!("not told");
        };
        assert!(spine.newest(after));
        assert!(spine.read());
        assert!(matches!(
            answer(&spine),
            Content::Files {
                mode: Mode::Copy,
                ..
            }
        ));
    }
}
