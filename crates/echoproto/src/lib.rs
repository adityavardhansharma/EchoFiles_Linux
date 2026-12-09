//! EchoProto v1: compact binary wire protocol for EchoFiles ↔ EchoConnect and
//! EchoFiles ↔ EchoFiles P2P links.
//!
//! Wire frame layout (10 bytes fixed header + `len` bytes payload):
//! - byte 0: version (`PROTO_VERSION = 1`)
//! - byte 1: frame kind (`FrameKind` as `u8`)
//! - bytes 2..6: big-endian `u32` logical stream ID (`0` for control plane)
//! - bytes 6..10: big-endian `u32` payload byte length (capped at `MAX_FRAME_BYTES`)

pub mod audio;
pub mod compress;
pub mod fs;
pub mod iroh_transport;
pub mod mdns;
pub mod media;
pub mod mux;
pub mod quic;
pub mod relay;
pub mod transport;
pub mod usb;

use std::io;

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Serialize, de::DeserializeOwned};

pub const PROTO_VERSION: u8 = 1;
pub const HEADER_LEN: usize = 10;
/// Maximum single frame payload (8 MiB), preventing unbounded memory allocation from a peer.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameKind {
    Hello = 1,
    Ping = 2,
    Pong = 3,
    Control = 4,
    FsReq = 10,
    FsResp = 11,
    FsInvalidate = 12,
    MediaReq = 20,
    MediaResp = 21,
    TransferMeta = 30,
    TransferChunk = 31,
    TransferAck = 32,
    ScribeAudio = 40,
}

impl FrameKind {
    pub fn from_u8(v: u8) -> io::Result<Self> {
        match v {
            1 => Ok(Self::Hello),
            2 => Ok(Self::Ping),
            3 => Ok(Self::Pong),
            4 => Ok(Self::Control),
            10 => Ok(Self::FsReq),
            11 => Ok(Self::FsResp),
            12 => Ok(Self::FsInvalidate),
            20 => Ok(Self::MediaReq),
            21 => Ok(Self::MediaResp),
            30 => Ok(Self::TransferMeta),
            31 => Ok(Self::TransferChunk),
            32 => Ok(Self::TransferAck),
            40 => Ok(Self::ScribeAudio),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, format!("unknown EchoProto frame kind {v}"))),
        }
    }
}

/// One framed EchoProto message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub stream_id: u32,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(kind: FrameKind, stream_id: u32, payload: impl Into<Bytes>) -> Self {
        Self { kind, stream_id, payload: payload.into() }
    }

    pub fn encode_value<T: Serialize>(kind: FrameKind, stream_id: u32, value: &T) -> io::Result<Self> {
        let vec = postcard::to_stdvec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if vec.len() > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "EchoProto frame exceeds MAX_FRAME_BYTES"));
        }
        Ok(Self { kind, stream_id, payload: Bytes::from(vec) })
    }

    pub fn decode_value<T: DeserializeOwned>(&self) -> io::Result<T> {
        postcard::from_bytes(&self.payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Append this frame's wire representation into `dst`.
    pub fn write_into(&self, dst: &mut BytesMut) -> io::Result<()> {
        if self.payload.len() > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "EchoProto frame exceeds MAX_FRAME_BYTES"));
        }
        dst.reserve(HEADER_LEN + self.payload.len());
        dst.put_u8(PROTO_VERSION);
        dst.put_u8(self.kind as u8);
        dst.put_u32(self.stream_id);
        dst.put_u32(self.payload.len() as u32);
        dst.put_slice(&self.payload);
        Ok(())
    }

    /// Try to parse one complete frame from the front of `src`, advancing `src` on success.
    pub fn decode_from(src: &mut BytesMut) -> io::Result<Option<Self>> {
        if src.len() < HEADER_LEN {
            return Ok(None);
        }
        let ver = src[0];
        if ver != PROTO_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unsupported EchoProto version {ver}")));
        }
        let kind = FrameKind::from_u8(src[1])?;
        let stream_id = u32::from_be_bytes([src[2], src[3], src[4], src[5]]);
        let len = u32::from_be_bytes([src[6], src[7], src[8], src[9]]) as usize;
        if len > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("EchoProto frame too large: {len}")));
        }
        if src.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let _ = src.split_to(HEADER_LEN);
        let payload = src.split_to(len).freeze();
        Ok(Some(Self { kind, stream_id, payload }))
    }
}

/// Capability advertisement carried in `FrameKind::Hello`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Hello {
    pub device_id: String,
    pub device_name: String,
    pub protocol_version: u8,
    pub supports_echofs: bool,
    pub supports_media_batch: bool,
    pub supports_resumable_xfer: bool,
    pub supports_p2p_laptop: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_postcard() {
        let hello = Hello {
            device_id: "dev-123".into(),
            device_name: "ThinkPad".into(),
            protocol_version: PROTO_VERSION,
            supports_echofs: true,
            supports_media_batch: true,
            supports_resumable_xfer: true,
            supports_p2p_laptop: true,
        };
        let frame = Frame::encode_value(FrameKind::Hello, 42, &hello).unwrap();
        let mut wire = BytesMut::new();
        frame.write_into(&mut wire).unwrap();

        let decoded = Frame::decode_from(&mut wire).unwrap().expect("complete frame");
        assert!(wire.is_empty());
        assert_eq!(decoded.kind, FrameKind::Hello);
        assert_eq!(decoded.stream_id, 42);
        let back: Hello = decoded.decode_value().unwrap();
        assert_eq!(back, hello);
    }

    #[test]
    fn partial_frame_waits_for_more_bytes() {
        let f = Frame::new(FrameKind::Ping, 0, Bytes::from_static(b"hello"));
        let mut wire = BytesMut::new();
        f.write_into(&mut wire).unwrap();
        let mut partial = wire.split_to(HEADER_LEN + 2);
        assert!(Frame::decode_from(&mut partial).unwrap().is_none());
        partial.unsplit(wire);
        let got = Frame::decode_from(&mut partial).unwrap().unwrap();
        assert_eq!(got.payload.as_ref(), b"hello");
    }
}
