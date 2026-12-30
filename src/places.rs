//! The places column: Home, the XDG folders, the pinned folders and the
//! mounted drives. No GPUI types.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::task::{Poll, Waker};
use std::thread;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;

use crate::pins::Pins;

/// How long a drive may take to tell its free space.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// The XDG folders, in the order they are listed.
const XDG: [&[u8]; 8] = [
    b"DESKTOP",
    b"DOCUMENTS",
    b"DOWNLOAD",
    b"MUSIC",
    b"PICTURES",
    b"VIDEOS",
    b"TEMPLATES",
    b"PUBLICSHARE",
];

const NETWORK: [&str; 11] = [
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "ceph",
    "glusterfs",
    "davfs",
    "fuse.davfs",
    "fuse.glusterfs",
    "fuse.sshfs",
    "fuse.rclone",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub path: PathBuf,
    pub name: String,
    pub drive: bool,
}

/// One line of a `mountinfo` table.
struct Mount {
    /// The folder of the filesystem that is mounted.
    root: Vec<u8>,
    point: PathBuf,
    kind: Vec<u8>,
    source: OsString,
}

impl Mount {
    fn parse(line: &[u8]) -> Option<Mount> {
        let mut fields = line.split(|&byte| byte == b' ');
        let root = unescape(fields.nth(3)?);
        let point = PathBuf::from(OsString::from_vec(unescape(fields.next()?)));
        // Any number of optional fields end at a lone dash.
        fields.find(|field| *field == b"-")?;
        let kind = fields.next()?.to_vec();
        let source = OsString::from_vec(unescape(fields.next()?));
        Some(Mount {
            root,
            point,
            kind,
            source,
        })
    }

    fn network(&self) -> bool {
        NETWORK.iter().any(|kind| kind.as_bytes() == self.kind)
    }

    /// Whether reading it may wait for a server or a program, or mount
    /// something: `autofs` mounts at a look inside. `fuseblk` is a local disk
    /// behind ntfs-3g or exfat-fuse.
    fn remote(&self) -> bool {
        let fuse = self.kind.starts_with(b"fuse") && self.kind != b"fuseblk";
        self.network() || fuse || self.kind == b"autofs"
    }

    /// Whether a real disk is behind it.
    fn block(&self) -> bool {
        let source = self.source.as_bytes();
        source.starts_with(b"/dev/")
            && ![&b"/dev/loop"[..], b"/dev/ram", b"/dev/zram"]
                .iter()
                .any(|prefix| source.starts_with(prefix))
    }

    /// Whether the disk mounted here is the system's own.
    fn system_disk(&self) -> bool {
        ["/", "/home", "/usr", "/var"]
            .iter()
            .any(|point| self.point == Path::new(point))
            || self.point.starts_with("/boot")
            || self.point.starts_with("/efi")
    }

    /// Whether this is a mount point of the system, not one to browse to.
    fn hidden(&self) -> bool {
        let under = |folder| self.point.starts_with(folder);
        self.system_disk()
            || ["/root", "/srv", "/opt", "/tmp", "/nix"]
                .iter()
                .any(|point| self.point == Path::new(point))
            || ["/var", "/usr", "/snap", "/etc", "/dev", "/proc", "/sys"]
                .into_iter()
                .any(under)
            || (under("/run") && !under("/run/media"))
    }
}

/// Every mount point of a `mountinfo` table, and whether it is remote: a
/// network, FUSE or `autofs` mount, but not a local disk mounted by FUSE.
pub fn mounts(table: &[u8]) -> Vec<(PathBuf, bool)> {
    table
        .split(|&byte| byte == b'\n')
        .filter_map(Mount::parse)
        .map(|mount| {
            let remote = mount.remote();
            (mount.point, remote)
        })
        .collect()
}

/// Undoes the `\040` kind of escape of the mount table.
fn unescape(field: &[u8]) -> Vec<u8> {
    decode(field, b"\\", 3, 8)
}

