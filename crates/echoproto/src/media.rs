//! Binary media, batched thumbnail, resumable bulk transfer, and EchoScribe audio frames.

use serde::{Deserialize, Serialize};

/// Compact photo/video catalog item for binary delta sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItem {
    pub id: u64,
    pub name: String,
    pub folder: String,
    pub date_secs: i64,
    pub size: u64,
    pub is_video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaRequest {
    /// Paginated listing older than `(before_secs, before_id)`, or delta newer than `since_secs`.
    ListPhotos { before_secs: Option<i64>, before_id: Option<u64>, since_secs: Option<i64>, limit: u16 },
    /// Request a batch of thumbnails in a single multiplexed pipeline (no per-thumb TCP connections).
    ThumbBatch { ids: Vec<u64>, max_px: u16, prefer_webp: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaResponse {
    PhotosPage { items: Vec<MediaItem>, has_more: bool },
    ThumbFrame { id: u64, is_webp: bool, data: Vec<u8> },
    ThumbError { id: u64, message: String },
}

/// Resumable chunked transfer metadata (sent on `FrameKind::TransferMeta`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOffer {
    pub transfer_id: u64,
    pub filename: String,
    pub total_size: u64,
    pub modified_ms: i64,
    pub chunk_size: u32,
    /// Optional resume offset already persisted on receiver.
    pub resume_offset: u64,
}

/// One data chunk in a multiplexed bulk transfer (`FrameKind::TransferChunk`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferChunk {
    pub transfer_id: u64,
    pub offset: u64,
    pub eof: bool,
    pub data: Vec<u8>,
}

/// Flow-control / completion acknowledgment (`FrameKind::TransferAck`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferAck {
    pub transfer_id: u64,
    pub received_offset: u64,
    pub accepted: bool,
    pub error: Option<String>,
}

/// Low-latency audio frame for EchoScribe (raw PCM16 or Opus packet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScribeAudioFrame {
    pub session_id: u32,
    pub seq: u32,
    pub opus: bool,
    pub sample_rate: u32,
    pub payload: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Frame, FrameKind};

    #[test]
    fn media_and_transfer_roundtrip() {
        let req = MediaRequest::ThumbBatch { ids: vec![10, 11, 12], max_px: 256, prefer_webp: true };
        let f = Frame::encode_value(FrameKind::MediaReq, 2, &req).unwrap();
        assert_eq!(f.decode_value::<MediaRequest>().unwrap(), req);

        let chunk = TransferChunk { transfer_id: 99, offset: 262_144, eof: false, data: vec![0xAB; 1024] };
        let cf = Frame::encode_value(FrameKind::TransferChunk, 99, &chunk).unwrap();
        assert_eq!(cf.decode_value::<TransferChunk>().unwrap(), chunk);
    }
}
