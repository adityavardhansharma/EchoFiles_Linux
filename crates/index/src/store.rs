//! On-disk format, designed to be searched in place through `mmap`:
//!
//! ```text
//! header (64 B): magic "EFIDX004", n, folded_len, orig_len, root_len, excl_len,
//!                skip_cache_tagged, content_hash                  — all u64
//! root path, exclude names (NUL-separated), zero padding to 4 bytes
//! parent [u32; n] · end [u32; n] · foff [u32; n + 1] · ooff [u32; n]
//! flags [u8; n] · folded [u8; folded_len] · orig [u8; orig_len]
//! [EFIDX004] zero padding to 8 bytes · trigram_blocks [[u64; 4]; ceil(n / 4096)]
//! ```
//!
//! The folded arena is stored ready to search, so opening an index costs a validation pass
//! and no folding. Original names equal to their folded form (most lowercase ASCII names)
//! are not stored twice: their `ooff` is `NONE`.
//!
//! A [`MappedIndex`] keeps all of this in the page cache, not on the heap: the kernel can
//! drop those pages under memory pressure and read them back on the next search.

use std::ffi::OsStr;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::view::{Names, View};
use crate::{Index, Kind, NONE, Options, Query, Stats};

const MAGIC_V3: &[u8; 8] = b"EFIDX003";
const MAGIC: &[u8; 8] = b"EFIDX004";
const HEADER: usize = 64;

#[cfg(not(target_endian = "little"))]
compile_error!("the index file format assumes a little-endian target");

fn pad4(n: usize) -> usize {
    n.next_multiple_of(4)
}

impl Index {
    /// Write the index atomically (temp file + rename), so readers — including processes
    /// that have the old file mapped — never see a half-written index.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.save_if_changed(path).map(drop)
    }

    /// [`save`](Index::save), skipped when the file already holds exactly these bytes (a
    /// periodic rebuild of an unchanged tree then costs no disk write or fsync). Returns
    /// whether the file was written.
    pub fn save_if_changed(&self, path: &Path) -> io::Result<bool> {
        let n = self.len();
        let v = self.view();
        let mut ooff = Vec::with_capacity(n);
        let mut orig = Vec::new();
        for i in 0..n {
            let name = v.name(i as u32);
            if name == v.folded_name(i) {
                ooff.push(NONE);
            } else {
                ooff.push(orig.len() as u32);
                orig.extend_from_slice(name);
                orig.push(0);
            }
        }
        let root = self.root.as_os_str().as_bytes();
        // Names never contain '/', paths always start with it, so one list holds both.
        let excl = self.opts.exclude_names.iter().chain(&self.opts.exclude_paths).cloned().collect::<Vec<_>>().join(&0u8);

        let hash = header_content_hash(
            MAGIC,
            n,
            self.folded.len(),
            orig.len(),
            root,
            &excl,
            self.opts.skip_cache_tagged,
            &self.parent,
            &self.end,
            &self.foff,
            &ooff,
            &self.flags,
            &self.folded,
            &orig,
        );
        let parent = path.parent().ok_or_else(|| io::Error::other("missing parent"))?;
        let pad_len = pad4(root.len() + excl.len()) - (root.len() + excl.len());
        let trigrams = crate::trigram::TrigramBlocks::build(&self.foff, &self.folded);
        let body_before_trigrams = HEADER
            + root.len()
            + excl.len()
            + pad_len
            + 4 * (self.parent.len() + self.end.len() + self.foff.len() + ooff.len())
            + self.flags.len()
            + self.folded.len()
            + orig.len();
        let trigram_pad = body_before_trigrams.next_multiple_of(8) - body_before_trigrams;
        let total_len = (body_before_trigrams + trigram_pad + trigrams.serialized_len()) as u64;
        if same_header_hash(path, total_len, hash) {
            return Ok(false);
        }
        write_atomically_with(path, parent, |w| {
            w.write_all(MAGIC)?;
            for x in [
                n as u64,
                self.folded.len() as u64,
                orig.len() as u64,
                root.len() as u64,
                excl.len() as u64,
                self.opts.skip_cache_tagged as u64,
                hash,
            ] {
                w.write_all(&x.to_le_bytes())?;
            }
            w.write_all(root)?;
            w.write_all(&excl)?;
            w.write_all(&[0u8; 3][..pad_len])?;
            for a in [&self.parent, &self.end, &self.foff, &ooff] {
                w.write_all(u32_bytes(a))?;
            }
            w.write_all(&self.flags)?;
            w.write_all(&self.folded)?;
            w.write_all(&orig)?;
            w.write_all(&[0u8; 7][..trigram_pad])?;
            trigrams.write_to(&mut *w)?;
            Ok(())
        })?;
        Ok(true)
    }

    /// Read a saved index onto the heap (for an index that will be updated with
    /// [`rescan`](Index::rescan)). To only search, [`MappedIndex::open`] is cheaper.
    pub fn load(path: &Path) -> io::Result<Index> {
        let m = MappedIndex::open(path)?;
        let v = m.view();
        let n = v.len();
        let mut off = Vec::with_capacity(n + 1);
        let mut names = Vec::new();
        for i in 0..n {
            off.push(names.len() as u32);
            names.extend_from_slice(v.name(i as u32));
            names.push(0);
        }
        off.push(names.len() as u32);
        Ok(Index {
            root: m.root.clone(),
            parent: v.parent.to_vec(),
            end: v.end.to_vec(),
            flags: v.flags.to_vec(),
            off,
            names,
            foff: v.foff.to_vec(),
            folded: v.folded.to_vec(),
            stats: Stats::default(),
            opts: m.opts.clone(),
        })
    }
}

