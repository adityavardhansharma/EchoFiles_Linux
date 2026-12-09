//! Native mDNS / DNS-SD advertisement for `_echoconnect._udp.local` via Avahi D-Bus on Linux.
//!
//! Eliminates raw UDP multicast broadcast storms (and Android `MulticastLock` battery drain)
//! by registering our QUIC UDP endpoint directly with the system mDNS daemon.

/// DNS-SD service type for `EchoProto v1` QUIC peers.
pub const SERVICE_TYPE: &str = "_echoconnect._udp";

/// Handle keeping our `_echoconnect._udp` Avahi entry group alive until dropped.
pub struct MdnsAdvertiser {
    #[cfg(target_os = "linux")]
    _conn: Option<zbus::blocking::Connection>,
}

impl MdnsAdvertiser {
    /// Register `service_name` on `quic_port` with TXT records (`id=...`, `proto=1`).
    /// Returns cleanly even if Avahi isn't installed or running (QR / direct IP fallback).
    pub fn register(service_name: &str, device_id: &str, quic_port: u16) -> Self {
        #[cfg(target_os = "linux")]
        {
            let conn = try_register_avahi(service_name, device_id, quic_port);
            Self { _conn: conn }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (service_name, device_id, quic_port);
            Self {}
        }
    }
}

#[cfg(target_os = "linux")]
fn try_register_avahi(service_name: &str, device_id: &str, quic_port: u16) -> Option<zbus::blocking::Connection> {
    let conn = zbus::blocking::Connection::system().ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.Avahi"),
            "/",
            Some("org.freedesktop.Avahi.Server"),
            "EntryGroupNew",
            &(),
        )
        .ok()?;
    let group_path: zbus::zvariant::OwnedObjectPath = reply.body().deserialize().ok()?;
    let txt: Vec<Vec<u8>> = vec![
        format!("id={device_id}").into_bytes(),
        b"proto=1".to_vec(),
        b"fs=echofs1".to_vec(),
    ];
    // IF_UNSPEC = -1, PROTO_UNSPEC = -1, flags = 0
    conn.call_method(
        Some("org.freedesktop.Avahi"),
        group_path.as_str(),
        Some("org.freedesktop.Avahi.EntryGroup"),
        "AddService",
        &(-1i32, -1i32, 0u32, service_name, SERVICE_TYPE, "local", "", quic_port, txt),
    )
    .ok()?;
    conn.call_method(
        Some("org.freedesktop.Avahi"),
        group_path.as_str(),
        Some("org.freedesktop.Avahi.EntryGroup"),
        "Commit",
        &(),
    )
    .ok()?;
    Some(conn)
}
