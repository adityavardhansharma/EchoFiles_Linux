//! Sort keys and order permutations (build plan §2.3).
//!
//! A sort never moves entries: it produces a `Vec<u32>` permutation over a [`Listing`].
//! Name keys are computed once — casefolded, with digit runs encoded so `file2 < file10`,
//! the order Windows Explorer uses.

use std::cmp::Ordering;

use rayon::prelude::*;

use crate::listing::Listing;

/// Above this many entries the sort runs on the rayon pool.
const PARALLEL_SORT_MIN: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortBy {
    Name,
    Size,
    Modified,
    Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortSpec {
    pub by: SortBy,
    pub descending: bool,
    pub folders_first: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self { by: SortBy::Name, descending: false, folders_first: true }
    }
}

/// Natural-order name keys for a whole listing, stored in one arena.
#[derive(Clone, Debug)]
pub struct NameKeys {
    bytes: Vec<u8>,
    off: Vec<u32>,
}

impl NameKeys {
    pub fn build(listing: &Listing) -> Self {
        const CHUNK: usize = 4096;
        let n = listing.len();
        // Fast sequential path for small/medium folders: single allocation, zero rayon overhead.
        if n < CHUNK * 2 {
            let mut bytes = Vec::with_capacity(n * 20);
            let mut off = Vec::with_capacity(n + 1);
            off.push(0);
            for i in 0..n {
                push_key(&mut bytes, listing.name_bytes(i));
                off.push(bytes.len() as u32);
            }
            return Self { bytes, off };
        }
        // Build per-chunk arenas in parallel directly over chunk indices (no `(0..n).collect()`).
        let num_chunks = n.div_ceil(CHUNK);
        let parts: Vec<(Vec<u8>, Vec<u32>)> = (0..num_chunks)
            .into_par_iter()
            .map(|c| {
                let start = c * CHUNK;
                let end = (start + CHUNK).min(n);
                let len = end - start;
                let mut bytes = Vec::with_capacity(len * 20);
                let mut ends = Vec::with_capacity(len);
                for i in start..end {
                    push_key(&mut bytes, listing.name_bytes(i));
                    ends.push(bytes.len() as u32);
                }
                (bytes, ends)
            })
            .collect();
        let total: usize = parts.iter().map(|p| p.0.len()).sum();
        let mut bytes = Vec::with_capacity(total);
        let mut off = Vec::with_capacity(n + 1);
        off.push(0);
        for (b, ends) in parts {
            let base = bytes.len() as u32;
            bytes.extend_from_slice(&b);
            off.extend(ends.into_iter().map(|e| base + e));
        }
        Self { bytes, off }
    }

    pub fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.off[i] as usize..self.off[i + 1] as usize]
    }

    /// Append a single key for a newly inserted listing entry.
    pub fn push_one(&mut self, name: &[u8]) {
        if self.off.is_empty() {
            self.off.push(0);
        }
        push_key(&mut self.bytes, name);
        self.off.push(self.bytes.len() as u32);
    }

    /// First 8 key bytes packed big-endian: comparing prefixes orders like comparing keys,
    /// except on ties.
    fn prefix(&self, i: usize) -> u64 {
        let k = self.get(i);
        let mut buf = [0u8; 8];
        let m = k.len().min(8);
        buf[..m].copy_from_slice(&k[..m]);
        u64::from_be_bytes(buf)
    }
}

