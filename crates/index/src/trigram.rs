//! Block-level 256-bit trigram bloom filter over `EFIDX` folded-name blocks.
//!
//! Each block covers `BLOCK_SIZE = 4096` entries and stores a compact 256-bit (`[u64; 4]`)
//! signature of all byte trigrams appearing inside that block's `folded` slice (~0.008 B/entry!).
//! For any ≥3-byte literal prefilter, checking a block takes ~2 ns and skips 95–99.9% of
//! `folded` pages before `memchr::memmem` ever touches RAM.

use rayon::prelude::*;

pub const BLOCK_SIZE: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Sig(pub [u64; 4]);

impl Sig {
    #[inline]
    fn set_trigram(&mut self, a: u8, b: u8, c: u8) {
        let h = trigram_hash(a, b, c);
        let bit1 = (h & 255) as usize;
        let bit2 = ((h >> 8) & 255) as usize;
        self.0[bit1 >> 6] |= 1u64 << (bit1 & 63);
        self.0[bit2 >> 6] |= 1u64 << (bit2 & 63);
    }

    #[inline]
    pub fn contains_all(&self, needle: &Sig) -> bool {
        (self.0[0] & needle.0[0]) == needle.0[0]
            && (self.0[1] & needle.0[1]) == needle.0[1]
            && (self.0[2] & needle.0[2]) == needle.0[2]
            && (self.0[3] & needle.0[3]) == needle.0[3]
    }
}

#[inline]
fn trigram_hash(a: u8, b: u8, c: u8) -> u32 {
    let x = (a as u32) | ((b as u32) << 8) | ((c as u32) << 16);
    x.wrapping_mul(0x9E37_79B1) >> 16
}

/// Build the query signature for a ≥3-byte folded literal needle.
pub fn needle_sig(needle: &[u8]) -> Option<Sig> {
    if needle.len() < 3 {
        return None;
    }
    let mut sig = Sig::default();
    for w in needle.windows(3) {
        sig.set_trigram(w[0], w[1], w[2]);
    }
    Some(sig)
}

/// Per-4096-entry trigram signatures for an entire `MappedIndex`.
#[derive(Debug)]
pub struct TrigramBlocks {
    sigs: Vec<Sig>,
}

impl TrigramBlocks {
    pub fn build(foff: &[u32], folded: &[u8]) -> Self {
        let n = foff.len().saturating_sub(1);
        let blocks = n.div_ceil(BLOCK_SIZE);
        let sigs: Vec<Sig> = (0..blocks)
            .into_par_iter()
            .map(|b| {
                let start_id = b * BLOCK_SIZE;
                let end_id = ((b + 1) * BLOCK_SIZE).min(n);
                let lo = foff[start_id] as usize;
                let hi = foff[end_id] as usize;
                let bytes = &folded[lo..hi];
                let mut sig = Sig::default();
                let mut i = 0;
                while i + 2 < bytes.len() {
                    let (x, y, z) = (bytes[i], bytes[i + 1], bytes[i + 2]);
                    if x == 0 {
                        i += 1;
                        continue;
                    }
                    if y == 0 {
                        i += 2;
                        continue;
                    }
                    if z == 0 {
                        i += 3;
                        continue;
                    }
                    sig.set_trigram(x, y, z);
                    i += 1;
                }
                sig
            })
            .collect();
        Self { sigs }
    }

    /// Serialize block signatures as little-endian bytes for persistence inside `EFIDX004`.
    pub fn write_to<W: std::io::Write>(&self, mut w: W) -> std::io::Result<()> {
        for s in &self.sigs {
            for word in s.0 {
                w.write_all(&word.to_le_bytes())?;
            }
        }
        Ok(())
    }

    /// Load precomputed block signatures directly from an `EFIDX004` mmap slice.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if !bytes.len().is_multiple_of(32) {
            return None;
        }
        let mut sigs = Vec::with_capacity(bytes.len() / 32);
        for chunk in bytes.chunks_exact(32) {
            sigs.push(Sig([
                u64::from_le_bytes(chunk[0..8].try_into().ok()?),
                u64::from_le_bytes(chunk[8..16].try_into().ok()?),
                u64::from_le_bytes(chunk[16..24].try_into().ok()?),
                u64::from_le_bytes(chunk[24..32].try_into().ok()?),
            ]));
        }
        Some(Self { sigs })
    }

    /// Number of bytes written by `write_to`.
    pub fn serialized_len(&self) -> usize {
        self.sigs.len() * 32
    }

    /// True if any 4096-entry block overlapping `[a, b)` could contain `needle`.
    pub fn range_may_match(&self, a: usize, b: usize, needle: &Sig) -> bool {
        if a >= b {
            return false;
        }
        let first_blk = a / BLOCK_SIZE;
        let last_blk = (b - 1) / BLOCK_SIZE;
        for blk in first_blk..=last_blk.min(self.sigs.len().saturating_sub(1)) {
            if self.sigs[blk].contains_all(needle) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_non_matching_blocks_and_never_false_negatives() {
        let mut folded = Vec::new();
        let mut foff = vec![0u32];
        for i in 0..8192 {
            let name = if i == 5000 { b"quarterly_report.pdf".as_slice() } else { b"alpha_beta.txt".as_slice() };
            folded.extend_from_slice(name);
            folded.push(0);
            foff.push(folded.len() as u32);
        }
        let tb = TrigramBlocks::build(&foff, &folded);
        let q = needle_sig(b"report").unwrap();
        assert!(!tb.range_may_match(0, 4096, &q));
        assert!(tb.range_may_match(4096, 8192, &q));
    }
}
