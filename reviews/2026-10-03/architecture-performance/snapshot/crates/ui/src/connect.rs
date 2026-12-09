//! EchoConnect-only laptop integration. Protocol data stays on the authenticated link.
use std::{collections::HashMap, path::{Path, PathBuf}, time::Duration};
use ef_phone::{json, Service, Value};
use ef_theme::{Palette, Rgb};
use zbus::{blocking::{Connection, Proxy}, zvariant::{OwnedObjectPath, OwnedValue}};

pub const BT_UUID: &str = "d5f58a22-99f5-4c68-9e21-e1b168395832";
type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

struct BluetoothProfile(Service);
#[zbus::interface(name = "org.bluez.Profile1")]
impl BluetoothProfile {
    fn release(&self) {}
    fn new_connection(&self, _device: OwnedObjectPath, fd: zbus::zvariant::OwnedFd, _properties: HashMap<String, OwnedValue>) {
        self.0.adopt(fd.into(), false);
    }
    fn request_disconnection(&self, _device: OwnedObjectPath) {}
}

pub fn bluetooth(service: Service) {
    std::thread::spawn(move || {
        let run = || -> Result<(), Box<dyn std::error::Error>> {
            let c = Connection::system()?;
            let path = "/app/echofiles/EchoConnect";
            c.object_server().at(path, BluetoothProfile(service))?;
            let manager = Proxy::new(&c, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1")?;
            let options: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::from([
                ("Name", "EchoConnect".into()), ("Role", "server".into()),
                ("RequireAuthentication", true.into()), ("RequireAuthorization", false.into()),
            ]);
            manager.call::<_, _, ()>("RegisterProfile", &(zbus::zvariant::ObjectPath::try_from(path)?, BT_UUID, options))?;
            loop { std::thread::park_timeout(Duration::from_secs(60)); }
        };
        if let Err(e) = run() { eprintln!("EchoConnect Bluetooth: {e}"); }
    });
}

pub fn bluetooth_address() -> Option<String> {
    let c = Connection::system().ok()?;
    let objects: Objects = Proxy::new(&c, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager").ok()?.call("GetManagedObjects", &()).ok()?;
    objects.values().find_map(|interfaces| interfaces.get("org.bluez.Adapter1").and_then(|a| a.get("Address")).and_then(|v| <&str>::try_from(v).ok()).map(str::to_owned))
}

/// PipeWire exposes HFP calls, including Answer/Hangup, on the session bus.
pub fn call(action: &str) -> Result<(), String> {
    let c = Connection::session().map_err(|e| e.to_string())?;
    let manager = Proxy::new(&c, "org.pipewire.Telephony", "/org/pipewire/Telephony", "org.freedesktop.DBus.ObjectManager").map_err(|e| e.to_string())?;
    let objects: Objects = manager.call("GetManagedObjects", &()).map_err(|e| e.to_string())?;
    let method = match action { "answer" => "Answer", "hangup" => "Hangup", _ => return Err("Unknown call action".into()) };
    for (path, interfaces) in objects {
        if interfaces.contains_key("org.pipewire.Telephony.Call1") {
            return Proxy::new(&c, "org.pipewire.Telephony", path, "org.pipewire.Telephony.Call1").map_err(|e| e.to_string())?.call::<_, _, ()>(method, &()).map_err(|e| e.to_string());
        }
    }
    Err("No Bluetooth call is available. Pair the phone in Bluetooth settings and connect its headset profile.".into())
}

pub fn connect_headset() -> Result<(), String> {
    let c = Connection::system().map_err(|e| e.to_string())?;
    let objects: Objects = Proxy::new(&c, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager").map_err(|e| e.to_string())?.call("GetManagedObjects", &()).map_err(|e| e.to_string())?;
    for (path, interfaces) in objects {
        if let Some(device) = interfaces.get("org.bluez.Device1") {
            if device.get("Paired").and_then(|v| bool::try_from(v).ok()) == Some(true) {
                let uuids = device.get("UUIDs").and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
                if uuids.iter().any(|u| u == "0000111f-0000-1000-8000-00805f9b34fb") {
                    let p = Proxy::new(&c, "org.bluez", path, "org.bluez.Device1").map_err(|e| e.to_string())?;
                    p.call::<_, _, ()>("ConnectProfile", &("0000111f-0000-1000-8000-00805f9b34fb",)).map_err(|e| e.to_string())?;
                    return Ok(());
                }
            }
        }
    }
    Err("Pair this phone with the laptop in Bluetooth settings first.".into())
}

pub fn theme(p: &Palette) -> Value {
    let mut tokens = json!({});
    let rgb = |c: Rgb| -> u64 { 0xff000000 | (((c.r * 255.0).round() as u64) << 16) | (((c.g * 255.0).round() as u64) << 8) | (c.b * 255.0).round() as u64 };
    macro_rules! colors { ($($field:ident),*) => { $(tokens[stringify!($field).replace('_', "-")] = json!(rgb(p.$field));)* }; }
    colors!(bg,bg_sunken,bg_deep,bg_raised,line,line_strong,ink,ink_strong,ink_muted,ink_faint,accent,accent_ink,on_accent,accent_soft,selection,focus_ring,state_hover,state_active,state_press,scrim,world_linux,world_windows,world_phone,world_network);
    for (name, s) in [("success",p.success),("warning",p.warning),("danger",p.danger),("info",p.info)] {
        tokens[name] = json!(rgb(s.base)); tokens[format!("{name}-soft")] = json!(rgb(s.soft)); tokens[format!("{name}-ink")] = json!(rgb(s.ink)); tokens[format!("on-{name}")] = json!(rgb(s.on));
    }
    for (name, c) in &p.icon_slots { tokens[*name] = json!(rgb(*c)); }
    json!({ "tokens": tokens })
}

pub fn pairing_svg(s: &Service) -> Option<Vec<u8>> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    let body = json!({"app":"echoconnect", "version":1, "id":s.device_id(), "host":sock.local_addr().ok()?.ip().to_string(), "port":s.port(), "fingerprint":s.fingerprint(), "bluetooth":bluetooth_address()});
    let qr = qrcode::QrCode::new(body.to_string()).ok()?;
    Some(qr.render::<qrcode::render::svg::Color>().min_dimensions(240,240).build().into_bytes())
}

pub fn grant_clipboard(address: &str, code: &str, connect: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    if address.parse::<std::net::SocketAddr>().is_err() || connect.parse::<std::net::SocketAddr>().is_err() || code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Enter the wireless-debugging IP:port, six-digit pairing code and connection IP:port shown on your phone.".into());
    }
    let mut pair = Command::new("adb").args(["pair", address]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|_| "Install android-tools to set up automatic clipboard.".to_string())?;
    writeln!(pair.stdin.take().ok_or("No adb input")?, "{code}").map_err(|e| e.to_string())?;
    let result = pair.wait_with_output().map_err(|e| e.to_string())?;
    if !result.status.success() { return Err("Wireless debugging pairing failed. Generate a new code on the phone.".into()); }
    let output = Command::new("adb").args(["connect", connect]).output().map_err(|e| e.to_string())?;
    if !output.status.success() { return Err("Couldn't connect to wireless debugging.".into()); }
    let result = Command::new("adb").args(["-s", connect, "shell", "pm", "grant", "app.echoconnect", "android.permission.READ_LOGS"]).output().map_err(|e| e.to_string())?;
    let _ = Command::new("adb").args(["disconnect", connect]).output();
    if result.status.success() && result.stderr.is_empty() { Ok(()) } else { Err(String::from_utf8_lossy(&result.stderr).into_owned()) }
}

pub fn lock() { let _ = std::process::Command::new("loginctl").arg("lock-session").spawn(); }

pub fn otp(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if !["otp", "verification", "one-time", "security code", "login code"].iter().any(|word| lower.contains(word)) { return None; }
    text.split(|c: char| !c.is_ascii_digit()).find(|s| (4..=8).contains(&s.len())).map(str::to_owned)
}

pub fn cache_entries(device: &str, body: &Value) -> std::io::Result<()> {
    // Device IDs were validated by the authenticated connection layer.
    let dir = ef_config::state_dir().join("phone-index"); std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{device}.jsonl"));
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    use std::io::Write;
    if let Some(entries) = body["entries"].as_array() {
        for entry in entries { writeln!(file, "{}", json!({"device":device,"path":entry["path"],"directory":entry["directory"],"size":entry["size"],"modified":entry["modified"]}))?; }
    }
    Ok(())
}

pub fn deduplicate_backup(path: &Path) -> std::io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?; let mut hash = Sha256::new(); let mut buf = [0u8;65536];
    loop { let n = file.read(&mut buf)?; if n == 0 { break; } hash.update(&buf[..n]); }
    let digest = format!("{:x}", hash.finalize());
    let dir = path.parent().unwrap_or(Path::new("."));
    let index = dir.join(".echo-hashes"); std::fs::create_dir_all(&index)?;
    // A marker is a hint. Verify the original still exists and has the same bytes
    // before deleting a retry; an interrupted write or user deletion must not lose data.
    static BACKUP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let marker = index.join(&digest);
    if let Ok(name) = std::fs::read_to_string(&marker) {
        if Path::new(&name).file_name().is_some_and(|n| n == name.as_str()) {
            let original = dir.join(&name);
            if original != path {
                if let Ok(mut file) = std::fs::File::open(&original) {
                    let mut hash = Sha256::new();
                    loop { let n = file.read(&mut buf)?; if n == 0 { break; } hash.update(&buf[..n]); }
                    if format!("{:x}", hash.finalize()) == digest { std::fs::remove_file(path)?; return Ok(original); }
                }
            }
        }
    }
    std::fs::write(marker, path.file_name().unwrap_or_default().as_encoded_bytes())?;
    Ok(path.into())
}

