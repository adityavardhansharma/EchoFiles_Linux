//! What EchoFiles does to files: clipboard, rename, new folder, trash, delete, copy and
//! move (with the conflict dialog and progress toasts), drag and drop, undo, pins.
//! Everything that touches the disk runs on a worker thread; results come back as
//! [`FileMsg`]s and end in a toast — with Undo when the step can be reversed.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use ef_config as config;
use ef_core::ops::{self, Kind, Outcome, Plan, Progress, Resolution, Undo};
use ef_core::trash::{self, Trashed};
use iced::Task;

use crate::app::{App, Message, RENAME_ID};
use crate::file_list;
use crate::overlay::{Dialog, MenuFor, Tone};

/// Cut or copied files, waiting for Paste.
#[derive(Debug, Clone)]
pub struct Clip {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

/// A step Undo can reverse, and for a copy or move, what to run again to redo it.
#[derive(Debug, Clone)]
pub struct Done {
    pub undo: Undo,
    pub transfer: Option<(Kind, Vec<PathBuf>, PathBuf)>,
}

/// A step Redo (Ctrl+Shift+Z) can do again.
#[derive(Debug, Clone)]
pub enum Again {
    Step(ops::Redo),
    /// Copy or move these again (conflicts ask again, like the first time).
    Transfer {
        kind: Kind,
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
}

/// The inline rename in progress.
#[derive(Debug, Clone)]
pub struct Rename {
    pub pane: u64,
    pub path: PathBuf,
    pub value: String,
    /// What's wrong with `value`, and the name that would fix it (Windows rules).
    pub error: Option<String>,
    pub fixed: Option<String>,
    /// Display position once the item is listed.
    pub pos: Option<usize>,
}

/// A copy or move in flight (design system `TransferToast`, `ConflictDialog`).
pub struct Transfer {
    pub id: u64,
    pub import_keys: HashMap<PathBuf, String>,
    pub kind: Kind,
    pub dest: PathBuf,
    pub sources: Vec<PathBuf>,
    pub progress: Arc<Progress>,
    pub plan: Option<Arc<Plan>>,
    pub choices: HashMap<PathBuf, Resolution>,
    pub default: Resolution,
    pub fix_names: bool,
    pub started: Instant,
    /// Smoothed bytes per second.
    pub rate: f64,
    sample: (Instant, u64),
    pub outcome: Option<Arc<Outcome>>,
    pub finished: Option<Instant>,
    pub error: Option<String>,
    /// Started by Redo: finishing it keeps the rest of the redo history.
    pub redo: bool,
    /// The app's `history` when it started (a failed redo goes back only if it's unchanged).
    history: u64,
}

impl Transfer {
    /// For a transfer started by Redo: the redo entry, to put back if it does nothing, and
    /// the history it belongs to.
    fn again(&self) -> Option<(u64, Again)> {
        self.redo.then(|| (self.history, Again::Transfer { kind: self.kind, sources: self.sources.clone(), dest: self.dest.clone() }))
    }

    pub fn running(&self) -> bool {
        self.outcome.is_none() && self.error.is_none()
    }

    /// Update the smoothed rate from the progress counters (called per frame).
    pub fn sample(&mut self) {
        let now = Instant::now();
        let done = self.progress.bytes_done.load(Ordering::Relaxed);
        let dt = now.duration_since(self.sample.0).as_secs_f64();
        if dt >= 0.25 {
            let r = (done.saturating_sub(self.sample.1)) as f64 / dt;
            self.rate = if self.rate == 0.0 { r } else { self.rate * 0.7 + r * 0.3 };
            self.sample = (now, done);
        }
    }

    pub fn title(&self) -> String {
        let n = self.sources.len();
        let what = if n == 1 {
            format!("“{}”", self.sources[0].file_name().unwrap_or_default().to_string_lossy())
        } else {
            format!("{n} items")
        };
        let verb = match (self.kind, self.running()) {
            (Kind::Copy, true) => "Copying",
            (Kind::Move, true) => "Moving",
            (Kind::Copy, false) => "Copied",
            (Kind::Move, false) => "Moved",
        };
        format!("{verb} {what} to {}", place_name(&self.dest))
    }
}

/// "Downloads", "Home", "AVS (D:)".
pub fn place_name(p: &Path) -> String {
    if p == config::home() {
        return "Home".into();
    }
    if let Some(n) = ef_net::gvfs::folder_name(p) {
        return n;
    }
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What a trash run did: items that went, and (path, reason) for those that couldn't.
pub type TrashResult = Arc<(Vec<Trashed>, Vec<(PathBuf, String)>)>;

#[derive(Debug, Clone)]
pub enum FileMsg {
    Open,
    Opened(Result<(), String>),
    Changed(PathBuf, Result<(), String>),
    OpenDirectories(Vec<PathBuf>, bool),
    OpenInTab,
    OpenInOther,
    OpenWith,
    Copy,
    Cut,
    Paste,
    PasteInto(PathBuf),
    SystemClipboard(Option<(Vec<PathBuf>, bool)>, PathBuf),
    CopyPath,
    CopyWindowsPath,
    StartRename,
    RenameDraft(String),
    RenameCommit,
    /// (old path, new path), or (old path, the name tried, why it failed).
    Renamed(Result<(PathBuf, PathBuf), (PathBuf, String, String)>),
    Trash,
    /// Trash these (the selection, or files dropped on the sidebar's Trash).
    TrashPaths(Vec<PathBuf>),
    Trashed(TrashResult),
    AskDelete,
    Delete(Vec<PathBuf>),
    Deleted(Vec<PathBuf>, Vec<String>),
    NewFolder,
    NewFile,
    Created(Result<PathBuf, String>),
    Undo,
    Undone(Done, Option<Again>, Result<String, String>),
    Redo,
    Redone(Again, Option<Undo>, Option<String>),
    Start {
        kind: Kind,
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
    ToOther(Kind),
    Planned(u64, Result<Arc<Plan>, String>),
    Resolve(Resolution, bool),
    FixNames(bool),
    Finished(u64, Arc<Outcome>),
    Pause(u64),
    Cancel(u64),
    Dismiss(u64),
    Properties,
    Pin(PathBuf),
    Unpin(PathBuf),
    MenuAtCursor,
    Restore,
    Restored(Vec<String>),
    AskEmptyTrash,
    EmptyTrash,
    Emptied(Result<(), String>),
    SetAttr(PathBuf, u32, bool),
    /// Change Linux permission bits (the preview pane's switches).
    SetMode(PathBuf, u32),
    PropsLoaded(PathBuf, Arc<crate::preview::PreviewData>),
    SelectAll,
    OpenTerminal,
}

/// `file://` URI for the system clipboard.
pub(crate) fn uri(p: &Path) -> String {
    let mut out = String::from("file://");
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn from_uri(s: &str) -> Option<PathBuf> {
    let rest = s.trim().strip_prefix("file://")?;
    let b = rest.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&out)))
}

/// Offer the files to other apps too: GTK/Qt file managers read
/// `x-special/gnome-copied-files`; browsers and chat apps read `text/uri-list`.
fn write_system_clipboard(paths: &[PathBuf], cut: bool) {
    let uris: Vec<String> = paths.iter().map(|p| uri(p)).collect();
    let gnome = format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n"));
    std::thread::spawn(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};
        if let Ok(mut child) = Command::new("wl-copy")
            .args(["--type", "x-special/gnome-copied-files"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(gnome.as_bytes());
            }
            let _ = child.wait();
        }
    });
}

