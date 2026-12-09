//! Copy, move, delete, rename and create (build plan §2.5).
//!
//! Every copy or move is planned first: totals, conflicts, Windows-name problems and free
//! space are known before a byte is written. Execution reports through [`Progress`]
//! atomics that the UI reads at frame rate. Copies try a reflink (`FICLONE`, instant on
//! btrfs), then `copy_file_range`, then a plain read/write loop; nothing is fsynced per
//! file — one `syncfs` at the end says when it is safe to reboot into Windows.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use rayon::prelude::*;

use crate::trash::{self, Trashed};

const CHUNK: usize = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Copy,
    Move,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Planning = 0,
    Running = 1,
    Syncing = 2,
    Done = 3,
}

/// Shared between the worker thread and the UI; the UI only reads (and sets cancel/pause).
#[derive(Default, Debug)]
pub struct Progress {
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    pub cancel: AtomicBool,
    pub paused: AtomicBool,
    phase: AtomicU8,
    current: Mutex<PathBuf>,
}

impl Progress {
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            0 => Phase::Planning,
            1 => Phase::Running,
            2 => Phase::Syncing,
            _ => Phase::Done,
        }
    }

    pub fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Relaxed);
    }

    pub fn current(&self) -> PathBuf {
        self.current.lock().unwrap().clone()
    }

    fn set_current(&self, p: &Path) {
        *self.current.lock().unwrap() = p.to_path_buf();
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Block while paused; false once cancelled.
    fn proceed(&self) -> bool {
        while self.paused.load(Ordering::Relaxed) && !self.cancelled() {
            std::thread::sleep(Duration::from_millis(50));
        }
        !self.cancelled()
    }
}

fn cancelled_err() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

// ------------------------------------------------------------------------------ naming

/// How a free name is made: `photo (2).jpg` for Keep both, `photo (copy).jpg` for a
/// copy into the same folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Naming {
    Numbered,
    Copy,
}

fn split_ext(name: &[u8], is_dir: bool) -> (&[u8], &[u8]) {
    if is_dir {
        return (name, b"");
    }
    match name.iter().rposition(|&c| c == b'.').filter(|&p| p > 0 && name.len() - p <= 8) {
        Some(p) => (&name[..p], &name[p..]),
        None => (name, b""),
    }
}

/// The first name next to `path` that doesn't exist yet.
pub fn unique_path(path: &Path, naming: Naming) -> PathBuf {
    let Some(parent) = path.parent() else { return path.to_path_buf() };
    let name = path.file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_default();
    let is_dir = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let (stem, ext) = split_ext(&name, is_dir);
    for n in 1.. {
        let tag = match (naming, n) {
            (Naming::Numbered, _) => format!(" ({})", n + 1),
            (Naming::Copy, 1) => " (copy)".to_string(),
            (Naming::Copy, _) => format!(" (copy {n})"),
        };
        let candidate = parent.join(OsString::from_vec([stem, tag.as_bytes(), ext].concat()));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

/// `rename` that never replaces an existing file. A case-only rename (`a.txt` → `A.txt`)
/// on a case-insensitive filesystem goes through a temporary name.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        // Never emulate NOREPLACE with a check followed by an overwriting rename.
        Err(e) => Err(e.into()),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// Rename `path` to `new_name` in the same folder. Returns the new path.
pub fn rename(path: &Path, new_name: &str) -> io::Result<PathBuf> {
    let new_name = new_name.trim_end_matches(['\n', '\r']);
    if let Some(problem) = name_problem(new_name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
    }
    let to = path.with_file_name(new_name);
    if to == path {
        return Ok(to);
    }
    rename_noreplace(path, &to)?;
    Ok(to)
}

/// Why `name` can't be a file name on Linux, if it can't.
pub fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() || name.trim().is_empty() {
        Some("A name can't be empty.")
    } else if name == "." || name == ".." {
        Some("“.” and “..” are reserved names.")
    } else if name.contains('/') {
        Some("A name can't contain “/”.")
    } else if name.contains('\0') {
        Some("A name can't contain a null character.")
    } else if name.len() > 255 {
        Some("That name is too long (255 bytes at most).")
    } else {
        None
    }
}

const WIN_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5",
    "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Windows can't use this name: the reason and a fixed name.
pub fn windows_name(name: &str) -> Option<(String, String)> {
    let bad: Vec<char> = name.chars().filter(|c| "<>:\"\\|?*".contains(*c) || (*c as u32) < 32).collect();
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let reserved = WIN_RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem));
    let trailing = name.ends_with('.') || name.ends_with(' ');
    if bad.is_empty() && !reserved && !trailing {
        return None;
    }
    let mut fixed: String = name.chars().map(|c| if "<>:\"\\|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect();
    while fixed.ends_with('.') || fixed.ends_with(' ') {
        fixed.pop();
    }
    if reserved {
        fixed = match fixed.find('.') {
            Some(p) => format!("{}_{}", &fixed[..p], &fixed[p..]),
            None => format!("{fixed}_"),
        };
    }
    if fixed.is_empty() {
        fixed = "_".into();
    }
    let why = if !bad.is_empty() {
        let list: String = bad.iter().filter(|c| (**c as u32) >= 32).map(|c| format!("{c} ")).collect();
        format!("Windows doesn't allow {} in names.", list.trim())
    } else if reserved {
        format!("“{stem}” is a reserved name on Windows.")
    } else {
        "Windows drops a trailing dot or space.".to_string()
    };
    Some((why, fixed))
}

