//! LSM-style Tombstone Bitset + Live Delta Overlay over an immutable [`MappedIndex`].
//!
//! Instead of loading a 50 MB index onto the heap, running an O(N) `Vec::splice`, and
//! rewriting + fsyncing the entire file on every watched change, live updates record:
//! 1. Tombstone bits for removed/replaced base IDs (1 bit per base entry).
//! 2. Compact live delta entries for created/modified/moved paths.
//!
//! Compaction into a new atomic `.efidx` only runs lazily once the dirty ratio exceeds 5%
//! (or on explicit rebuild / shutdown).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{Kind, MappedIndex, fold};

/// One live entry added or updated after the base `MappedIndex` snapshot.
#[derive(Clone, Debug)]
pub struct DeltaEntry {
    pub path: PathBuf,
    pub name: Vec<u8>,
    pub folded: Vec<u8>,
    pub kind: Kind,
    pub hidden: bool,
}

/// Immutable mmap base + O(1) tombstone bitset + live delta overlay.
pub struct LiveOverlay {
    base: Arc<MappedIndex>,
    tombstones: Vec<u64>,
    tombstone_count: usize,
    /// Relative or absolute path → latest live entry (`None` = deleted).
    delta: HashMap<PathBuf, Option<DeltaEntry>>,
}

impl LiveOverlay {
    pub fn new(base: Arc<MappedIndex>) -> Self {
        let words = base.len().div_ceil(64);
        Self { base, tombstones: vec![0u64; words], tombstone_count: 0, delta: HashMap::new() }
    }

    pub fn base(&self) -> &Arc<MappedIndex> {
        &self.base
    }

    /// True if base entry `id` has been tombstoned by a live delete or replacement.
    #[inline]
    pub fn is_tombstoned(&self, id: u32) -> bool {
        let i = id as usize;
        self.tombstones.get(i / 64).is_some_and(|w| w & (1u64 << (i % 64)) != 0)
    }

    fn mark_tombstone(&mut self, id: u32) {
        let i = id as usize;
        if let Some(w) = self.tombstones.get_mut(i / 64) {
            let bit = 1u64 << (i % 64);
            if *w & bit == 0 {
                *w |= bit;
                self.tombstone_count += 1;
            }
        }
    }

    /// Tombstone an entry (and its entire subtree if it is a directory in the base index).
    pub fn remove_path(&mut self, path: &Path) {
        if let Some(id) = self.base.lookup(path) {
            let end = self.base.view().end[id as usize];
            for k in id..end {
                self.mark_tombstone(k);
            }
        }
        // Drop any prior delta entries inside this path as well.
        self.delta.retain(|p, _| !p.starts_with(path));
        self.delta.insert(path.to_path_buf(), None);
    }

    /// Record a created or updated entry in O(1).
    pub fn upsert_path(&mut self, path: PathBuf, kind: Kind) {
        if let Some(id) = self.base.lookup(&path) {
            self.mark_tombstone(id);
        }
        let name = path.file_name().map(|n| n.as_encoded_bytes().to_vec()).unwrap_or_default();
        let mut folded = Vec::with_capacity(name.len());
        fold::fold_into(&name, &mut folded);
        let hidden = name.first() == Some(&b'.');
        self.delta.insert(path.clone(), Some(DeltaEntry { path, name, folded, kind, hidden }));
    }

    /// Live added/updated entries not present in the base snapshot.
    pub fn live_entries(&self) -> impl Iterator<Item = &DeltaEntry> {
        self.delta.values().filter_map(|v| v.as_ref())
    }

    /// Total dirty entries (tombstones + delta writes).
    pub fn dirty_count(&self) -> usize {
        self.tombstone_count + self.delta.len()
    }

    /// True once dirty entries exceed 5% of the base index (or >= 5,000 entries),
    /// signalling that an asynchronous background compaction is worthwhile.
    pub fn should_compact(&self) -> bool {
        let dirty = self.dirty_count();
        dirty >= 5_000 || (self.base.len() > 0 && dirty * 20 >= self.base.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Index;

    #[test]
    fn tombstone_and_delta_avoid_splice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("beta.txt"), b"b").unwrap();
        let idx = Index::build(dir.path()).unwrap();
        let file = dir.path().join("test.efidx");
        idx.save(&file).unwrap();
        let mapped = Arc::new(MappedIndex::open(&file).unwrap());
        let alpha_id = mapped.lookup(&dir.path().join("alpha.txt")).unwrap();
        let mut ov = LiveOverlay::new(mapped);
        assert!(!ov.is_tombstoned(alpha_id));
        ov.remove_path(&dir.path().join("alpha.txt"));
        assert!(ov.is_tombstoned(alpha_id));
        ov.upsert_path(dir.path().join("gamma.rs"), Kind::File);
        assert_eq!(ov.live_entries().count(), 1);
    }
}