/// Replaces every `prefix` followed by `digits` digits of `radix` by the byte
/// they stand for.
pub(crate) fn decode(mut text: &[u8], prefix: &[u8], digits: usize, radix: u32) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(text.len());
    while let Some((&first, rest)) = text.split_first() {
        let byte = text
            .strip_prefix(prefix)
            .and_then(|rest| rest.get(..digits))
            .filter(|code| code.iter().all(|&c| char::from(c).is_digit(radix)))
            .and_then(|code| std::str::from_utf8(code).ok())
            .and_then(|code| u8::from_str_radix(code, radix).ok());
        match byte {
            Some(byte) => {
                decoded.push(byte);
                text = &text[prefix.len() + digits..];
            }
            None => {
                decoded.push(first);
                text = rest;
            }
        }
    }
    decoded
}

/// The name a `/dev/disk/by-label` entry stands for.
fn decode_label(name: &[u8]) -> String {
    String::from_utf8_lossy(&decode(name, b"\\x", 2, 16)).into_owned()
}

/// The last part of a path, or all of a root.
pub(crate) fn last_part(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The mounted drives of a `mountinfo` table; `label` is that of a device.
pub fn drives(table: &[u8], label: impl Fn(&OsStr) -> Option<String>) -> Vec<Place> {
    let mounts: Vec<Mount> = table
        .split(|&byte| byte == b'\n')
        .filter_map(Mount::parse)
        .collect();
    // One for each source: the mount of the least deep folder, so that bind
    // mounts and further subvolumes are left out.
    let mut picked: HashMap<&OsStr, usize> = HashMap::new();
    for (ix, mount) in mounts.iter().enumerate() {
        // Only btrfs mounts a drive by a folder other than its root.
        let whole = mount.network() || mount.kind == b"btrfs" || mount.root == b"/";
        if !(mount.network() || mount.block()) || !whole || mount.hidden() {
            continue;
        }
        let best = picked.entry(&mount.source).or_insert(ix);
        if mount.root.len() < mounts[*best].root.len() {
            *best = ix;
        }
    }
    for mount in &mounts {
        if mount.block() && mount.system_disk() {
            picked.remove(mount.source.as_os_str());
        }
    }
    let mut picked: Vec<usize> = picked.into_values().collect();
    picked.sort_unstable();
    picked
        .into_iter()
        .map(|ix| {
            let mount = &mounts[ix];
            let label = mount.block().then(|| label(&mount.source)).flatten();
            Place {
                name: label.unwrap_or_else(|| last_part(&mount.point)),
                path: mount.point.clone(),
                drive: true,
            }
        })
        .collect()
}

/// Home, then the folders `user-dirs.dirs` names that exist.
pub fn folders(home: &Path, config: Option<&[u8]>, exists: impl Fn(&Path) -> bool) -> Vec<Place> {
    let mut named: [Option<PathBuf>; XDG.len()] = Default::default();
    for line in config.unwrap_or_default().split(|&byte| byte == b'\n') {
        let Some(line) = line.trim_ascii().strip_prefix(b"XDG_") else {
            continue;
        };
        let Some(ix) = XDG.iter().position(|key| {
            line.strip_prefix(*key)
                .is_some_and(|rest| rest.starts_with(b"_DIR="))
        }) else {
            continue;
        };
        let value = &line[XDG[ix].len() + b"_DIR=".len()..];
        let Some(value) = value
            .strip_prefix(b"\"")
            .and_then(|value| value.strip_suffix(b"\""))
        else {
            continue;
        };
        let path = |bytes: &[u8]| PathBuf::from(OsString::from_vec(bytes.to_vec()));
        if let Some(rest) = value.strip_prefix(b"$HOME/") {
            named[ix] = Some(home.join(path(rest)));
        } else if value.starts_with(b"/") {
            named[ix] = Some(path(value));
        }
    }
    let mut places = vec![Place {
        path: home.to_path_buf(),
        name: "Home".into(),
        drive: false,
    }];
    for path in named.into_iter().flatten() {
        // A folder that is turned off is set to Home itself.
        if places.iter().all(|place| place.path != path) && exists(&path) {
            places.push(Place {
                name: last_part(&path),
                path,
                drive: false,
            });
        }
    }
    places
}

/// The place that holds `folder`; the deepest one if several do.
pub fn current(places: &[Place], folder: &Path) -> Option<usize> {
    (0..places.len())
        .filter(|&ix| folder.starts_with(&places[ix].path))
        .max_by_key(|&ix| places[ix].path.components().count())
}

/// One row of the places column.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub place: Place,
    /// The user pinned this folder.
    pub pin: bool,
    /// A pin whose folder is not there now.
    pub missing: bool,
    /// The open folder is here, most exactly.
    pub current: bool,
}