/// Filesystems that follow Windows naming rules.
pub fn windows_fs(fs_type: &str) -> bool {
    matches!(fs_type, "ntfs" | "ntfs3" | "vfat" | "exfat" | "fuseblk")
}

// ------------------------------------------------------------------------------ create

/// Make "New folder" (then "New folder 2", …) in `dir`.
pub fn new_folder(dir: &Path) -> io::Result<PathBuf> {
    new_item(dir, "New folder", |p| fs::create_dir(p))
}

/// Make an empty "Untitled.txt" (then "Untitled 2.txt", …) in `dir`.
pub fn new_file(dir: &Path) -> io::Result<PathBuf> {
    new_item(dir, "Untitled.txt", |p| OpenOptions::new().write(true).create_new(true).open(p).map(drop))
}

fn new_item(dir: &Path, base: &str, make: impl Fn(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
    let (stem, ext) = match base.rfind('.') {
        Some(p) => (&base[..p], &base[p..]),
        None => (base, ""),
    };
    for n in 1..10_000 {
        let name = if n == 1 { base.to_string() } else { format!("{stem} {n}{ext}") };
        let p = dir.join(name);
        match make(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("too many items with that name"))
}

// ------------------------------------------------------------------------------ plan

#[derive(Clone, Debug)]
pub struct Conflict {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_size: u64,
    pub src_mtime: i64,
    pub dst_size: u64,
    pub dst_mtime: i64,
    /// Both are folders: Replace means merge.
    pub dirs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Replace,
    Skip,
    KeepBoth,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub src: PathBuf,
    pub dst: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub kind: Kind,
    pub dest: PathBuf,
    pub items: Vec<Item>,
    pub conflicts: Vec<Conflict>,
    /// Names the destination (NTFS, FAT) can't store: (path, reason, fixed name).
    pub bad_names: Vec<(PathBuf, String, String)>,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Default)]
struct Tally {
    bytes: u64,
    files: u64,
    bad: Vec<(PathBuf, String, String)>,
}

fn tally(p: &Path, check_names: bool, progress: &Progress) -> io::Result<Tally> {
    let mut t = Tally::default();
    if progress.cancelled() {
        return Err(cancelled_err());
    }
    if check_names && let Some((why, fixed)) = p.file_name().and_then(|n| n.to_str()).and_then(windows_name) {
        t.bad.push((p.to_path_buf(), why, fixed));
    }
    let m = fs::symlink_metadata(p)?;
    if m.is_dir() {
        let children: Vec<PathBuf> = fs::read_dir(p)?.map(|e| e.map(|e| e.path())).collect::<io::Result<_>>()?;
        let parts: Vec<Tally> = children.par_iter().map(|c| tally(c, check_names, progress)).collect::<io::Result<_>>()?;
        for s in parts {
            t.bytes += s.bytes;
            t.files += s.files;
            t.bad.extend(s.bad);
        }
    } else {
        t.bytes += m.len();
        t.files += 1;
        progress.files_total.fetch_add(1, Ordering::Relaxed);
        progress.bytes_total.fetch_add(m.len(), Ordering::Relaxed);
    }
    Ok(t)
}

fn describe_io(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => "you don't have permission".into(),
        io::ErrorKind::NotFound => "it no longer exists".into(),
        io::ErrorKind::StorageFull => "the drive is full".into(),
        io::ErrorKind::ReadOnlyFilesystem => "the drive is read-only".into(),
        _ => e.to_string(),
    }
}

