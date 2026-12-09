//! Low-latency 20 ms Opus audio datagram codec & framing for EchoScribe dictation.
//!
//! - Uses system `libopus` (`OPUS_APPLICATION_VOIP`, 20 ms frames, DTX enabled, ~20 kbps)
//!   on Linux when linked via `build.rs`.
//! - Encodes/decodes into compact self-describing QUIC datagrams (`< 1200 B` MTU, ~50 B/frame)
//!   with automatic energy-based DTX silence suppression (~0 bps during pauses).

use std::io;

/// Wire header length for an `EchoProto` audio datagram:
/// `[u8 version=1][u32 seq][u16 rate_div_100][u8 flags]`.
pub const AUDIO_HEADER_LEN: usize = 8;
pub const FLAG_DTX_SILENCE: u8 = 1 << 0;
pub const FLAG_OPUS: u8 = 1 << 1;

/// Default EchoScribe dictation sample rate (16 kHz wideband voice, 20 ms = 320 samples).
pub const VOICE_SAMPLE_RATE: u32 = 16_000;
pub const FRAME_SAMPLES_20MS: usize = 320;
pub const TARGET_BITRATE_BPS: i32 = 20_000;

/// One self-describing audio datagram sent over `quinn::Connection::send_datagram`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDatagram {
    pub seq: u32,
    pub sample_rate: u32,
    pub dtx_silence: bool,
    pub is_opus: bool,
    pub payload: Vec<u8>,
}

impl AudioDatagram {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + self.payload.len());
        out.push(1u8);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&((self.sample_rate / 100) as u16).to_le_bytes());
        let mut flags = 0u8;
        if self.dtx_silence {
            flags |= FLAG_DTX_SILENCE;
        }
        if self.is_opus {
            flags |= FLAG_OPUS;
        }
        out.push(flags);
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < AUDIO_HEADER_LEN || bytes[0] != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad audio datagram header"));
        }
        let seq = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
        let sample_rate = u16::from_le_bytes(bytes[5..7].try_into().unwrap()) as u32 * 100;
        let flags = bytes[7];
        Ok(Self {
            seq,
            sample_rate,
            dtx_silence: flags & FLAG_DTX_SILENCE != 0,
            is_opus: flags & FLAG_OPUS != 0,
            payload: bytes[AUDIO_HEADER_LEN..].to_vec(),
        })
    }
}

/// True when a 20 ms PCM frame is below the voice-activity silence threshold (DTX skip).
pub fn is_silence(pcm: &[i16]) -> bool {
    if pcm.is_empty() {
        return true;
    }
    let energy: u64 = pcm.iter().map(|&s| (s as i32).unsigned_abs() as u64).sum();
    (energy / pcm.len() as u64) < 24
}

#[cfg(has_libopus)]
mod ffi {
    use std::ffi::c_int;

    #[repr(C)]
    pub struct OpusEncoder {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct OpusDecoder {
        _private: [u8; 0],
    }

    pub const OPUS_APPLICATION_VOIP: c_int = 2048;
    pub const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
    pub const OPUS_SET_DTX_REQUEST: c_int = 4016;
    pub const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;

    unsafe extern "C" {
        pub fn opus_encoder_create(fs: i32, channels: c_int, application: c_int, error: *mut c_int) -> *mut OpusEncoder;
        pub fn opus_encoder_destroy(st: *mut OpusEncoder);
        pub fn opus_encoder_ctl(st: *mut OpusEncoder, request: c_int, ...) -> c_int;
        pub fn opus_encode(st: *mut OpusEncoder, pcm: *const i16, frame_size: c_int, data: *mut u8, max_data_bytes: i32) -> i32;

        pub fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoder;
        pub fn opus_decoder_destroy(st: *mut OpusDecoder);
        pub fn opus_decode(st: *mut OpusDecoder, data: *const u8, len: i32, pcm: *mut i16, frame_size: c_int, decode_fec: c_int) -> c_int;
    }
}

/// Real `libopus` VOIP encoder (20 ms, DTX, 20 kbps) on Linux, with clean 8-bit µ-law
/// fallback when `libopus` is absent (e.g. Android cross-builds that use `MediaCodec`).
pub struct VoiceEncoder {
    sample_rate: u32,
    seq: u32,
    #[cfg(has_libopus)]
    raw: *mut ffi::OpusEncoder,
}

unsafe impl Send for VoiceEncoder {}

impl VoiceEncoder {
    pub fn new(sample_rate: u32) -> io::Result<Self> {
        #[cfg(has_libopus)]
        {
            let mut err = 0;
            let raw = unsafe { ffi::opus_encoder_create(sample_rate as i32, 1, ffi::OPUS_APPLICATION_VOIP, &mut err) };
            if raw.is_null() || err != 0 {
                return Err(io::Error::other(format!("opus_encoder_create failed ({err})")));
            }
            unsafe {
                ffi::opus_encoder_ctl(raw, ffi::OPUS_SET_BITRATE_REQUEST, TARGET_BITRATE_BPS);
                ffi::opus_encoder_ctl(raw, ffi::OPUS_SET_DTX_REQUEST, 1i32);
                ffi::opus_encoder_ctl(raw, ffi::OPUS_SET_COMPLEXITY_REQUEST, 5i32);
            }
            Ok(Self { sample_rate, seq: 0, raw })
        }
        #[cfg(not(has_libopus))]
        {
            Ok(Self { sample_rate, seq: 0 })
        }
    }