/// Append the natural sort key for `name` to `out`.
///
/// Letters are casefolded (runtime-dispatched AVX2 fast path for ASCII non-digit runs;
/// full Unicode lowercase for non-ASCII UTF-8). A run of digits becomes `0x1F, len, digits…`
/// with leading zeros stripped, so shorter numbers sort first and runs sort before letters.
pub fn push_key(out: &mut Vec<u8>, name: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if name.len() >= 16 && crate::hw::simd_level() >= crate::hw::SimdLevel::Avx2 {
        // SAFETY: `simd_level() >= Avx2` checked at runtime.
        if unsafe { try_push_ascii_nodigit_avx2(out, name) } {
            return;
        }
    }
    push_key_scalar(out, name);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn try_push_ascii_nodigit_avx2(out: &mut Vec<u8>, name: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let n = name.len();
    // Quick scan: if any byte is non-ASCII (>= 0x80) or an ASCII digit ('0'..='9'), fall back.
    let mut i = 0;
    let v_zero = _mm256_set1_epi8(b'0' as i8);
    let v_nine = _mm256_set1_epi8(b'9' as i8);
    let v_a = _mm256_set1_epi8(b'A' as i8);
    let v_z = _mm256_set1_epi8(b'Z' as i8);
    let v_case = _mm256_set1_epi8(0x20);
    let orig_len = out.len();
    out.reserve(n);
    while i + 32 <= n {
        let v = unsafe { _mm256_loadu_si256(name.as_ptr().add(i).cast()) };
        if _mm256_movemask_epi8(v) != 0 {
            out.truncate(orig_len);
            return false;
        }
        let ge0 = _mm256_cmpgt_epi8(v, _mm256_sub_epi8(v_zero, _mm256_set1_epi8(1)));
        let le9 = _mm256_cmpgt_epi8(_mm256_add_epi8(v_nine, _mm256_set1_epi8(1)), v);
        if _mm256_movemask_epi8(_mm256_and_si256(ge0, le9)) != 0 {
            out.truncate(orig_len);
            return false;
        }
        let ge_a = _mm256_cmpgt_epi8(v, _mm256_sub_epi8(v_a, _mm256_set1_epi8(1)));
        let le_z = _mm256_cmpgt_epi8(_mm256_add_epi8(v_z, _mm256_set1_epi8(1)), v);
        let is_upper = _mm256_and_si256(ge_a, le_z);
        let lowered = _mm256_or_si256(v, _mm256_and_si256(is_upper, v_case));
        let mut tmp = [0u8; 32];
        unsafe { _mm256_storeu_si256(tmp.as_mut_ptr().cast(), lowered) };
        out.extend_from_slice(&tmp);
        i += 32;
    }
    for &b in &name[i..] {
        if !b.is_ascii() || b.is_ascii_digit() {
            out.truncate(orig_len);
            return false;
        }
        out.push(b.to_ascii_lowercase());
    }
    true
}

fn push_key_scalar(out: &mut Vec<u8>, name: &[u8]) {
    let mut i = 0;
    while i < name.len() {
        let b = name[i];
        if b.is_ascii_digit() {
            let start = i;
            while i < name.len() && name[i].is_ascii_digit() {
                i += 1;
            }
            let digits = &name[start..i];
            let trimmed = match digits.iter().position(|&d| d != b'0') {
                Some(p) => &digits[p..],
                None => &digits[digits.len() - 1..],
            };
            out.push(0x1F);
            out.push(trimmed.len().min(255) as u8);
            out.extend_from_slice(trimmed);
        } else if b.is_ascii() {
            out.push(b.to_ascii_lowercase());
            i += 1;
        } else {
            // Lowercase the next UTF-8 character; invalid bytes pass through unchanged.
            let rest = &name[i..];
            let len = utf8_len(b).min(rest.len());
            match std::str::from_utf8(&rest[..len]) {
                Ok(s) => {
                    for c in s.chars().flat_map(char::to_lowercase) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                    }
                    i += len;
                }
                Err(_) => {
                    out.push(b);
                    i += 1;
                }
            }
        }
    }
}

