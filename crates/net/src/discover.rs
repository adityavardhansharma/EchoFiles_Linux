//! Servers announcing themselves on the local network (mDNS/DNS-SD through Avahi): NAS
//! boxes, Macs and Linux machines sharing files, printers-with-storage…

use std::collections::HashSet;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use crate::address::{Address, Protocol};

/// One server found nearby.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nearby {
    /// What it calls itself: "Living Room NAS".
    pub name: String,
    pub address: Address,
}

fn protocol_for(service: &str) -> Option<Protocol> {
    Some(match service {
        "_smb._tcp" => Protocol::Smb,
        "_sftp-ssh._tcp" | "_ssh._tcp" => Protocol::Sftp,
        "_ftp._tcp" => Protocol::Ftp,
        _ => return None,
    })
}

/// Avahi's parsable output escapes bytes as `\DDD` (decimal).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 4 <= b.len()
            && b[i + 1..i + 4].iter().all(u8::is_ascii_digit)
            && let Ok(v) = std::str::from_utf8(&b[i + 1..i + 4]).unwrap_or("").parse::<u8>()
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `avahi-browse -p -r` output: resolved lines start with `=`.
/// `=;eth0;IPv4;Living\032Room;_smb._tcp;local;nas.local;192.168.1.5;445;"txt"`
pub fn parse(output: &str) -> Vec<Nearby> {
    let mut out: Vec<Nearby> = Vec::new();
    let mut seen: HashSet<Address> = HashSet::new();
    for line in output.lines() {
        let mut fields = line.split(';');
        if fields.next() != Some("=") {
            continue;
        }
        let _iface = fields.next();
        let _proto = fields.next();
        let Some(raw_name) = fields.next() else { continue };
        let Some(svc) = fields.next() else { continue };
        let _domain = fields.next();
        let Some(f6) = fields.next() else { continue };
        let Some(f7) = fields.next() else { continue };
        let Some(f8) = fields.next() else { continue };
        let Some(protocol) = protocol_for(svc) else { continue };
        // Prefer the .local name (survives DHCP changes); the IP when there's none.
        let host = if f6.is_empty() { f7.to_string() } else { f6.to_string() };
        let port = f8.parse::<u16>().ok().filter(|&p| p != protocol.default_port());
        let address = Address { protocol, host, port, user: None, domain: None, share: None, path: String::new() };
        // SFTP is announced as both _ssh and _sftp-ssh; IPv4 and IPv6 repeat everything.
        if !seen.insert(address.clone()) {
            continue;
        }
        out.push(Nearby { name: unescape(raw_name), address });
    }
    out.sort_by_cached_key(|n| (n.name.to_lowercase(), n.address.protocol.label()));
    out
}

/// Look for servers for up to `limit`. Empty when Avahi isn't installed or running.
pub fn scan(limit: Duration) -> Result<Vec<Nearby>, String> {
    let mut child = Command::new("avahi-browse")
        .args(["--all", "--resolve", "--parsable", "--terminate", "--no-db-lookup"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Avahi isn't installed, so EchoFiles can't look for servers nearby.".to_string())?;
    // Drain stdout and stderr concurrently so large LAN announcements can never deadlock
    // on a full 64 KiB pipe buffer, and wait via channel timeout instead of a 50 ms poll loop.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let out_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut o) = stdout {
            let _ = o.read_to_string(&mut s);
        }
        let _ = done_tx.send(());
        s
    });
    let err_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    if done_rx.recv_timeout(limit).is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let text = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    if text.is_empty() && err.to_lowercase().contains("daemon not running") {
        return Err("The Avahi service isn't running, so EchoFiles can't look for servers nearby.".into());
    }
    Ok(parse(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_resolved_services() {
        let text = "+;eth0;IPv4;Living\\032Room;_smb._tcp;local\n\
=;eth0;IPv4;Living\\032Room;_smb._tcp;local;nas.local;192.168.1.5;445;\"\"\n\
=;eth0;IPv6;Living\\032Room;_smb._tcp;local;nas.local;fe80::1;445;\"\"\n\
=;eth0;IPv4;box;_ssh._tcp;local;box.local;192.168.1.9;22;\"\"\n\
=;eth0;IPv4;box;_sftp-ssh._tcp;local;box.local;192.168.1.9;22;\"\"\n\
=;eth0;IPv4;printer;_ipp._tcp;local;p.local;192.168.1.3;631;\"\"\n";
        let n = parse(text);
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].name, "box");
        assert_eq!(n[0].address.protocol, Protocol::Sftp);
        assert_eq!(n[1].name, "Living Room");
        assert_eq!(n[1].address.uri(), "smb://nas.local/");
    }
}