/// Files another app put on the clipboard, and whether they were cut.
/// Whether another app's clipboard holds files (only the type list is read).
pub(crate) fn system_clipboard_has_files() -> bool {
    std::process::Command::new("wl-paste")
        .arg("--list-types")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l == "x-special/gnome-copied-files" || l == "text/uri-list"))
}

pub(crate) fn read_system_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    use std::process::Command;
    let types = Command::new("wl-paste").arg("--list-types").output().ok()?;
    let types = String::from_utf8_lossy(&types.stdout).into_owned();
    let get = |t: &str| {
        Command::new("wl-paste").args(["--no-newline", "--type", t]).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    if types.lines().any(|l| l == "x-special/gnome-copied-files") {
        let text = get("x-special/gnome-copied-files")?;
        let mut lines = text.lines();
        let cut = lines.next()? == "cut";
        let paths: Vec<PathBuf> = lines.filter_map(from_uri).collect();
        return (!paths.is_empty()).then_some((paths, cut));
    }
    if types.lines().any(|l| l == "text/uri-list") {
        let text = get("text/uri-list")?;
        let paths: Vec<PathBuf> = text.lines().filter(|l| !l.starts_with('#')).filter_map(from_uri).collect();
        return (!paths.is_empty()).then_some((paths, false));
    }
    None
}