/// Which of `pins` are not folders now. Blocks: not for the UI thread.
pub fn missing(pins: &[PathBuf]) -> HashSet<PathBuf> {
    pins.iter().filter(|path| !path.is_dir()).cloned().collect()
}

/// What a click on a pin says when its folder is not there.
pub fn gone(path: &Path) -> String {
    format!("{} is not there", path.display())
}

/// The places column: the standard folders, then the pins in the user's
/// order, then the drives. Only the most exact place is marked as current;
/// a pin whose folder is not there is not.
pub fn column(places: &[Place], pins: &Pins, missing: &HashSet<PathBuf>, open: &Path) -> Vec<Row> {
    fn plain(place: Place) -> Row {
        Row {
            place,
            pin: false,
            missing: false,
            current: false,
        }
    }
    let mut rows: Vec<Row> = Vec::with_capacity(places.len() + pins.paths().len());
    rows.extend(
        places
            .iter()
            .filter(|place| !place.drive)
            .cloned()
            .map(plain),
    );
    for path in pins.paths() {
        rows.push(Row {
            place: Place {
                name: last_part(path),
                path: path.clone(),
                drive: false,
            },
            pin: true,
            missing: missing.contains(path),
            current: false,
        });
    }
    rows.extend(
        places
            .iter()
            .filter(|place| place.drive)
            .cloned()
            .map(plain),
    );
    let holders: Vec<(usize, Place)> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.missing)
        .map(|(ix, row)| (ix, row.place.clone()))
        .collect();
    let shown: Vec<Place> = holders.iter().map(|(_, place)| place.clone()).collect();
    if let Some(at) = current(&shown, open) {
        rows[holders[at].0].current = true;
    }
    rows
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The mounts whose free space is still being asked for.
#[derive(Clone, Default)]
pub struct Asking(Arc<Mutex<HashSet<PathBuf>>>);

impl Asking {
    /// What `stat` says about `path`, waiting `timeout` at most. A mount that
    /// has not answered keeps its one thread and is not asked again until it
    /// does. Blocks: not for the UI thread.
    pub fn ask(
        &self,
        path: &Path,
        timeout: Duration,
        stat: impl FnOnce(&Path) -> Option<u64> + Send + 'static,
    ) -> Option<u64> {
        if !lock(&self.0).insert(path.to_path_buf()) {
            return None;
        }
        let (send, answer) = mpsc::channel();
        let (asking, asked) = (self.clone(), path.to_path_buf());
        let thread = thread::Builder::new().spawn(move || {
            let answered = stat(&asked);
            lock(&asking.0).remove(&asked);
            // Nobody listens after the timeout.
            send.send(answered).ok();
        });
        if thread.is_err() {
            lock(&self.0).remove(path);
        }
        answer.recv_timeout(timeout).ok().flatten()
    }
}

/// The bytes an ordinary user may still write at `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Reads the places from the disk.
fn gather(home: &Path, config: &Path) -> Vec<Place> {
    let config = fs::read(config.join("user-dirs.dirs")).ok();
    let mut places = folders(home, config.as_deref(), Path::is_dir);
    let labels: HashMap<PathBuf, String> = fs::read_dir("/dev/disk/by-label")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let device = fs::canonicalize(entry.path()).ok()?;
            Some((device, decode_label(entry.file_name().as_bytes())))
        })
        .collect();
    let table = fs::read("/proc/self/mountinfo").unwrap_or_default();
    places.extend(drives(&table, |device| {
        labels.get(&fs::canonicalize(device).ok()?).cloned()
    }));
    places
}

/// The newest places that have not been taken yet.
#[derive(Default)]
pub struct Feed(Mutex<(Option<Vec<Place>>, Option<Waker>)>);

