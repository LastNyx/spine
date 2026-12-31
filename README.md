<p align="center">
  <img src="docs/images/banner.jpg" width="100%" alt="Spine, a Linux file manager that shows your files, not their icons">
</p>

<h1 align="center"><img src="assets/brand/spine.svg" width="44" align="top" alt=""> Spine</h1>

<p align="center">
  A Linux file manager that shows the files themselves.<br>
  Pictures, PDFs, video, code and whole folders at full size, and every name in your home folder as you type.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/platform-Linux-0a0a0b?labelColor=0a0a0b&color=ff5a36" alt="Linux">
  <img src="https://img.shields.io/badge/Rust-1.101-0a0a0b?labelColor=0a0a0b&color=ff5a36" alt="Rust 1.101">
  <img src="https://img.shields.io/badge/UI-GPUI_0.3-0a0a0b?labelColor=0a0a0b&color=ff5a36" alt="GPUI 0.3">
  <img src="https://img.shields.io/badge/license-MIT-0a0a0b?labelColor=0a0a0b&color=ff5a36" alt="MIT license">
  <img src="https://img.shields.io/badge/status-early-0a0a0b?labelColor=0a0a0b&color=ff5a36" alt="Early version">
</p>

<p align="center">
  <img src="docs/images/demo.gif" width="100%" alt="Moving through a folder of photos, searching by typing, and stepping through a video">
</p>

> [!NOTE]
> Spine is days old, so try it on files you have a copy of. This version can copy, move, merge, rename,
> make folders, change permissions, move to the Trash and undo. It deletes for good only what is
> already in the Trash, and asks first.

## The stage

Most file managers give the right half of the window to a small thumbnail and a list of properties. Spine gives it to the file.

<table>
  <tr>
    <td width="50%"><img src="docs/images/folder.jpg" alt="A folder shown as a mosaic of its contents"><br>A folder is a mosaic of what is inside it. Bigger files get bigger tiles, and subfolders keep their own frame.</td>
    <td width="50%"><img src="docs/images/photo.jpg" alt="A photo filling the stage"><br>Pictures fill the stage.</td>
  </tr>
  <tr>
    <td><img src="docs/images/pdf.jpg" alt="A PDF page shown as a sheet of paper"><br>PDFs open as a sheet of paper. Turn pages with the wheel or Page Down.</td>
    <td><img src="docs/images/video.jpg" alt="A video frame with a position line"><br>Press and drag across a video to step through it.</td>
  </tr>
</table>

It also shows SVG, the contents of archives without unpacking them, text and code, and the title and artist of sound files.

An archive shows what it holds as a treemap. Above it are its name, `31 MB packed, 74 MB unpacked.` (the unpacked part only when the whole listing was read) and an accent **Extract here** button; Tab reaches the button and Space or Enter presses it.

A ZIP with a password shows `31 MB packed. It needs a password.` and a **Password** field with **Show** and **Extract here**. Click the field, Tab to it, press Enter on the file or choose **Extract here** in the menu; Enter in the field extracts and Escape goes back to the list. One password is used for all picked archives, and one it does not open is left out and named. Spine does not save the password. Locked 7z and RAR archives can't be opened yet.

## The grid

**List** and **Grid**, at the right of the breadcrumbs, or Ctrl+1 and Ctrl+2, show the files as rows or as tiles. The choice is remembered for the folder on show and everything below it, until another is made there. A tile shows the picture, the video or the first page of a PDF, the first lines of a text, what is in a folder, or else the extension, and below it the name and what the files are sorted by. **Smaller** and **Larger**, or Ctrl and the wheel, go through three sizes: tiles at least 112, 164 or 236 px wide.

The grid takes the preview's place. Space shows the selected file over the whole window and brings the grid back; while Settings or the properties are open, the preview is beside it again. Search results and the Trash stay lists.

## Sizes

