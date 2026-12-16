//! File tools beyond copy and move: archives (extract into a folder named after the
//! archive, compress a selection, passwords, progress with a time estimate), clipboard
//! extras (copy the name or a `file://` link, paste as links, paste a copied picture as a
//! file) and inverting the selection.
//!
//! Archives are read and written by `bsdtar` (libarchive, which pacman itself depends on),
//! so every format it knows works: zip, 7z, rar, tar and its compressed forms, ISO, cab,
//! deb, rpm. It runs with its default safety checks: entries can't escape the folder
//! through `..`, absolute names or symlinks.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ef_core::ops::{self, Naming, Undo};
use iced::widget::{column, container, row, text, text_input};
use iced::{Alignment, Background, Border, Color, Element, Length, Shadow, Task, Vector};

use crate::app::{App, Message, background};
use crate::file_list;
use crate::overlay::{Dialog, Tone, UiMsg};
use crate::style::{self, color};
use crate::widgets::{self as w, Variant};

pub const FIELD_ID: &str = "tool-field";

/// Archive formats offered when compressing: (label, suffix).
pub const FORMATS: [(&str, &str); 5] = [("ZIP", ".zip"), ("7-Zip", ".7z"), ("tar.gz", ".tar.gz"), ("tar.zst", ".tar.zst"), ("tar.xz", ".tar.xz")];

/// Long-running work shown as a card with a bar and a time estimate.
pub struct Job {
    pub id: u64,
    pub icon: &'static str,
    pub title: String,
    pub done: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
    pub started: Instant,
    pub cancel: Arc<AtomicBool>,
}

impl Job {
    /// (fraction done, "42 of 310 files · about 12 s left").
    fn state(&self) -> (f32, String) {
        let (done, total) = (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed));
        if total == 0 {
            return if done > 0 {
                (0.0, format!("{done} {}…", if done == 1 { "item" } else { "items" }))
            } else {
                (0.0, "Reading…".into())
            };
        }
        let frac = (done as f32 / total as f32).min(1.0);
        let mut s = format!("{done} of {total} {}", if total == 1 { "item" } else { "items" });
        let secs = self.started.elapsed().as_secs_f64();
        if done > 0 && done < total && secs > 1.0 {
            let left = secs * (total - done) as f64 / done as f64;
            if left >= 1.0 {
                s.push_str(&format!(
                    " · about {} left",
                    if left < 60.0 { format!("{} s", left.ceil() as u64) } else { format!("{} min", (left / 60.0).ceil() as u64) }
                ));
            }
        }
        (frac, s)
    }
}

/// Why an archive couldn't be extracted.
#[derive(Debug, Clone)]
pub enum Problem {
    /// It is encrypted; `wrong` when a password was tried and didn't fit.
    Password { wrong: bool },
    Cancelled,
    Other(String),
}

/// Dialogs the tools ask their questions with.
pub enum ToolDialog {
    /// An encrypted archive wants its password.
    ArchivePassword { archive: PathBuf, value: String, wrong: bool },
    Compress { sources: Vec<PathBuf>, name: String, format: usize, password: String },
}

#[derive(Debug, Clone)]
pub enum ToolMsg {
    InvertSelection,
    CopyName,
    CopyUri,
    /// Paste what was copied as links to the originals.
    PasteLinks,
    Linked(PathBuf, Vec<PathBuf>, Vec<String>),
    /// Nothing file-like is on the clipboard: paste a copied picture, if there is one.
    PasteImage(PathBuf),
    PastedImage(Result<Option<PathBuf>, String>),
    Extract,
    ExtractOne(PathBuf, Option<String>),
    Extracted(u64, PathBuf, Result<PathBuf, Problem>),
    AskCompress,
    Compressed(u64, Result<PathBuf, Problem>),
    CancelJob(u64),
    // dialog fields
    Draft(String),
    Secret(String),
    Format(usize),
    Submit,
}

// ------------------------------------------------------------------------------ archives