/// Stream index bytes to a fresh private file next to `path`, flush + sync, and rename
/// atomically (avoids materializing a 60 MB `Vec<u8>` in RAM).
fn write_atomically_with(path: &Path, parent: &Path, mut write_body: impl FnMut(&mut io::BufWriter<&std::fs::File>) -> io::Result<()>) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for _ in 0..16 {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = parent.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
        let file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::CLOEXEC.bits() as i32)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let done = (|| {
            let mut w = io::BufWriter::with_capacity(64 * 1024, &file);
            write_body(&mut w)?;
            w.flush()?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = done {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        return std::fs::File::open(parent)?.sync_all();
    }
    Err(io::Error::other("couldn't create a temporary file"))
}

/// A read-only memory mapping of a whole file, unmapped on drop.
struct Map {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

// SAFETY: the mapping is read-only and never written through; it may be read from any
// thread.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

impl Map {
    fn of(file: &std::fs::File) -> io::Result<Map> {
        let len = file.metadata()?.len() as usize;
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "empty file"));
        }
        // SAFETY: a fresh private read-only mapping of an open file; no existing memory is
        // affected.
        let ptr =
            unsafe { rustix::mm::mmap(std::ptr::null_mut(), len, rustix::mm::ProtFlags::READ, rustix::mm::MapFlags::SHARED, file, 0)? };
        Ok(Map { ptr, len })
    }
}

impl std::ops::Deref for Map {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: `ptr` maps `len` readable bytes for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the range `of` mapped; no slices outlive `self`.
        unsafe {
            let _ = rustix::mm::munmap(self.ptr, self.len);
        }
    }
}

/// A saved index searched in place, without copying it onto the heap. Read-only: the
/// indexer rewrites the file (atomically) and readers reopen it.
pub struct MappedIndex {
    map: Map,
    root: PathBuf,
    opts: Options,
    n: usize,
    parent_at: usize,
    folded_len: usize,
    orig_len: usize,
    trigrams_at: Option<(usize, usize)>,
    trigrams: std::sync::OnceLock<crate::trigram::TrigramBlocks>,
}