**Sizes**, right of List and Grid, or Ctrl+3, draws the folder as a map: the area of a tile is the room it takes on disk. Folders are framed around what is in them, up to four levels. What would be under 26 px goes into one **+N smaller** tile, which opens the list sorted by size; if that would be too small as well, the line above says how many items are too small to draw. It also says how much is here, how much of the drive is free and how many folders could not be read. Tab and Shift+Tab reach **… can be rebuilt…** and **Find duplicates…** on that line, and Space or Enter presses them.

The tiles of the folder itself work like rows: click, Ctrl+click, double click or Enter to go in, Backspace out, the menu, Delete and dragging. The arrows go to the next tile in that direction, and Shift adds it to the selection. Hidden files are shown and counted, whatever the setting.

Spine counts the blocks used: a file with several names once, links not followed, nothing on another filesystem: a folder that is on another drive is not drawn, and the line above the map names it or says how many there are. The count is kept in memory only, serves the folders below too, and is made anew after changes in them that Spine sees, or with F5. Sizes belongs to the tab, goes along into other folders and is not remembered. The Trash, search results and archives have none.

The line above the map also says what can be rebuilt, when anything can: **66.1 GB can be rebuilt…** opens the panel of the folders a build or an install makes again, largest first. One is a `node_modules` with a `package.json` and a lock file (npm, Yarn, pnpm or Bun) beside it, or a folder whose `CACHEDIR.TAG` has the standard signature line. Nothing in a Trash is listed, and nothing in or below a dot folder in your home itself, like `~/.cache` or `~/.vscode`, where installed programs keep their things; never by the name `target`, `build` or `dist` alone, and one inside another is listed once. Each row shows its parent and name, where it is and how much room it takes, with a box to pick it. All are picked but those changed in the last hour, which may be in use and say **changed just now**. **Move to Trash** is one step with one undo and nothing is deleted for good; each folder is looked at once more before it goes, and one that is not there, is no longer the same folder or is not rebuildable now stays and is said. Tab and Shift+Tab go round the rows, **Cancel** and **Move to Trash**; Space or Enter ticks a row or presses the button, and Escape keeps.

## Search is the title

<img src="docs/images/search.jpg" width="100%" alt="Search results for a word typed into the folder title">

The big folder name is also the search field. Start typing anywhere and it searches your home folder and the drives you have mounted. The first result is on the stage before you press anything.

| Type | To find |
|---|---|
| `invoice 2026` | names with both words, in any order |
| `beach ext:jpg,png` | only these file types |
| `main in:website` | a word in the folder path |
| `notes type:folder` | folders only |
| `lbrary` | `library`, one typo is forgiven |
| `/usr/share` or `~/Doc` | a folder, Tab completes it |

The insides of hidden folders, `node_modules`, `.git`, caches, build folders and virtual environments are skipped. When nothing matches, one button searches them too.

While a search is on, **Names** and **Inside files** above the title choose what is searched, and Ctrl+F switches between them. Inside files looks for your words in the text, code, Markdown and PDF files of the folder that was on show and of the folders below it, and **Search all of Home** widens it. It starts from two letters on. A file is listed when it has all the words, with the first line found and how often they are in it; the files with the most come first. It keeps no index, so it reads the files each time. Files over 20 MB are not read, at most 2,000 files are shown, and PDFs need `pdftotext`. Alt+Left, right after you leave such a search for a folder, brings it back.

The preview of a file found this way shows where your words are. A line at its top says **Match 2 of 5**, with **Previous** and **Next**; F3 and Shift+F3 do the same and go round at the ends. Text is shown from 200 lines before the match to 200 lines after it, every match marked and the current one in the accent colour, with long lines cut around the word. A PDF shows the page with the match and a frame around each word found; a word split over two lines may have none. Once you have picked a result, Space shows it over the whole window, and Space or Escape brings the list back.

## Select with a frame

Press on empty space in a folder and drag: a frame is drawn, and everything it touches is selected. In the grid that is anywhere outside the tiles; in the list, right of a name's text and below the last row. A drag from a name, a small picture or a tile still drags the file. With Ctrl or Shift held at the press the frame adds to the selection, else it replaces it. Near the top or bottom edge the list scrolls, faster the farther you go, and the wheel works too. Escape, or leaving the window, brings the old selection back. A label at the pointer says how many are selected and how large they are. It works in folders, not in Sizes, search results, the Trash or archives.