/// Something `bsdtar` can open, judged by name.
pub fn is_archive(p: &Path) -> bool {
    let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.contains(".tar.") {
        return true;
    }
    matches!(
        name.rsplit_once('.').map(|(_, e)| e).unwrap_or(""),
        "zip" | "jar" | "tar" | "tgz" | "tbz" | "tbz2" | "txz" | "tzst" | "tlz" | "7z" | "rar" | "cab" | "iso" | "cpio" | "deb" | "rpm" | "xar"
    )
}

/// `photos.tar.gz` → `photos`.
fn archive_stem(p: &Path) -> String {
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // Use ASCII-only case folding so byte indices match `name` 1:1 even for multi-byte UTF-8
    // characters whose Unicode lowercase changes byte length (e.g. `İ`).
    let lower = name.to_ascii_lowercase();
    let cut = lower.rfind(".tar.").or_else(|| lower.rfind('.')).filter(|&i| i > 0).unwrap_or(name.len());
    name[..cut].to_string()
}

/// A name in `dir` that is free: `name`, else `name (2)`…
fn free_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if std::fs::symlink_metadata(&p).is_ok() { ops::unique_path(&p, Naming::Numbered) } else { p }
}

fn password_error(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("passphrase") || s.contains("encrypt") || s.contains("password")
}

/// Run `bsdtar`, counting the entries it reports (one per line on stderr) into `done`.
/// Returns its other output when it fails; `Cancelled` when `cancel` was set (it is killed).
fn run_counted(mut cmd: Command, done: &AtomicU64, cancel: &AtomicBool) -> Result<(), Problem> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Problem::Other(format!("Couldn't start bsdtar: {e}.")))?;
    let pid = child.id() as libc::pid_t;
    let stderr = child.stderr.take();
    let finished = AtomicBool::new(false);
    let mut notes: Vec<String> = Vec::new();
    std::thread::scope(|s| {
        s.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    // SAFETY: the child is ours and not yet reaped (wait() runs after this scope).
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        });
        if let Some(out) = stderr {
            for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line).into_owned();
                if (line.starts_with("x ") || line.starts_with("a ")) && !password_error(&line) {
                    done.fetch_add(1, Ordering::Relaxed);
                } else if !line.trim().is_empty() {
                    notes.push(line);
                    if notes.len() > 6 {
                        notes.remove(0);
                    }
                }
            }
        }
        finished.store(true, Ordering::Relaxed);
    });
    let status = child.wait().map_err(|e| Problem::Other(e.to_string()))?;
    if cancel.load(Ordering::Relaxed) {
        return Err(Problem::Cancelled);
    }
    if status.success() {
        return Ok(());
    }
    let said = notes.join("\n");
    if password_error(&said) { Err(Problem::Password { wrong: false }) } else { Err(Problem::Other(tidy(&said))) }
}

/// bsdtar's messages without its own name in front.
fn tidy(s: &str) -> String {
    let lines: Vec<&str> = s.lines().map(|l| l.trim_start_matches("bsdtar: ").trim()).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() { "The archive couldn't be read.".into() } else { lines.join("\n") }
}

/// Formats with an O(1) central directory where `bsdtar -tf` is instant.
/// Streaming tarballs (`.tar.gz`, `.tar.xz`, `.tar.zst`) would decompress the entire file
/// twice if listed first, so we extract them in a single pass.
fn has_fast_toc(p: &Path) -> bool {
    let name = p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if name.contains(".tar.") {
        return false;
    }
    matches!(name.rsplit_once('.').map(|(_, e)| e).unwrap_or(""), "zip" | "jar" | "7z" | "rar" | "iso" | "cab")
}