impl Feed {
    fn put(&self, places: Vec<Place>) {
        let mut feed = lock(&self.0);
        feed.0 = Some(places);
        if let Some(waker) = feed.1.take() {
            waker.wake();
        }
    }

    pub async fn next(&self) -> Vec<Place> {
        std::future::poll_fn(|context| {
            let mut feed = lock(&self.0);
            match feed.0.take() {
                Some(places) => Poll::Ready(places),
                None => {
                    feed.1 = Some(context.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}

/// Waits for the mount table to change. False if that cannot be told.
fn changed(mounts: &fs::File) -> bool {
    let mut fds = [PollFd::new(mounts, PollFlags::PRI)];
    loop {
        match poll(&mut fds, None) {
            Ok(_) => return true,
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

/// Feeds the places now and after every change of the mount table, from a
/// thread of its own.
pub fn follow(home: PathBuf, config: PathBuf) -> Arc<Feed> {
    let feed = Arc::new(Feed::default());
    let out = feed.clone();
    let spawned = thread::Builder::new().spawn(move || {
        // Opened before the first read, so that no change falls between.
        let mounts = fs::File::open("/proc/self/mounts");
        loop {
            out.put(gather(&home, &config));
            if !mounts.as_ref().is_ok_and(changed) {
                break;
            }
        }
    });
    if let Err(error) = spawned {
        log::error!("places: {error}");
    }
    feed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A system disk with btrfs subvolumes, then drives of every kind.
    const MOUNTS: &str = r"23 30 0:21 / /proc rw,nosuid shared:12 - proc proc rw
24 30 0:22 / /sys rw,nosuid shared:6 - sysfs sysfs rw
30 1 0:27 /@ / rw,noatime shared:1 - btrfs /dev/nvme0n1p2 rw,subvol=/@
31 30 0:27 /@home /home rw,noatime shared:29 - btrfs /dev/nvme0n1p2 rw,subvol=/@home
32 30 0:27 /@log /var/log rw,noatime shared:31 - btrfs /dev/nvme0n1p2 rw,subvol=/@log
33 30 259:1 / /boot rw,relatime shared:33 - vfat /dev/nvme0n1p1 rw
34 30 7:0 / /snap/core22/1234 ro,nodev shared:35 - squashfs /dev/loop0 ro
35 30 7:1 / /mnt/image ro shared:36 - iso9660 /dev/loop1 ro
36 30 0:45 / /run/user/1000/doc rw,nosuid shared:37 - fuse.portal portal rw
37 30 0:46 / /run/user/1000/gvfs rw,nosuid shared:38 - fuse.gvfsd-fuse gvfsd-fuse rw
40 30 8:17 / /run/media/ben/My\040Data rw,nosuid shared:40 - fuseblk /dev/sdb1 rw
41 30 0:50 / /mnt/nas rw,relatime shared:41 - cifs //nas/share\040one rw
42 30 0:51 / /home/ben/server rw shared:42 - nfs4 server:/export rw
43 30 0:52 /@games /mnt/games rw shared:43 - btrfs /dev/sdc1 rw,subvol=/@games
44 30 0:52 /@games/saves /mnt/saves rw shared:43 - btrfs /dev/sdc1 rw,subvol=/@games
45 30 8:17 /photos /home/ben/photos rw shared:40 - fuseblk /dev/sdb1 rw
46 30 8:33 /music /home/ben/music rw - ext4 /dev/sdd1 rw
47 30 0:60 / /tmp/.mount_app ro - fuse.app app ro
";

    fn drive(path: &str, name: &str) -> Place {
        Place {
            path: path.into(),
            name: name.into(),
            drive: true,
        }
    }

    #[test]
    fn only_real_drives_and_network_mounts_are_listed() {
        let label = |device: &OsStr| (device == "/dev/sdb1").then(|| "My Data".to_string());
        assert_eq!(
            drives(MOUNTS.as_bytes(), label),
            [
                drive("/run/media/ben/My Data", "My Data"),
                drive("/mnt/nas", "nas"),
                drive("/home/ben/server", "server"),
                drive("/mnt/games", "games"),
            ]
        );
    }

    #[test]
    fn automounts_and_fuse_are_remote_but_a_local_fuse_disk_is_not() {
        let table = b"50 30 0:70 / /mnt/auto rw - autofs systemd-1 rw
51 30 8:49 / /mnt/ntfs rw - fuseblk /dev/sde1 rw
52 30 0:71 / /mnt/ssh rw - fuse.sshfs ben@host: rw
53 30 0:72 / /mnt/smb rw - cifs //nas/share rw
54 30 0:73 / /run/user/1000/doc rw - fuse.portal portal rw
55 30 0:74 / /sys/fs/fuse/connections rw - fusectl fusectl rw
56 30 8:65 / /mnt/disk rw - ext4 /dev/sdf1 rw
";
        let remote: Vec<bool> = mounts(table)
            .into_iter()
            .map(|(_, remote)| remote)
            .collect();
        assert_eq!(remote, [true, false, true, true, true, true, false]);
    }

    #[test]
    fn a_broken_table_lists_nothing() {
        let table = b"\nnonsense\n1 2 3:4 / /mnt/x rw\n1 2 3:4 / /mnt/y rw -\n";
        assert_eq!(drives(table, |_| None), []);
    }

    #[test]
    fn labels_are_decoded() {
        assert_eq!(decode_label(br"My\x20Data"), "My Data");
        assert_eq!(decode_label(br"a\x2fb\x5cc"), r"a/b\c");
        assert_eq!(decode_label(br"odd\x2"), r"odd\x2");
        assert_eq!(decode_label(br"odd\xzz"), r"odd\xzz");
    }

    fn names(places: &[Place]) -> Vec<&str> {
        places.iter().map(|place| place.name.as_str()).collect()
    }

    #[test]
    fn folders_are_the_existing_xdg_ones_under_their_real_names() {
        let config = br##"# written by xdg-user-dirs-update
XDG_DOWNLOAD_DIR="$HOME/Unduhan"
XDG_DOCUMENTS_DIR="$HOME/Dokumen"
XDG_PICTURES_DIR="/data/Gambar"
XDG_MUSIC_DIR="$HOME/gone"
XDG_DESKTOP_DIR="$HOME/"
XDG_VIDEOS_DIR="$HOME/Unduhan"
"##;
        let places = folders(Path::new("/home/ben"), Some(config), |path| {
            !path.ends_with("gone")
        });
        assert_eq!(names(&places), ["Home", "Dokumen", "Unduhan", "Gambar"]);
        assert_eq!(places[1].path, Path::new("/home/ben/Dokumen"));
        assert_eq!(places[3].path, Path::new("/data/Gambar"));
        assert!(places.iter().all(|place| !place.drive));
    }

    #[test]
    fn a_missing_or_odd_user_dirs_file_still_gives_home() {
        for config in [
            None,
            Some(&b""[..]),
            Some(b"\xff\xfe\0garbage\n=\nXDG_MUSIC_DIR=\nXDG_MUSIC_DIR=\"\n"),
            Some(b"XDG_MUSIC_DIR=\"relative/path\"\nXDG_NOPE_DIR=\"/srv\"\n"),
        ] {
            let places = folders(Path::new("/home/ben"), config, |_| true);
            assert_eq!(names(&places), ["Home"], "{config:?}");
            assert_eq!(places[0].path, Path::new("/home/ben"));
        }
    }

    #[test]
    fn the_most_specific_place_wins() {
        let places = [
            drive("/home/ben", "Home"),
            drive("/home/ben/Dokumen", "Dokumen"),
            drive("/mnt/data", "data"),
        ];
        let at = |folder: &str| current(&places, Path::new(folder));
        assert_eq!(at("/home/ben"), Some(0));
        assert_eq!(at("/home/ben/x"), Some(0));
        assert_eq!(at("/home/ben/Dokumen/a/b"), Some(1));
        assert_eq!(at("/home/ben/Dokumentasi"), Some(0));
        assert_eq!(at("/mnt/data"), Some(2));
        assert_eq!(at("/etc"), None);
    }

    #[test]
    fn a_mount_that_never_answers_is_given_up_and_not_asked_twice() {
        let asking = Asking::default();
        let path = Path::new("/mnt/dead");
        let (release, held) = mpsc::channel::<()>();
        let short = Duration::from_millis(20);
        let answer = asking.ask(path, short, move |_| {
            held.recv().ok();
            Some(1)
        });
        assert_eq!(answer, None);
        // Still stuck: no second thread is started for it.
        let again = asking.ask(path, short, |_| panic!("asked twice"));
        assert_eq!(again, None);
        // Another mount is not held up.
        let other = asking.ask(Path::new("/mnt/ok"), Duration::from_secs(5), |_| Some(7));
        assert_eq!(other, Some(7));
        drop(release);
        let answered = (0..500).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            asking.ask(path, Duration::from_secs(5), |_| Some(2)) == Some(2)
        });
        assert!(answered);
    }

    fn pinned(paths: &[&str]) -> Pins {
        let mut pins = Pins::default();
        for path in paths {
            pins.apply(&crate::pins::Change::Pin(path.into()));
        }
        pins
    }

    fn folder(path: &str, name: &str) -> Place {
        Place {
            path: path.into(),
            name: name.into(),
            drive: false,
        }
    }

    #[test]
    fn pins_are_a_group_between_the_folders_and_the_drives() {
        let places = [
            folder("/home/ben", "Home"),
            folder("/home/ben/Dokumen", "Dokumen"),
            drive("/mnt/data", "data"),
        ];
        let pins = pinned(&["/home/ben/kerja", "/mnt/data/arsip"]);
        let rows = column(&places, &pins, &HashSet::new(), Path::new("/home/ben"));
        let names: Vec<(&str, bool, bool)> = rows
            .iter()
            .map(|row| (row.place.name.as_str(), row.pin, row.place.drive))
            .collect();
        assert_eq!(
            names,
            [
                ("Home", false, false),
                ("Dokumen", false, false),
                ("kerja", true, false),
                ("arsip", true, false),
                ("data", false, true),
            ]
        );
    }

    #[test]
    fn pins_only_the_most_exact_place_is_current() {
        let places = [
            folder("/home/ben", "Home"),
            folder("/home/ben/Dokumen", "Dokumen"),
        ];
        let pins = pinned(&["/home/ben/kerja", "/home/ben/Dokumen"]);
        let here = |open: &str, missing: &HashSet<PathBuf>| -> Vec<(String, bool)> {
            column(&places, &pins, missing, Path::new(open))
                .into_iter()
                .filter(|row| row.current)
                .map(|row| (row.place.name, row.pin))
                .collect()
        };
        let none = HashSet::new();
        assert_eq!(
            here("/home/ben/kerja/proyek", &none),
            [("kerja".to_string(), true)]
        );
        assert_eq!(
            here("/home/ben/kerja", &none),
            [("kerja".to_string(), true)]
        );
        assert_eq!(here("/home/ben", &none), [("Home".to_string(), false)]);
        // A pin of a standard folder is the one marked, not both.
        assert_eq!(
            here("/home/ben/Dokumen/a", &none),
            [("Dokumen".to_string(), true)]
        );
        assert_eq!(here("/etc", &none), []);
        // A pin that is not there is not the current place.
        let gone = HashSet::from([PathBuf::from("/home/ben/kerja")]);
        assert_eq!(
            here("/home/ben/kerja/proyek", &gone),
            [("Home".to_string(), false)]
        );
    }

    #[test]
    fn pins_a_gone_pin_is_marked_missing() {
        let temp = crate::log_file::tests::Temp::new("places-pins");
        let there = temp.0.join("there");
        let away = temp.0.join("away");
        std::fs::create_dir(&there).unwrap();
        let found = missing(&[there.clone(), away.clone()]);
        assert_eq!(found, HashSet::from([away.clone()]));
        let places = [folder("/home/ben", "Home")];
        let mut pins = Pins::default();
        pins.apply(&crate::pins::Change::Pin(there.clone()));
        pins.apply(&crate::pins::Change::Pin(away.clone()));
        let rows = column(&places, &pins, &found, &there);
        let pins: Vec<(bool, bool)> = rows
            .iter()
            .filter(|row| row.pin)
            .map(|row| (row.missing, row.current))
            .collect();
        assert_eq!(pins, [(false, true), (true, false)]);
        assert!(gone(&away).contains("is not there"));
    }
}
