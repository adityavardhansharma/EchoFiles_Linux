//! Two-phase directory listing (build plan §2.2).
//!
//! Phase A reads names and `d_type` with raw `getdents64` into a struct-of-arrays
//! [`Listing`]; phase B fills size/mtime/mode with dirfd-relative `statx` calls spread
//! across the rayon pool.

use std::ffi::{CStr, OsStr};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustix::fs::{AtFlags, Mode, OFlags, RawDir, StatxFlags};

/// Buffer size for `getdents64`; 1 MB measured 30% faster than 32 KB on 100k entries.
const DENTS_BUF: usize = 1 << 20;
/// Names per `statx` batch handed to one rayon task.
const STAT_CHUNK: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Kind {
    Dir = 0,
    File = 1,
    Symlink = 2,
    Other = 3,
    Unknown = 4,
}

pub mod flags {
    /// Dotfile (Windows Hidden/System attributes are added later for NTFS).
    pub const HIDDEN: u16 = 1 << 0;
    /// Metadata has been filled by phase B.
    pub const STATED: u16 = 1 << 1;
    /// `statx` failed (entry vanished, permission denied…).
    pub const STAT_FAILED: u16 = 1 << 2;
    /// A symlink whose target is a folder: opens like one.
    pub const LINK_DIR: u16 = 1 << 3;
    /// A symlink whose target is gone.
    pub const BROKEN: u16 = 1 << 4;
    /// NTFS: a cloud placeholder (OneDrive "online-only").
    pub const CLOUD: u16 = 1 << 5;
    /// NTFS: EFS-encrypted; unreadable without the Windows certificate.
    pub const LOCKED: u16 = 1 << 6;
    /// Tombstone: entry was removed incrementally by the watcher without shifting SoA arrays.
    pub const DELETED: u16 = 1 << 7;
}

/// NTFS attribute bits (`FILE_ATTRIBUTE_*`), read through ntfs3's `system.ntfs_attrib`.
pub mod win {
    pub const READONLY: u32 = 0x1;
    pub const HIDDEN: u32 = 0x2;
    pub const SYSTEM: u32 = 0x4;
    pub const ARCHIVE: u32 = 0x20;
    pub const SPARSE: u32 = 0x200;
    pub const REPARSE: u32 = 0x400;
    pub const COMPRESSED: u32 = 0x800;
    pub const OFFLINE: u32 = 0x1000;
    pub const ENCRYPTED: u32 = 0x4000;
    pub const RECALL_ON_OPEN: u32 = 0x40000;
    pub const RECALL_ON_DATA_ACCESS: u32 = 0x400000;
}

/// Files Windows keeps at a volume's top level that Explorer never shows.
const WINDOWS_JUNK: [&str; 13] = [
    "$recycle.bin",
    "system volume information",
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "dumpstack.log.tmp",
    "dumpstack.log",
    "thumbs.db",
    "desktop.ini",
    "$winreagent",
    "config.msi",
    "$sysreset",
    "recovery",
];