/// Unpack `archive` into a new folder beside it, named after it.
fn extract(archive: &Path, password: Option<&str>, done: &AtomicU64, total: &AtomicU64, cancel: &AtomicBool) -> Result<PathBuf, Problem> {
    let parent = archive.parent().ok_or_else(|| Problem::Other("The archive has no folder.".into()))?;
    let with_password = |cmd: &mut Command| {
        // Always pass a non-empty `--passphrase` sentinel when no password was given:
        // plain archives ignore it cleanly, while encrypted archives fail immediately
        // with "Incorrect passphrase" instead of hanging on `/dev/tty` or looping 10k prompts.
        cmd.arg("--passphrase").arg(password.unwrap_or("\x1b__ef_nopw__"));
    };
    if has_fast_toc(archive) {
        // How many entries, for the bar. Archives with encrypted names fail here already.
        let mut list = Command::new("bsdtar");
        list.arg("-tf").arg(archive);
        with_password(&mut list);
        let listed = list.stdin(Stdio::null()).output().map_err(|e| Problem::Other(format!("Couldn't start bsdtar: {e}.")))?;
        if !listed.status.success() {
            let said = String::from_utf8_lossy(&listed.stderr).into_owned();
            return Err(if password_error(&said) { Problem::Password { wrong: password.is_some() } } else { Problem::Other(tidy(&said)) });
        }
        total.store(listed.stdout.split(|&b| b == b'\n').filter(|l| !l.is_empty()).count().max(1) as u64, Ordering::Relaxed);
    } else {
        // Single-pass extraction for streaming tarballs (cuts extraction time in half).
        total.store(0, Ordering::Relaxed);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(Problem::Cancelled);
    }
    let dest = free_path(parent, &archive_stem(archive));
    std::fs::create_dir(&dest).map_err(|e| Problem::Other(format!("Couldn't make “{}”: {e}.", dest.display())))?;
    let mut cmd = Command::new("bsdtar");
    cmd.arg("-xvf").arg(archive).arg("-C").arg(&dest);
    with_password(&mut cmd);
    match run_counted(cmd, done, cancel) {
        Ok(()) => Ok(dest),
        Err(e) => {
            // The folder is ours and new: a half-unpacked archive isn't left behind.
            let _ = std::fs::remove_dir_all(&dest);
            Err(match e {
                Problem::Password { .. } => Problem::Password { wrong: password.is_some() },
                other => other,
            })
        }
    }
}

fn count_entries(p: &Path, cancel: &AtomicBool) -> u64 {
    if cancel.load(Ordering::Relaxed) {
        return 0;
    }
    let mut n = 1;
    if std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
        && let Ok(rd) = std::fs::read_dir(p)
    {
        for e in rd.flatten() {
            n += count_entries(&e.path(), cancel);
        }
    }
    n
}

/// Pack `sources` into `out` (the suffix picks the format).
fn compress(sources: &[PathBuf], out: &Path, password: Option<&str>, done: &AtomicU64, total: &AtomicU64, cancel: &AtomicBool) -> Result<PathBuf, Problem> {
    total.store(sources.iter().map(|s| count_entries(s, cancel)).sum::<u64>().max(1), Ordering::Relaxed);
    let mut cmd = Command::new("bsdtar");
    cmd.arg("-a").arg("-cvf").arg(out);
    let out_lower = out.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if out_lower.ends_with(".zst") || out_lower.ends_with(".tzst") {
        cmd.args(["--options", "zstd:threads=0"]);
    } else if out_lower.ends_with(".xz") || out_lower.ends_with(".txz") {
        cmd.args(["--options", "xz:threads=0"]);
    }
    if let Some(p) = password {
        cmd.args(["--options", "zip:encryption=aes256", "--passphrase", p]);
    }
    for s in sources {
        let (Some(dir), Some(name)) = (s.parent(), s.file_name()) else { continue };
        // Guard names starting with `-` so bsdtar never interprets them as CLI flags.
        let safe_name = if name.as_encoded_bytes().starts_with(b"-") {
            PathBuf::from(".").join(name)
        } else {
            PathBuf::from(name)
        };
        cmd.arg("-C").arg(dir).arg(safe_name);
    }
    match run_counted(cmd, done, cancel) {
        Ok(()) => Ok(out.to_path_buf()),
        Err(e) => {
            let _ = std::fs::remove_file(out);
            Err(e)
        }
    }
}

// ------------------------------------------------------------------------------ clipboard