## Duplicates

**Find duplicates here…** in the menu of one folder looks in that folder, in the menu of empty space in the folder on show; **Find duplicates…** above the map in Sizes does the latter too. It compares byte for byte, in the folder and below it; names do not matter. Hidden files, hidden folders, `node_modules`, links, empty files and other drives are left out. It is not offered in the Trash or in search results.

The panel says how much the extra copies take. **Keep the oldest** (the start), **Keep the newest** or **Keep those in this folder…**, which offers up to 12 folders, says which copy of every group stays. The copies of the picked group are side by side, and all groups are listed below, those that take the most first. **Keep** moves to another copy, and a copy whose box you untick stays too. One copy of each group always stays.

**Move N copies to Trash** is one step, and one undo brings all back. Right before a copy goes, it and the kept one are compared again; what changed stays and is named. The space is free once you empty the Trash. Closing the panel or leaving the folder stops the search.

## Moving files

<table>
  <tr>
    <td width="50%"><img src="docs/images/clash.jpg" alt="Two versions of a picture side by side, with a choice for each"><br>When names clash, you see both versions and pick. A replaced file goes to the Trash.</td>
    <td width="50%"><img src="docs/images/light.jpg" alt="A folder of photos in the light theme"><br>Dark is the default. Settings switches to light, or follows the system.</td>
  </tr>
</table>

Copy, move, rename, new folder, Trash and permission changes are steps you can undo and redo. Files copied or cut in Dolphin paste in Spine, and the other way round. Alt+Enter shows the properties of the selection and changes its permissions.

In the Trash, **Put back** and **Delete for good…** act on the selected items, and **Empty Trash…** on all that is listed; the Delete key and the right-click menu do the same. Spine first asks, with the names and sizes and the focus on **Keep them**. What is deleted for good cannot be undone, and steps of the history that needed it are greyed; undo and redo pass over them without touching a file.

The right-click menu also opens a file with another installed program, copies paths as text, and opens your terminal in a folder. When every picked item is an archive, it has **Extract here**, or **Extract N archives here**: never in the Trash, and greyed where the folder cannot be written to. Each archive is a step of its own, so each can be undone on its own, with the same progress and Cancel as other steps. A name already taken gets a number: `name (2).ext` for a file, `folder (2)` for a folder. An archive that leaves entries out says so in the report, as other steps do.

**Compress…** is in the menu of any picked items outside the Trash. It opens a panel with a name (that of the one item without its ending, else of the folder), **ZIP** (opens on every system, Windows too) or **TAR.ZST** (smaller and faster to make, keeps Linux permissions and links), the picked items with their sizes, and **Cancel** and **Compress**. Enter in the name presses Compress and Escape closes. Tab and Shift+Tab go round the name, both kinds, **Cancel** and **Compress**, and Space or Enter presses the button they are on. The archive is made beside the items, which stay. A name that is taken or is no name switches the button off; nothing is ever replaced. Links are stored as links. If a file cannot be read or changes meanwhile, if there is a pipe, socket or device among them, or on Cancel, no archive is kept and the reason is said. Undo removes the archive if it is still the one that was made.

**Rename many** opens with F2 when two or more items are picked, and as **Rename 13 items…** in their menu. One picked item renames in place, as before. **Change the names** replaces text (exact, capitals count, every place before the ending) and adds text in front and at the end; **New name and number** gives each item a name and a number that counts along the list, with as many digits as the last number (`beach-01.jpg`), starting from **First number**. The endings stay, a folder's dot is part of its name, and a dotfile has none. The table shows each name now and the name it would get, the changed parts tinted; a name that cannot be used says why: it is already here, it would be empty, it holds a slash, another of them would get it, or it is not UTF-8. Nothing is renamed until every name works, and one undo brings all the old names back. Enter in a field presses Rename and Escape closes. Tab and Shift+Tab go round the two ways, the fields, **Cancel** and **Rename**, and Space or Enter presses the button they are on. Renamed items are still picked.