/// Walk the sources and find everything that could go wrong before writing anything.
pub fn plan(kind: Kind, sources: &[PathBuf], dest: &Path, progress: &Progress) -> Result<Plan, String> {
    progress.set_phase(Phase::Planning);
    let dest_meta = fs::metadata(dest).map_err(|e| format!("Can't open the destination: {}.", describe_io(&e)))?;
    if !dest_meta.is_dir() {
        return Err("The destination isn't a folder.".into());
    }
    let dest_fs = crate::volume::fs_info(dest);
    let check_names = dest_fs.as_ref().is_some_and(|f| windows_fs(f.fs_type));
    let mut items = Vec::new();
    let mut conflicts = Vec::new();
    let mut cross_fs_bytes = 0u64;
    let mut totals = Tally::default();
    for src in sources {
        let sm = fs::symlink_metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
        let Some(name) = src.file_name() else { continue };
        let mut dst = dest.join(name);
        if sm.is_dir() && fs::canonicalize(dest).map_err(|e| e.to_string())?.starts_with(fs::canonicalize(src).map_err(|e| e.to_string())?) {
            return Err(format!("You can't {} “{}” into itself.", if kind == Kind::Copy { "copy" } else { "move" }, name.to_string_lossy()));
        }
        if src == &dst || same_file(src, &dst) {
            if kind == Kind::Move {
                continue; // already here
            }
            dst = unique_path(&dst, Naming::Copy);
        }
        let same_dev = sm.dev() == dest_meta.dev();
        let t = if kind == Kind::Move && same_dev {
            // A rename: no bytes move; count the item itself.
            progress.files_total.fetch_add(1, Ordering::Relaxed);
            let mut t = Tally { bytes: 0, files: 1, bad: Vec::new() };
            if check_names {
                t.bad = tally(src, true, &Progress::default()).map_err(|e| e.to_string())?.bad;
            }
            t
        } else {
            let t = tally(src, check_names, progress).map_err(|e| e.to_string())?;
            cross_fs_bytes += t.bytes;
            t
        };
        totals.bytes += t.bytes;
        totals.files += t.files;
        totals.bad.extend(t.bad);
        if let Ok(dm) = fs::symlink_metadata(&dst)
            && (!same_file(src, &dst) || kind == Kind::Copy) {
                conflicts.push(Conflict {
                    src: src.clone(),
                    dst: dst.clone(),
                    src_size: sm.len(),
                    src_mtime: sm.mtime(),
                    dst_size: dm.len(),
                    dst_mtime: dm.mtime(),
                    dirs: sm.is_dir() && dm.is_dir(),
                });
            }
        items.push(Item { src: src.clone(), dst });
        if progress.cancelled() {
            return Err("Cancelled.".into());
        }
    }
    // A filesystem reporting no size at all (GVfs' FUSE bridge for network places, some
    // FUSE mounts) doesn't know its free space; let the copy find out instead.
    if let Some(f) = dest_fs.as_ref().filter(|f| f.total > 0)
        && cross_fs_bytes > f.free {
            let mut need = String::new();
            crate::fmt::size(cross_fs_bytes, &mut need);
            let mut free = String::new();
            crate::fmt::size(f.free, &mut free);
            return Err(format!("Not enough space: this needs {need} but only {free} is free there."));
        }
    Ok(Plan { kind, dest: dest.to_path_buf(), items, conflicts, bad_names: totals.bad, bytes: totals.bytes, files: totals.files })
}

// ------------------------------------------------------------------------------ execute

/// What a finished copy or move did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// (source, where it is now) for every top-level item that landed.
    pub done: Vec<(PathBuf, PathBuf)>,
    pub journal: Vec<Undo>,
    pub errors: Vec<String>,
    pub cancelled: bool,
    /// `syncfs` finished: safe to unplug or reboot.
    pub synced: bool,
    pub skipped: usize,
}

