//! Binary `EchoFS` filesystem RPC protocol (`postcard`-encoded over EchoProto streams).
//!
//! Designed to replace SFTP's sequential 32 KiB SSH channel packets with direct stateless
//! positioned `pread`/`pwrite`, batched `ReadDirPlus` entries, and server-pushed
//! `FsInvalidate` notifications.

use serde::{Deserialize, Serialize};

/// Compact binary file metadata (no string-encoded mode/mtime/permissions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EchoAttr {
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub mode: u32,
    pub is_dir: bool,
    pub is_symlink: bool,
}

/// One entry returned by `ReadDirPlus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EchoDirEntry {
    pub name: String,
    pub attr: EchoAttr,
}

/// Filesystem capacity metrics (`statvfs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EchoStatFs {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub avail_bytes: u64,
    pub block_size: u32,
}

/// Request sent by the client to the EchoFS server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FsRequest {
    Stat { path: String, follow_symlinks: bool },
    ReadDirPlus { path: String, cursor: u32, limit: u32 },
    ReadRange { path: String, offset: u64, len: u32 },
    WriteRange { path: String, offset: u64, data: Vec<u8>, truncate: bool },
    Create { path: String, exclusive: bool },
    Mkdir { path: String },
    Rename { from: String, to: String, noreplace: bool },
    Unlink { path: String, is_dir: bool },
    Truncate { path: String, size: u64 },
    SetMtime { path: String, mtime_secs: i64, mtime_nanos: u32 },
    StatFs { path: String },
    /// Authenticate a newly established QUIC connection with the per-session bearer token
    /// exchanged over the mTLS control link (`kdeconnect.sftp`).
    Auth { token: String },
}

/// Response returned by the EchoFS server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FsResponse {
    Attr(EchoAttr),
    DirEntries { entries: Vec<EchoDirEntry>, next_cursor: Option<u32> },
    Data { data: Vec<u8>, eof: bool },
    Written(u32),
    StatFs(EchoStatFs),
    Ok,
    Err { errno: i32, message: String },
}

/// Server-pushed cache invalidation (from Android `FileObserver` or Linux `inotify`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsInvalidate {
    /// Relative paths under the shared root whose attributes/listings changed.
    pub paths: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Frame, FrameKind};

    #[test]
    fn echofs_rpc_roundtrip() {
        let req = FsRequest::ReadDirPlus { path: "DCIM/Camera".into(), cursor: 0, limit: 250 };
        let frame = Frame::encode_value(FrameKind::FsReq, 7, &req).unwrap();
        let back: FsRequest = frame.decode_value().unwrap();
        assert_eq!(back, req);

        let resp = FsResponse::DirEntries {
            entries: vec![EchoDirEntry {
                name: "IMG_001.jpg".into(),
                attr: EchoAttr {
                    size: 4_200_000,
                    mtime_secs: 1_700_000_000,
                    mtime_nanos: 123_456,
                    mode: 0o100644,
                    is_dir: false,
                    is_symlink: false,
                },
            }],
            next_cursor: Some(1),
        };
        let rframe = Frame::encode_value(FrameKind::FsResp, 7, &resp).unwrap();
        // Verify compact binary encoding: well under 64 bytes for a full entry!
        assert!(rframe.payload.len() < 64);
        let rback: FsResponse = rframe.decode_value().unwrap();
        assert_eq!(rback, resp);
    }
}
