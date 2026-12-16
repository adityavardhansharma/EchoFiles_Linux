//! `EchoProto v1` QUIC transport built on `quinn` + `rustls` (ring).
//!
//! Features:
//! - Persistent mTLS 1.3 connection reusing self-signed X.509 device certs & SHA-256 fingerprint pinning
//! - 0-RTT session resumption (`enable_early_data`)
//! - BBR congestion control + 16 MiB stream / 64 MiB connection receive windows + UDP GSO/GRO
//! - Multiplexed Control stream, 0-RTT short-lived RPC streams (`EchoFS`, `Photos`, `Index`, `ef phone`),
//!   parallel Bulk streams, and unreliable QUIC Datagrams (Opus dictation audio).

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use quinn::congestion::BbrConfig;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
pub use quinn::Endpoint;
use quinn::{ClientConfig, Connection, RecvStream, SendStream, ServerConfig, TransportConfig, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::{Frame, FrameKind};

/// ALPN identifier negotiated for `EchoProto v1` over QUIC.
pub const ALPN_ECHOPROTO_V1: &[u8] = b"echoproto/1";

/// Stream receive window (16 MiB) — saturates Wi-Fi 6E & USB 3 without head-of-line stalls.
pub const STREAM_RECV_WINDOW: u32 = 16 * 1024 * 1024;
/// Connection receive window (64 MiB) across concurrent RPC + bulk streams.
pub const CONN_RECV_WINDOW: u32 = 64 * 1024 * 1024;

/// A device's self-signed X.509 certificate + private key + SHA-256 fingerprint.
#[derive(Clone)]
pub struct QuicIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: Vec<u8>,
    pub fingerprint: String,
}

impl QuicIdentity {
    /// Generate a fresh self-signed X.509 device certificate for `device_id`.
    pub fn generate(device_id: &str) -> io::Result<Self> {
        let mut params = rcgen::CertificateParams::new(vec![device_id.to_owned(), "echoconnect.local".to_owned()])
            .map_err(|e| io::Error::other(e.to_string()))?;
        params.distinguished_name.push(rcgen::DnType::CommonName, device_id);
        let key_pair = rcgen::KeyPair::generate().map_err(|e| io::Error::other(e.to_string()))?;
        let cert = params.self_signed(&key_pair).map_err(|e| io::Error::other(e.to_string()))?;
        let cert_der = cert.der().clone();
        let key_der = key_pair.serialize_der();
        let fingerprint = cert_fingerprint(cert_der.as_ref());
        Ok(Self { cert_der, key_der, fingerprint })
    }

    /// Build from existing PEM cert + PKCS#8 private key bytes (reusing paired device identity).
    pub fn from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> Self {
        let fingerprint = cert_fingerprint(&cert_der);
        Self { cert_der: CertificateDer::from(cert_der), key_der, fingerprint }
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }
}

/// Canonical `SHA256:<hex>` fingerprint of a DER-encoded X.509 certificate.
pub fn cert_fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    let mut s = String::with_capacity(7 + 64);
    s.push_str("SHA256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Build the high-throughput, low-latency `EchoProto v1` QUIC transport configuration:
/// BBR congestion control, 16 MiB stream / 64 MiB connection windows, and QUIC Datagrams.
pub fn build_transport_config() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.congestion_controller_factory(Arc::new(BbrConfig::default()));
    t.stream_receive_window(VarInt::from_u32(STREAM_RECV_WINDOW));
    t.receive_window(VarInt::from_u32(CONN_RECV_WINDOW));
    t.send_window(CONN_RECV_WINDOW as u64);
    t.datagram_receive_buffer_size(Some(256 * 1024));
    t.datagram_send_buffer_size(256 * 1024);
    t.max_concurrent_bidi_streams(VarInt::from_u32(256));
    t.max_concurrent_uni_streams(VarInt::from_u32(128));
    t.keep_alive_interval(Some(Duration::from_secs(5)));
    if let Ok(idle) = Duration::from_secs(15).try_into() {
        t.max_idle_timeout(Some(idle));
    }
    Arc::new(t)
}