/// Run a plan. `choices` resolves conflicts by destination path; anything missing uses
/// `default`. With `fix_names`, names the destination can't store are replaced by their
/// fixed form.
pub fn execute(plan: &Plan, choices: &HashMap<PathBuf, Resolution>, default: Resolution, fix_names: bool, progress: &Progress) -> Outcome {
    progress.set_phase(Phase::Running);
    let mut out = Outcome::default();
    let fixes: HashMap<&Path, &str> = if fix_names { plan.bad_names.iter().map(|(p, _, f)| (p.as_path(), f.as_str())).collect() } else { HashMap::new() };
    for item in &plan.items {
        let dst = fixes.get(item.src.as_path()).map(|n| item.dst.with_file_name(n)).unwrap_or_else(|| item.dst.clone());
        let choice = choices.get(&item.dst).copied().unwrap_or(default);
        match transfer_entry(plan.kind, &item.src, &dst, choice, &fixes, progress, &mut out) {
            Ok(()) => {},
            Err(e) if e.kind() == io::ErrorKind::Interrupted => { out.cancelled = true; break; },
            Err(e) => out.errors.push(format!("{}: {e}", item.src.display())),
        }
    }
    if out.cancelled && plan.kind == Kind::Move {
        while let Some(step) = out.journal.last() {
            match step.apply() {
                Ok(_) => { out.journal.pop(); },
                Err(e) => { out.errors.push(format!("Cancellation recovery incomplete: {e}")); break; },
            }
        }
        if out.journal.is_empty() { out.done.clear(); }
    }
    progress.set_phase(Phase::Syncing);
    match File::open(&plan.dest).and_then(|d| rustix::fs::syncfs(&d).map_err(Into::into)) {
        Ok(()) => out.synced = true,
        Err(e) => out.errors.push(format!("Couldn't sync the destination: {e}")),
    }
    progress.set_phase(Phase::Done);
    out
}