impl App {
    /// Dim cut items in every pane showing their folder.
    pub(crate) fn refresh_cut(&mut self) {
        let clip = self.clip.clone();
        for pane in self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()) {
            let Some(l) = pane.loaded.clone() else { continue };
            let mut bits = vec![0u64; l.listing.len().div_ceil(64)];
            if let Some(c) = clip.as_ref().filter(|c| c.cut) {
                // A set: with everything cut, a Vec lookup per entry was O(n²) on every reload.
                let names: HashSet<&std::ffi::OsStr> =
                    c.paths.iter().filter(|p| p.parent() == Some(pane.location.as_path())).filter_map(|p| p.file_name()).collect();
                if !names.is_empty() {
                    for i in 0..l.listing.len() {
                        if names.contains(l.listing.name(i)) {
                            file_list::set_bit(&mut bits, i, true);
                        }
                    }
                }
            }
            pane.cut = bits;
        }
    }

    /// Put the pending rename's field on its item once it's listed.
    pub(crate) fn resume_rename(&mut self, pane_id: u64) -> Task<Message> {
        let Some(r) = self.rename.as_ref().filter(|r| r.pane == pane_id) else { return Task::none() };
        let Some(pane) = self.pane_by_id(pane_id) else { return Task::none() };
        let Some(l) = pane.loaded.clone() else { return Task::none() };
        let name = r.path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        let pos = pane.order.iter().position(|&i| l.listing.name(i as usize) == name);
        let had = r.pos.is_some();
        let r = self.rename.as_mut().unwrap();
        r.pos = pos;
        match pos {
            Some(p) if !had => {
                let pane = self.pane_by_id_mut(pane_id).unwrap();
                pane.select_only(p);
                focus_rename(&self.rename.as_ref().unwrap().value, l.listing.is_dir(self.pane_by_id(pane_id).unwrap().order[p] as usize))
            }
            _ => Task::none(),
        }
    }

    pub(crate) fn toast_error(&mut self, title: String, body: String) {
        self.push_toast(Tone::Danger, title, Some(body), None);
    }

    fn is_windows_fs(&self, dir: &Path) -> bool {
        self.tabs
            .iter()
            .flat_map(|t| &t.panes)
            .find(|p| p.location == dir)
            .and_then(|p| p.fs.as_ref())
            .is_some_and(|f| ops::windows_fs(f.fs_type))
    }

    /// Copy or move `paths` into `dest`: the drag-and-drop rule is move within a drive, copy
    /// between drives; Ctrl forces copy, Shift forces move.
    pub(crate) fn drop_paths(&mut self, paths: Vec<PathBuf>, dest: PathBuf) -> Task<Message> {
        if paths.iter().all(|p| p.parent() == Some(dest.as_path())) || paths.iter().any(|p| p == &dest) {
            return Task::none();
        }
        let (copy, shift) = (self.modifiers.control(), self.modifiers.shift());
        background(
            move || {
                let same =
                    |a: &Path, b: &Path| std::fs::metadata(a).ok().zip(std::fs::metadata(b).ok()).is_some_and(|(x, y)| x.dev() == y.dev());
                let kind = if copy {
                    Kind::Copy
                } else if shift || paths.iter().all(|p| same(p, &dest)) {
                    Kind::Move
                } else {
                    Kind::Copy
                };
                FileMsg::Start { kind, sources: paths, dest }
            },
            Message::File,
        )
    }

    fn start_transfer(&mut self, kind: Kind, sources: Vec<PathBuf>, dest: PathBuf) -> Task<Message> {
        self.start_transfer_as(kind, sources, dest, false)
    }

    fn start_transfer_as(&mut self, kind: Kind, sources: Vec<PathBuf>, dest: PathBuf, redo: bool) -> Task<Message> {
        if sources.is_empty() {
            return Task::none();
        }
        // Static-dispatch VFS transfer planner: copies inside one Google Drive stay
        // server-side via rclone instead of pulling gigabytes through local FUSE mounts.
        let cloud_mounts: Vec<(String, PathBuf)> = self
            .settings
            .cloud
            .accounts
            .iter()
            .map(|a| (a.id.clone(), ef_cloud::paths::mount_point(&a.id)))
            .collect();
        let dest_backend = ef_vfs::classify_path(&dest, &cloud_mounts, &[]);
        if kind == Kind::Copy
            && sources.iter().all(|s| {
                let src_backend = ef_vfs::classify_path(s, &cloud_mounts, &[]);
                ef_vfs::plan_transfer(&src_backend, &dest_backend) == ef_vfs::TransferStrategy::CloudServerSide
            })
            && App::same_cloud(&sources, &dest)
        {
            return self.cloud_copy_within(sources, dest);
        }
        let id = crate::pane::next_id();
        let progress = Arc::new(Progress::default());
        let import_keys = sources.iter().filter_map(|p| self.phone.import_pending.remove(p).map(|k| (p.clone(), k))).collect();
        self.transfers.push(Transfer {
            import_keys,
            id,
            kind,
            dest: dest.clone(),
            sources: sources.clone(),
            progress: progress.clone(),
            plan: None,
            choices: HashMap::new(),
            default: Resolution::Skip,
            fix_names: false,
            started: Instant::now(),
            rate: 0.0,
            sample: (Instant::now(), 0),
            outcome: None,
            finished: None,
            error: None,
            redo,
            history: self.history,
        });
        background(move || ops::plan(kind, &sources, &dest, &progress).map(Arc::new), move |r| Message::File(FileMsg::Planned(id, r)))
    }

    fn run_transfer(&mut self, id: u64) -> Task<Message> {
        let Some(t) = self.transfers.iter().find(|t| t.id == id) else { return Task::none() };
        let Some(plan) = t.plan.clone() else { return Task::none() };
        let (choices, default, fix, progress) = (t.choices.clone(), t.default, t.fix_names, t.progress.clone());
        background(
            move || Arc::new(ops::execute(&plan, &choices, default, fix, &progress)),
            move |o| Message::File(FileMsg::Finished(id, o)),
        )
    }

    /// Next question for a planned transfer, or run it.
    fn next_step(&mut self, id: u64, index: usize) -> Task<Message> {
        let Some(t) = self.transfers.iter().find(|t| t.id == id) else { return Task::none() };
        let Some(plan) = t.plan.clone() else { return Task::none() };
        if index < plan.conflicts.len() && t.default == Resolution::Skip && t.choices.len() < plan.conflicts.len() {
            self.queue_dialog(Dialog::Conflict { id, index, all: false, opened: Instant::now() });
            return Task::none();
        }
        if !plan.bad_names.is_empty() && !t.fix_names {
            self.queue_dialog(Dialog::BadNames { id, opened: Instant::now() });
            return Task::none();
        }
        self.run_transfer(id)
    }

    fn targets(&self) -> Vec<PathBuf> {
        self.pane().targets()
    }

    pub(crate) fn file_update(&mut self, msg: FileMsg) -> Task<Message> {
        if self.pane().special()
            && matches!(
                msg,
                FileMsg::Open
                    | FileMsg::OpenInTab
                    | FileMsg::OpenInOther
                    | FileMsg::Copy
                    | FileMsg::Cut
                    | FileMsg::Paste
                    | FileMsg::Trash
                    | FileMsg::AskDelete
                    | FileMsg::StartRename
                    | FileMsg::NewFolder
                    | FileMsg::NewFile
                    | FileMsg::Properties
                    | FileMsg::SelectAll
                    | FileMsg::Restore
            )
        {
            return Task::none();
        }
        match msg {
            FileMsg::Open => {
                let targets = self.targets();
                let mut tasks = Vec::new();
                for p in targets.iter().take(20) {
                    tasks.push(self.open_path(p.clone()));
                    if self.visible_dir(p) {
                        break;
                    }
                }
                Task::batch(tasks)
            }
            FileMsg::OpenInTab | FileMsg::OpenInOther => {
                let other = matches!(msg, FileMsg::OpenInOther);
                let paths = self.targets();
                background(
                    move || paths.into_iter().filter(|p| p.is_dir()).collect(),
                    move |p| Message::File(FileMsg::OpenDirectories(p, other)),
                )
            }
            FileMsg::OpenDirectories(dirs, other) => {
                if !other {
                    return Task::batch(dirs.into_iter().map(|d| self.update(Message::OpenTab(d))));
                }
                let Some(dir) = dirs.into_iter().next() else { return Task::none() };
                if !self.dual() {
                    let t = self.update(Message::ToggleDual);
                    return Task::batch([t, self.update(Message::Navigate(dir))]);
                }
                let t = self.update(Message::SwitchPane);
                Task::batch([t, self.update(Message::Navigate(dir))])
            }
            FileMsg::OpenWith => {
                let Some(path) = self.targets().into_iter().next() else { return Task::none() };
                background(
                    move || {
                        let handlr = std::process::Command::new("which").arg("handlr").output().is_ok_and(|o| o.status.success());
                        let mut cmd = std::process::Command::new(if handlr { "handlr" } else { "xdg-open" });
                        if handlr {
                            cmd.arg("open");
                        }
                        crate::system::spawn_detached(cmd.arg(path)).map_err(|e| e.to_string())
                    },
                    |r| Message::File(FileMsg::Opened(r)),
                )
            }
            FileMsg::OpenTerminal => {
                let dir = self.pane().location.clone();
                background(
                    move || {
                        crate::system::spawn_detached(std::process::Command::new("xdg-terminal-exec").current_dir(&dir))
                            .or_else(|_| crate::system::spawn_detached(std::process::Command::new("alacritty").current_dir(&dir)))
                            .map_err(|e| e.to_string())
                    },
                    |r| Message::File(FileMsg::Opened(r)),
                )
            }
            FileMsg::Opened(result) => {
                if let Err(e) = result {
                    self.toast_error("Couldn't open that".into(), e);
                }
                Task::none()
            }
            FileMsg::Copy | FileMsg::Cut => {
                let cut = matches!(msg, FileMsg::Cut);
                let paths = self.targets();
                if paths.is_empty() {
                    return Task::none();
                }
                write_system_clipboard(&paths, cut);
                self.clip = Some(Clip { paths, cut });
                self.refresh_cut();
                Task::none()
            }
            FileMsg::Paste => {
                let dest = self.pane().location.clone();
                self.file_update(FileMsg::PasteInto(dest))
            }
            FileMsg::PasteInto(dest) => match self.clip.clone() {
                Some(c) => {
                    if c.cut {
                        self.clip = None;
                        self.refresh_cut();
                    }
                    self.start_transfer(if c.cut { Kind::Move } else { Kind::Copy }, c.paths, dest)
                }
                None => background(read_system_clipboard, move |r| Message::File(FileMsg::SystemClipboard(r, dest.clone()))),
            },
            FileMsg::SystemClipboard(r, dest) => match r {
                Some((paths, cut)) => self.start_transfer(if cut { Kind::Move } else { Kind::Copy }, paths, dest),
                // No files: a picture copied in another app becomes a file here.
                None => self.tool_update(crate::tools::ToolMsg::PasteImage(dest)),
            },
            FileMsg::CopyPath => {
                let text: Vec<String> = self.targets().iter().map(|p| p.display().to_string()).collect();
                let text = if text.is_empty() { self.pane().location.display().to_string() } else { text.join("\n") };
                iced::clipboard::write(text)
            }
            FileMsg::CopyWindowsPath => {
                let paths = self.targets();
                let mut out = Vec::new();
                for p in &paths {
                    match self.windows_path(p) {
                        Some(w) => out.push(w),
                        None => {
                            self.toast_error(
                                "No drive letter yet".into(),
                                "EchoFiles learns drive letters from Windows (C:) — mount it once.".into(),
                            );
                            return Task::none();
                        }
                    }
                }
                iced::clipboard::write(out.join("\r\n"))
            }
            FileMsg::StartRename => {
                let pane = self.pane();
                let Some(l) = pane.loaded.clone() else { return Task::none() };
                let pos =
                    pane.cursor.or_else(|| pane.selected_entries().first().and_then(|&i| pane.order.iter().position(|&x| x as usize == i)));
                let Some(pos) = pos else { return Task::none() };
                let Some(i) = pane.entry_at(pos) else { return Task::none() };
                let path = l.listing.path(i);
                let value = l.listing.name(i).to_string_lossy().into_owned();
                let id = pane.id;
                self.pane_mut().select_only(pos);
                self.rename = Some(Rename { pane: id, path: path.clone(), value: value.clone(), error: None, fixed: None, pos: Some(pos) });
                focus_rename(&value, l.listing.is_dir(i))
            }
            FileMsg::RenameDraft(v) => {
                let windows = self.rename.as_ref().is_some_and(|r| r.path.parent().is_some_and(|d| self.is_windows_fs(d)));
                let Some(r) = self.rename.as_mut() else { return Task::none() };
                r.error = ops::name_problem(&v).map(String::from).or_else(|| taken_name(&r.path, &v));
                r.fixed = None;
                if r.error.is_none()
                    && windows
                    && let Some((why, fixed)) = ops::windows_name(&v)
                {
                    r.error = Some(format!("{why} Press Enter to use “{fixed}”."));
                    r.fixed = Some(fixed);
                }
                r.value = v;
                Task::none()
            }
            FileMsg::RenameCommit => {
                let Some(r) = self.rename.take() else { return Task::none() };
                let original = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let name = match (&r.error, &r.fixed) {
                    (_, Some(f)) => f.clone(),
                    (Some(_), None) => {
                        // Keep editing: the message says what's wrong.
                        self.rename = Some(r);
                        return Task::none();
                    }
                    _ => r.value.clone(),
                };
                if name == original {
                    return Task::none();
                }
                let from = r.path.clone();
                background(
                    move || {
                        ops::rename(&from, &name)
                            .map(|to| (from.clone(), to))
                            .map_err(|e| (from.clone(), name.clone(), rename_problem(&e, &name)))
                    },
                    |res| Message::File(FileMsg::Renamed(res)),
                )
            }
            FileMsg::Renamed(Ok((from, to))) => {
                self.push_undo(Undo::Rename { from: from.clone(), to: to.clone() });
                self.folders.moved(&from, &to);
                let dir = to.parent().map(Path::to_path_buf).unwrap_or_default();
                if let Some(name) = to.file_name() {
                    for pane in self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).filter(|p| p.location == dir) {
                        pane.reveal = vec![name.to_os_string()];
                    }
                }
                self.refresh(&dir)
            }
            FileMsg::Renamed(Err((from, tried, why))) => {
                // Back into the editor with what was typed and why it didn't work, rather
                // than a toast and a lost name, when the item is still on screen.
                let pane = self.pane();
                let found = pane.loaded.as_ref().filter(|l| from.parent() == Some(l.listing.dir.as_path())).and_then(|l| {
                    let pos = pane.order.iter().position(|&i| Some(l.listing.name(i as usize)) == from.file_name())?;
                    Some((pos, l.listing.is_dir(pane.order[pos] as usize)))
                });
                let Some((pos, is_dir)) = found else {
                    self.toast_error("Couldn't rename".into(), why);
                    return Task::none();
                };
                let id = pane.id;
                self.pane_mut().select_only(pos);
                self.rename = Some(Rename { pane: id, path: from, value: tried.clone(), error: Some(why), fixed: None, pos: Some(pos) });
                focus_rename(&tried, is_dir)
            }
            FileMsg::Trash => {
                let paths = self.targets();
                self.file_update(FileMsg::TrashPaths(paths))
            }
            FileMsg::TrashPaths(paths) => {
                // From the selection (Del) or dropped on the sidebar's Trash.
                let selected = paths == self.targets();
                if paths.is_empty() {
                    return Task::none();
                }
                // Items already in a trash can only be deleted for good.
                if paths.iter().any(|p| p.parent().is_some_and(trash::is_trash_files)) {
                    return if selected { self.file_update(FileMsg::AskDelete) } else { Task::none() };
                }
                // Network servers have no Trash (and a `.Trash-1000` folder left on someone's
                // share would be rude): say so and offer deleting for good.
                if paths.iter().any(|p| ef_net::gvfs::is_network_path(p)) {
                    self.queue_dialog(Dialog::Delete {
                        paths,
                        reason: Some("Files on network servers can't go to the Trash.".into()),
                        opened: Instant::now(),
                    });
                    return Task::none();
                }
                // Google Drive has its own trash: rclone moves deleted files there.
                if paths.iter().all(|p| ef_config::is_cloud_path(p)) {
                    if selected {
                        self.select_after_removal();
                    }
                    return self.cloud_trash(paths);
                }
                if paths.iter().any(|p| ef_config::is_cloud_path(p)) {
                    self.toast_error(
                        "Couldn't move to Trash".into(),
                        "Google Drive files and files on this computer go to different trashes. Delete them separately.".into(),
                    );
                    return Task::none();
                }
                if selected {
                    self.select_after_removal();
                }
                background(move || Arc::new(ops::trash_all(&paths)), |r| Message::File(FileMsg::Trashed(r)))
            }
            FileMsg::Trashed(r) => {
                let (ok, failed) = (&r.0, &r.1);
                let mut dirs: Vec<PathBuf> = ok.iter().filter_map(|t| t.original.parent().map(Path::to_path_buf)).collect();
                dirs.dedup();
                if !ok.is_empty() {
                    self.push_undo(Undo::Trash(ok.clone()));
                }
                self.refresh_trashes();
                if !failed.is_empty() {
                    // No trash on this drive (read-only, or no permission to make one): offer
                    // to delete for good instead, never silently.
                    let paths: Vec<PathBuf> = failed.iter().map(|f| f.0.clone()).collect();
                    let reason = failed[0].1.clone();
                    self.queue_dialog(Dialog::Delete {
                        paths,
                        reason: Some(format!("It can't go to the Trash: {reason}.")),
                        opened: Instant::now(),
                    });
                }
                Task::batch(dirs.iter().map(|d| self.refresh(d)).collect::<Vec<_>>())
            }
            FileMsg::AskDelete => {
                let paths = self.targets();
                if !paths.is_empty() {
                    let reason = paths.iter().any(|p| ef_config::is_cloud_path(p)).then(|| "This skips Google Drive's trash.".to_string());
                    self.queue_dialog(Dialog::Delete { paths, reason, opened: Instant::now() });
                }
                Task::none()
            }
            FileMsg::Delete(paths) => {
                self.select_after_removal();
                // Drive files are deleted on Google's side, past its trash (FUSE would trash them).
                let (cloud, paths): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| ef_config::is_cloud_path(p));
                let purge = if cloud.is_empty() { Task::none() } else { self.cloud_purge(cloud) };
                if paths.is_empty() {
                    return purge;
                }
                let p2 = paths.clone();
                Task::batch([
                    purge,
                    background(
                        move || ops::delete(&p2, &Progress::default()),
                        move |errs| Message::File(FileMsg::Deleted(paths.clone(), errs)),
                    ),
                ])
            }
            FileMsg::Deleted(paths, errs) => {
                // Success speaks for itself (the items are gone); only problems get a toast.
                if !errs.is_empty() {
                    self.toast_error(format!("Couldn't delete {}", plural(errs.len(), "item", "items")), errs.join("\n"));
                }
                let mut dirs: Vec<PathBuf> = paths.iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
                dirs.dedup();
                self.refresh_trashes();
                Task::batch(dirs.iter().map(|d| self.refresh(d)).collect::<Vec<_>>())
            }
            FileMsg::NewFolder | FileMsg::NewFile => {
                let dir = self.pane().location.clone();
                let folder = matches!(msg, FileMsg::NewFolder);
                background(
                    move || if folder { ops::new_folder(&dir) } else { ops::new_file(&dir) }.map_err(|e| e.to_string()),
                    |r| Message::File(FileMsg::Created(r)),
                )
            }
            FileMsg::Created(Ok(path)) => {
                self.push_undo(Undo::Create(path.clone()));
                let id = self.pane().id;
                let value = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.rename = Some(Rename { pane: id, path: path.clone(), value, error: None, fixed: None, pos: None });
                let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
                self.refresh(&dir)
            }
            FileMsg::Created(Err(e)) => {
                self.toast_error("Couldn't create it here".into(), e);
                Task::none()
            }
            FileMsg::Undo => {
                if self.undo_busy || self.transfers.iter().any(|t| t.running()) {
                    return Task::none();
                }
                match self.undo.pop() {
                    Some(Done { undo, transfer }) => {
                        self.undo_busy = true;
                        self.undo_history = self.history;
                        background(
                            move || {
                                // What redo needs is read before the step is undone.
                                let again = match &transfer {
                                    Some((kind, sources, dest)) => {
                                        Some(Again::Transfer { kind: *kind, sources: sources.clone(), dest: dest.clone() })
                                    }
                                    None => undo.redo().map(Again::Step),
                                };
                                let undo = undo.retryable();
                                let r = undo.apply();
                                (Done { undo, transfer }, again, r)
                            },
                            |(d, again, r)| Message::File(FileMsg::Undone(d, again, r)),
                        )
                    }
                    None => Task::none(),
                }
            }
            FileMsg::Undone(d, again, r) => {
                self.undo_busy = false;
                match r {
                    Ok(_) => {
                        if let Undo::Rename { from, to } = &d.undo {
                            self.folders.moved(to, from);
                        }
                        // A new action finished meanwhile: the old redo history is gone.
                        if self.history == self.undo_history {
                            self.redo.extend(again);
                        }
                    }
                    Err(e) => {
                        self.undo.push(d);
                        self.toast_error("Couldn't undo".into(), e);
                    }
                }
                self.refresh_trashes();
                let dirs: Vec<PathBuf> = self.tabs[self.tab].panes.iter().map(|p| p.location.clone()).collect();
                Task::batch(dirs.iter().map(|d| self.refresh(d)).collect::<Vec<_>>())
            }
            FileMsg::Redo => {
                if self.undo_busy || self.transfers.iter().any(|t| t.running()) {
                    return Task::none();
                }
                match self.redo.pop() {
                    Some(Again::Transfer { kind, sources, dest }) => self.start_transfer_as(kind, sources, dest, true),
                    Some(again @ Again::Step(_)) => {
                        self.undo_busy = true;
                        self.undo_history = self.history;
                        background(
                            move || {
                                let Again::Step(step) = &again else { unreachable!() };
                                let (undo, problem) = step.apply();
                                (again, undo, problem)
                            },
                            |(again, undo, problem)| Message::File(FileMsg::Redone(again, undo, problem)),
                        )
                    }
                    None => Task::none(),
                }
            }
            FileMsg::Redone(again, undo, problem) => {
                self.undo_busy = false;
                let did = undo.is_some();
                if let Some(u) = undo {
                    if let Undo::Rename { from, to } = &u {
                        self.folders.moved(from, to);
                    }
                    self.undo.push(Done { undo: u, transfer: None });
                }
                if let Some(e) = problem {
                    // Nothing happened: it can be tried again.
                    if !did && self.history == self.undo_history {
                        self.redo.push(again);
                    }
                    self.toast_error("Couldn't redo".into(), e);
                }
                let dirs: Vec<PathBuf> = self.tabs[self.tab].panes.iter().map(|p| p.location.clone()).collect();
                Task::batch(dirs.iter().map(|d| self.refresh(d)).collect::<Vec<_>>())
            }
            FileMsg::Start { kind, sources, dest } => self.start_transfer(kind, sources, dest),
            FileMsg::ToOther(kind) => {
                let Some(dest) = self.other_pane().map(|p| p.location.clone()) else { return Task::none() };
                let sources = self.targets();
                self.start_transfer(kind, sources, dest)
            }
            FileMsg::Planned(id, r) => {
                let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return Task::none() };
                let back = t.again();
                match r {
                    Ok(plan) => {
                        if plan.items.is_empty() {
                            self.transfers.retain(|t| t.id != id);
                            self.redo_back(back);
                            return Task::none();
                        }
                        t.plan = Some(plan);
                        self.next_step(id, 0)
                    }
                    Err(e) => {
                        let verb = if t.kind == Kind::Copy { "copy" } else { "move" };
                        self.transfers.retain(|t| t.id != id);
                        self.redo_back(back);
                        self.toast_error(format!("Couldn't {verb} those files"), e);
                        Task::none()
                    }
                }
            }
            FileMsg::Resolve(choice, all) => {
                let Some(Dialog::Conflict { id, index, .. }) = self.dialog.take() else { return Task::none() };
                let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return Task::none() };
                let Some(plan) = t.plan.clone() else { return Task::none() };
                if all {
                    t.default = choice;
                    for c in &plan.conflicts[index..] {
                        t.choices.insert(c.dst.clone(), choice);
                    }
                    self.next_step(id, plan.conflicts.len())
                } else {
                    t.choices.insert(plan.conflicts[index].dst.clone(), choice);
                    self.next_step(id, index + 1)
                }
            }
            FileMsg::FixNames(fix) => {
                let Some(Dialog::BadNames { id, .. }) = self.dialog.take() else { return Task::none() };
                if !fix {
                    let back = self.transfers.iter().find(|t| t.id == id).and_then(Transfer::again);
                    self.transfers.retain(|t| t.id != id);
                    self.redo_back(back);
                    return Task::none();
                }
                if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                    t.fix_names = true;
                }
                self.run_transfer(id)
            }
            FileMsg::Finished(id, outcome) => {
                let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return Task::none() };
                t.finished = Some(Instant::now());
                t.outcome = Some(outcome.clone());
                let (kind, dest, sources, redo) = (t.kind, t.dest.clone(), t.sources.clone(), t.redo);
                let back = t.again();
                let keys = if outcome.synced {
                    outcome.done.iter().filter_map(|(src, _)| t.import_keys.get(src).cloned()).collect()
                } else {
                    Vec::new()
                };
                self.imported_copies(keys);
                let ok = outcome.errors.is_empty() && !outcome.cancelled;
                if !outcome.journal.is_empty() {
                    let undo = Undo::Journal(Arc::new(std::sync::Mutex::new(outcome.journal.clone())));
                    let transfer = Some((kind, sources, dest.clone()));
                    if redo {
                        self.undo.push(Done { undo, transfer });
                        self.trim_undo();
                    } else {
                        self.push_done(Done { undo, transfer });
                    }
                } else {
                    // A redo that changed nothing (cancelled, or every item failed) can be tried again.
                    self.redo_back(back);
                }
                if outcome.cancelled && outcome.errors.is_empty() {
                    self.push_toast(
                        Tone::Accent,
                        if kind == Kind::Move {
                            if outcome.errors.is_empty() {
                                "Move cancelled — completed entries restored".into()
                            } else {
                                "Move cancelled — recovery needs attention".into()
                            }
                        } else {
                            "Copy cancelled".into()
                        },
                        None,
                        None,
                    );
                } else if !outcome.errors.is_empty() {
                    let n = outcome.errors.len();
                    self.toast_error(
                        format!("{} couldn't be {}", plural(n, "item", "items"), if kind == Kind::Copy { "copied" } else { "moved" }),
                        outcome.errors.iter().take(3).cloned().collect::<Vec<_>>().join("\n"),
                    );
                }
                // A finished transfer leaves at once; only problems stay on screen.
                if ok {
                    self.transfers.retain(|t| t.id != id);
                }
                // Select what arrived.
                let names: Vec<OsString> = outcome.done.iter().filter_map(|(_, d)| d.file_name().map(|n| n.to_os_string())).collect();
                for pane in self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).filter(|p| p.location == dest) {
                    pane.reveal = names.clone();
                }
                let mut dirs: Vec<PathBuf> = outcome.done.iter().filter_map(|(s, _)| s.parent().map(Path::to_path_buf)).collect();
                dirs.push(dest);
                dirs.sort();
                dirs.dedup();
                Task::batch(dirs.iter().map(|d| self.refresh(d)).collect::<Vec<_>>())
            }
            FileMsg::Pause(id) => {
                if let Some(t) = self.transfers.iter().find(|t| t.id == id) {
                    let p = !t.progress.paused.load(Ordering::Relaxed);
                    t.progress.paused.store(p, Ordering::Relaxed);
                }
                Task::none()
            }
            FileMsg::Cancel(id) => {
                if let Some(t) = self.transfers.iter().find(|t| t.id == id) {
                    t.progress.cancel.store(true, Ordering::Relaxed);
                }
                Task::none()
            }
            FileMsg::Dismiss(id) => {
                self.transfers.retain(|t| t.id != id);
                Task::none()
            }
            FileMsg::Properties => {
                // The selection, or the open folder when nothing is selected.
                let mut paths = self.targets();
                if paths.is_empty() {
                    paths.push(self.pane().location.clone());
                }
                let cancel: Arc<std::sync::atomic::AtomicBool> = Arc::default();
                let mut total = None;
                let mut task = Task::none();
                if paths.len() == 1 {
                    let p = paths[0].clone();
                    task = background(
                        move || Arc::new(crate::preview::gather(&p)),
                        |d| {
                            let path = PathBuf::from(&d.path);
                            Message::File(FileMsg::PropsLoaded(path, d))
                        },
                    );
                } else {
                    let size = Arc::new(ops::DirSize::default());
                    let (s2, c2, p2) = (size.clone(), cancel.clone(), paths.clone());
                    std::thread::spawn(move || ops::measure(&p2, &s2, &c2));
                    total = Some(size);
                }
                self.menu = None;
                self.queue_dialog(Dialog::Properties { paths, data: None, total, cancel, opened: Instant::now() });
                task
            }
            FileMsg::PropsLoaded(path, d) => {
                match &mut self.dialog {
                    Some(Dialog::Properties { paths, data, .. }) if paths.len() == 1 && paths[0] == path => *data = Some(d),
                    _ => d.cancel.store(true, Ordering::Relaxed),
                }
                Task::none()
            }
            FileMsg::SetMode(path, mode) => {
                let dest = path.clone();
                background(
                    move || {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
                    },
                    move |r| Message::File(FileMsg::Changed(dest.clone(), r)),
                )
            }
            FileMsg::Changed(path, result) => {
                if let Err(e) = result {
                    self.toast_error("Couldn't change the file".into(), e);
                }
                self.preview_want = None;
                self.refresh(path.parent().unwrap_or(Path::new("/")))
            }
            FileMsg::Pin(p) => {
                let s = config::tilde(&p);
                if !self.settings.sidebar.pinned.contains(&s) {
                    self.settings.sidebar.pinned.push(s);
                }
                self.persist_settings()
            }
            FileMsg::Unpin(p) => {
                let s = config::tilde(&p);
                self.settings.sidebar.pinned.retain(|x| x != &s && config::expand(x) != p);
                self.persist_settings()
            }
            FileMsg::MenuAtCursor => {
                let id = self.pane().id;
                let on_item = !self.pane().targets().is_empty();
                let at = if self.mouse == iced::Point::ORIGIN { iced::Point::new(400.0, 200.0) } else { self.mouse };
                self.open_menu(MenuFor::Files { pane: id, on_item }, at);
                Task::none()
            }
            FileMsg::Restore => {
                let paths = self.targets();
                background(
                    move || {
                        let mut errs = Vec::new();
                        for p in paths {
                            match trash::entry_for(&p) {
                                Some(e) => {
                                    if let Err(err) = trash::restore(&e.trashed) {
                                        errs.push(format!("{}: {err}", p.display()));
                                    }
                                }
                                None => errs.push(format!("{}: no record of where it came from", p.display())),
                            }
                        }
                        errs
                    },
                    |errs| Message::File(FileMsg::Restored(errs)),
                )
            }
            FileMsg::Restored(errs) => {
                if !errs.is_empty() {
                    self.toast_error("Couldn't restore everything".into(), errs.join("\n"));
                }
                self.refresh_trashes();
                let dir = self.pane().location.clone();
                self.refresh(&dir)
            }
            FileMsg::AskEmptyTrash => {
                self.queue_dialog(Dialog::EmptyTrash { items: trash::count_all(), opened: Instant::now() });
                Task::none()
            }
            // Every trash: items trashed on another drive wait in that drive's own trash.
            FileMsg::EmptyTrash => background(|| trash::empty_all().map_err(|e| e.to_string()), |r| Message::File(FileMsg::Emptied(r))),
            FileMsg::Emptied(r) => {
                match r {
                    Ok(()) => {}
                    Err(e) => self.toast_error("Couldn't empty the Trash".into(), e),
                }
                let mut dirs = vec![trash::home_trash().join("files")];
                dirs.append(&mut self.trashes);
                self.refresh_trashes();
                Task::batch(dirs.iter().map(|d| self.refresh(d)).collect::<Vec<_>>())
            }
            FileMsg::SetAttr(path, bit, on) => {
                let dest = path.clone();
                background(
                    move || {
                        let mut buf = [0; 4];
                        rustix::fs::lgetxattr(&path, "system.ntfs_attrib", &mut buf)
                            .and_then(|_| {
                                let a = if on { u32::from_le_bytes(buf) | bit } else { u32::from_le_bytes(buf) & !bit };
                                rustix::fs::lsetxattr(&path, "system.ntfs_attrib", &a.to_le_bytes(), rustix::fs::XattrFlags::empty())
                            })
                            .map_err(|e| e.to_string())
                    },
                    move |r| Message::File(FileMsg::Changed(dest.clone(), r)),
                )
            }
            FileMsg::SelectAll => {
                self.pane_mut().select_all();
                Task::none()
            }
        }
    }

    /// Remember how to undo something. Something new done by hand ends what Redo could do.
    pub(crate) fn push_undo(&mut self, u: Undo) {
        self.push_done(Done { undo: u, transfer: None });
    }

    /// Put back a redo that did nothing, unless a new action has ended that history since.
    fn redo_back(&mut self, back: Option<(u64, Again)>) {
        if let Some((history, again)) = back
            && history == self.history
        {
            self.redo.push(again);
        }
    }

    fn push_done(&mut self, d: Done) {
        self.redo.clear();
        self.history += 1;
        self.undo.push(d);
        self.trim_undo();
    }

    /// The history is bounded: the oldest entry is dropped and whatever it kept for undo
    /// (replaced files) is deleted in the background.
    fn trim_undo(&mut self) {
        if self.undo.len() > UNDO_LIMIT {
            let old = self.undo.remove(0);
            std::thread::spawn(move || old.undo.discard());
        }
    }

    /// Before items disappear, put the cursor on the next item that stays.
    fn select_after_removal(&mut self) {
        let pane = self.pane_mut();
        let Some(l) = pane.loaded.clone() else { return };
        let start = pane.cursor.unwrap_or(0);
        let current = pane.cursor.and_then(|c| pane.entry_at(c));
        // The selection bitset answers "is it selected?" directly (a Vec scan per position
        // was O(n²) after Select all).
        let keep = (start..pane.order.len())
            .chain((0..start).rev())
            .map(|p| pane.order[p] as usize)
            .find(|&i| !file_list::is_selected(&pane.selected, i) && Some(i) != current);
        if let Some(i) = keep {
            pane.reveal = vec![l.listing.name(i).to_os_string()];
        }
    }

    /// `D:\Work\file.txt` for a path on a Windows volume with a known letter.
    pub(crate) fn windows_path(&self, p: &Path) -> Option<String> {
        self.volumes.iter().find_map(|v| {
            let mp = v.mount_points.first()?;
            let rest = p.strip_prefix(mp).ok()?;
            let letter = v.letter?;
            Some(format!("{letter}:\\{}", rest.to_string_lossy().replace('/', "\\")))
        })
    }
}

