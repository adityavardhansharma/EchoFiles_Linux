//! Runtime hardware profiling for adaptive scaling across weak and high-end machines.
//!
//! Instead of compiling for a single CPU microarchitecture or hardcoding NVMe-only thread
//! counts, EchoFiles detects CPU cores, system RAM, runtime SIMD support, and per-device
//! storage class (NVMe/SSD vs rotational HDD vs remote/FUSE) at runtime.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Coarse RAM tier used to scale in-memory caches (thumbnails, folder columns, overlays).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemTier {
    /// <= 4 GiB total RAM (or unknown).
    Low,
    /// > 4 GiB and <= 12 GiB total RAM.
    Medium,
    /// > 12 GiB total RAM.
    High,
}

/// Snapshot of static host hardware capabilities, computed once per process.
#[derive(Clone, Copy, Debug)]
pub struct HostCaps {
    pub logical_cpus: usize,
    pub total_ram_bytes: u64,
    pub mem_tier: MemTier,
}

static HOST_CAPS: OnceLock<HostCaps> = OnceLock::new();

/// Static host CPU and memory capabilities (cached).
pub fn host() -> HostCaps {
    *HOST_CAPS.get_or_init(|| {
        let logical_cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).max(1);
        let total_ram_bytes = read_total_ram_bytes();
        let mem_tier = match total_ram_bytes {
            0..=4_500_000_000 => MemTier::Low,
            4_500_000_001..=13_000_000_000 => MemTier::Medium,
            _ => MemTier::High,
        };
        HostCaps { logical_cpus, total_ram_bytes, mem_tier }
    })
}

/// Logical CPU count (at least 1).
pub fn logical_cpus() -> usize {
    host().logical_cpus
}

/// Total physical RAM in bytes (0 if unreadable).
pub fn total_ram_bytes() -> u64 {
    host().total_ram_bytes
}

/// Coarse RAM budget tier.
pub fn mem_tier() -> MemTier {
    host().mem_tier
}

fn read_total_ram_bytes() -> u64 {
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kib = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                if kib > 0 {
                    return kib.saturating_mul(1024);
                }
            }
        }
    }
    // Fallback to POSIX sysconf if /proc/meminfo is unavailable.
    // SAFETY: sysconf has no preconditions.
    unsafe {
        let pages = libc::sysconf(libc::_SC_PHYS_PAGES);
        let page_size = libc::sysconf(libc::_SC_PAGESIZE);
        if pages > 0 && page_size > 0 {
            return (pages as u64).saturating_mul(page_size as u64);
        }
    }
    0
}

/// Highest SIMD instruction set available at runtime for custom fast paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SimdLevel {
    Scalar,
    Sse41,
    Avx2,
    Avx512,
    Neon,
}

static SIMD_LEVEL: OnceLock<SimdLevel> = OnceLock::new();

/// Runtime-detected SIMD capability (cached).
pub fn simd_level() -> SimdLevel {
    *SIMD_LEVEL.get_or_init(detect_simd_level)
}

fn detect_simd_level() -> SimdLevel {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx512f") && std::arch::is_x86_feature_detected!("avx512bw") {
            return SimdLevel::Avx512;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            return SimdLevel::Avx2;
        }
        if std::arch::is_x86_feature_detected!("sse4.1") {
            return SimdLevel::Sse41;
        }
        return SimdLevel::Scalar;
    }
    #[cfg(target_arch = "aarch64")]
    {
        SimdLevel::Neon
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    {
        SimdLevel::Scalar
    }
}

/// Coarse storage class for a filesystem mount, used to adapt I/O concurrency and ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageClass {
    /// Local non-rotational NVMe/SSD/tmpfs: high IOPS, benefits from parallel statx/copy.
    NvmeOrSsd,
    /// Spinning HDD (`queue/rotational == 1`): low random IOPS, prefers inode-sorted / low concurrency.
    RotationalHdd,
    /// Remote or userspace FUSE mount (SFTP, PhoneFS, GVfs, rclone, NFS, CIFS).
    RemoteFuse,
}