#[cfg(test)] mod tests {
    #[test] fn codes_need_context() { assert_eq!(super::otp("Your verification code is 194285"), Some("194285".into())); assert_eq!(super::otp("Order 194285 shipped"), None); }
}

pub fn clipboard_qr() -> Result<(Vec<u8>, String, String), String> {
    let mut random = [0u8; 24]; getrandom::fill(&mut random).map_err(|e| e.to_string())?;
    let name = format!("studio-{}", random[..8].iter().map(|b| format!("{b:02x}")).collect::<String>());
    let secret = random[8..].iter().map(|b| format!("{b:02x}")).collect::<String>();
    let qr = qrcode::QrCode::new(format!("WIFI:T:ADB;S:{name};P:{secret};;")).map_err(|e| e.to_string())?;
    Ok((qr.render::<qrcode::render::svg::Color>().min_dimensions(240,240).build().into_bytes(), name, secret))
}

fn adb(args: &[&str], input: Option<&str>) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("adb").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|_| "Install android-tools to enable automatic clipboard.".to_string())?;
    if let Some(text) = input { if let Some(mut stdin) = child.stdin.take() { writeln!(stdin, "{text}").map_err(|e| e.to_string())?; } }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(_) => { let out = child.wait_with_output().map_err(|e| e.to_string())?; if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).into_owned()); } return Ok(String::from_utf8_lossy(&out.stdout).into_owned()); }
            None if std::time::Instant::now() > deadline => { let _ = child.kill(); let _ = child.wait(); return Err("Wireless debugging timed out. Open its Settings page and try again.".into()); }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Only the service name and phone IP belonging to this displayed, one-time QR are used.