**Pin to places** is in the menu of one folder, and of the folder on show. The folder joins the places column, in your order, between the standard folders and the drives; only the most exact place is in bold. Right-click a pin to **Unpin from places** or **Move up** and **Move down**, off at the ends; a click opens it, a middle click opens it in a new tab, and files can be dropped on it. A pin whose folder is gone, or on a drive that is not mounted, stays and is faint, and a click says so. Up to `50` folders can be pinned, each once; the column scrolls and Settings stays at the bottom.

## Measured

On an 8-thread laptop with Intel UHD 630 graphics, on 28 December 2026, release build.

| What | Result |
|---|---|
| Folder with 100,000 files, first rows | 114 to 153 ms |
| The same folder, all rows | 208 to 278 ms |
| Memory with that folder open | 99 MB |
| Search index of a home folder, 545,139 names | 20 MB, built in about half a second once the disk cache is warm |
| Search result on screen after a key | 33 ms, 67 ms for a single letter |
| Next picture in a folder | 17 ms |
| Picture opened before: preview, then sharp | 33 ms, then about 120 ms |

Dolphin 26.12 opened the same 100,000 files on the same machine in a fresh profile. It showed files within one to two seconds of starting, was still listing after five, and used 165 MB once it had finished. Those times come from screenshots and include program start, so they are not a like-for-like race with the numbers above.

The benchmarks are built in: `spine --bench-open PATH`, `--bench-search "words"`, `--sample --bench-stage`.

## Install

