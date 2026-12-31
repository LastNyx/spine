# Changelog

## 0.1.5

**New**

- While you search, "Inside files" finds your words in text, code, Markdown and PDF files in the folder on show and below. Ctrl+F switches between it and "Names", and "Search all of Home" widens it.
- The words found are marked in the results and in the file shown. F3 and Shift+F3 go through them.
- "Find duplicates here…" lists files with exactly the same content, compared byte for byte. One copy of each always stays. The others go to the Trash as one step with one undo.
- Press on empty space in the list or grid and drag to select what the frame touches. Ctrl or Shift adds to what is selected, and Escape brings the old selection back.
- A ZIP with a password is unpacked after you type it. Spine does not save the password. Locked 7z and RAR archives stay shut and say so.

**Changed**

- A drag now follows Alt+Tab into the other window.
- PDFs that use the system's fonts are drawn much faster.

## 0.1.4

**New**

- "Extract here" unpacks an archive beside itself, from the menu or the preview. Several things inside go into a folder with the archive's name, and so does a single hidden one.
- Nothing is replaced, nothing is written outside that folder, and names that point outside it are left out and listed. Archives with a password are not opened.
- "Compress…" makes a ZIP or TAR.ZST of the picked items. The items stay and no archive is replaced.
- "Pin to places" puts a folder in the places column. Right-click a pin to move it up or down or to unpin it.
- F2 with several items picked renames them together, by changing the names or numbering them. The old and new names are shown side by side, and nothing runs until every name works.
- "Sizes", or Ctrl+3, draws a folder as a map in which the area of a tile is the room it takes on disk.
- "Can be rebuilt" lists build folders and node_modules with their sizes and moves the chosen ones to the Trash. The space is free once you empty the Trash.
- One undo takes back an extract, a compress, a rename of many items or a move from "Can be rebuilt".

## 0.1.3

**New**

- The Trash can now be emptied for good: "Empty Trash…" deletes all that is listed, and "Delete for good…" or the Delete key the selected items.
- Both ask first. What is deleted this way cannot be undone, not with Ctrl+Z and not from another file manager.
- Grid view: "Grid" at the top right, or Ctrl+2, shows your files as tiles with their pictures and what is in each folder. Ctrl+1 goes back to the list.
- Three tile sizes, with "Smaller" and "Larger" or Ctrl and the wheel.
- Each folder remembers list or grid, and the folders below it follow until you choose another there.

**Changed**

- "Open with…" on an executable script starts on a text editor, or on nothing if there is none.
- Steps in the history whose files were deleted for good are greyed and say so. Undo and redo pass over them without touching a file.
- Where only some files of a step were deleted for good, redo leaves those alone, names them and does the rest.
- A new version is told of right after the start, and Spine looks for one at most once an hour instead of once a day.

**Fixed**

- In the Trash, "Put back" is off when nothing is selected.
- In Settings, "Version" and "Default program" line up with the text beside them.
- A thin strip no longer shows above or below the highlighted first or last entry of the right-click menu.

## 0.1.2

**New**

- Right-click menu on files, folders, empty space and in the Trash, with "Open with…", "Copy path" and "Open terminal here". Shift+F10 opens it from the keyboard.
- Settings (Ctrl+comma): version, "Check now", updates on or off, dark, light or like the system, hidden files, and the log folder.
- Spine can become your default file manager with a button in Settings, and give it back. Installing never does this by itself.
- Your tabs come back when you open Spine again. Ctrl+Shift+T reopens the tab you closed last.

**Changed**

- A video preview stays still when the mouse passes over it. Press and drag to look through it.
- The theme and update switches moved from the left column into Settings.

**Fixed**

- An update is no longer given up after 15 minutes on a slow connection, only when the download stalls.
- A lock on one of Spine's own files could stay held for a moment after Spine let go of it.

## 0.1.1

The first public release of Spine, a file manager for Linux.

- Previews of pictures, PDFs, videos, sound, archives and text beside the file list.
- Tabs, and search across your files.
- Copy, move, rename, new folder and Trash, with undo and redo. When names clash you see both versions and pick.
- Copy and cut files to and from Dolphin.
- Properties and permissions with Alt+Enter.
- Dark and light theme.
- Signed updates: Spine looks once a day and installs only when you press Install.

## 0.1.0

Not published.