/// Each merged entry commits separately. Existing destinations are retained in a private
/// recovery directory until their journal entry has been undone.
fn transfer_entry(kind: Kind, src: &Path, dst: &Path, choice: Resolution, fixes: &HashMap<&Path, &str>, progress: &Progress, out: &mut Outcome) -> io::Result<()> {
    if !progress.proceed() { return Err(cancelled_err()); }
    let sm = fs::symlink_metadata(src)?;
    if same_file(src, dst) { return Err(io::Error::other("source and destination are the same file")); }
    if sm.is_dir() && fs::canonicalize(dst.parent().ok_or_else(|| io::Error::other("missing parent"))?)?.starts_with(fs::canonicalize(src)?) {
        return Err(io::Error::other("cannot transfer a directory into itself"));
    }
    let dm = match fs::symlink_metadata(dst) { Ok(m) => Some(m), Err(e) if e.kind() == io::ErrorKind::NotFound => None, Err(e) => return Err(e) };
    let dst = if dm.is_some() {
        match choice {
            Resolution::Skip => { out.skipped += 1; return Ok(()); },
            Resolution::KeepBoth => unique_path(dst, Naming::Numbered),
            Resolution::Replace if sm.is_dir() && dm.as_ref().is_some_and(|m| m.is_dir()) => {
                // Open the destination without following a substituted symlink. The fd
                // pins the directory for the entire recursive merge.
                use std::os::fd::AsRawFd;
                let dir = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(dst)?;
                let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
                for e in fs::read_dir(src)? {
                    let e = e?;
                    let from = e.path();
                    let name = fixes.get(from.as_path()).map(OsString::from).unwrap_or_else(|| e.file_name());
                    let start = out.journal.len();
                    transfer_entry(kind, &from, &pinned.join(&name), choice, fixes, progress, out)?;
                    // Journal paths must survive closing the directory descriptor.
                    for step in &mut out.journal[start..] { step.rebase(&pinned, dst); }
                    for (_, landed) in &mut out.done { if let Ok(rel) = landed.strip_prefix(&pinned) { *landed = dst.join(rel); } }
                }
                // Keep the empty source directory: per-entry undo can restore into it.
                return Ok(());
            },
            Resolution::Replace => dst.to_path_buf(),
        }
    } else { dst.to_path_buf() };
    let parent = dst.parent().ok_or_else(|| io::Error::other("missing destination parent"))?;
    let stage = tempfile::Builder::new().prefix(".echofiles-recovery-").tempdir_in(parent)?;
    let staged = stage.path().join("new");
    let backup = stage.path().join("previous");
    // Prepare a complete copy before touching an existing destination. A same-device
    // move can instead commit with rename and keep its original until that point.
    let direct_move = kind == Kind::Move && sm.dev() == fs::metadata(parent)?.dev();
    if !direct_move { copy_tree(src, &staged, false, fixes, progress)?; rustix::fs::syncfs(&File::open(stage.path())?)?; }
    if !progress.proceed() { return Err(cancelled_err()); }
    let replaced = choice == Resolution::Replace && dm.is_some();
    if replaced {
        // Preserve, never delete, the old entry. Unexpected replacements are recoverable.
        rename_noreplace(&dst, &backup)?;
    }
    let from = if direct_move { src } else { &staged };
    if let Err(e) = rename_noreplace(from, &dst) {
        if replaced {
            if let Err(restore) = rename_noreplace(&backup, &dst) {
                let recovery = stage.keep();
                return Err(io::Error::other(format!("{e}; original retained in {} ({restore})", recovery.display())));
            }
        }
        return Err(e);
    }
    if replaced {
        let recovery = stage.keep();
        out.journal.push(Undo::Rename { from: dst.clone(), to: recovery.join("previous") });
    }
    let mut moved = direct_move;
    if kind == Kind::Move && !direct_move {
        match rustix::fs::syncfs(&File::open(parent)?).map_err(io::Error::from).and_then(|_| remove_any(src)) {
            Ok(()) => moved = true,
            Err(e) => out.errors.push(format!("Copy saved at {}; original retained at {}: {e}", dst.display(), src.display())),
        }
    }
    out.journal.push(if moved { Undo::Move(vec![(src.to_path_buf(), dst.clone())]) } else { Undo::Copy(vec![dst.clone()]) });
    out.done.push((src.to_path_buf(), dst));
    progress.files_done.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path, merge: bool, fixes: &HashMap<&Path, &str>, progress: &Progress) -> io::Result<()> {
    if !progress.proceed() {
        return Err(cancelled_err());
    }
    let m = fs::symlink_metadata(src)?;
    let ft = m.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        if merge {
            let _ = fs::remove_file(dst);
        }
        std::os::unix::fs::symlink(target, dst)?;
        progress.files_done.fetch_add(1, Ordering::Relaxed);
    } else if ft.is_dir() {
        match fs::create_dir(dst) {
            Ok(()) => {}
            Err(e) if merge && e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        for e in fs::read_dir(src)? {
            let e = e?;
            let from = e.path();
            let name = fixes.get(from.as_path()).map(OsString::from).unwrap_or_else(|| e.file_name());
            let to = dst.join(name);
            let child_merge = merge && fs::symlink_metadata(&to).is_ok();
            if child_merge && !e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_any(&to)?;
            }
            copy_tree(&from, &to, child_merge, fixes, progress)?;
        }
        fs::set_permissions(dst, fs::Permissions::from_mode(m.mode() & 0o7777))?;
        set_times(dst, &m)?;
        copy_xattrs(src, dst)?;
    } else if ft.is_file() {
        progress.set_current(src);
        copy_file(src, dst, &m, progress)?;
        progress.files_done.fetch_add(1, Ordering::Relaxed);
    }
    else { return Err(io::Error::new(io::ErrorKind::Unsupported, "cannot copy a socket, FIFO or device")); }
    Ok(())
}

fn set_times(p: &Path, m: &fs::Metadata) -> io::Result<()> {
    let f = File::open(p)?;
    let ts = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec { tv_sec: m.atime(), tv_nsec: m.atime_nsec() as _ },
        last_modification: rustix::fs::Timespec { tv_sec: m.mtime(), tv_nsec: m.mtime_nsec() as _ },
    };
    rustix::fs::futimens(&f, &ts).map_err(Into::into)
}

