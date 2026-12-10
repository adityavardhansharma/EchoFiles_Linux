//! Optional `iroh` remote P2P + encrypted relay transport (`EchoProto v1` over 5G / away from LAN).
//!
//! Strictly opt-in (`RelayConfig::enabled == true`): when disabled, zero sockets, zero
//! DNS lookups, and zero background tasks are created (100% LAN/USB-only default).

#[cfg(feature = "iroh-relay")]
use std::io;

#[cfg(feature = "iroh-relay")]
use crate::quic::ALPN_ECHOPROTO_V1;
#[cfg(any(feature = "iroh-relay", test))]
use crate::relay::RelayConfig;

/// An active opt-in `iroh` P2P/relay endpoint carrying the exact same `EchoProto v1` ALPN.
#[cfg(feature = "iroh-relay")]
pub struct RemoteRelayEndpoint {
    endpoint: iroh::Endpoint,
}

#[cfg(feature = "iroh-relay")]
impl RemoteRelayEndpoint {
    /// Start an `iroh` endpoint ONLY if `cfg.enabled` is `true`. Returns `Ok(None)` with
    /// zero overhead when `remote_relay` is off.
    pub async fn bind_if_enabled(cfg: &RelayConfig) -> io::Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
            .alpns(vec![ALPN_ECHOPROTO_V1.to_vec()])
            .bind()
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Some(Self { endpoint }))
    }

    /// Stable public endpoint ID shared during device pairing for remote reachability.
    pub fn endpoint_id(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// Dial a paired peer's `iroh` endpoint ID using `EchoProto v1` ALPN.
    pub async fn connect(&self, peer_id: &str) -> io::Result<iroh::endpoint::Connection> {
        let id: iroh::EndpointId = peer_id.parse().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{e}")))?;
        self.endpoint
            .connect(id, ALPN_ECHOPROTO_V1)
            .await
            .map_err(|e| io::Error::other(e.to_string()))
    }

    /// Accept an incoming remote `EchoProto v1` QUIC connection over `iroh`.
    pub async fn accept(&self) -> Option<iroh::endpoint::Incoming> {
        self.endpoint.accept().await
    }

    pub async fn close(self) {
        self.endpoint.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_relay_creates_zero_endpoints() {
        let cfg = RelayConfig::default();
        assert!(!cfg.enabled);
        #[cfg(feature = "iroh-relay")]
        assert!(RemoteRelayEndpoint::bind_if_enabled(&cfg).await.unwrap().is_none());
    }
}
