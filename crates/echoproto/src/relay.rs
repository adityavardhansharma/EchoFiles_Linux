//! Opt-in remote relay transport policy (off by default: LAN and USB stay zero-cloud).
//!
//! When a user explicitly enables remote relay access, EchoProto still prefers direct USB
//! and local Wi-Fi routes first and only dials a configured relay endpoint when no direct
//! route is reachable.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::transport::{Route, TransportKind, best_route};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayConfig {
    /// Disabled by default so no traffic ever leaves the local network unasked.
    pub enabled: bool,
    /// Optional custom relay URL (e.g. self-hosted DERP / iroh relay).
    pub relay_url: Option<String>,
    /// Maximum idle time before a relay standby tunnel tears down to save battery.
    pub idle_timeout_secs: u64,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            relay_url: None,
            idle_timeout_secs: 60,
        }
    }
}

/// Filter candidate routes according to `RelayConfig` and pick the fastest allowed route.
pub fn select_route<'a>(routes: &'a [Route], cfg: &RelayConfig, require_bulk: bool, max_stale: Duration) -> Option<&'a Route> {
    if cfg.enabled {
        best_route(routes, require_bulk, max_stale)
    } else {
        let local_only: Vec<&Route> = routes
            .iter()
            .filter(|r| r.kind != TransportKind::Relay && (!require_bulk || r.kind.supports_bulk()) && r.last_ok.elapsed() <= max_stale)
            .collect();
        local_only.into_iter().min_by_key(|r| (r.kind, r.rtt))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn relay_never_used_when_disabled_and_lan_always_preferred_when_enabled() {
        let now = Instant::now();
        let relay = Route { kind: TransportKind::Relay, addr: None, rtt: Duration::from_millis(25), last_ok: now };
        let lan = Route { kind: TransportKind::Lan, addr: None, rtt: Duration::from_millis(5), last_ok: now };

        let off = RelayConfig::default();
        assert!(select_route(std::slice::from_ref(&relay), &off, true, Duration::from_secs(30)).is_none());

        let on = RelayConfig { enabled: true, ..Default::default() };
        assert_eq!(select_route(std::slice::from_ref(&relay), &on, true, Duration::from_secs(30)).unwrap().kind, TransportKind::Relay);
        assert_eq!(select_route(&[relay, lan], &on, true, Duration::from_secs(30)).unwrap().kind, TransportKind::Lan);
    }
}