// Includes user attributes and POSIX ACLs. Failure is an error, so a move retains its
// original when the destination cannot preserve the source's metadata.
fn copy_xattrs(src: &Path, dst: &Path) -> io::Result<()> {
    let src = std::ffi::CString::new(src.as_os_str().as_bytes())?;
    let dst = std::ffi::CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: all pointers reference live C strings or correctly sized byte buffers.
    unsafe {
        let n = libc::llistxattr(src.as_ptr(), std::ptr::null_mut(), 0);
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENOTSUP) { Ok(()) } else { Err(e) };
        }
        let mut names = vec![0u8; n as usize];
        let n = libc::llistxattr(src.as_ptr(), names.as_mut_ptr().cast(), names.len());
        if n < 0 { return Err(io::Error::last_os_error()); }
        for name in names[..n as usize].split(|b| *b == 0).filter(|n| !n.is_empty()) {
            let name = std::ffi::CString::new(name)?;
            let n = libc::lgetxattr(src.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0);
            if n < 0 { return Err(io::Error::last_os_error()); }
            let mut value = vec![0u8; n as usize];
            let n = libc::lgetxattr(src.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len());
            if n < 0 { return Err(io::Error::last_os_error()); }
            if libc::lsetxattr(dst.as_ptr(), name.as_ptr(), value.as_ptr().cast(), n as usize, 0) < 0 { return Err(io::Error::last_os_error()); }
        }
    }
    Ok(())
}

fn copy_file(src: &Path, dst: &Path, m: &fs::Metadata, progress: &Progress) -> io::Result<()> {
    let mut from = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(src)?;
    if from.metadata()?.ino() != m.ino() || from.metadata()?.dev() != m.dev() { return Err(io::Error::other("source changed while copying")); }
    let mut to = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
    let size = m.len();
    let result = (|| {
        // Reflink: instant on btrfs/xfs, shares extents until either copy changes.
        if size > 0 && rustix::fs::ioctl_ficlone(&to, &from).is_ok() {
            progress.bytes_done.fetch_add(size, Ordering::Relaxed);
            return Ok(());
        }
        if size > 64 << 20 {
            let _ = rustix::fs::fadvise(&from, 0, None, rustix::fs::Advice::Sequential);
        }
        let mut kernel = true;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            if !progress.proceed() {
                return Err(cancelled_err());
            }
            let n = if kernel {
                match rustix::fs::copy_file_range(&from, None, &to, None, CHUNK) {
                    Ok(n) => n,
                    Err(rustix::io::Errno::XDEV | rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
                        kernel = false;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                if buf.is_empty() {
                    buf = vec![0; 1 << 20];
                }
                let n = from.read(&mut buf)?;
                to.write_all(&buf[..n])?;
                n
            };
            if n == 0 {
                return Ok(());
            }
            progress.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        }
    })();
    if let Err(e) = result {
        drop(to);
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    rustix::fs::fchmod(&to, rustix::fs::Mode::from_raw_mode(m.mode() & 0o7777))?;
    let ts = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec { tv_sec: m.atime(), tv_nsec: m.atime_nsec() as _ },
        last_modification: rustix::fs::Timespec { tv_sec: m.mtime(), tv_nsec: m.mtime_nsec() as _ },
    };
    rustix::fs::futimens(&to, &ts)?;
    copy_xattrs(src, dst)?;
    Ok(())
}

fn remove_any(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
        Err(e) => Err(e),
    }
}

// ------------------------------------------------------------------------------ delete

/// Permanently delete; returns one message per failure.
pub fn delete(paths: &[PathBuf], progress: &Progress) -> Vec<String> {
    progress.set_phase(Phase::Running);
    progress.files_total.store(paths.len() as u64, Ordering::Relaxed);
    let errors: Vec<String> = paths
        .par_iter()
        .filter_map(|p| {
            if progress.cancelled() {
                return None;
            }
            progress.set_current(p);
            let r = remove_any(p);
            progress.files_done.fetch_add(1, Ordering::Relaxed);
            r.err().map(|e| format!("Couldn't delete {}: {}.", p.display(), describe_io(&e)))
        })
        .collect();
    progress.set_phase(Phase::Done);
    errors
}

/// Move to the trash; returns what went and one message per failure.
pub fn trash_all(paths: &[PathBuf]) -> (Vec<Trashed>, Vec<(PathBuf, String)>) {
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    for p in paths {
        match trash::trash(p) {
            Ok(t) => ok.push(t),
            Err(e) => failed.push((p.clone(), describe_io(&e))),
        }
    }
    (ok, failed)
}