/// The picture another app copied, written as a new file in `dest`.
fn paste_image(dest: &Path) -> Result<Option<PathBuf>, String> {
    let types = Command::new("wl-paste").arg("--list-types").output().map_err(|e| e.to_string())?;
    let types = String::from_utf8_lossy(&types.stdout).into_owned();
    let Some((mime, ext)) = [("image/png", "png"), ("image/jpeg", "jpg"), ("image/webp", "webp"), ("image/gif", "gif"), ("image/bmp", "bmp")]
        .into_iter()
        .find(|(m, _)| types.lines().any(|l| l == *m))
    else {
        return Ok(None);
    };
    let data = Command::new("wl-paste").args(["--type", mime]).output().map_err(|e| e.to_string())?;
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let path = free_path(dest, &format!("Pasted image.{ext}"));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut f, &data.stdout).map_err(|e| e.to_string())?;
    Ok(Some(path))
}

/// A link in `dest` to each of `sources`: (links made, problems).
fn link_all(sources: &[PathBuf], dest: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let (mut made, mut errs) = (Vec::new(), Vec::new());
    for s in sources {
        let Some(name) = s.file_name() else { continue };
        let link = free_path(dest, &name.to_string_lossy());
        match std::os::unix::fs::symlink(s, &link) {
            Ok(()) => made.push(link),
            Err(e) => errs.push(format!("{}: {e}", name.to_string_lossy())),
        }
    }
    (made, errs)
}

// ------------------------------------------------------------------------------ app

impl App {
    fn start_job(&mut self, icon: &'static str, title: String) -> (u64, Arc<AtomicU64>, Arc<AtomicU64>, Arc<AtomicBool>) {
        let job = Job {
            id: crate::pane::next_id(),
            icon,
            title,
            done: Arc::default(),
            total: Arc::default(),
            started: Instant::now(),
            cancel: Arc::default(),
        };
        let handles = (job.id, job.done.clone(), job.total.clone(), job.cancel.clone());
        self.jobs.push(job);
        handles
    }