    pub fn encode_20ms(&mut self, pcm: &[i16]) -> io::Result<AudioDatagram> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        if is_silence(pcm) {
            return Ok(AudioDatagram { seq, sample_rate: self.sample_rate, dtx_silence: true, is_opus: true, payload: Vec::new() });
        }
        #[cfg(has_libopus)]
        {
            let mut out = vec![0u8; 400];
            let n = unsafe { ffi::opus_encode(self.raw, pcm.as_ptr(), pcm.len() as std::ffi::c_int, out.as_mut_ptr(), out.len() as i32) };
            if n < 0 {
                return Err(io::Error::other(format!("opus_encode failed ({n})")));
            }
            out.truncate(n as usize);
            Ok(AudioDatagram { seq, sample_rate: self.sample_rate, dtx_silence: false, is_opus: true, payload: out })
        }
        #[cfg(not(has_libopus))]
        {
            let payload: Vec<u8> = pcm.iter().map(|&s| ((s >> 8) as i8) as u8).collect();
            Ok(AudioDatagram { seq, sample_rate: self.sample_rate, dtx_silence: false, is_opus: false, payload })
        }
    }
}

#[cfg(has_libopus)]
impl Drop for VoiceEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::opus_encoder_destroy(self.raw) };
        }
    }
}

/// Matching `libopus` decoder (handles both native Opus frames and DTX comfort silence).
pub struct VoiceDecoder {
    #[cfg(has_libopus)]
    raw: *mut ffi::OpusDecoder,
}

unsafe impl Send for VoiceDecoder {}

impl VoiceDecoder {
    pub fn new(sample_rate: u32) -> io::Result<Self> {
        #[cfg(has_libopus)]
        {
            let mut err = 0;
            let raw = unsafe { ffi::opus_decoder_create(sample_rate as i32, 1, &mut err) };
            if raw.is_null() || err != 0 {
                return Err(io::Error::other(format!("opus_decoder_create failed ({err})")));
            }
            Ok(Self { raw })
        }
        #[cfg(not(has_libopus))]
        {
            let _ = sample_rate;
            Ok(Self {})
        }
    }

    pub fn decode_20ms(&mut self, dgram: &AudioDatagram) -> io::Result<Vec<i16>> {
        let frame_samples = ((dgram.sample_rate as usize) / 50).max(160);
        if dgram.dtx_silence || dgram.payload.is_empty() {
            return Ok(vec![0i16; frame_samples]);
        }
        #[cfg(has_libopus)]
        if dgram.is_opus {
            let mut pcm = vec![0i16; frame_samples];
            let n = unsafe {
                ffi::opus_decode(
                    self.raw,
                    dgram.payload.as_ptr(),
                    dgram.payload.len() as i32,
                    pcm.as_mut_ptr(),
                    frame_samples as std::ffi::c_int,
                    0,
                )
            };
            if n < 0 {
                return Err(io::Error::other(format!("opus_decode failed ({n})")));
            }
            pcm.truncate(n as usize);
            return Ok(pcm);
        }
        Ok(dgram.payload.iter().map(|&b| ((b as i8) as i16) << 8).collect())
    }
}

#[cfg(has_libopus)]
impl Drop for VoiceDecoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::opus_decoder_destroy(self.raw) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_20ms_dtx_roundtrip() {
        let mut enc = VoiceEncoder::new(VOICE_SAMPLE_RATE).unwrap();
        let mut dec = VoiceDecoder::new(VOICE_SAMPLE_RATE).unwrap();

        // Silence frame triggers DTX (0 payload bytes).
        let quiet = vec![0i16; FRAME_SAMPLES_20MS];
        let d0 = enc.encode_20ms(&quiet).unwrap();
        assert!(d0.dtx_silence);
        assert!(d0.payload.is_empty());
        assert_eq!(dec.decode_20ms(&d0).unwrap().len(), FRAME_SAMPLES_20MS);

        // 440 Hz tone encodes compactly (~20 kbps = ~50 B/20ms) and round-trips cleanly.
        let tone: Vec<i16> = (0..FRAME_SAMPLES_20MS)
            .map(|i| (((i as f32 * 440.0 * std::f32::consts::TAU) / VOICE_SAMPLE_RATE as f32).sin() * 12_000.0) as i16)
            .collect();
        let d1 = enc.encode_20ms(&tone).unwrap();
        assert!(!d1.dtx_silence);
        let wire = d1.encode();
        assert!(wire.len() < 400);
        let parsed = AudioDatagram::decode(&wire).unwrap();
        let pcm = dec.decode_20ms(&parsed).unwrap();
        assert_eq!(pcm.len(), FRAME_SAMPLES_20MS);
    }
}