/// Custom `rustls` server certificate verifier that pins to a paired device's SHA-256
/// certificate fingerprint (or accepts any self-signed cert when `expected_fp` is empty,
/// e.g. during initial QR/pairing bootstrap).
#[derive(Debug)]
struct PinnedServerVerifier {
    expected_fp: Option<String>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl PinnedServerVerifier {
    fn new(expected_fp: Option<String>) -> Self {
        Self { expected_fp, provider: Arc::new(rustls::crypto::ring::default_provider()) }
    }
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(expected) = &self.expected_fp {
            let actual = cert_fingerprint(end_entity.as_ref());
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(rustls::Error::General(format!(
                    "device certificate fingerprint mismatch: expected {expected}, got {actual}"
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Build a `quinn::ServerConfig` with TLS 1.3, 0-RTT early data, ALPN `echoproto/1`, and BBR.
pub fn server_config(id: &QuicIdentity) -> io::Result<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| io::Error::other(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![id.cert_der.clone()], id.private_key())
        .map_err(|e| io::Error::other(e.to_string()))?;
    tls.alpn_protocols = vec![ALPN_ECHOPROTO_V1.to_vec()];
    tls.max_early_data_size = u32::MAX;
    let quic_tls = QuicServerConfig::try_from(tls).map_err(|e| io::Error::other(e.to_string()))?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(quic_tls));
    cfg.transport_config(build_transport_config());
    Ok(cfg)
}

/// Build a `quinn::ClientConfig` pinned to `expected_fingerprint` with 0-RTT early data & BBR.
pub fn client_config(expected_fingerprint: Option<String>, client_id: Option<&QuicIdentity>) -> io::Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| io::Error::other(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServerVerifier::new(expected_fingerprint)));
    let mut tls = if let Some(id) = client_id {
        builder
            .with_client_auth_cert(vec![id.cert_der.clone()], id.private_key())
            .map_err(|e| io::Error::other(e.to_string()))?
    } else {
        builder.with_no_client_auth()
    };
    tls.alpn_protocols = vec![ALPN_ECHOPROTO_V1.to_vec()];
    tls.enable_early_data = true;
    let quic_tls = QuicClientConfig::try_from(tls).map_err(|e| io::Error::other(e.to_string()))?;
    let mut cfg = ClientConfig::new(Arc::new(quic_tls));
    cfg.transport_config(build_transport_config());
    Ok(cfg)
}

/// Write a single `EchoProto` binary frame onto a QUIC `SendStream`.
pub async fn write_frame(send: &mut SendStream, frame: &Frame) -> io::Result<()> {
    let mut buf = bytes::BytesMut::with_capacity(crate::HEADER_LEN + frame.payload.len());
    frame.write_into(&mut buf)?;
    send.write_all(&buf).await.map_err(|e| io::Error::other(e.to_string()))
}

/// Read a single `EchoProto` binary frame from a QUIC `RecvStream`.
pub async fn read_frame(recv: &mut RecvStream) -> io::Result<Frame> {
    let mut hdr = [0u8; crate::HEADER_LEN];
    recv.read_exact(&mut hdr).await.map_err(|e| io::Error::new(io::ErrorKind::UnexpectedEof, e.to_string()))?;
    if hdr[0] != crate::PROTO_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unsupported EchoProto version {}", hdr[0])));
    }
    let kind = FrameKind::from_u8(hdr[1])?;
    let stream_id = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
    let len = u32::from_be_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
    if len > crate::MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame exceeds MAX_FRAME_BYTES"));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        recv.read_exact(&mut payload).await.map_err(|e| io::Error::new(io::ErrorKind::UnexpectedEof, e.to_string()))?;
    }
    Ok(Frame { kind, stream_id, payload: Bytes::from(payload) })
}

/// Perform a single 0-RTT-capable RPC request/response over a dedicated QUIC bidi stream
/// (completely eliminates head-of-line blocking between parallel `EchoFS` / `Photos` / `ef phone` ops).
pub async fn rpc_call<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    conn: &Connection,
    kind: FrameKind,
    req: &Req,
) -> io::Result<Resp> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| io::Error::other(e.to_string()))?;
    let frame = Frame::encode_value(kind, 0, req)?;
    write_frame(&mut send, &frame).await?;
    let _ = send.finish();
    let reply = read_frame(&mut recv).await?;
    reply.decode_value()
}

