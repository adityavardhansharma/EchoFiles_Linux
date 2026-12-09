//! Locations independent of where things are mounted (build plan §1). v0.1 only has local
//! paths; the phone backend (v0.3+) adds a remote variant without touching callers.

use std::path::{Path, PathBuf};

/// Stable identity of a volume. Mount paths move (duplicate labels mount as `AVS` or `AVS1`
/// depending on order), so caches and bookmarks key on this instead.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VolumeId {
    /// The Linux root filesystem and everything that isn't a known volume.
    LinuxRoot,
    /// A partition, by filesystem UUID.
    Uuid(String),
    /// A Google Drive account, by EchoFiles' account ID (never its mount path or email).
    Cloud(String),
    /// A paired phone, by EchoConnect device ID.
    Phone(String),
}

/// Static-dispatch filesystem backend classification (zero `dyn Trait` vtable overhead).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FsBackend {
    Local,
    Cloud { account: String },
    EchoFs { device: String },
}

/// Optimal transfer strategy chosen by comparing source and destination backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferStrategy {
    /// Same local filesystem or FUSE mount: O(1) rename or server-side move.
    SameBackendFastPath,
    /// Same cloud account: use rclone RC `operations/copyfile` / `operations/movefile` (zero download/upload).
    CloudServerSide,
    /// Same paired phone over EchoFS: direct on-device rename/copy.
    EchoFsServerSide,
    /// Cross-backend transfer: stream through local I/O pipeline.
    StreamCopy,
}

/// Classify the fastest transfer strategy between `src` and `dst`.
pub fn plan_transfer(src: &FsBackend, dst: &FsBackend) -> TransferStrategy {
    match (src, dst) {
        (FsBackend::Local, FsBackend::Local) => TransferStrategy::SameBackendFastPath,
        (FsBackend::Cloud { account: a }, FsBackend::Cloud { account: b }) if a == b => TransferStrategy::CloudServerSide,
        (FsBackend::EchoFs { device: a }, FsBackend::EchoFs { device: b }) if a == b => TransferStrategy::EchoFsServerSide,
        _ => TransferStrategy::StreamCopy,
    }
}

/// Classify a filesystem path against known cloud and phone mount prefixes.
pub fn classify_path(path: &Path, cloud_mounts: &[(String, PathBuf)], phone_mounts: &[(String, PathBuf)]) -> FsBackend {
    for (account, root) in cloud_mounts {
        if path.starts_with(root) {
            return FsBackend::Cloud { account: account.clone() };
        }
    }
    for (device, root) in phone_mounts {
        if path.starts_with(root) {
            return FsBackend::EchoFs { device: device.clone() };
        }
    }
    FsBackend::Local
}

/// A place the file manager can show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Location {
    Local(PathBuf),
    Cloud { account: String, path: String },
    Phone { device: String, path: String },
}

impl Location {
    pub fn local_path(&self) -> Option<&std::path::Path> {
        match self {
            Location::Local(p) => Some(p),
            Location::Cloud { .. } | Location::Phone { .. } => None,
        }
    }

    pub fn backend(&self) -> FsBackend {
        match self {
            Location::Local(_) => FsBackend::Local,
            Location::Cloud { account, .. } => FsBackend::Cloud { account: account.clone() },
            Location::Phone { device, .. } => FsBackend::EchoFs { device: device.clone() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_server_side_fast_paths() {
        let clouds = vec![("acct1".into(), PathBuf::from("/run/user/1000/echofiles/drive/acct1"))];
        let phones = vec![("s24".into(), PathBuf::from("/run/user/1000/echofiles/S24"))];
        let c1 = classify_path(Path::new("/run/user/1000/echofiles/drive/acct1/a.pdf"), &clouds, &phones);
        let c2 = classify_path(Path::new("/run/user/1000/echofiles/drive/acct1/sub/b.pdf"), &clouds, &phones);
        let p1 = classify_path(Path::new("/run/user/1000/echofiles/S24/DCIM/1.jpg"), &clouds, &phones);
        let p2 = classify_path(Path::new("/run/user/1000/echofiles/S24/Download/1.jpg"), &clouds, &phones);
        let l1 = classify_path(Path::new("/home/user/a.txt"), &clouds, &phones);

        assert_eq!(plan_transfer(&c1, &c2), TransferStrategy::CloudServerSide);
        assert_eq!(plan_transfer(&p1, &p2), TransferStrategy::EchoFsServerSide);
        assert_eq!(plan_transfer(&c1, &l1), TransferStrategy::StreamCopy);
        assert_eq!(plan_transfer(&l1, &l1), TransferStrategy::SameBackendFastPath);
    }
}

#[cfg(test)]
mod edge_tests {
    use super::*;

    #[test]
    fn different_accounts_and_devices_stream() {
        let a = FsBackend::Cloud { account: "a".into() };
        let b = FsBackend::Cloud { account: "b".into() };
        let p = FsBackend::EchoFs { device: "s24".into() };
        let q = FsBackend::EchoFs { device: "pixel".into() };
        assert_eq!(plan_transfer(&a, &b), TransferStrategy::StreamCopy);
        assert_eq!(plan_transfer(&p, &q), TransferStrategy::StreamCopy);
        assert_eq!(plan_transfer(&a, &p), TransferStrategy::StreamCopy);
        assert_eq!(plan_transfer(&FsBackend::Local, &p), TransferStrategy::StreamCopy);
    }

    #[test]
    fn prefix_match_is_by_component_not_string() {
        let clouds = vec![("acct".into(), PathBuf::from("/mnt/drive"))];
        // `/mnt/drive2` shares a string prefix with `/mnt/drive` but isn't under it.
        assert_eq!(classify_path(Path::new("/mnt/drive2/x"), &clouds, &[]), FsBackend::Local);
        assert_eq!(classify_path(Path::new("/mnt/drive"), &clouds, &[]), FsBackend::Cloud { account: "acct".into() });
    }

    #[test]
    fn location_backend_matches_variant() {
        assert_eq!(Location::Local("/x".into()).backend(), FsBackend::Local);
        assert_eq!(Location::Phone { device: "d".into(), path: "/".into() }.backend(), FsBackend::EchoFs { device: "d".into() });
        assert!(Location::Cloud { account: "a".into(), path: "/".into() }.local_path().is_none());
    }
}