impl MappedIndex {
    /// Read only the 64-byte header and file length in O(1) without mapping or faulting
    /// pages (used by `ef status` and quick staleness checks). Returns `(entries, bytes)`.
    pub fn peek_header(path: &Path) -> io::Result<(usize, usize)> {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "not an EchoFiles index");
        if len < HEADER {
            return Err(bad());
        }
        let mut hdr = [0u8; HEADER];
        file.read_exact(&mut hdr)?;
        if &hdr[..8] != MAGIC && &hdr[..8] != MAGIC_V3 {
            return Err(bad());
        }
        let n = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) as usize;
        if n == 0 {
            return Err(bad());
        }
        Ok((n, len))
    }

    pub fn open(path: &Path) -> io::Result<MappedIndex> {
        let file = std::fs::File::open(path)?;
        // The indexer only ever replaces index files by rename, never truncates or writes
        // them in place, so the mapped bytes can't change under us.
        let map = Map::of(&file)?;
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "not an EchoFiles index");
        if map.len() < HEADER {
            return Err(bad());
        }
        let is_v4 = &map[..8] == MAGIC;
        if !is_v4 && &map[..8] != MAGIC_V3 {
            return Err(bad());
        }
        let rd = |at: usize| u64::from_le_bytes(map[at..at + 8].try_into().unwrap()) as usize;
        let (n, folded_len, orig_len, root_len, excl_len, skip) = (rd(8), rd(16), rd(24), rd(32), rd(40), rd(48));
        let parent_at = root_len
            .checked_add(excl_len)
            .and_then(|v| v.checked_add(3))
            .map(|v| v & !3)
            .and_then(|v| v.checked_add(HEADER))
            .ok_or_else(bad)?;
        let body_end = n
            .checked_mul(17)
            .and_then(|v| parent_at.checked_add(4).and_then(|p| v.checked_add(p)))
            .and_then(|v| v.checked_add(folded_len))
            .and_then(|v| v.checked_add(orig_len))
            .ok_or_else(bad)?;
        let trigrams_at = if is_v4 {
            let aligned = body_end.checked_next_multiple_of(8).ok_or_else(bad)?;
            let tri_len = n.div_ceil(crate::trigram::BLOCK_SIZE).checked_mul(32).ok_or_else(bad)?;
            if n == 0 || aligned.checked_add(tri_len) != Some(map.len()) {
                return Err(bad());
            }
            Some((aligned, tri_len))
        } else {
            if n == 0 || body_end != map.len() {
                return Err(bad());
            }
            None
        };
        let root = PathBuf::from(OsStr::from_bytes(&map[HEADER..HEADER + root_len]));
        let excl = &map[HEADER + root_len..HEADER + root_len + excl_len];
        let all: Vec<Vec<u8>> = if excl.is_empty() { Vec::new() } else { excl.split(|&b| b == 0).map(<[u8]>::to_vec).collect() };
        let (exclude_paths, exclude_names) = all.into_iter().partition(|e| e.first() == Some(&b'/'));
        let hash = rd(56) as u64;
        let m = MappedIndex {
            map,
            root,
            opts: Options { exclude_names, skip_cache_tagged: skip != 0, exclude_paths },
            n,
            parent_at,
            folded_len,
            orig_len,
            trigrams_at,
            trigrams: std::sync::OnceLock::new(),
        };
        let ok = m.validate() && (hash == 0 || m.verify_header_hash(hash, skip != 0, excl_len));
        ok.then_some(m).ok_or_else(bad)
    }

    /// Verify the BLAKE3 header integrity tag against the mapped index body.
    fn verify_header_hash(&self, expected: u64, skip_cache_tagged: bool, excl_len: usize) -> bool {
        let v = self.view();
        let root_len = self.root.as_os_str().as_bytes().len();
        let excl = &self.map[HEADER + root_len..HEADER + root_len + excl_len];
        let (ooff, orig) = match v.names {
            Names::Deduped { ooff, orig } => (ooff, orig),
            Names::Owned { .. } => return false,
        };
        let computed = header_content_hash(
            &self.map[..8],
            self.n,
            v.folded.len(),
            orig.len(),
            &self.map[HEADER..HEADER + root_len],
            excl,
            skip_cache_tagged,
            v.parent,
            v.end,
            v.foff,
            ooff,
            v.flags,
            v.folded,
            orig,
        );
        computed == expected
    }

    /// One linear pass proving every later slice and lookup is in bounds, so a corrupt file
    /// is rejected here instead of crashing a search.
    fn validate(&self) -> bool {
        let v = self.view();
        let n = self.n;
        let tree = v.parent[0] == NONE
            && v.end[0] as usize == n
            && (1..n).all(|i| {
                let (p, e) = (v.parent[i] as usize, v.end[i] as usize);
                p < i && e > i && e <= v.end[p] as usize
            });
        let folded_ok = v.foff[0] == 0
            && v.foff[n] as usize == v.folded.len()
            && v.foff.windows(2).all(|w| w[0] < w[1])
            && (0..n).all(|i| v.folded[v.foff[i + 1] as usize - 1] == 0);
        let orig_ok = match v.names {
            Names::Deduped { ooff, orig } => {
                orig.last().is_none_or(|&b| b == 0) && ooff.iter().all(|&o| o == NONE || (o as usize) < orig.len())
            }
            Names::Owned { .. } => false,
        };
        tree && folded_ok && orig_ok
    }

    pub(crate) fn view(&self) -> View<'_> {
        let n = self.n;
        let at = self.parent_at;
        let u32s = |from: usize, len: usize| -> &[u32] {
            let bytes = &self.map[from..from + len * 4];
            // SAFETY: `from` is a multiple of 4 inside a page-aligned mapping, the range was
            // bounds-checked in `open`, and every bit pattern is a valid u32 (little-endian
            // enforced above).
            unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<u32>(), len) }
        };
        let flags_at = at + 4 * (4 * n + 1);
        let folded_at = flags_at + n;
        View {
            root: &self.root,
            parent: u32s(at, n),
            end: u32s(at + 4 * n, n),
            foff: u32s(at + 8 * n, n + 1),
            flags: &self.map[flags_at..folded_at],
            folded: &self.map[folded_at..folded_at + self.folded_len],
            names: Names::Deduped {
                ooff: u32s(at + 4 * (3 * n + 1), n),
                orig: &self.map[folded_at + self.folded_len..folded_at + self.folded_len + self.orig_len],
            },
        }
    }

    /// Precomputed block trigram bloom filter: loaded in O(1) directly from `EFIDX004`
    /// without faulting `folded` pages (falls back to lazy build for legacy `EFIDX003`).
    pub fn trigrams(&self) -> &crate::trigram::TrigramBlocks {
        self.trigrams.get_or_init(|| {
            if let Some((at, len)) = self.trigrams_at
                && let Some(tb) = crate::trigram::TrigramBlocks::from_bytes(&self.map[at..at + len])
            {
                return tb;
            }
            let v = self.view();
            crate::trigram::TrigramBlocks::build(v.foff, v.folded)
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// Number of entries, including the root.
    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n <= 1
    }

    /// Size of the mapped file (page cache, not heap).
    pub fn mapped_bytes(&self) -> usize {
        self.map.len()
    }

    pub fn name(&self, id: u32) -> &[u8] {
        self.view().name(id)
    }

    pub fn kind(&self, id: u32) -> Kind {
        self.view().kind(id)
    }

    pub fn path(&self, id: u32) -> PathBuf {
        self.view().path(id)
    }

    pub fn lookup(&self, path: &Path) -> Option<u32> {
        self.view().lookup(path)
    }

    /// Same results as [`Index::search`] on the index this file was saved from.
    pub fn search(&self, q: &Query) -> Vec<u32> {
        self.view().search(q)
    }

    /// See [`Index::search_counted`](crate::Index::search_counted).
    pub fn search_counted(&self, q: &Query) -> (usize, Vec<u32>) {
        self.view().search_counted(q)
    }

    /// Number of entries below `id` (all depths).
    pub fn descendants(&self, id: u32) -> usize {
        self.view().descendants(id)
    }
}

#[allow(clippy::too_many_arguments)]
fn header_content_hash(
    magic: &[u8],
    n: usize,
    folded_len: usize,
    orig_len: usize,
    root: &[u8],
    excl: &[u8],
    skip_cache_tagged: bool,
    parent: &[u32],
    end: &[u32],
    foff: &[u32],
    ooff: &[u32],
    flags: &[u8],
    folded: &[u8],
    orig: &[u8],
) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(magic);
    for x in [n as u64, folded_len as u64, orig_len as u64, root.len() as u64, excl.len() as u64, skip_cache_tagged as u64] {
        h.update(&x.to_le_bytes());
    }
    h.update(root);
    h.update(excl);
    h.update(u32_bytes(parent));
    h.update(u32_bytes(end));
    h.update(u32_bytes(foff));
    h.update(u32_bytes(ooff));
    h.update(flags);
    h.update(folded);
    h.update(orig);
    let digest = h.finalize();
    let v = u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap());
    // Reserve 0 for legacy unhashed files.
    if v == 0 { 1 } else { v }
}

/// O(1) equality check against the existing file's 64-byte header hash + length.
fn same_header_hash(path: &Path, expected_len: u64, expected_hash: u64) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    if file.metadata().map(|m| m.len()).ok() != Some(expected_len) {
        return false;
    }
    let mut hdr = [0u8; HEADER];
    if file.read_exact(&mut hdr).is_err() || &hdr[..8] != MAGIC {
        return false;
    }
    u64::from_le_bytes(hdr[56..64].try_into().unwrap()) == expected_hash
}

fn u32_bytes(v: &[u32]) -> &[u8] {
    // SAFETY: u32 has no padding and any byte pattern is a valid u8; little-endian is
    // enforced above.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), std::mem::size_of_val(v)) }
}
