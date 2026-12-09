//! Adaptive `zstd` framing and small-file batch packing over `EchoProto v1` QUIC bulk streams.
//!
//! - Incompressible media/archive extensions (`.jpg`, `.mp4`, `.heic`, `.png`, `.zip`, `.zst`, …)
//!   bypass compression completely (zero wasted CPU).
//! - Compressible payloads (`ReadDirPlus`, text, source trees, PDFs, JSON, APKs) use fast
//!   zstd level 3.
//! - Small-file batches pack hundreds of files into a single QUIC stream with zero per-file RTTs.

use std::io;

use serde::{Deserialize, Serialize};

/// Extensions that are already entropy-coded and should never burn CPU in zstd.
const INCOMPRESSIBLE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "webp", "avif", "heic", "heif", "gif",
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "3gp",
    "mp3", "aac", "m4a", "ogg", "opus", "flac",
    "zip", "zst", "gz", "tgz", "bz2", "xz", "7z", "rar", "br", "lz4",
    "apk", "aab", "jar", "woff2",
];

/// True when `filename` is an already-compressed format that should be streamed raw.
pub fn is_incompressible(filename: &str) -> bool {
    let Some((_, ext)) = filename.rsplit_once('.') else { return false };
    INCOMPRESSIBLE_EXTS.iter().any(|&e| ext.eq_ignore_ascii_case(e))
}

/// Compress `data` with zstd level 3 only if `filename` is compressible and `data.len() >= 512`.
/// Returns `(payload, compressed)`.
pub fn encode_adaptive(filename: &str, data: &[u8]) -> io::Result<(Vec<u8>, bool)> {
    if data.len() < 512 || is_incompressible(filename) {
        return Ok((data.to_vec(), false));
    }
    let compressed = zstd::bulk::compress(data, 3)?;
    // Only keep compressed output if it genuinely shrank the payload by >= 10%.
    if compressed.len() + (compressed.len() / 10) < data.len() {
        Ok((compressed, true))
    } else {
        Ok((data.to_vec(), false))
    }
}

/// Decode a payload produced by [`encode_adaptive`].
pub fn decode_adaptive(data: &[u8], compressed: bool, max_output: usize) -> io::Result<Vec<u8>> {
    if !compressed {
        return Ok(data.to_vec());
    }
    zstd::bulk::decompress(data, max_output)
}

/// One entry in a single-stream small-file batch (zero per-file RTTs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchItem {
    pub rel_path: String,
    pub mode: u32,
    pub mtime_secs: i64,
    pub data: Vec<u8>,
}

/// Pack multiple small files into a single zstd-compressed blob for 1-RTT transfer.
pub fn pack_small_batch(items: &[BatchItem]) -> io::Result<Vec<u8>> {
    let raw = postcard::to_stdvec(items).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    zstd::bulk::compress(&raw, 3)
}

/// Unpack a small-file batch produced by [`pack_small_batch`].
pub fn unpack_small_batch(blob: &[u8], max_bytes: usize) -> io::Result<Vec<BatchItem>> {
    let raw = zstd::bulk::decompress(blob, max_bytes)?;
    postcard::from_bytes(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_incompressible_and_compresses_text() {
        assert!(is_incompressible("IMG_2026.JPG"));
        assert!(is_incompressible("clip.mp4"));
        assert!(!is_incompressible("notes.md"));

        let text = b"EchoFiles fast binary protocol line\n".repeat(120);
        let (enc, comp) = encode_adaptive("notes.md", &text).unwrap();
        assert!(comp);
        assert!(enc.len() < text.len() / 4);
        assert_eq!(decode_adaptive(&enc, comp, text.len() * 2).unwrap(), text);

        let (raw, comp2) = encode_adaptive("photo.jpg", &text).unwrap();
        assert!(!comp2);
        assert_eq!(raw, text);
    }

    #[test]
    fn small_batch_roundtrip() {
        let items = vec![
            BatchItem { rel_path: "a.txt".into(), mode: 0o644, mtime_secs: 100, data: b"hello".to_vec() },
            BatchItem { rel_path: "sub/b.rs".into(), mode: 0o644, mtime_secs: 200, data: b"fn main() {}".to_vec() },
        ];
        let blob = pack_small_batch(&items).unwrap();
        let out = unpack_small_batch(&blob, 1024 * 1024).unwrap();
        assert_eq!(out, items);
    }
}
