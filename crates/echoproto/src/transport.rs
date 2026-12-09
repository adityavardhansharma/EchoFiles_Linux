//! Transport ranking and automatic USB ↔ Wi-Fi ↔ Bluetooth failover selection.
//!
//! Any EchoProto peer may be reachable simultaneously over multiple transports (for example
//! a USB cable via `adb forward` / USB tethering, Wi-Fi LAN, Bluetooth RFCOMM, or an optional
//! remote relay). This module orders active routes so bulk traffic always upgrades to USB
//! when plugged in and falls back seamlessly to Wi-Fi or Bluetooth when unplugged.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TransportKind {
    /// USB cable (`127.0.0.1` forwarded port or `usb0`/`rndis0` link-local): lowest latency, highest throughput.
    Usb = 0,
    /// Same-subnet Wi-Fi or Ethernet LAN.
    Lan = 1,
    /// Optional internet relay (Phase 8 toggle, off by default).
    Relay = 2,
    /// Bluetooth RFCOMM (control, clipboard, calls, dictation only).
    Bluetooth = 3,
}

impl TransportKind {
    /// Whether this transport can carry bulk file/photo/EchoFS payloads.
    pub fn supports_bulk(self) -> bool {
        !matches!(self, Self::Bluetooth)
    }

    /// Classify a peer socket address (loopback USB forward vs LAN).
    pub fn from_addr(ip: IpAddr) -> Self {
        if ip.is_loopback() {
            Self::Usb
        } else {
            Self::Lan
        }
    }
}

/// One candidate route to a peer.
#[derive(Debug, Clone)]
pub struct Route {
    pub kind: TransportKind,
    pub addr: Option<SocketAddr>,
    pub rtt: Duration,
    pub last_ok: Instant,
}

/// Pick the fastest healthy route, optionally requiring bulk transfer capability.
pub fn best_route<'a>(routes: &'a [Route], require_bulk: bool, max_stale: Duration) -> Option<&'a Route> {
    routes
        .iter()
        .filter(|r| (!require_bulk || r.kind.supports_bulk()) && r.last_ok.elapsed() <= max_stale)
        .min_by_key(|r| (r.kind, r.rtt))
}

/// Default loopback address used for USB `adb forward tcp:<port> tcp:<port>` tunnels.
pub fn usb_loopback_addr(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_beats_lan_beats_bluetooth() {
        let now = Instant::now();
        let routes = vec![
            Route { kind: TransportKind::Bluetooth, addr: None, rtt: Duration::from_millis(12), last_ok: now },
            Route { kind: TransportKind::Lan, addr: Some("192.168.1.20:1716".parse().unwrap()), rtt: Duration::from_millis(3), last_ok: now },
            Route { kind: TransportKind::Usb, addr: Some(usb_loopback_addr(1716)), rtt: Duration::from_millis(1), last_ok: now },
        ];
        assert_eq!(best_route(&routes, true, Duration::from_secs(30)).unwrap().kind, TransportKind::Usb);
        assert_eq!(best_route(&routes[..2], true, Duration::from_secs(30)).unwrap().kind, TransportKind::Lan);
        assert!(best_route(&routes[..1], true, Duration::from_secs(30)).is_none());
        assert_eq!(best_route(&routes[..1], false, Duration::from_secs(30)).unwrap().kind, TransportKind::Bluetooth);
    }
}