static NEXT_LISTING_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_listing_rev() -> u64 {
    NEXT_LISTING_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A directory's entries as parallel columns; ~40 bytes per entry, no per-entry heap allocation.
#[derive(Debug)]
pub struct Listing {
    /// Strictly monotonic identity bumped on every new listing, clone, or in-place mutation.
    /// UI caches key on `rev` (never on pane navigation generation) so stale labels from a
    /// previous folder or earlier partial batch can never bleed across folders.
    pub rev: u64,
    pub dir: PathBuf,
    names: Vec<u8>,
    name_off: Vec<u32>,
    pub kind: Vec<Kind>,
    pub size: Vec<u64>,
    /// Modification time, seconds since the epoch.
    pub mtime: Vec<i64>,
    pub mode: Vec<u32>,
    pub flags: Vec<u16>,
    /// NTFS attributes; empty on other filesystems.
    pub attrs: Vec<u32>,
}

impl Default for Listing {
    fn default() -> Self {
        Self {
            rev: next_listing_rev(),
            dir: PathBuf::new(),
            names: Vec::new(),
            name_off: Vec::new(),
            kind: Vec::new(),
            size: Vec::new(),
            mtime: Vec::new(),
            mode: Vec::new(),
            flags: Vec::new(),
            attrs: Vec::new(),
        }
    }
}

impl Clone for Listing {
    fn clone(&self) -> Self {
        Self {
            rev: next_listing_rev(),
            dir: self.dir.clone(),
            names: self.names.clone(),
            name_off: self.name_off.clone(),
            kind: self.kind.clone(),
            size: self.size.clone(),
            mtime: self.mtime.clone(),
            mode: self.mode.clone(),
            flags: self.flags.clone(),
            attrs: self.attrs.clone(),
        }
    }
}

impl Listing {
    pub fn len(&self) -> usize {
        self.kind.len()
    }

    pub fn is_empty(&self) -> bool {
        self.kind.is_empty()
    }

    /// Raw name bytes (without the NUL terminator kept for `statx`).
    pub fn name_bytes(&self, i: usize) -> &[u8] {
        let (a, b) = (self.name_off[i] as usize, self.name_off[i + 1] as usize);
        &self.names[a..b - 1]
    }

    pub fn name(&self, i: usize) -> &OsStr {
        OsStr::from_bytes(self.name_bytes(i))
    }

    fn name_cstr(&self, i: usize) -> &CStr {
        let (a, b) = (self.name_off[i] as usize, self.name_off[i + 1] as usize);
        // SAFETY: `push` writes raw `getdents64` names (guaranteed NUL-free by kernel)
        // followed by a single NUL terminator.
        unsafe { CStr::from_bytes_with_nul_unchecked(&self.names[a..b]) }
    }

    pub fn path(&self, i: usize) -> PathBuf {
        self.dir.join(self.name(i))
    }

    pub fn is_dir(&self, i: usize) -> bool {
        self.kind[i] == Kind::Dir
    }

    /// A folder, or a link to one: what sorts with folders and shows a folder icon.
    pub fn is_folderish(&self, i: usize) -> bool {
        self.kind[i] == Kind::Dir || (self.kind[i] == Kind::Symlink && self.flags[i] & flags::LINK_DIR != 0)
    }

    /// A link whose target doesn't exist.
    pub fn is_broken_link(&self, i: usize) -> bool {
        self.kind[i] == Kind::Symlink && self.flags[i] & flags::BROKEN != 0
    }

    pub fn is_hidden(&self, i: usize) -> bool {
        self.flags[i] & flags::HIDDEN != 0
    }

    pub fn is_deleted(&self, i: usize) -> bool {
        self.flags[i] & flags::DELETED != 0
    }

    /// Find an active (non-deleted) entry index by exact raw name bytes.
    pub fn find_name(&self, name: &[u8]) -> Option<usize> {
        (0..self.len()).find(|&i| !self.is_deleted(i) && self.name_bytes(i) == name)
    }

    /// Bump the revision token after in-place mutations so UI caches invalidate immediately.
    pub fn bump_rev(&mut self) {
        self.rev = next_listing_rev();
    }

    /// Mark an entry as removed without shifting columns or invalidating existing indices.
    pub fn mark_deleted(&mut self, i: usize) {
        if i < self.flags.len() {
            self.flags[i] |= flags::DELETED;
            self.bump_rev();
        }
    }

    /// Update an existing entry in place or append a new one from a single `statx` result.
    /// Returns `(entry_index, is_new_entry)`.
    pub fn upsert_stat(&mut self, name: &[u8], kind: Kind, size: u64, mtime: i64, mode: u32, extra_flags: u16) -> (usize, bool) {
        let base_flags = (if name.first() == Some(&b'.') { flags::HIDDEN } else { 0 }) | flags::STATED | extra_flags;
        if let Some(i) = self.find_name(name) {
            self.kind[i] = kind;
            self.size[i] = size;
            self.mtime[i] = mtime;
            self.mode[i] = mode;
            self.flags[i] = base_flags;
            self.bump_rev();
            return (i, false);
        }
        let i = self.len();
        self.push(name, kind);
        self.size[i] = size;
        self.mtime[i] = mtime;
        self.mode[i] = mode;
        self.flags[i] = base_flags;
        if !self.attrs.is_empty() {
            self.attrs.push(0);
        }
        self.bump_rev();
        (i, true)
    }

    /// Bytes held by this listing's buffers.
    pub fn heap_bytes(&self) -> usize {
        self.names.capacity()
            + self.name_off.capacity() * 4
            + self.kind.capacity()
            + self.size.capacity() * 8
            + self.mtime.capacity() * 8
            + self.mode.capacity() * 4
            + self.flags.capacity() * 2
            + self.attrs.capacity() * 4
    }

    /// The Windows attribute bits of entry `i`, if this is an NTFS listing.
    pub fn win_attrs(&self, i: usize) -> Option<u32> {
        self.attrs.get(i).copied()
    }

    fn push(&mut self, name: &[u8], kind: Kind) {
        if self.name_off.is_empty() {
            self.name_off.push(0);
        }
        self.names.extend_from_slice(name);
        self.names.push(0);
        self.name_off.push(self.names.len() as u32);
        self.kind.push(kind);
        self.size.push(0);
        self.mtime.push(0);
        self.mode.push(0);
        self.flags.push(if name.first() == Some(&b'.') { flags::HIDDEN } else { 0 });
    }
}

/// Open a directory for listing; the fd is reused for every `statx` in phase B.
pub fn open_dir(dir: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(dir, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?)
}

/// Phase A: names and types only. Enough to paint the first frame.
pub fn read_names(dir: &Path, fd: &OwnedFd) -> io::Result<Listing> {
    read_names_with(dir, fd, std::time::Duration::MAX, |_| {})
}

thread_local! {
    static DENTS_SCRATCH: std::cell::RefCell<Vec<MaybeUninit<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Phase A, handing `partial` the names read so far every `every` while reading takes
/// that long — a phone folder arrives in batches over Wi-Fi, so it can be painted as it
/// comes. A local folder is read long before the first hand-over.
pub fn read_names_with(dir: &Path, fd: &OwnedFd, every: std::time::Duration, mut partial: impl FnMut(&Listing)) -> io::Result<Listing> {
    let timed = every != std::time::Duration::MAX;
    let started = std::time::Instant::now();
    let mut next = every;
    let mut listing = Listing { dir: dir.to_path_buf(), ..Default::default() };
    DENTS_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < DENTS_BUF {
            buf.resize(DENTS_BUF, MaybeUninit::uninit());
        }
        let mut raw = RawDir::new(fd.as_fd(), &mut buf[..DENTS_BUF]);
        while let Some(entry) = raw.next() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match entry.file_type() {
                rustix::fs::FileType::Directory => Kind::Dir,
                rustix::fs::FileType::RegularFile => Kind::File,
                rustix::fs::FileType::Symlink => Kind::Symlink,
                rustix::fs::FileType::Unknown => Kind::Unknown,
                _ => Kind::Other,
            };
            listing.push(name, kind);
            if timed && listing.len().is_multiple_of(64) && started.elapsed() >= next {
                partial(&listing);
                next = started.elapsed() + every;
            }
        }
        Ok::<(), io::Error>(())
    })?;
    if listing.name_off.is_empty() {
        listing.name_off.push(0);
    }
    Ok(listing)
}