// ------------------------------------------------------------------------------ undo

/// One step of the undo journal (Ctrl+Z).
#[derive(Clone, Debug)]
pub enum Undo {
    Rename { from: PathBuf, to: PathBuf },
    Journal(std::sync::Arc<Mutex<Vec<Undo>>>),
    /// (original, where it is now)
    Move(Vec<(PathBuf, PathBuf)>),
    Trash(Vec<Trashed>),
    /// Copies that were made.
    Copy(Vec<PathBuf>),
    Create(PathBuf),
}

impl Undo {
    fn rebase(&mut self, old: &Path, new: &Path) {
        let rebase = |p: &mut PathBuf| { if let Ok(rel) = p.strip_prefix(old) { *p = new.join(rel); } };
        match self {
            Undo::Rename { from, to } => { rebase(from); rebase(to); },
            Undo::Move(pairs) => for (a, b) in pairs { rebase(a); rebase(b); },
            Undo::Copy(paths) => for p in paths { rebase(p); },
            _ => {},
        }
    }

    /// "Undo rename" etc. for the toast and menus.
    pub fn label(&self) -> &'static str {
        match self {
            Undo::Journal(_) => "transfer",
            Undo::Rename { .. } => "rename",
            Undo::Move(_) => "move",
            Undo::Trash(_) => "move to Trash",
            Undo::Copy(_) => "copy",
            Undo::Create(_) => "new item",
        }
    }

    /// Reverse the step. Copies and new items go to the trash rather than being deleted.
    pub fn apply(&self) -> Result<String, String> {
        let err = |p: &Path, e: io::Error| format!("Couldn't undo for {}: {}.", p.display(), describe_io(&e));
        match self {
            Undo::Journal(journal) => {
                let mut journal = journal.lock().unwrap();
                while let Some(step) = journal.last() { step.apply()?; journal.pop(); }
                Ok("Transfer undone".into())
            }
            Undo::Rename { from, to } => {
                rename_noreplace(to, from).map_err(|e| err(to, e))?;
                Ok(format!("Renamed back to {}", from.file_name().unwrap_or_default().to_string_lossy()))
            }
            Undo::Move(pairs) => {
                let mut n = 0;
                for (orig, now) in pairs.iter().rev() {
                    match rename_noreplace(now, orig) {
                        Ok(()) => n += 1,
                        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                            let p = Progress::default();
                            copy_tree(now, orig, false, &HashMap::new(), &p).map_err(|e| err(now, e))?;
                            rustix::fs::syncfs(&File::open(orig).map_err(|e| err(orig, e))?).map_err(|e| err(orig, e.into()))?;
                            remove_any(now).map_err(|e| err(now, e))?;
                            n += 1;
                        }
                        Err(e) => return Err(err(now, e)),
                    }
                }
                Ok(format!("Moved {n} {} back", if n == 1 { "item" } else { "items" }))
            }
            Undo::Trash(items) => {
                for t in items.iter().rev() {
                    trash::restore(t).map_err(|e| err(&t.original, e))?;
                }
                Ok(format!("Restored {} {} from the Trash", items.len(), if items.len() == 1 { "item" } else { "items" }))
            }
            Undo::Copy(made) => {
                for p in made {
                    trash::trash(p).map_err(|e| err(p, e))?;
                }
                Ok(format!("Moved {} {} to the Trash", made.len(), if made.len() == 1 { "copy" } else { "copies" }))
            }
            Undo::Create(p) => {
                let r = if p.is_dir() { fs::remove_dir(p) } else if fs::metadata(p).is_ok_and(|m| m.len() == 0) { fs::remove_file(p) } else { trash::trash(p).map(drop) };
                r.map_err(|e| err(p, e))?;
                Ok(format!("Removed {}", p.file_name().unwrap_or_default().to_string_lossy()))
            }
        }
    }
}

// ------------------------------------------------------------------------------ sizes

/// Totals for a folder tree, filled in as the walk goes (for Properties and the status bar).
#[derive(Default, Debug)]
pub struct DirSize {
    pub bytes: AtomicU64,
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub done: AtomicBool,
}

