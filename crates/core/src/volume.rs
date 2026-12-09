//! Filesystem facts for the status bar and drive list: type, free and total space.

use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsInfo {
    /// `btrfs`, `ntfs3`, `ext4`, …
    pub fs_type: &'static str,
    pub free: u64,
    pub total: u64,
    /// Mounted read-only.
    pub read_only: bool,
}

impl FsInfo {
    pub fn used_fraction(&self) -> f32 {
        if self.total == 0 { 0.0 } else { 1.0 - self.free as f32 / self.total as f32 }
    }
}

/// One `statfs` call; cheap enough for every navigation.
pub fn fs_info(path: &Path) -> Option<FsInfo> {
    let st = rustix::fs::statfs(path).ok()?;
    let block = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
    let mut fs_type = fs_name(st.f_type as i64);
    if fs_type == "fuse" && is_fuseblk_mount(path) {
        fs_type = "fuseblk";
    }
    Some(FsInfo {
        fs_type,
        free: (st.f_bavail as u64).saturating_mul(block),
        total: (st.f_blocks as u64).saturating_mul(block),
        read_only: (st.f_flags as u64) & 1 != 0, // ST_RDONLY
    })
}

fn is_fuseblk_mount(path: &Path) -> bool {
    let p = path.to_string_lossy();
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else { return false };
    let mut best_len = 0usize;
    let mut best_fuseblk = false;
    for line in info.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let Some(mp) = left.split_whitespace().nth(4) else { continue };
        let Some(fstype) = right.split_whitespace().next() else { continue };
        if (p == mp || (mp == "/" && p.starts_with('/')) || (p.starts_with(mp) && p.as_bytes().get(mp.len()) == Some(&b'/')))
            && mp.len() >= best_len
        {
            best_len = mp.len();
            best_fuseblk = fstype == "fuseblk";
        }
    }
    best_fuseblk
}

fn fs_name(magic: i64) -> &'static str {
    match magic as u32 {
        0x9123_683E => "btrfs",
        0xEF53 => "ext4",
        0x5846_5342 => "xfs",
        0x7366_746E => "ntfs3",
        0x5346_544E => "ntfs",
        0x6573_5546 => "fuse",
        0x4d44 => "vfat",
        0x2011_BAB0 => "exfat",
        0x0102_1994 => "tmpfs",
        0xF15F => "ecryptfs",
        0x6969 => "nfs",
        0xFF53_4D42 | 0xFE53_4D42 => "cifs",
        0x794C_7630 => "overlay",
        0x9FA0 => "proc",
        0x2FC1_2FC1 => "zfs",
        0xF2F5_2010 => "f2fs",
        _ => "unknown",
    }
}
