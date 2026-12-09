//! Automatic USB link detection for seamless USB ↔ Wi-Fi QUIC connection migration.
//!
//! Detects:
//! 1. USB Ethernet / NCM / RNDIS gadgets via `/sys/class/net/<iface>/device/subsystem`
//!    (`usb`), yielding direct zero-hop USB IP routes.
//! 2. `adb forward` / loopback USB tunnels (`127.0.0.1:<port>`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::transport::{Route, TransportKind};

/// Return the interface names of currently-up USB network links (USB tethering / NCM / RNDIS).
pub fn detect_usb_net_interfaces() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else { return out };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "lo" {
            continue;
        }
        let dev_path = entry.path().join("device");
        let is_usb = is_usb_device(&dev_path) || name.starts_with("usb") || name.starts_with("rndis");
        if !is_usb {
            continue;
        }
        let oper = std::fs::read_to_string(entry.path().join("operstate")).unwrap_or_default();
        if matches!(oper.trim(), "up" | "unknown") {
            out.push(name);
        }
    }
    out
}

fn is_usb_device(dev_path: &Path) -> bool {
    let Ok(subsys) = std::fs::read_link(dev_path.join("subsystem")) else {
        return false;
    };
    subsys.file_name().and_then(|s| s.to_str()) == Some("usb")
}

/// Build a preferred `TransportKind::Usb` route for an active ADB/USB loopback port.
pub fn usb_loopback_route(port: u16) -> Route {
    Route {
        kind: TransportKind::Usb,
        addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        rtt: Duration::from_micros(350),
        last_ok: Instant::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::best_route;

    #[test]
    fn usb_loopback_route_beats_lan_in_selector() {
        let now = Instant::now();
        let lan = Route {
            kind: TransportKind::Lan,
            addr: Some("192.168.1.40:1716".parse().unwrap()),
            rtt: Duration::from_micros(1500),
            last_ok: now,
        };
        let usb = usb_loopback_route(1716);
        let routes = [lan, usb.clone()];
        let picked = best_route(&routes, true, Duration::from_secs(30)).unwrap();
        assert_eq!(picked.kind, TransportKind::Usb);
        assert_eq!(picked.addr, usb.addr);
    }
}