static STORAGE_CACHE: OnceLock<Mutex<HashMap<u64, StorageClass>>> = OnceLock::new();

/// Classify the storage backing `path`, cached by `st_dev`.
pub fn storage_class(path: &Path) -> StorageClass {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return StorageClass::NvmeOrSsd;
    };
    let dev = meta.dev();
    let cache = STORAGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&class) = guard.get(&dev)
    {
        return class;
    }
    let class = probe_storage_class(path, dev);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(dev, class);
    }
    class
}

fn probe_storage_class(path: &Path, dev: u64) -> StorageClass {
    if let Ok(st) = rustix::fs::statfs(path) {
        let magic = st.f_type as u32;
        // FUSE (0x65735546), NFS (0x6969), SMB/CIFS (0xFF534D42 / 0xFE534D42)
        if matches!(magic, 0x6573_5546 | 0x6969 | 0xFF53_4D42 | 0xFE53_4D42) {
            return StorageClass::RemoteFuse;
        }
        // tmpfs is pure RAM
        if magic == 0x0102_1994 {
            return StorageClass::NvmeOrSsd;
        }
    }
    if is_rotational_dev(dev) {
        StorageClass::RotationalHdd
    } else {
        StorageClass::NvmeOrSsd
    }
}

fn is_rotational_dev(dev: u64) -> bool {
    let major = libc::major(dev);
    let minor = libc::minor(dev);
    // Walk `/sys/dev/block/<maj>:<min>` (partition or whole disk) up to the queue/rotational file.
    let direct = format!("/sys/dev/block/{major}:{minor}/queue/rotational");
    if let Ok(s) = std::fs::read_to_string(&direct) {
        return s.trim() == "1";
    }
    let parent = format!("/sys/dev/block/{major}:{minor}/../queue/rotational");
    if let Ok(s) = std::fs::read_to_string(&parent) {
        return s.trim() == "1";
    }
    false
}

/// Recommended worker thread count for parallel `statx` on `class`.
pub fn stat_threads(class: StorageClass) -> usize {
    let cpus = logical_cpus();
    match class {
        StorageClass::NvmeOrSsd => cpus.clamp(1, 16),
        StorageClass::RotationalHdd => cpus.min(2).max(1),
        StorageClass::RemoteFuse => cpus.min(4).max(1),
    }
}

/// Recommended worker thread count for parallel small-file copies on `class`.
pub fn copy_threads(class: StorageClass) -> usize {
    let cpus = logical_cpus();
    match class {
        StorageClass::NvmeOrSsd => (cpus / 2).clamp(2, 8).min(cpus),
        StorageClass::RotationalHdd => 1,
        StorageClass::RemoteFuse => cpus.min(4).max(1),
    }
}

/// Recommended worker thread count for low-priority background indexing.
pub fn index_threads() -> usize {
    (logical_cpus() / 2).clamp(1, 4)
}

/// Recommended decoded RGBA thumbnail cache capacity (entries) scaled by host RAM tier.
pub fn thumb_cache_entries() -> usize {
    match mem_tier() {
        MemTier::Low => 128,
        MemTier::Medium => 256,
        MemTier::High => 512,
    }
}

/// Recommended `copy_file_range` chunk size scaled by host RAM tier.
pub fn copy_chunk_bytes() -> usize {
    match mem_tier() {
        MemTier::Low => 8 << 20,
        MemTier::Medium => 16 << 20,
        MemTier::High => 32 << 20,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_caps_are_sane() {
        let caps = host();
        assert!(caps.logical_cpus >= 1);
        assert!(stat_threads(StorageClass::NvmeOrSsd) >= 1);
        assert!(stat_threads(StorageClass::RotationalHdd) <= 2);
        assert_eq!(copy_threads(StorageClass::RotationalHdd), 1);
        assert!(index_threads() >= 1 && index_threads() <= 4);
        assert!(thumb_cache_entries() >= 128);
        assert!(copy_chunk_bytes() >= (8 << 20));
    }

    #[test]
    fn simd_level_detects_consistently() {
        assert_eq!(simd_level(), simd_level());
    }
}