/// Walk `paths` in parallel without following symlinks; stops early when `cancel` is set.
pub fn measure(paths: &[PathBuf], out: &DirSize, cancel: &AtomicBool) {
    fn walk(p: &Path, out: &DirSize, cancel: &AtomicBool) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(m) = fs::symlink_metadata(p) else { return };
        if m.is_dir() {
            out.dirs.fetch_add(1, Ordering::Relaxed);
            let kids: Vec<PathBuf> = fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
            kids.par_iter().for_each(|k| walk(k, out, cancel));
        } else {
            out.files.fetch_add(1, Ordering::Relaxed);
            out.bytes.fetch_add(m.len(), Ordering::Relaxed);
        }
    }
    paths.par_iter().for_each(|p| walk(p, out, cancel));
    out.done.store(true, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ef-ops-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names() {
        assert_eq!(windows_name("a:b?.txt").unwrap().1, "a_b_.txt");
        assert_eq!(windows_name("con.txt").unwrap().1, "con_.txt");
        assert_eq!(windows_name("notes. ").unwrap().1, "notes");
        assert!(windows_name("fine name.txt").is_none());
        assert!(name_problem("a/b").is_some());
    }

    #[test]
    fn unique_names() {
        let d = tmp("uniq");
        fs::write(d.join("photo.jpg"), b"").unwrap();
        assert_eq!(unique_path(&d.join("photo.jpg"), Naming::Numbered), d.join("photo (2).jpg"));
        assert_eq!(unique_path(&d.join("photo.jpg"), Naming::Copy), d.join("photo (copy).jpg"));
        assert_eq!(new_folder(&d).unwrap(), d.join("New folder"));
        assert_eq!(new_folder(&d).unwrap(), d.join("New folder 2"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn copy_with_conflicts_and_undo() {
        let d = tmp("copy");
        let (a, b) = (d.join("a"), d.join("b"));
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("sub/x.txt"), b"hello").unwrap();
        fs::write(a.join("y.txt"), b"new").unwrap();
        fs::write(b.join("y.txt"), b"old").unwrap();
        let p = Progress::default();
        let p1 = plan(Kind::Copy, &[a.join("sub"), a.join("y.txt")], &b, &p).unwrap();
        assert_eq!(p1.conflicts.len(), 1);
        assert_eq!(p1.bytes, 8);
        let out = execute(&p1, &HashMap::new(), Resolution::KeepBoth, false, &p);
        assert!(out.errors.is_empty() && out.synced);
        assert_eq!(fs::read(b.join("sub/x.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(b.join("y (2).txt")).unwrap(), b"new");
        assert_eq!(fs::read(b.join("y.txt")).unwrap(), b"old");
        // Copy into the same folder makes "(copy)".
        let plan2 = plan(Kind::Copy, &[b.join("y.txt")], &b, &p).unwrap();
        let out2 = execute(&plan2, &HashMap::new(), Resolution::Skip, false, &p);
        assert_eq!(out2.done[0].1, b.join("y (copy).txt"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn move_and_undo() {
        let d = tmp("move");
        let (a, b) = (d.join("a"), d.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("f.txt"), b"1").unwrap();
        let p = Progress::default();
        let pm = plan(Kind::Move, &[a.join("f.txt")], &b, &p).unwrap();
        let out = execute(&pm, &HashMap::new(), Resolution::Skip, false, &p);
        assert!(b.join("f.txt").exists() && !a.join("f.txt").exists());
        Undo::Move(out.done).apply().unwrap();
        assert!(a.join("f.txt").exists() && !b.join("f.txt").exists());
        assert!(plan_into_self(&a));
        fs::remove_dir_all(&d).unwrap();
    }

    fn plan_into_self(a: &Path) -> bool {
        fs::create_dir_all(a.join("inner")).unwrap();
        plan(Kind::Move, &[a.to_path_buf()], &a.join("inner"), &Progress::default()).is_err()
    }

    #[test]
    fn rename_refuses_to_clobber() {
        let d = tmp("rename");
        fs::write(d.join("a"), b"").unwrap();
        fs::write(d.join("b"), b"").unwrap();
        assert!(rename(&d.join("a"), "b").is_err());
        assert_eq!(rename(&d.join("a"), "c").unwrap(), d.join("c"));
        fs::remove_dir_all(&d).unwrap();
    }
}