Download `spine-VERSION-x86_64-linux.tar.gz` from the [newest release](https://github.com/LastNyx/spine/releases/latest), unpack it into a folder of its own and run `install.sh`:

```sh
mkdir spine-release
tar -xzf spine-*-x86_64-linux.tar.gz -C spine-release
./spine-release/install.sh
```

It needs an x86_64 PC, glibc 2.39 or newer (Ubuntu 24.04 or newer) and a GPU with Vulkan.

This puts Spine into `~/.local` for your user: the program, a menu entry and the icon. It needs no root and downloads nothing. After [building it yourself](#build-it), run `./packaging/install.sh` instead.

Run it again from a newer release or build to update; a Spine that is open goes on until you close it. `--prefix DIR` installs into another folder, and `--remove` (with the same `--prefix`) takes those three files away again, and the `spine.previous` an update has kept. Where an icon cache is already there (`share/icons/hicolor/icon-theme.cache`), an install and `--remove` refresh it, or else touch the `hicolor` folder so that the old cache is ignored. Your settings, journals and logs in `~/.local/state/spine` stay. Installing never makes Spine your default file manager; [Settings](#settings) can. `--remove` gives folders back to the program that had them if Spine has them at that time, and says so.

What is new in each version is in [CHANGELOG.md](CHANGELOG.md).

## Settings

**Settings**, at the bottom of the places column, or Ctrl+comma, lays a panel over the preview. Ctrl+comma, Escape or **Close** takes it away, as does selecting a file or opening a folder. Tab and Shift+Tab go from button to button, scrolling to it if need be, Space or Enter presses one.

- **Version:** the version and commit that run, **Check now** and **What is new**, which opens the release page of this version in the browser.
- **New versions:** whether Spine looks by itself (see [New versions](#new-versions)).
- **Theme:** dark, light, or like the system, which follows the desktop at once when it changes.
- **Hidden files:** whether names that start with a dot show from the start. Ctrl+H switches them for now only.
- **Log:** opens the log folder in a new tab.
- **Default program:** **Open folders in Spine** makes Spine the program that folders open in, and **Use … again** gives them back to the one before. It uses `xdg-mime`, and shows only what `xdg-mime` then reports. It needs a Spine put there by `install.sh`, in a folder the desktop looks for menu entries in (`~/.local` is one) and whose path has no spaces or signs such as `$`. Installing leaves the line that lists folders out of the menu entry, so that it never makes Spine the default by itself; the button adds it first, and completes a menu entry from an older Spine. Nothing changes until you press the button.

Spine takes paths and `file://` addresses, one tab each; for a file it opens the folder and selects it. Other addresses, such as `trash:` or `smb:`, are not opened.

Started with no path or address, Spine opens the tabs it was closed with again, each on the folder it showed and the same one in front.

## New versions

Looking for new versions is on. A few seconds after the start, then each hour while it stays open, and never more than once an hour over all starts and windows, Spine asks the newest release of this repository on GitHub, at `https://github.com/LastNyx/spine/releases/latest/download`, for two small files: its manifest (version, file name, size and SHA-256) and the signature of it. It sends the plain request and nothing else: no id and no file names. As with any request, the server, and any server GitHub redirects to, sees your IP address. It downloads with `/usr/bin/curl`, over https only, and without `curl` it does not look. **New versions**, **Off** in [Settings](#settings), turns this off. If no release can be found, Spine shows nothing, writes a line to the program log and asks again an hour later. A newer version it has already heard of is shown right at the start, without asking. **Check now** in Settings asks at once, also when this is off or the hour's look is made, and says what it found or why it could not.

A newer version is only told of when the manifest is signed with the key built into Spine. **What is new** opens its release page and **Later** hides it for a week. Nothing is installed until you press **Install**: Spine then downloads the archive, saying how much of it has arrived, and calls a slow download off only if less than 1,024 bytes a second arrive for a minute, or after 6 hours. It then compares it with the manifest, starts the new program once with `--version`, and puts it in the place of the old one, which stays beside it as `spine.previous`. If a file step is running when the download is done, Spine installs it when the last step ends; closing Spine before that installs nothing. If anything does not match, nothing changes and the program log says why. Start Spine again to use the new version.

`spine --previous` goes back to the version before. If the new one does not start at all, run `~/.local/bin/spine.previous --previous`.

**Install** is offered only for a Spine that `install.sh` put into a folder you can write. One under `/usr` or in a `target` folder is only told that there is a new version.

## Build it

You need Rust through [rustup](https://rustup.rs), a C compiler, and a GPU with Vulkan. The first build compiles GPUI and takes about 15 minutes on the laptop above.

```sh
# Arch, CachyOS
sudo pacman -S --needed base-devel libxkbcommon libxkbcommon-x11 \
  libxcb wayland fontconfig vulkan-icd-loader
sudo pacman -S --needed bubblewrap poppler ffmpeg libarchive

git clone https://github.com/LastNyx/spine
cd spine
cargo build --release
./target/release/spine
```

The second `pacman` line is optional. Without `bubblewrap` there are no PDF, video, archive or sound previews, because Spine only runs those tools inside a sandbox.

Tested on CachyOS with KDE Plasma on Wayland. X11 works in tests under a virtual display. Other desktops and distributions have not been tried.

## Keys

| Key | Does |
|---|---|
| Any letter, Ctrl+F | search |
| Ctrl+F while searching | switch between Names and Inside files |
| F3, Shift+F3 | next and previous match of a search inside files |
| Up, Down, Home, End, Page Up, Page Down | move through the list, or by rows of tiles, with Shift to select |
| Left, Right | one tile back or on, in the grid |
| Ctrl+1, Ctrl+2, Ctrl+3 | list, grid, sizes |
| Ctrl and the wheel over the grid | smaller and larger tiles |
| Enter | open |
| Ctrl+click, Shift+click, Ctrl+A | select more, select all |
| Space, Escape | the stage fills the window, and back |
| Backspace, Alt+Up | parent folder |
| Alt+Left, Alt+Right, mouse side buttons | back, forward |
| Drag on empty space, with Ctrl or Shift to add, Escape to undo | select with a frame |
| Ctrl+T, Ctrl+W, Ctrl+Tab | new tab, close, switch |
| Ctrl+Shift+T | open the tab closed last again, at its place, up to 20 back |
| Middle click on a folder | open in a new tab |
| Ctrl+H, F5 | hidden files, read again |
| Ctrl+comma | open and close Settings |
| Ctrl+C, Ctrl+X, Ctrl+V | copy, cut, paste; a copy pasted in its own folder is named "name (2).ext"; also to and from other file managers |
| F2, Ctrl+Shift+N | rename (many: the Rename panel), new folder |
| Delete | move to the Trash |
| Delete, in the Trash | delete the selected items for good, after asking |
| Alt+Enter, then Alt+Enter or Escape | properties and permissions of the selection, and close them |
| Menu key, Shift+F10 | the right-click menu of the selection, or of the folder |
| Ctrl+Z, Ctrl+Shift+Z | undo, redo |

Each tab keeps its own history, selection and scroll position.

## How it is kept safe

- Files are untrusted. `pdftoppm`, `ffmpeg` and `bsdtar` run in a `bubblewrap` sandbox with no network, a memory and time limit, and read access to the one file they are asked about.
- Programs and scripts are not run when you open them. **Open with...** in the right-click menu opens a script that is text in the program you pick. For an executable script the list starts on a text editor, or on nothing if there is none.
- A list of files from another program's clipboard is pasted only if every entry is a plain file on this PC. It is moved only if the list is marked as cut; in doubt it is copied. What is on the clipboard is never logged.
- Network and FUSE folders are never read for a preview you did not ask for.
- Permissions change only for files you own, and never through a link: the file is held open, checked to be the one you looked at, and that one is changed. setuid, setgid and sticky are kept as they are. Undo puts the old permissions back only if nobody has changed them since.
- Besides the files you tell it to change, Spine writes to `~/.cache/spine` (small previews and the search index, readable by you alone), to `~/.local/state/spine/journal` (a record of each step, removed after 30 days once there is nothing left to tell), to `~/.local/state/spine/theme` (one word, `dark`, `light` or `system`, as last chosen in [Settings](#settings)), to `~/.local/state/spine/hidden` (`show` or `hide`, chosen there too), to `~/.local/state/spine/tabs` (the folder of each open tab and which one is in front, readable by you alone, with `tabs.lock` beside it), to `~/.local/state/spine/views` (the folders you chose List or Grid for and the tile size, readable by you alone, with `views.lock` beside it), to `~/.local/state/spine/pins` (the folders pinned to the places column, in your order, readable by you alone, with `pins.lock` beside it), to `~/.local/state/spine/folders-before` (the program folders opened in before Spine), to `~/.local/state/spine/update` and the two files of the newest release beside it (see [New versions](#new-versions)) and to `~/.local/state/spine/log` (errors, crashes and steps of the last 10 runs, never sent anywhere). The **Open folders in Spine** button in [Settings](#settings) also rewrites Spine's own menu entry, `spine.desktop`.
- If Spine ends in the middle of a step (a crash, a power cut), the next start says which step was cut off, how far it came, where the item it stopped at is now, and which temporary files were left. Nothing is finished, undone or removed by itself. Network and FUSE folders are not looked at.
- To send a log with a bug report, look through it first: it holds file and folder names.

A test kills the program at random moments during copies, moves, merges and undo, then checks that every file still exists. It has passed 1,800 rounds.

## Not there yet

Sharing copied or cut files with other programs on X11 or on a desktop without `ext_data_control_v1`, changing the owner, permissions of everything inside a folder, ACLs, network folders, packages, 7z and RAR archives with a password, adding to or changing an archive, extracting to another folder.

## How it is made

Spine is designed and directed by [LastNyx](https://github.com/LastNyx). Most of the code is written by AI agents, then reviewed, tested and tried on screen before it is merged. The photos in the pictures above were made with ComfyUI.

The interface is drawn with [GPUI](https://www.gpui.rs), the UI library of the Zed editor. The typeface is [Anybody](https://github.com/Etcetera-Type-Co/Anybody), which can be very narrow or very wide, so every folder name fills its column.

## License

[MIT](LICENSE). The fonts in `assets/fonts` are under the [SIL Open Font License](assets/fonts/OFL.txt).