pub fn grant_clipboard_qr(name: &str, secret: &str, phone_ip: std::net::IpAddr) -> Result<String, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let mut paired = false;
    while std::time::Instant::now() < deadline {
        let services = adb(&["mdns", "services"], None)?;
        for line in services.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 3 { continue; }
            let Some(address) = fields.last().and_then(|s| s.parse::<std::net::SocketAddr>().ok()) else { continue };
            if address.ip() != phone_ip { continue; }
            let endpoint = address.to_string();
            if !paired && fields[0] == name && line.contains("_adb-tls-pairing") {
                let response = adb(&["pair", &endpoint], Some(secret))?;
                if !response.contains("Successfully paired") { return Err("Pairing failed. Generate another code.".into()); }
                paired = true;
            }
            if paired && line.contains("_adb-tls-connect") {
                adb(&["connect", &endpoint], None)?;
                let result = adb(&["-s", &endpoint, "shell", "pm", "grant", "app.echoconnect", "android.permission.READ_LOGS"], None);
                let _ = adb(&["disconnect", &endpoint], None);
                result?;
                return Ok("Permission granted. Allow Display over other apps, then turn Developer options off on the phone.".into());
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err("The QR code expired. Open Wireless debugging → Pair device with QR code and try again.".into())
}

pub fn set_dnd(enabled: bool) {
    let _ = std::process::Command::new("makoctl").args(["mode", if enabled { "-a" } else { "-r" }, "do-not-disturb"]).output();
}
