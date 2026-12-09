//! Loopback latency and throughput benchmark for `ef_phone` (RPC, small files, bulk transfer).
//!
//! Run after build: `cargo run --release -p echofiles-phone --example bench_loopback`

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ef_phone::{Event, Service};

fn start(name: &str, role: &str) -> (Service, mpsc::Receiver<Event>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ef-phone-bench-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (tx, rx) = mpsc::channel();
    let svc = Service::start_without_discovery(dir.clone(), Some(name.to_string()), role, move |e| {
        let _ = tx.send(e);
    })
    .expect("start service");
    (svc, rx, dir)
}

fn wait<T>(rx: &mpsc::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(e) => {
                if let Some(v) = f(&e) {
                    return v;
                }
            }
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

fn main() {
    let (a, ra, da) = start("laptop", "laptop");
    let (b, rb, db) = start("phone", "laptop");
    b.connect_to(SocketAddr::from((Ipv4Addr::LOCALHOST, a.port())));

    let (want_a, want_b) = (a.device_id().to_string(), b.device_id().to_string());
    let b_id = wait(&ra, "a sees b", |e| match e {
        Event::Device(d) if d.id == want_b => Some(d.id.clone()),
        _ => None,
    });
    let a_id = wait(&rb, "b sees a", |e| match e {
        Event::Device(d) if d.id == want_a => Some(d.id.clone()),
        _ => None,
    });

    a.pair(&b_id);
    wait(&rb, "pair request", |e| matches!(e, Event::PairRequested { id, .. } if *id == a_id).then_some(()));
    b.accept_pair(&a_id);
    wait(&ra, "paired", |e| matches!(e, Event::Paired(d) if d.id == b_id).then_some(()));

    // 1. Control-plane ping-pong RPC latency (20 round trips)
    let mut rtts = Vec::with_capacity(20);
    for i in 0..20u32 {
        let t0 = Instant::now();
        let msg = format!("ping-{i}");
        assert!(a.send_clipboard(&b_id, &msg, false, false));
        wait(&rb, "clipboard", |e| matches!(e, Event::Clipboard { text, .. } if text == &msg).then_some(()));
        rtts.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    rtts.sort_by(|x, y| x.total_cmp(y));
    println!("control_rpc_ms   median={:.2}  p95={:.2}", rtts[rtts.len() / 2], rtts[(rtts.len() * 95) / 100]);

    // 2. Bulk 16 MiB file throughput
    let bulk_path = da.join("bulk16m.bin");
    let payload = vec![0x5Au8; 16 << 20];
    std::fs::write(&bulk_path, &payload).unwrap();
    let inbox = db.join("inbox");
    let t0 = Instant::now();
    a.send_files(&b_id, vec![bulk_path]);
    let transfer = wait(&rb, "offer", |e| match e {
        Event::Incoming { transfer, .. } => Some(*transfer),
        _ => None,
    });
    b.accept_file(transfer, inbox.clone());
    wait(&rb, "done", |e| matches!(e, Event::TransferDone { upload: false, result: Ok(_), .. }).then_some(()));
    let secs = t0.elapsed().as_secs_f64();
    println!("bulk_16mib       time={:.3} s  throughput={:.1} MiB/s", secs, 16.0 / secs);

    let _ = std::fs::remove_dir_all(&da);
    let _ = std::fs::remove_dir_all(&db);
}