/// Focus the rename field with the name's stem selected (the extension stays).
/// Another entry already has this name in the same folder (a case-only change of the
/// same file is fine).
fn taken_name(path: &Path, name: &str) -> Option<String> {
    let original = path.file_name()?.to_str()?;
    if name.is_empty() || name == original {
        return None;
    }
    let other = path.with_file_name(name);
    let there = std::fs::symlink_metadata(&other).ok()?;
    let me = std::fs::symlink_metadata(path).ok()?;
    use std::os::unix::fs::MetadataExt;
    (there.dev() != me.dev() || there.ino() != me.ino()).then(|| format!("“{name}” already exists in this folder."))
}

/// A rename failure in words, not "os error 17".
fn rename_problem(e: &std::io::Error, name: &str) -> String {
    match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("“{name}” already exists in this folder."),
        std::io::ErrorKind::PermissionDenied => "You don't have permission to rename this.".into(),
        std::io::ErrorKind::NotFound => "It no longer exists.".into(),
        std::io::ErrorKind::ReadOnlyFilesystem => "The drive is read-only.".into(),
        std::io::ErrorKind::InvalidInput => e.to_string(),
        _ => format!("Couldn't rename: {e}."),
    }
}

fn focus_rename(value: &str, is_dir: bool) -> Task<Message> {
    let chars = value.chars().count();
    let stem = if is_dir { chars } else { value.rfind('.').filter(|&p| p > 0).map(|p| value[..p].chars().count()).unwrap_or(chars) };
    Task::batch([iced::widget::operation::focus(RENAME_ID), iced::widget::operation::select_range(RENAME_ID, 0, stem)])
}

/// Undo steps kept per session.
const UNDO_LIMIT: usize = 50;

static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub(crate) fn busy() -> bool {
    ACTIVE.load(Ordering::Acquire) != 0
}
fn background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, to: impl Fn(T) -> Message + Send + 'static) -> Task<Message> {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::AcqRel);
        }
    }
    ACTIVE.fetch_add(1, Ordering::AcqRel);
    let guard = Guard;
    crate::app::background(
        move || {
            let _guard = guard;
            work()
        },
        to,
    )
}
