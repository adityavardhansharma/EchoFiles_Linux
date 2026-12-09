# Flea parity checklist

Features Flea has that EchoFiles doesn't. Tick each one when it lands.

The Flea source is at `/media/data106/Projects/flea` (commit `5da9181`, 11 Nov 2026).
The names in brackets are the Flea modules to read for each feature.

## Preview (Quick Look)

- [ ] PDF page preview
- [ ] Office documents (DOCX/ODT/XLSX via LibreOffice → PDF) (`officepdf*`, `officesheets`)
- [ ] HTML rendered in a sandbox (`htmlrender`, `htmlsandbox`)
- [ ] Markdown rendered, including Mermaid diagrams and a rendered/source toggle
- [ ] CSV/TSV as a table with a row count (`csvrange`)
- [ ] JSON formatted and coloured (`jsondoc`)
- [ ] Syntax-highlighted code in the preview
- [ ] Font samples at three sizes (`fontinfo`)
- [ ] 3D models: STL, OBJ, 3MF, AMF, PLY (`model3d*`)
- [ ] G-code: toolpath, print time and a layer slider
- [ ] Camera RAW from the embedded preview (`rawtiff`, `rawraf`, `rawbmff`, `rawembed`)
- [ ] Audio and video playback (`mpv.rs`)
- [ ] MPRIS media controls (`tools/flea-mpris`)
- [ ] Animated GIF playback
- [ ] Archive contents with unpacked size (`archivelist`)
- [ ] Look inside ISO images and packages
- [ ] EXIF details in the preview (`exiffacts`)
- [ ] Selectable text in previews
- [ ] Zoom (`+`/`-`/`0`) and `j`/`k` to step between files in Quick Look
- [ ] PDF page navigation and fit to window

## Archives

- [ ] Extract into a new folder named after the archive (`extract*`)
- [ ] Compress a selection (`archivezip`, `archiveops`)
- [ ] Password-protected and encrypted archives (`archivepass`, `archiveenc`)
- [ ] Extraction progress with an ETA (`extractprogress`)

## File tools

- [ ] Bulk rename: find/replace, live preview, undo (`bulkrename`)
- [ ] Bulk rename: edit the names in a text editor
- [ ] Convert images to JPEG, PNG, WebP, AVIF, HEIC, TIFF, BMP or PDF, optionally stripping metadata (`convert`, `convertbatch`)
- [ ] Combine images into a row, column or grid as PNG, JPEG, WebP or PDF (`combine`)
- [ ] Compare two text files and copy a patch (`compare`)
- [ ] Print (`printing`, `printtool`)
- [ ] Write an ISO/IMG to USB, including compressed images, and verify every byte (`flash*`)
- [ ] Merge folders on paste, with undo (`merge*`)
- [ ] Paste a clipboard image as a file (`pasteimage`)
- [ ] Paste as symlinks
- [ ] Copy as name or URI (as well as path)
- [ ] Verify the copy before a cross-device move deletes the original (`copyverify`)
- [ ] Folder sizes that update live (`dirsize*`)
- [ ] Custom menu actions defined by the user (`actionmanifest`, `custom_actions`)
- [ ] For a script: choose Open as Text or Run in Terminal (`shebang`, `runfile`)

## Organisation

- [ ] Colour tags (7 colours) stored as xattrs (`tags*`, `tagsedit`, `tagsundo`)
- [ ] Tags section in the sidebar
- [ ] `tag:red` search (`searchtags`)
- [ ] Git status marks on files (`gitstatus`, `gitreq`)
- [ ] Branch and change count in the path bar
- [ ] Trash browser with restore and delete (`trashbrowse`, `trashthumb`)
- [ ] Drop files on the sidebar Trash to trash them
- [ ] Favourites (`favourites.rs`)
- [ ] Path-bar jump by folder name using zoxide (`jump`)
- [ ] Path bar accepts `user@host:/path`

## Search

- [ ] Search inside files (`contents*`)
- [ ] Typo-tolerant name search (`searchtypo`)
- [ ] Filter the current folder as you type (`filter`)

## Sharing and devices

- [ ] LocalSend (`localsend*`)
- [ ] Nearby sharing (`nearby*`)
- [ ] AirDrop (`airdropsend`)
- [ ] Taildrop (`taildrop`)
- [ ] Send with rclone (`rclone*`)
- [ ] Shelf: a holding area in the Omarchy bar (`shelf/`, `shelf*.rs`)
- [ ] iPhones (AFC) and cameras through GVfs (`gvfslist`)
- [ ] WebDAV, NFS and Dropbox shares

## Views and navigation

- [ ] View remembered per folder
- [ ] Sort order remembered per folder
- [ ] Downloads, Pictures and Videos sorted newest first by default
- [ ] Expand a folder in place in list view
- [ ] More grid sizes (Huge, Largest) and Ctrl+scroll zoom
- [ ] Marks on files that have been copied or cut
- [ ] Invert the selection
- [ ] Move a tab into a new window (`tearoff.rs`)

## Keys

- [ ] Configurable keys (`keys.toml`)
- [ ] Key presets: Default, Vim, Mac, Windows
- [ ] Searchable key sheet (`?`)

## Platform and integration

- [ ] System Open/Save dialog through xdg-desktop-portal (`chooser.rs`, `picker_portal`)
- [ ] `--default` / `--picker` switches, with matching `off` options
- [ ] FileManager1 D-Bus service for "Show in folder" (`tools/flea-filemanager1`)
- [ ] Terminal UI (`flea --tui`) with image and 3D previews (`src/tui`)
- [ ] Plugins running as separate sandboxed processes (`plugin*`, `PLUGINS.md`)
- [ ] Translations (50 languages, right-to-left layout) (`i18n/`)
- [ ] AI agent launcher in the current folder (`Shift+A`)
- [ ] Scripting interface: `flea ipc` (`src/ipc`)
- [ ] Built-in update check (`update.rs`)
- [ ] Per-app transparency setting in Omarchy's `shell.toml`