/// Batched `io_uring` `IORING_OP_STATX` over a slice of entries (128 SQEs per kernel
/// enter). Returns `false` if `io_uring` is unavailable on this kernel/sandbox so the
/// caller falls back cleanly to synchronous `statx(2)`.
fn try_statx_uring(
    dir_fd: std::os::fd::RawFd,
    names: &[u8],
    name_off: &[u32],
    base: usize,
    sizes: &mut [u64],
    mtimes: &mut [i64],
    modes: &mut [u32],
    flags_col: &mut [u16],
    kinds: &mut [Kind],
) -> bool {
    use io_uring::{opcode, types, IoUring};
    const BATCH: usize = 128;
    // Declare `bufs` *before* `ring` so Rust drops `ring` first (flushing/tearing down the
    // kernel io_uring instance) before `bufs` is freed on any early return.
    let mut bufs: Vec<libc::statx> = vec![unsafe { std::mem::zeroed() }; BATCH];
    let Ok(mut ring) = IoUring::new((BATCH * 2) as u32) else {
        return false;
    };
    let at_flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_DONT_SYNC;
    let mask = libc::STATX_SIZE | libc::STATX_MTIME | libc::STATX_TYPE | libc::STATX_MODE;
    let mut pos = 0;
    while pos < sizes.len() {
        let count = (sizes.len() - pos).min(BATCH);
        {
            let mut sq = ring.submission();
            for slot in 0..count {
                let i = base + pos + slot;
                let (a, b) = (name_off[i] as usize, name_off[i + 1] as usize);
                // SAFETY: `push` guarantees NUL-terminated bytes; `bufs` outlives `ring`.
                let cname = unsafe { CStr::from_bytes_with_nul_unchecked(&names[a..b]) };
                let sqe = opcode::Statx::new(
                    types::Fd(dir_fd),
                    cname.as_ptr(),
                    (&mut bufs[slot] as *mut libc::statx).cast::<types::statx>(),
                )
                .flags(at_flags)
                .mask(mask)
                .build()
                .user_data(slot as u64);
                if unsafe { sq.push(&sqe) }.is_err() {
                    return false;
                }
            }
        }
        loop {
            match ring.submit_and_wait(count) {
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        let cq = ring.completion();
        for cqe in cq {
            let slot = cqe.user_data() as usize;
            let off = pos + slot;
            if cqe.result() == 0 {
                let st = &bufs[slot];
                sizes[off] = st.stx_size;
                mtimes[off] = st.stx_mtime.tv_sec;
                let mode = st.stx_mode as u32;
                modes[off] = mode;
                flags_col[off] |= flags::STATED;
                if kinds[off] == Kind::Unknown {
                    kinds[off] = kind_from_mode(mode);
                }
            } else {
                flags_col[off] |= flags::STAT_FAILED;
            }
        }
        pos += count;
    }
    true
}

/// Phase B: size, mtime and mode for every entry, writing directly into disjoint SoA slices
/// with storage-class-adaptive concurrency and batched `io_uring` `IORING_OP_STATX` on NVMe/SSD.
pub fn fill_metadata(listing: &mut Listing, fd: &OwnedFd) {
    let n = listing.len();
    if n == 0 {
        return;
    }
    let mask = StatxFlags::SIZE | StatxFlags::MTIME | StatxFlags::TYPE | StatxFlags::MODE;
    let at = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_DONT_SYNC;
    let class = crate::hw::storage_class(&listing.dir);
    let use_uring = n >= 128 && class == crate::hw::StorageClass::NvmeOrSsd;
    let parallel = n >= STAT_CHUNK && crate::hw::stat_threads(class) > 1;
    let raw_fd = std::os::fd::AsRawFd::as_raw_fd(fd);
    let names = &listing.names;
    let name_off = &listing.name_off;
    let stat_range = |base: usize,
                      sizes: &mut [u64],
                      mtimes: &mut [i64],
                      modes: &mut [u32],
                      flags_col: &mut [u16],
                      kinds: &mut [Kind]| {
        if use_uring && try_statx_uring(raw_fd, names, name_off, base, sizes, mtimes, modes, flags_col, kinds) {
            return;
        }
        for off in 0..sizes.len() {
            let i = base + off;
            let (a, b) = (name_off[i] as usize, name_off[i + 1] as usize);
            // SAFETY: `push` guarantees NUL-free bytes terminated by a single NUL.
            let cname = unsafe { CStr::from_bytes_with_nul_unchecked(&names[a..b]) };
            match rustix::fs::statx(fd.as_fd(), cname, at, mask) {
                Ok(st) => {
                    sizes[off] = st.stx_size;
                    mtimes[off] = st.stx_mtime.tv_sec;
                    let mode = st.stx_mode as u32;
                    modes[off] = mode;
                    flags_col[off] |= flags::STATED;
                    if kinds[off] == Kind::Unknown {
                        kinds[off] = kind_from_mode(mode);
                    }
                }
                Err(_) => flags_col[off] |= flags::STAT_FAILED,
            }
        }
    };
    if parallel {
        listing
            .size
            .par_chunks_mut(STAT_CHUNK)
            .zip(listing.mtime.par_chunks_mut(STAT_CHUNK))
            .zip(listing.mode.par_chunks_mut(STAT_CHUNK))
            .zip(listing.flags.par_chunks_mut(STAT_CHUNK))
            .zip(listing.kind.par_chunks_mut(STAT_CHUNK))
            .enumerate()
            .for_each(|(chunk_idx, ((((sizes, mtimes), modes), flags_col), kinds))| {
                stat_range(chunk_idx * STAT_CHUNK, sizes, mtimes, modes, flags_col, kinds);
            });
    } else {
        stat_range(0, &mut listing.size, &mut listing.mtime, &mut listing.mode, &mut listing.flags, &mut listing.kind);
    }
    // Symlinks: where do they point? Skip rayon completely for small symlink counts.
    let links: Vec<usize> = (0..n).filter(|&i| listing.kind[i] == Kind::Symlink).collect();
    if links.is_empty() {
        listing.bump_rev();
        return;
    }
    let targets: Vec<(usize, Option<u32>)> = if links.len() >= 64 {
        links
            .par_iter()
            .map(|&i| {
                (
                    i,
                    rustix::fs::statx(fd.as_fd(), listing.name_cstr(i), AtFlags::STATX_DONT_SYNC, StatxFlags::TYPE)
                        .ok()
                        .map(|st| st.stx_mode as u32),
                )
            })
            .collect()
    } else {
        links
            .iter()
            .map(|&i| {
                (
                    i,
                    rustix::fs::statx(fd.as_fd(), listing.name_cstr(i), AtFlags::STATX_DONT_SYNC, StatxFlags::TYPE)
                        .ok()
                        .map(|st| st.stx_mode as u32),
                )
            })
            .collect()
    };
    for (i, mode) in targets {
        match mode {
            Some(m) if kind_from_mode(m) == Kind::Dir => listing.flags[i] |= flags::LINK_DIR,
            Some(_) => {}
            None => listing.flags[i] |= flags::BROKEN,
        }
    }
    listing.bump_rev();
}

/// Viewport-first Phase B: stat only a specific slice of entry indices (e.g. the first
/// ~64 visible rows in display order) so sizes and dates paint in < 0.5 ms before the rest
/// of a 100k or remote folder finishes.
pub fn fill_metadata_subset(listing: &mut Listing, fd: &OwnedFd, indices: &[u32]) {
    let mask = StatxFlags::SIZE | StatxFlags::MTIME | StatxFlags::TYPE | StatxFlags::MODE;
    let at = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_DONT_SYNC;
    for &idx in indices {
        let i = idx as usize;
        if i >= listing.len() || (listing.flags[i] & (flags::STATED | flags::STAT_FAILED)) != 0 {
            continue;
        }
        match rustix::fs::statx(fd.as_fd(), listing.name_cstr(i), at, mask) {
            Ok(st) => {
                listing.size[i] = st.stx_size;
                listing.mtime[i] = st.stx_mtime.tv_sec;
                let mode = st.stx_mode as u32;
                listing.mode[i] = mode;
                listing.flags[i] |= flags::STATED;
                if listing.kind[i] == Kind::Unknown {
                    listing.kind[i] = kind_from_mode(mode);
                }
                if listing.kind[i] == Kind::Symlink {
                    match rustix::fs::statx(fd.as_fd(), listing.name_cstr(i), AtFlags::STATX_DONT_SYNC, StatxFlags::TYPE) {
                        Ok(t) if kind_from_mode(t.stx_mode as u32) == Kind::Dir => listing.flags[i] |= flags::LINK_DIR,
                        Ok(_) => {}
                        Err(_) => listing.flags[i] |= flags::BROKEN,
                    }
                }
            }
            Err(_) => listing.flags[i] |= flags::STAT_FAILED,
        }
    }
    listing.bump_rev();
}

/// Hide Windows' own bookkeeping files the way Explorer does (names phase, no I/O).
pub fn mark_windows_junk(listing: &mut Listing) {
    for i in 0..listing.len() {
        let n = listing.name_bytes(i);
        if n.len() <= 26 && WINDOWS_JUNK.iter().any(|j| j.as_bytes().eq_ignore_ascii_case(n)) || n.starts_with(b"found.") {
            listing.flags[i] |= flags::HIDDEN;
        }
    }
}

/// NTFS: read each entry's attributes using dirfd-relative `/proc/self/fd/<fd>/<name>`
/// in a reusable stack buffer (zero per-entry `PathBuf`/`CString` heap allocations).
pub fn fill_windows_attributes(listing: &mut Listing, fd: &OwnedFd) {
    use std::os::fd::AsRawFd;
    let n = listing.len();
    let prefix = format!("/proc/self/fd/{}/", fd.as_raw_fd());
    let prefix_bytes = prefix.as_bytes();
    let attrs: Vec<u32> = (0..n)
        .into_par_iter()
        .with_min_len(STAT_CHUNK)
        .map(|i| {
            let name = listing.name_bytes(i);
            let mut path_buf = [0u8; 512];
            let need = prefix_bytes.len() + name.len() + 1;
            let mut buf = [0u8; 4];
            let res = if need <= path_buf.len() {
                path_buf[..prefix_bytes.len()].copy_from_slice(prefix_bytes);
                path_buf[prefix_bytes.len()..prefix_bytes.len() + name.len()].copy_from_slice(name);
                path_buf[need - 1] = 0;
                // SAFETY: `prefix_bytes` and `name` are NUL-free, terminated by 0 at `need - 1`.
                let cpath = unsafe { CStr::from_bytes_with_nul_unchecked(&path_buf[..need]) };
                rustix::fs::lgetxattr(cpath, "system.ntfs_attrib", &mut buf)
            } else {
                rustix::fs::lgetxattr(listing.dir.join(listing.name(i)), "system.ntfs_attrib", &mut buf)
            };
            match res {
                Ok(4) => u32::from_le_bytes(buf),
                _ => 0,
            }
        })
        .collect();
    for (i, a) in attrs.iter().enumerate() {
        if a & (win::HIDDEN | win::SYSTEM) != 0 {
            listing.flags[i] |= flags::HIDDEN;
        }
        if a & (win::OFFLINE | win::RECALL_ON_OPEN | win::RECALL_ON_DATA_ACCESS) != 0 {
            listing.flags[i] |= flags::CLOUD;
        }
        if a & win::ENCRYPTED != 0 {
            listing.flags[i] |= flags::LOCKED;
        }
    }
    listing.attrs = attrs;
    listing.bump_rev();
}

fn kind_from_mode(mode: u32) -> Kind {
    match mode & 0o170000 {
        0o040000 => Kind::Dir,
        0o100000 => Kind::File,
        0o120000 => Kind::Symlink,
        _ => Kind::Other,
    }
}

/// Stat a single entry inside `dir_fd` for incremental watcher updates.
pub fn stat_one(dir_fd: &OwnedFd, name: &[u8]) -> Option<(Kind, u64, i64, u32, u16)> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mask = StatxFlags::SIZE | StatxFlags::MTIME | StatxFlags::TYPE | StatxFlags::MODE;
    let at = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_DONT_SYNC;
    let st = rustix::fs::statx(dir_fd.as_fd(), cname.as_c_str(), at, mask).ok()?;
    let mode = st.stx_mode as u32;
    let kind = kind_from_mode(mode);
    let mut extra = 0u16;
    if kind == Kind::Symlink {
        match rustix::fs::statx(dir_fd.as_fd(), cname.as_c_str(), AtFlags::STATX_DONT_SYNC, StatxFlags::TYPE) {
            Ok(t) if kind_from_mode(t.stx_mode as u32) == Kind::Dir => extra |= flags::LINK_DIR,
            Ok(_) => {}
            Err(_) => extra |= flags::BROKEN,
        }
    }
    Some((kind, st.stx_size, st.stx_mtime.tv_sec, mode, extra))
}

/// Both phases, back to back. Callers that paint between phases call them separately.
pub fn list(dir: &Path) -> io::Result<Listing> {
    let fd = open_dir(dir)?;
    let mut listing = read_names(dir, &fd)?;
    fill_metadata(&mut listing, &fd);
    Ok(listing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lists_names_kinds_and_sizes() {
        let dir = std::env::temp_dir().join(format!("ef-core-list-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::write(dir.join(".hidden"), b"").unwrap();
        std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();

        let l = list(&dir).unwrap();
        assert_eq!(l.len(), 4);
        let find = |n: &str| (0..l.len()).find(|&i| l.name(i) == n).unwrap();
        assert_eq!(l.kind[find("sub")], Kind::Dir);
        assert_eq!(l.kind[find("link")], Kind::Symlink);
        assert_eq!(l.size[find("a.txt")], 5);
        assert!(l.is_hidden(find(".hidden")));
        assert!((0..l.len()).all(|i| l.flags[i] & flags::STATED != 0));
        fs::remove_dir_all(&dir).unwrap();
    }
}