    /// Show a new item in every pane on its folder, and reload them.
    fn reveal_new(&mut self, path: &Path) -> Task<Message> {
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        if let Some(name) = path.file_name() {
            for pane in self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).filter(|p| p.location == dir) {
                pane.reveal = vec![name.to_os_string()];
            }
        }
        self.refresh(&dir)
    }

    pub(crate) fn tool_update(&mut self, msg: ToolMsg) -> Task<Message> {
        match msg {
            ToolMsg::InvertSelection => {
                let pane = self.pane_mut();
                if pane.special() || pane.everywhere() {
                    return Task::none();
                }
                for pos in 0..pane.order.len() {
                    let i = pane.order[pos] as usize;
                    let on = file_list::is_selected(&pane.selected, i);
                    pane.set_bit(i, !on);
                }
                Task::none()
            }
            ToolMsg::CopyName => {
                let names: Vec<String> =
                    self.pane().targets().iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
                if names.is_empty() {
                    return Task::none();
                }
                iced::clipboard::write(names.join("\n"))
            }
            ToolMsg::CopyUri => {
                let mut paths = self.pane().targets();
                if paths.is_empty() {
                    paths.push(self.pane().location.clone());
                }
                iced::clipboard::write(paths.iter().map(|p| crate::actions::uri(p)).collect::<Vec<_>>().join("\n"))
            }
            ToolMsg::PasteLinks => {
                if self.pane().special() {
                    return Task::none();
                }
                let dest = self.pane().location.clone();
                let own = self.clip.as_ref().map(|c| c.paths.clone());
                let d2 = dest.clone();
                background(
                    move || {
                        let sources = own.or_else(|| crate::actions::read_system_clipboard().map(|c| c.0)).unwrap_or_default();
                        link_all(&sources, &d2)
                    },
                    move |(made, errs)| Message::Tool(ToolMsg::Linked(dest.clone(), made, errs)),
                )
            }
            ToolMsg::Linked(dest, made, errs) => {
                if made.is_empty() && errs.is_empty() {
                    self.push_toast(Tone::Accent, "Nothing to paste".into(), Some("Copy files first (Ctrl+C).".into()), None);
                    return Task::none();
                }
                if !errs.is_empty() {
                    self.toast_error("Couldn't make every link".into(), errs.join("\n"));
                }
                if !made.is_empty() {
                    let names = made.iter().filter_map(|p| p.file_name().map(|n| n.to_os_string())).collect::<Vec<_>>();
                    for pane in self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).filter(|p| p.location == dest) {
                        pane.reveal = names.clone();
                    }
                    self.push_undo(Undo::Journal(Arc::new(Mutex::new(made.into_iter().map(Undo::Create).collect()))));
                }
                self.refresh(&dest)
            }
            ToolMsg::PasteImage(dest) => background(move || paste_image(&dest), |r| Message::Tool(ToolMsg::PastedImage(r))),
            ToolMsg::PastedImage(r) => match r {
                Ok(Some(path)) => {
                    self.push_undo(Undo::Create(path.clone()));
                    self.reveal_new(&path)
                }
                Ok(None) => {
                    self.push_toast(
                        Tone::Accent,
                        "Nothing to paste".into(),
                        Some("Copy or cut files first (Ctrl+C / Ctrl+X), or copy a picture.".into()),
                        None,
                    );
                    Task::none()
                }
                Err(e) => {
                    self.toast_error("Couldn't paste the picture".into(), e);
                    Task::none()
                }
            },
            ToolMsg::Extract => {
                let archives: Vec<PathBuf> = self.pane().targets().into_iter().filter(|p| is_archive(p)).collect();
                Task::batch(archives.into_iter().map(|a| self.tool_update(ToolMsg::ExtractOne(a, None))).collect::<Vec<_>>())
            }
            ToolMsg::ExtractOne(archive, password) => {
                let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let (id, done, total, cancel) = self.start_job("archive", format!("Extracting “{name}”"));
                let a2 = archive.clone();
                crate::app::background_blocking_fallible(
                    move || extract(&a2, password.as_deref(), &done, &total, &cancel),
                    Problem::Other,
                    move |r| Message::Tool(ToolMsg::Extracted(id, archive.clone(), r)),
                )
            }
            ToolMsg::Extracted(id, archive, r) => {
                self.jobs.retain(|j| j.id != id);
                match r {
                    Ok(dest) => {
                        self.push_undo(Undo::Copy(vec![dest.clone()]));
                        self.reveal_new(&dest)
                    }
                    Err(Problem::Password { wrong }) => {
                        self.queue_dialog(Dialog::Tool {
                            dialog: ToolDialog::ArchivePassword { archive, value: String::new(), wrong },
                            opened: Instant::now(),
                        });
                        iced::widget::operation::focus(FIELD_ID)
                    }
                    Err(Problem::Cancelled) => Task::none(),
                    Err(Problem::Other(e)) => {
                        let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        self.toast_error(format!("Couldn't extract “{name}”"), e);
                        Task::none()
                    }
                }
            }
            ToolMsg::AskCompress => {
                let sources = self.pane().targets();
                if sources.is_empty() || self.pane().special() {
                    return Task::none();
                }
                let pane = self.pane();
                let is_dir_cached = |path: &Path| -> bool {
                    if let Some(loaded) = pane.loaded.as_ref()
                        && path.parent() == Some(loaded.listing.dir.as_path())
                        && let Some(name) = path.file_name()
                        && let Some(idx) = loaded.listing.find_name(name.as_encoded_bytes())
                    {
                        return loaded.listing.is_dir(idx);
                    }
                    if self.phone_mount_root().is_some_and(|r| path.starts_with(r)) {
                        return false;
                    }
                    path.is_dir()
                };
                let name = match sources.as_slice() {
                    [one] if is_dir_cached(one) => one.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    [one] => one.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
                    _ => "Archive".into(),
                };
                let chars = name.chars().count();
                self.menu = None;
                self.queue_dialog(Dialog::Tool {
                    dialog: ToolDialog::Compress { sources, name, format: 0, password: String::new() },
                    opened: Instant::now(),
                });
                Task::batch([iced::widget::operation::focus(FIELD_ID), iced::widget::operation::select_range(FIELD_ID, 0, chars)])
            }
            ToolMsg::Compressed(id, r) => {
                self.jobs.retain(|j| j.id != id);
                match r {
                    Ok(out) => {
                        self.push_undo(Undo::Copy(vec![out.clone()]));
                        self.reveal_new(&out)
                    }
                    Err(Problem::Cancelled) => Task::none(),
                    Err(Problem::Password { .. }) => {
                        self.toast_error("Couldn't compress".into(), "This format can't be encrypted here.".into());
                        Task::none()
                    }
                    Err(Problem::Other(e)) => {
                        self.toast_error("Couldn't compress".into(), e);
                        Task::none()
                    }
                }
            }
            ToolMsg::CancelJob(id) => {
                if let Some(j) = self.jobs.iter().find(|j| j.id == id) {
                    j.cancel.store(true, Ordering::Relaxed);
                }
                Task::none()
            }
            ToolMsg::Draft(v) => {
                if let Some(Dialog::Tool { dialog: ToolDialog::Compress { name, .. }, .. }) = &mut self.dialog {
                    *name = v;
                }
                Task::none()
            }
            ToolMsg::Secret(v) => {
                match &mut self.dialog {
                    Some(Dialog::Tool { dialog: ToolDialog::Compress { password, .. }, .. }) => *password = v,
                    Some(Dialog::Tool { dialog: ToolDialog::ArchivePassword { value, .. }, .. }) => *value = v,
                    _ => {}
                }
                Task::none()
            }
            ToolMsg::Format(i) => {
                if let Some(Dialog::Tool { dialog: ToolDialog::Compress { format, .. }, .. }) = &mut self.dialog {
                    *format = i.min(FORMATS.len() - 1);
                }
                Task::none()
            }
            ToolMsg::Submit => self.tool_submit(),
        }
    }

    /// Enter, or the dialog's main button.
    fn tool_submit(&mut self) -> Task<Message> {
        match self.dialog.take() {
            Some(Dialog::Tool { dialog: ToolDialog::ArchivePassword { archive, value, wrong }, opened }) => {
                if value.is_empty() {
                    self.dialog = Some(Dialog::Tool { dialog: ToolDialog::ArchivePassword { archive, value, wrong }, opened });
                    return Task::none();
                }
                self.tool_update(ToolMsg::ExtractOne(archive, Some(value)))
            }
            Some(Dialog::Tool { dialog: ToolDialog::Compress { sources, name, format, password }, opened }) => {
                let trimmed = name.trim().to_string();
                if trimmed.is_empty() || ops::name_problem(&trimmed).is_some() {
                    self.dialog = Some(Dialog::Tool { dialog: ToolDialog::Compress { sources, name, format, password }, opened });
                    return Task::none();
                }
                let dir = self.pane().location.clone();
                let suffix = FORMATS[format].1;
                let file = format!("{trimmed}{suffix}");
                let password = (format == 0 && !password.is_empty()).then_some(password);
                let (id, done, total, cancel) = self.start_job("compress", format!("Compressing to “{file}”"));
                crate::app::background_blocking_fallible(
                    move || {
                        let out = free_path(&dir, &file);
                        compress(&sources, &out, password.as_deref(), &done, &total, &cancel)
                    },
                    Problem::Other,
                    move |r| Message::Tool(ToolMsg::Compressed(id, r)),
                )
            }
            other => {
                self.dialog = other;
                Task::none()
            }
        }
    }

    pub(crate) fn tool_dialog<'a>(&'a self, dialog: &'a ToolDialog, opened: Instant) -> Element<'a, Message> {
        let p = &self.palette;
        let t = |m: ToolMsg| Message::Tool(m);
        let cancel = w::text_button(p, &self.icons, "Cancel", None, Some("Esc"), Variant::Ghost, Some(Message::Ui(UiMsg::CloseDialog)));
        let label = |s: &str| text(s.to_string()).size(style::META).font(style::FONT).color(color(p.ink_muted));
        let body_text = |s: String| text(s).size(style::BODY).font(style::FONT).color(color(p.ink));
        match dialog {
            ToolDialog::ArchivePassword { archive, value, wrong } => {
                let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let field = text_input("Password", value)
                    .id(FIELD_ID)
                    .secure(true)
                    .on_input(move |v| t(ToolMsg::Secret(v)))
                    .on_submit(t(ToolMsg::Submit))
                    .size(style::BODY)
                    .font(style::FONT)
                    .padding([6, 10])
                    .style(w::field_style(p, *wrong));
                let mut body = column![body_text(format!("“{name}” is protected with a password.")), field].spacing(style::SPACE_3);
                if *wrong {
                    body = body.push(
                        row![
                            w::glyph(&self.icons, "error", 14.0, color(p.danger.ink)),
                            text("That password didn't work. Try again.").size(style::META).font(style::FONT).color(color(p.danger.ink))
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    );
                }
                let go = w::text_button(p, &self.icons, "Extract", Some("archive"), Some("Enter"), Variant::Primary, Some(t(ToolMsg::Submit)));
                self.dialog_frame_with("lock", "Password needed".into(), body.into(), vec![cancel, go], false, false, opened)
            }
            ToolDialog::Compress { sources, name, format, password } => {
                let problem = if name.trim().is_empty() { Some("Give the archive a name.") } else { ops::name_problem(name.trim()) };
                let field = text_input("Name", name)
                    .id(FIELD_ID)
                    .on_input(move |v| t(ToolMsg::Draft(v)))
                    .on_submit(t(ToolMsg::Submit))
                    .size(style::BODY)
                    .font(style::FONT)
                    .padding([6, 10])
                    .style(w::field_style(p, problem.is_some()));
                let options: Vec<(&str, Message)> = FORMATS.iter().enumerate().map(|(i, (l, _))| (*l, t(ToolMsg::Format(i)))).collect();
                let what = match sources.as_slice() {
                    [one] => format!("“{}”", one.file_name().unwrap_or_default().to_string_lossy()),
                    many => format!("{} items", many.len()),
                };
                let mut body = column![
                    body_text(format!("{what} will be packed into “{}{}” in this folder.", name.trim(), FORMATS[*format].1)),
                    label("NAME"),
                    field,
                    label("FORMAT"),
                    w::segmented(p, &options, *format),
                ]
                .spacing(style::SPACE_3);
                if let Some(why) = problem {
                    body = body.push(text(why).size(style::META).font(style::FONT).color(color(p.danger.ink)));
                }
                if *format == 0 {
                    body = body.push(label("PASSWORD (OPTIONAL, AES-256)"));
                    body = body.push(
                        text_input("No password", password)
                            .secure(true)
                            .on_input(move |v| t(ToolMsg::Secret(v)))
                            .on_submit(t(ToolMsg::Submit))
                            .size(style::BODY)
                            .font(style::FONT)
                            .padding([6, 10])
                            .style(w::field_style(p, false)),
                    );
                }
                let go = w::text_button(
                    p,
                    &self.icons,
                    "Compress",
                    Some("compress"),
                    Some("Enter"),
                    Variant::Primary,
                    problem.is_none().then(|| t(ToolMsg::Submit)),
                );
                self.dialog_frame_with("file-list", "Compress".into(), body.into(), vec![cancel, go], false, false, opened)
            }
        }
    }

    /// A running job's card: title, bar, how far along and how long still.
    pub(crate) fn job_toast<'a>(&'a self, j: &'a Job) -> Element<'a, Message> {
        let p = &self.palette;
        let (frac, meta) = j.state();
        let head = row![
            w::glyph(&self.icons, j.icon, 16.0, color(p.accent_ink)),
            text(j.title.clone())
                .size(style::BODY)
                .font(style::FONT_BOLD)
                .color(color(p.ink_strong))
                .width(Length::Fill)
                .wrapping(text::Wrapping::None),
            w::icon_button(p, &self.icons, "close", Some(Message::Tool(ToolMsg::CancelJob(j.id))), false),
        ]
        .spacing(style::SPACE_3)
        .align_y(Alignment::Center);
        let busy = j.total.load(Ordering::Relaxed) == 0;
        let c = column![
            head,
            w::progress(p, frac, p.accent, busy),
            text(meta).size(style::META).font(style::FONT).color(color(p.ink_muted))
        ]
        .spacing(6);
        let pal = p.clone();
        container(c)
            .width(380)
            .padding([8, 10])
            .clip(true)
            .style(move |_| container::Style {
                background: Some(Background::Color(color(pal.bg_raised))),
                border: Border { color: color(pal.accent), width: 2.0, radius: 0.0.into() },
                shadow: Shadow { color: Color { a: 0.3, ..Color::BLACK }, offset: Vector::new(0.0, 6.0), blur_radius: 16.0 },
                ..Default::default()
            })
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_by_name_and_their_folder_names() {
        for n in ["a.zip", "A.ZIP", "b.tar.gz", "c.tar.zst", "d.7z", "e.tgz", "f.iso", "g.deb"] {
            assert!(is_archive(Path::new(n)), "{n}");
        }
        for n in ["a.txt", "zip", "b.gz", "photo.jpg"] {
            assert!(!is_archive(Path::new(n)), "{n}");
        }
        assert_eq!(archive_stem(Path::new("/x/photos.tar.gz")), "photos");
        assert_eq!(archive_stem(Path::new("/x/My Files.zip")), "My Files");
        assert_eq!(archive_stem(Path::new("/x/.hidden")), ".hidden");
    }

    #[test]
    fn compress_then_extract_round_trip_with_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("b.txt"), b"beta").unwrap();
        let (done, total, cancel) = (AtomicU64::new(0), AtomicU64::new(0), AtomicBool::new(false));

        // Plain zip: packed, then unpacked into a folder named after the archive.
        let zip = dir.path().join("docs.zip");
        compress(&[src.clone()], &zip, None, &done, &total, &cancel).unwrap();
        assert_eq!(total.load(Ordering::Relaxed), 3);
        assert_eq!(done.load(Ordering::Relaxed), 3);
        done.store(0, Ordering::Relaxed);
        let out = extract(&zip, None, &done, &total, &cancel).unwrap();
        // "docs" is taken by the original folder, so the new one is numbered.
        assert_eq!(out, dir.path().join("docs (2)"));
        assert_eq!(std::fs::read(out.join("docs/a.txt")).unwrap(), b"alpha");
        assert_eq!(done.load(Ordering::Relaxed), 3);

        // Encrypted zip: asks for the password, refuses a wrong one, opens with the right one.
        let locked = dir.path().join("locked.zip");
        compress(&[src.clone()], &locked, Some("s3cret"), &done, &total, &cancel).unwrap();
        assert!(matches!(extract(&locked, None, &done, &total, &cancel), Err(Problem::Password { wrong: false })));
        assert!(!dir.path().join("locked").exists(), "a failed extraction leaves no folder");
        assert!(matches!(extract(&locked, Some("nope"), &done, &total, &cancel), Err(Problem::Password { wrong: true })));
        let out = extract(&locked, Some("s3cret"), &done, &total, &cancel).unwrap();
        assert_eq!(std::fs::read(out.join("docs/b.txt")).unwrap(), b"beta");

        // tar.zst goes through the same path.
        let tar = dir.path().join("docs.tar.zst");
        compress(&[src], &tar, None, &done, &total, &cancel).unwrap();
        let out = extract(&tar, None, &done, &total, &cancel).unwrap();
        assert_eq!(out, dir.path().join("docs (3)"));
    }

    #[test]
    fn links_get_free_names() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("note.txt");
        std::fs::write(&src, b"x").unwrap();
        let (made, errs) = link_all(&[src.clone()], dir.path());
        assert!(errs.is_empty());
        assert_eq!(made, vec![dir.path().join("note (2).txt")]);
        assert_eq!(std::fs::read_link(&made[0]).unwrap(), src);
    }
}