fn utf8_len(b: u8) -> usize {
    match b {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// Order of entries under `spec`, optionally skipping hidden files (and tombstones).
pub fn order(listing: &Listing, keys: &NameKeys, spec: SortSpec, show_hidden: bool) -> Vec<u32> {
    let visible = |i: usize| !listing.is_deleted(i) && (show_hidden || !listing.is_hidden(i));
    if spec.by == SortBy::Name {
        // Partition `[folders | files]` up front so every item keeps the full 64-bit name
        // prefix (no `>> 1` LSB truncation) and descending needs no post-sort scan.
        let mut folders: Vec<(u64, u32)> = Vec::new();
        let mut files: Vec<(u64, u32)> = Vec::with_capacity(listing.len());
        for i in 0..listing.len() {
            if !visible(i) {
                continue;
            }
            let pair = (keys.prefix(i), i as u32);
            if spec.folders_first && listing.is_folderish(i) {
                folders.push(pair);
            } else {
                files.push(pair);
            }
        }
        let sort_part = |v: &mut Vec<(u64, u32)>| {
            let cmp = |a: &(u64, u32), b: &(u64, u32)| {
                let ord = a.0.cmp(&b.0).then_with(|| {
                    let (x, y) = (a.1 as usize, b.1 as usize);
                    keys.get(x).cmp(keys.get(y)).then_with(|| listing.name_bytes(x).cmp(listing.name_bytes(y)))
                });
                if spec.descending { ord.reverse() } else { ord }
            };
            if v.len() >= PARALLEL_SORT_MIN {
                v.par_sort_unstable_by(cmp);
            } else {
                v.sort_unstable_by(cmp);
            }
        };
        sort_part(&mut folders);
        sort_part(&mut files);
        let mut out = Vec::with_capacity(folders.len() + files.len());
        out.extend(folders.into_iter().map(|(_, i)| i));
        out.extend(files.into_iter().map(|(_, i)| i));
        return out;
    }
    // Cache-local packed `(primary_u64, idx)` fast path for Size, Modified, and Kind:
    // eliminates random SoA cache misses during comparisons and fixes Kind case-sensitivity.
    let mut folders: Vec<(u64, u32)> = Vec::new();
    let mut files: Vec<(u64, u32)> = Vec::with_capacity(listing.len());
    for i in 0..listing.len() {
        if !visible(i) {
            continue;
        }
        let dir = listing.is_folderish(i);
        let key = match spec.by {
            SortBy::Name => keys.prefix(i),
            SortBy::Size => {
                if spec.folders_first && dir {
                    keys.prefix(i)
                } else if dir {
                    0
                } else {
                    listing.size[i]
                }
            }
            SortBy::Modified => (listing.mtime[i] as u64) ^ (1u64 << 63),
            SortBy::Kind => ext_prefix(listing.name_bytes(i)),
        };
        if spec.folders_first && dir {
            folders.push((key, i as u32));
        } else {
            files.push((key, i as u32));
        }
    }
    let sort_folders_as_name = spec.by == SortBy::Size && spec.folders_first;
    let sort_vec = |v: &mut Vec<(u64, u32)>, as_name: bool| {
        let cmp = |a: &(u64, u32), b: &(u64, u32)| {
            let (x, y) = (a.1 as usize, b.1 as usize);
            if as_name {
                return a.0.cmp(&b.0).then_with(|| keys.get(x).cmp(keys.get(y)).then_with(|| listing.name_bytes(x).cmp(listing.name_bytes(y))));
            }
            let ord = a.0.cmp(&b.0).then_with(|| {
                let primary_tie = if spec.by == SortBy::Kind {
                    cmp_ext_ci(extension(listing.name_bytes(x)), extension(listing.name_bytes(y)))
                } else {
                    Ordering::Equal
                };
                primary_tie.then_with(|| keys.get(x).cmp(keys.get(y))).then_with(|| listing.name_bytes(x).cmp(listing.name_bytes(y)))
            });
            if spec.descending { ord.reverse() } else { ord }
        };
        if v.len() >= PARALLEL_SORT_MIN {
            v.par_sort_unstable_by(cmp);
        } else {
            v.sort_unstable_by(cmp);
        }
    };
    sort_vec(&mut folders, sort_folders_as_name);
    sort_vec(&mut files, false);
    let mut out = Vec::with_capacity(folders.len() + files.len());
    out.extend(folders.into_iter().map(|(_, i)| i));
    out.extend(files.into_iter().map(|(_, i)| i));
    out
}

fn ext_prefix(name: &[u8]) -> u64 {
    let ext = extension(name);
    let mut buf = [0u8; 8];
    for (dst, &b) in buf.iter_mut().zip(ext.iter()) {
        *dst = b.to_ascii_lowercase();
    }
    u64::from_be_bytes(buf)
}

fn cmp_ext_ci(a: &[u8], b: &[u8]) -> Ordering {
    for (&x, &y) in a.iter().zip(b.iter()) {
        let o = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
        if o != Ordering::Equal {
            return o;
        }
    }
    a.len().cmp(&b.len())
}

/// Compare two entries under `spec` (used for incremental binary insertion into `order`).
pub fn compare_entries(l: &Listing, keys: &NameKeys, spec: SortSpec, a: usize, b: usize) -> Ordering {
    if spec.by == SortBy::Name {
        if spec.folders_first {
            let (da, db) = (l.is_folderish(a), l.is_folderish(b));
            if da != db {
                return db.cmp(&da);
            }
        }
        let ord = keys.get(a).cmp(keys.get(b)).then_with(|| l.name_bytes(a).cmp(l.name_bytes(b)));
        return if spec.descending { ord.reverse() } else { ord };
    }
    compare(l, keys, spec, a, b)
}

fn compare(l: &Listing, keys: &NameKeys, spec: SortSpec, a: usize, b: usize) -> Ordering {
    if spec.folders_first {
        let (da, db) = (l.is_folderish(a), l.is_folderish(b));
        if da != db {
            return db.cmp(&da);
        }
    }
    // A folder's st_size is its directory block, not its contents (the list shows "—"), so
    // sorting by size keeps grouped folders in name order. Mixed with files, a folder counts
    // as size 0 so the order stays transitive.
    let dir_a = l.is_folderish(a);
    let dir_b = l.is_folderish(b);
    if spec.by == SortBy::Size && spec.folders_first && dir_a && dir_b {
        return keys.get(a).cmp(keys.get(b)).then_with(|| l.name_bytes(a).cmp(l.name_bytes(b)));
    }
    let size = |i: usize, dir: bool| if dir { 0 } else { l.size[i] };
    let primary = match spec.by {
        SortBy::Name => Ordering::Equal,
        SortBy::Size => size(a, dir_a).cmp(&size(b, dir_b)),
        SortBy::Modified => l.mtime[a].cmp(&l.mtime[b]),
        SortBy::Kind => cmp_ext_ci(extension(l.name_bytes(a)), extension(l.name_bytes(b))),
    };
    let ord = primary.then_with(|| keys.get(a).cmp(keys.get(b))).then_with(|| l.name_bytes(a).cmp(l.name_bytes(b)));
    if spec.descending { ord.reverse() } else { ord }
}

fn extension(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&c| c == b'.') {
        Some(p) if p > 0 => &name[p + 1..],
        _ => b"",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> Vec<u8> {
        let mut v = Vec::new();
        push_key(&mut v, s.as_bytes());
        v
    }

    #[test]
    fn natural_order() {
        let mut names = vec!["file10.txt", "File2.txt", "file1.txt", "file02b", "Äpfel", "apple", "zeta"];
        names.sort_by_key(|n| key(n));
        assert_eq!(names, ["apple", "file1.txt", "File2.txt", "file02b", "file10.txt", "zeta", "Äpfel"]);
    }

    #[test]
    fn size_order_is_transitive_with_folders_mixed_in() {
        let dir = std::env::temp_dir().join(format!("ef-sort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("m"), b"").unwrap();
        let mut l = crate::listing::list(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        // Folder block sizes that used to give a < b, b < m, m < a.
        for i in 0..l.len() {
            l.size[i] = match l.name_bytes(i) {
                b"a" => 8192,
                b"b" => 4096,
                _ => 6144,
            };
        }
        let keys = NameKeys::build(&l);
        for folders_first in [false, true] {
            for descending in [false, true] {
                let spec = SortSpec { by: SortBy::Size, descending, folders_first };
                let n = l.len();
                for x in 0..n {
                    for y in 0..n {
                        for z in 0..n {
                            if compare(&l, &keys, spec, x, y).is_le() && compare(&l, &keys, spec, y, z).is_le() {
                                assert!(compare(&l, &keys, spec, x, z).is_le(), "{spec:?}: {x} {y} {z}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn leading_zeros_tie() {
        assert_eq!(key("img002"), key("IMG2"));
    }
}