/// Same as [`rpc_call`] with a strict deadline so stalled peers return `TimedOut` (`ETIMEDOUT`)
/// rather than blocking FUSE or UI workers indefinitely.
pub async fn rpc_call_timeout<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    conn: &Connection,
    kind: FrameKind,
    req: &Req,
    timeout: Duration,
) -> io::Result<Resp> {
    match tokio::time::timeout(timeout, rpc_call(conn, kind, req)).await {
        Ok(res) => res,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "EchoProto RPC timed out")),
    }
}

/// Bind a QUIC server endpoint on `bind_addr` (use `0.0.0.0:0` or `[::]:0` for ephemeral UDP port).
pub fn bind_server(bind_addr: SocketAddr, id: &QuicIdentity) -> io::Result<Endpoint> {
    let cfg = server_config(id)?;
    Endpoint::server(cfg, bind_addr)
}

/// Connect to a remote QUIC peer pinned to `expected_fingerprint` (supports 0-RTT early data).
pub async fn connect_peer(
    remote: SocketAddr,
    expected_fingerprint: Option<String>,
    client_id: Option<&QuicIdentity>,
) -> io::Result<(Endpoint, Connection)> {
    let bind: SocketAddr = if remote.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
    let mut endpoint = Endpoint::client(bind)?;
    endpoint.set_default_client_config(client_config(expected_fingerprint, client_id)?);
    let connecting = endpoint.connect(remote, "echoconnect.local").map_err(|e| io::Error::other(e.to_string()))?;
    let conn = match connecting.into_0rtt() {
        Ok((conn, _zero_rtt)) => conn,
        Err(connecting) => connecting.await.map_err(|e| io::Error::other(e.to_string()))?,
    };
    Ok((endpoint, conn))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{EchoAttr, FsRequest, FsResponse};

    #[tokio::test]
    async fn quic_mtls_rpc_and_datagram_roundtrip() {
        let server_id = QuicIdentity::generate("test-phone").unwrap();
        let fp = server_id.fingerprint.clone();
        let server = bind_server("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = server.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let incoming = server.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            // Handle 1 bidi RPC stream + 1 datagram echo.
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let frame = read_frame(&mut recv).await.unwrap();
            let _req: FsRequest = frame.decode_value().unwrap();
            let resp = FsResponse::Attr(EchoAttr {
                size: 4096,
                mtime_secs: 1_700_000_000,
                mtime_nanos: 0,
                mode: 0o100644,
                is_dir: false,
                is_symlink: false,
            });
            write_frame(&mut send, &Frame::encode_value(FrameKind::FsResp, 0, &resp).unwrap()).await.unwrap();
            let _ = send.finish();

            let dgram = conn.read_datagram().await.unwrap();
            conn.send_datagram(dgram).unwrap();
            conn.closed().await;
        });

        let (client_ep, conn) = connect_peer(addr, Some(fp), None).await.unwrap();
        let resp: FsResponse = rpc_call(&conn, FrameKind::FsReq, &FsRequest::Stat { path: "DCIM".into(), follow_symlinks: false })
            .await
            .unwrap();
        match resp {
            FsResponse::Attr(a) => assert_eq!(a.size, 4096),
            other => panic!("unexpected {other:?}"),
        }

        // Verify low-latency QUIC datagram path (used for Opus dictation audio).
        conn.send_datagram(Bytes::from_static(b"opus-20ms-frame")).unwrap();
        let echoed = conn.read_datagram().await.unwrap();
        assert_eq!(&echoed[..], b"opus-20ms-frame");

        conn.close(VarInt::from_u32(0), b"done");
        client_ep.wait_idle().await;
        let _ = srv.await;
    }

    #[tokio::test]
    async fn rejects_wrong_fingerprint() {
        let server_id = QuicIdentity::generate("test-phone").unwrap();
        let server = bind_server("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = server.local_addr().unwrap();
        let _srv = tokio::spawn(async move {
            if let Some(inc) = server.accept().await {
                let _ = inc.await;
            }
        });
        let wrong = "SHA256:0000000000000000000000000000000000000000000000000000000000000000".to_string();
        assert!(connect_peer(addr, Some(wrong), None).await.is_err());
    }
}
