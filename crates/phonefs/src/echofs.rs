//! Async `EchoFS` binary client over `ef_echoproto::FrameMux`.

use std::io;

use ef_echoproto::fs::{EchoAttr, EchoDirEntry, EchoStatFs, FsRequest, FsResponse};
use ef_echoproto::mux::FrameMux;
use ef_echoproto::{Frame, FrameKind};

#[derive(Clone)]
pub struct EchoFsClient {
    mux: FrameMux,
}

impl EchoFsClient {
    pub fn new(mux: FrameMux) -> Self {
        Self { mux }
    }

    async fn rpc(&self, req: &FsRequest) -> io::Result<FsResponse> {
        let encoded = Frame::encode_value(FrameKind::FsReq, 0, req)?;
        let reply = self.mux.call(FrameKind::FsReq, encoded.payload).await?;
        reply.decode_value()
    }

    pub async fn stat(&self, path: &str, follow_symlinks: bool) -> io::Result<EchoAttr> {
        match self.rpc(&FsRequest::Stat { path: path.into(), follow_symlinks }).await? {
            FsResponse::Attr(a) => Ok(a),
            FsResponse::Err { errno, message } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO }).with_fallback(message)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn readdir_plus(&self, path: &str, cursor: u32, limit: u32) -> io::Result<(Vec<EchoDirEntry>, Option<u32>)> {
        match self.rpc(&FsRequest::ReadDirPlus { path: path.into(), cursor, limit }).await? {
            FsResponse::DirEntries { entries, next_cursor } => Ok((entries, next_cursor)),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn read_range(&self, path: &str, offset: u64, len: u32) -> io::Result<(Vec<u8>, bool)> {
        match self.rpc(&FsRequest::ReadRange { path: path.into(), offset, len }).await? {
            FsResponse::Data { data, eof } => Ok((data, eof)),
            FsResponse::Err { errno, .. } => Err(io::Error::from_raw_os_error(if errno != 0 { errno } else { libc::EIO })),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected EchoFS reply")),
        }
    }

    pub async fn write_range(&self, path: &str, offset: u64, data: Vec<u8>, truncate: bool) -> io::Result<u32> {
        match self.rpc(&FsRequest::WriteRange { path: path.into(), offset, data, truncate }).await? {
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

trait IoFallback {
    fn with_fallback(self, _msg: String) -> Self;
}
impl IoFallback for io::Error {
    fn with_fallback(self, _msg: String) -> Self {
        self
    }
}
