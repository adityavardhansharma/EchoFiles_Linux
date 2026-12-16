//! Async `EchoFS` binary client over `quinn` QUIC 0-RTT bidi RPC streams (and `FrameMux`).

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use ef_echoproto::fs::{EchoAttr, EchoDirEntry, EchoStatFs, FsRequest, FsResponse};
use ef_echoproto::mux::FrameMux;
use ef_echoproto::quic;
use ef_echoproto::{Frame, FrameKind};
use quinn::{Connection, Endpoint};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const BULK_RPC_TIMEOUT: Duration = Duration::from_secs(20);

/// High-throughput `EchoFS` client backed directly by a `quinn::Connection`.
///
/// Every FUSE RPC runs on its own 0-RTT-capable QUIC bidi stream so directory reads,
/// parallel file transfers, and thumbnail fetches never head-of-line block each other.
pub struct EchoFsQuicClient {
    endpoint: Endpoint,
    conn: Connection,
}

impl EchoFsQuicClient {
    pub async fn connect(remote: SocketAddr, fingerprint: String, token: String) -> io::Result<Self> {
        let (endpoint, conn) = quic::connect_peer(remote, Some(fingerprint), None).await?;
        let client = Self { endpoint, conn };
        if !token.is_empty() {
            match client.rpc(&FsRequest::Auth { token }).await? {
                FsResponse::Ok => {}
                FsResponse::Err { errno, message } => {
                    client.close();
                    if errno == libc::EINVAL {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Update EchoConnect on your phone to match this EchoFiles version.",
                        ));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("EchoFS auth rejected (errno {errno}): {message}"),
                    ));
                }
                _ => {
                    client.close();
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS auth reply"));
                }
            }
        }
        Ok(client)
    }

    async fn rpc(&self, req: &FsRequest) -> io::Result<FsResponse> {
        self.rpc_with_timeout(req, RPC_TIMEOUT).await
    }

    async fn rpc_with_timeout(&self, req: &FsRequest, timeout: Duration) -> io::Result<FsResponse> {
        if self.conn.close_reason().is_some() {
            return Err(io::Error::from_raw_os_error(libc::ENOTCONN));
        }
        match quic::rpc_call_timeout(&self.conn, FrameKind::FsReq, req, timeout).await {
            Ok(resp) => Ok(resp),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
            Err(_) if self.conn.close_reason().is_some() => Err(io::Error::from_raw_os_error(libc::ENOTCONN)),
            Err(e) => Err(e),
        }
    }

    pub async fn stat(&self, path: &str, follow_symlinks: bool) -> io::Result<EchoAttr> {
        match self.rpc(&FsRequest::Stat { path: path.into(), follow_symlinks }).await? {
            FsResponse::Attr(a) => Ok(a),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn readdir_plus(&self, path: &str, cursor: u32, limit: u32) -> io::Result<(Vec<EchoDirEntry>, Option<u32>)> {
        match self.rpc_with_timeout(&FsRequest::ReadDirPlus { path: path.into(), cursor, limit }, BULK_RPC_TIMEOUT).await? {
            FsResponse::DirEntries { entries, next_cursor } => Ok((entries, next_cursor)),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn read_range(&self, path: &str, offset: u64, len: u32) -> io::Result<(Vec<u8>, bool)> {
        match self.rpc_with_timeout(&FsRequest::ReadRange { path: path.into(), offset, len }, BULK_RPC_TIMEOUT).await? {
            FsResponse::Data { data, eof } => Ok((data, eof)),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn write_range(&self, path: &str, offset: u64, data: Vec<u8>, truncate: bool) -> io::Result<u32> {
        match self.rpc_with_timeout(&FsRequest::WriteRange { path: path.into(), offset, data, truncate }, BULK_RPC_TIMEOUT).await? {
            FsResponse::Written(n) => Ok(n),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn create(&self, path: &str, exclusive: bool) -> io::Result<EchoAttr> {
        match self.rpc(&FsRequest::Create { path: path.into(), exclusive }).await? {
            FsResponse::Attr(a) => Ok(a),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn mkdir(&self, path: &str) -> io::Result<()> {
        match self.rpc(&FsRequest::Mkdir { path: path.into() }).await? {
            FsResponse::Ok => Ok(()),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn rename(&self, from: &str, to: &str, noreplace: bool) -> io::Result<()> {
        match self.rpc(&FsRequest::Rename { from: from.into(), to: to.into(), noreplace }).await? {
            FsResponse::Ok => Ok(()),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn unlink(&self, path: &str, is_dir: bool) -> io::Result<()> {
        match self.rpc(&FsRequest::Unlink { path: path.into(), is_dir }).await? {
            FsResponse::Ok => Ok(()),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn truncate(&self, path: &str, size: u64) -> io::Result<()> {
        match self.rpc(&FsRequest::Truncate { path: path.into(), size }).await? {
            FsResponse::Ok => Ok(()),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn set_mtime(&self, path: &str, mtime_secs: i64, mtime_nanos: u32) -> io::Result<()> {
        match self.rpc(&FsRequest::SetMtime { path: path.into(), mtime_secs, mtime_nanos }).await? {
            FsResponse::Ok => Ok(()),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn statfs(&self, path: &str) -> io::Result<EchoStatFs> {
        match self.rpc(&FsRequest::StatFs { path: path.into() }).await? {
            FsResponse::StatFs(s) => Ok(s),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.conn.close_reason().is_none()
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"unmount");
        self.endpoint.close(0u32.into(), b"unmount");
    }
}

/// Framed `EchoFS` client over an in-process or stream-based `FrameMux` (for tests & USB streams).
#[derive(Clone)]
pub struct EchoFsClient {
    mux: FrameMux,
}

impl EchoFsClient {
    pub fn new(mux: FrameMux) -> Self {
        Self { mux }
    }

    async fn rpc(&self, req: &FsRequest) -> io::Result<FsResponse> {
        self.rpc_with_timeout(req, RPC_TIMEOUT).await
    }

    async fn rpc_with_timeout(&self, req: &FsRequest, timeout: Duration) -> io::Result<FsResponse> {
        let encoded = Frame::encode_value(FrameKind::FsReq, 0, req)?;
        let reply = match tokio::time::timeout(timeout, self.mux.call(FrameKind::FsReq, encoded.payload)).await {
            Ok(r) => r?,
            Err(_) => return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
        };
        reply.decode_value()
    }

    pub async fn stat(&self, path: &str, follow_symlinks: bool) -> io::Result<EchoAttr> {
        match self.rpc(&FsRequest::Stat { path: path.into(), follow_symlinks }).await? {
            FsResponse::Attr(a) => Ok(a),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn readdir_plus(&self, path: &str, cursor: u32, limit: u32) -> io::Result<(Vec<EchoDirEntry>, Option<u32>)> {
        match self.rpc_with_timeout(&FsRequest::ReadDirPlus { path: path.into(), cursor, limit }, BULK_RPC_TIMEOUT).await? {
            FsResponse::DirEntries { entries, next_cursor } => Ok((entries, next_cursor)),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn read_range(&self, path: &str, offset: u64, len: u32) -> io::Result<(Vec<u8>, bool)> {
        match self.rpc_with_timeout(&FsRequest::ReadRange { path: path.into(), offset, len }, BULK_RPC_TIMEOUT).await? {
            FsResponse::Data { data, eof } => Ok((data, eof)),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn write_range(&self, path: &str, offset: u64, data: Vec<u8>, truncate: bool) -> io::Result<u32> {
        match self.rpc_with_timeout(&FsRequest::WriteRange { path: path.into(), offset, data, truncate }, BULK_RPC_TIMEOUT).await? {
            FsResponse::Written(n) => Ok(n),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn statfs(&self, path: &str) -> io::Result<EchoStatFs> {
        match self.rpc(&FsRequest::StatFs { path: path.into() }).await? {
            FsResponse::StatFs(s) => Ok(s),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }
}
