//! Serve a folder over EchoConnect's EchoFS QUIC server:
//! `cargo run -p echoconnect-core --example sftp_serve -- <dir>`.
//! Prints the UDP port, user, password and X.509 certificate fingerprint EchoFiles needs to mount it.
fn main() {
    let dir = std::env::args().nth(1).expect("dir");
    let state = std::env::temp_dir().join("echoconnect-example");
    let s = echoconnect::echofs::QuicFsServer::start(vec![dir], &state).expect("start");
    println!("{} {} {} {}", s.port(), s.user(), s.password(), s.fingerprint());
    std::thread::sleep(std::time::Duration::from_secs(600));
}
