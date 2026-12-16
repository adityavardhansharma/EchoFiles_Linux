use std::path::PathBuf;
use std::time::Instant;

use ef_cloud::catalog::{Catalog, Entry, load_from, write_base_to};
use ef_core::{listing, sort};
use ef_echoproto::audio::{FRAME_SAMPLES_20MS, VOICE_SAMPLE_RATE, VoiceDecoder, VoiceEncoder};
use ef_echoproto::compress::{BatchItem, pack_small_batch, unpack_small_batch};
use ef_echoproto::fs::{EchoAttr, FsRequest, FsResponse};
use ef_echoproto::{Frame, FrameKind, quic};
use ef_index::{Index, MappedIndex, Query};

#[tokio::main]
async fn main() {
    println!("=== 1. Core 100k Sort (Name / Size / Modified / Kind) ===");
    let d100k = PathBuf::from(std::env::var("HOME").unwrap()).join(".cache/echofiles-bench/d100k");
    if d100k.exists() {
        let l = listing::list(&d100k).unwrap();
        let keys = sort::NameKeys::build(&l);
        for (label, by) in [
            ("Name", sort::SortBy::Name),
            ("Size", sort::SortBy::Size),
            ("Modified", sort::SortBy::Modified),
            ("Kind", sort::SortBy::Kind),
        ] {
            let mut times = Vec::new();
            for _ in 0..7 {
                let t0 = Instant::now();
                let _ord = sort::order(&l, &keys, sort::SortSpec { by, descending: false, folders_first: true }, true);
                times.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!("  sort_100k_{label:<8}: median={:.2} ms (min={:.2} ms)", times[3], times[0]);
        }
    }

    println!("\n=== 2. EFIDX004 O(1) Open, Peek Header & Trigram Search (100k) ===");
    if d100k.exists() {
        let tmp = tempfile::tempdir().unwrap();
        let idx_path = tmp.path().join("d100k.efidx");
        let idx = Index::build(&d100k).unwrap();
        let t_save = Instant::now();
        idx.save(&idx_path).unwrap();
        println!("  efidx004_save_100k : {:.2} ms ({:.2} MB on disk)", t_save.elapsed().as_secs_f64() * 1000.0, std::fs::metadata(&idx_path).unwrap().len() as f64 / 1e6);

        let mut open_us = Vec::new();
        for _ in 0..25 {
            let t0 = Instant::now();
            let _m = MappedIndex::open(&idx_path).unwrap();
            open_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        open_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("  efidx004_open_100k : median={:.1} us (O(1) BLAKE3 header tag)", open_us[12]);

        let mut peek_us = Vec::new();
        for _ in 0..25 {
            let t0 = Instant::now();
            let _ = MappedIndex::peek_header(&idx_path).unwrap();
            peek_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        peek_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("  efidx004_peek_hdr  : median={:.1} us", peek_us[12]);

        let mapped = MappedIndex::open(&idx_path).unwrap();
        let t_tri = Instant::now();
        let _ = mapped.trigrams();
        println!("  efidx004_trigrams  : {:.1} us (precomputed mmap load)", t_tri.elapsed().as_secs_f64() * 1e6);

        let mut q_us = Vec::new();
        for _ in 0..50 {
            let t0 = Instant::now();
            let _ = mapped.search(&Query::new("zqxj_miss"));
            q_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        q_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("  efidx004_search_100k (no_match): median={:.1} us", q_us[25]);
    }

    println!("\n=== 3. Cloud Catalog 100k O(1) Mutations + redb Binary Load ===");
    {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("cat.jsonl");
        let delta = tmp.path().join("cat.delta.jsonl");
        let t0 = Instant::now();
        let mut cat = Catalog::default();
        for i in 0..100_000 {
            cat.put(Entry {
                id: format!("id_{i:06}"),
                parent: format!("dir_{:03}", i % 500),
                path: format!("Folder{:03}/file_{i:06}.pdf", i % 500),
                dir: false,
                size: (i as i64) * 128,
                modified: 1_700_000_000 + i as i64,
                mime: "application/pdf".into(),
                md5: String::new(),
            });
        }
        println!("  cloud_100k_put     : {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
        let t_w = Instant::now();
        write_base_to(&base, &delta, &cat).unwrap();
        println!("  cloud_100k_write   : {:.1} ms (JSONL + redb)", t_w.elapsed().as_secs_f64() * 1000.0);
        let t_r = Instant::now();
        let loaded = load_from(&base, &delta);
        println!("  cloud_100k_load    : {:.1} ms (redb binary, {} entries)", t_r.elapsed().as_secs_f64() * 1000.0, loaded.len());
    }

    println!("\n=== 4. EchoProto v1 quinn QUIC Loopback (RTT, Bulk MB/s, 500-file Batch, Opus 20ms) ===");
    {
        let server_id = quic::QuicIdentity::generate("bench-phone").unwrap();
        let fp = server_id.fingerprint.clone();
        let server = quic::bind_server("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = server.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                tokio::spawn(async move {
                    let Ok(frame) = quic::read_frame(&mut recv).await else { return };
                    match frame.kind {
                        FrameKind::FsReq => {
                            let resp = FsResponse::Attr(EchoAttr {
                                size: 4096, mtime_secs: 1_700_000_000, mtime_nanos: 0, mode: 0o100644, is_dir: false, is_symlink: false,
                            });
                            let reply = Frame::encode_value(FrameKind::FsResp, frame.stream_id, &resp).unwrap();
                            let _ = quic::write_frame(&mut send, &reply).await;
                            let _ = send.finish();
                        }
                        FrameKind::TransferChunk => {
                            // Drain 64 MiB bulk stream and ack.
                            let mut total = frame.payload.len() as u64;
                            let mut buf = vec![0u8; 256 * 1024];
                            while let Ok(Some(n)) = recv.read(&mut buf).await {
                                total += n as u64;
                            }
                            let _ = send.write_all(&total.to_le_bytes()).await;
                            let _ = send.finish();
                        }
                        _ => {}
                    }
                });
            }
        });

        let (ep, conn) = quic::connect_peer(addr, Some(fp), None).await.unwrap();
        // Warmup + 200 sequential EchoFS Stat RPCs over 0-RTT bidi streams
        let req = FsRequest::Stat { path: "DCIM/Camera".into(), follow_symlinks: false };
        let _: FsResponse = quic::rpc_call(&conn, FrameKind::FsReq, &req).await.unwrap();
        let mut rtts = Vec::with_capacity(200);
        for _ in 0..200 {
            let t0 = Instant::now();
            let _: FsResponse = quic::rpc_call(&conn, FrameKind::FsReq, &req).await.unwrap();
            rtts.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        rtts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("  quic_echofs_rtt    : median={:.0} us ({:.3} ms), p95={:.0} us", rtts[100], rtts[100] / 1000.0, rtts[190]);

        // Bulk 64 MiB transfer over single QUIC stream
        let chunk = vec![0xABu8; 256 * 1024];
        let total_bytes = 64usize * 1024 * 1024;
        let t_bulk = Instant::now();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        quic::write_frame(&mut send, &Frame::new(FrameKind::TransferChunk, 1, bytes::Bytes::new())).await.unwrap();
        let mut sent = 0usize;
        while sent < total_bytes {
            send.write_all(&chunk).await.unwrap();
            sent += chunk.len();
        }
        let _ = send.finish();
        let mut ack = [0u8; 8];
        recv.read_exact(&mut ack).await.unwrap();
        let secs = t_bulk.elapsed().as_secs_f64();
        println!("  quic_bulk_64mb     : {:.1} ms ({:.0} MB/s loopback)", secs * 1000.0, (total_bytes as f64 / (1024.0 * 1024.0)) / secs);

        // 500 small files packed into single zstd batch + sent over 1 QUIC stream
        let items: Vec<BatchItem> = (0..500)
            .map(|i| BatchItem {
                rel_path: format!("src/mod_{i:03}.rs"),
                mode: 0o644,
                mtime_secs: 1_700_000_000,
                data: format!("// file {i}\npub fn work_{i}() -> usize {{ {i} * 2 }}\n").into_bytes(),
            })
            .collect();
        let t_batch = Instant::now();
        let packed = pack_small_batch(&items).unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        quic::write_frame(&mut send, &Frame::new(FrameKind::TransferChunk, 2, bytes::Bytes::from(packed.clone()))).await.unwrap();
        let _ = send.finish();
        recv.read_exact(&mut ack).await.unwrap();
        let unpacked = unpack_small_batch(&packed, 4 * 1024 * 1024).unwrap();
        println!("  quic_500_small     : {:.2} ms ({} files packed to {} B)", t_batch.elapsed().as_secs_f64() * 1000.0, unpacked.len(), packed.len());

        // Opus 20ms DTX audio codec
        let mut enc = VoiceEncoder::new(VOICE_SAMPLE_RATE).unwrap();
        let mut dec = VoiceDecoder::new(VOICE_SAMPLE_RATE).unwrap();
        let tone: Vec<i16> = (0..FRAME_SAMPLES_20MS)
            .map(|i| (((i as f32 * 440.0 * std::f32::consts::TAU) / VOICE_SAMPLE_RATE as f32).sin() * 12_000.0) as i16)
            .collect();
        let t_op = Instant::now();
        let mut wire_bytes = 0usize;
        for _ in 0..50 {
            let d = enc.encode_20ms(&tone).unwrap();
            let w = d.encode();
            wire_bytes += w.len();
            let _ = dec.decode_20ms(&d).unwrap();
        }
        let kbps = (wire_bytes as f64 * 8.0) / 1000.0; // 50 frames * 20ms = 1.0 s
        println!("  opus_20ms_codec    : {:.1} us/frame enc+dec | {:.1} kbps (vs 256 kbps raw PCM = {:.1}x smaller)", t_op.elapsed().as_secs_f64() * 1e6 / 50.0, kbps, 256.0 / kbps);

        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        srv.abort();
    }

    println!("\n=== 5. SIMD fast_image_resize vs Scalar image::thumbnail (4K 3840x2160 -> 256x144) ===");
    {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(3840, 2160, |x, y| {
            image::Rgba([(x & 255) as u8, (y & 255) as u8, ((x ^ y) & 255) as u8, 255])
        }));
        let t_scalar = Instant::now();
        let _ = img.thumbnail(256, 256).to_rgba8();
        let scalar_ms = t_scalar.elapsed().as_secs_f64() * 1000.0;

        let rgba = img.to_rgba8();
        let src = fast_image_resize::images::Image::from_vec_u8(3840, 2160, rgba.into_raw(), fast_image_resize::PixelType::U8x4).unwrap();
        let mut dst = fast_image_resize::images::Image::new(256, 144, fast_image_resize::PixelType::U8x4);
        let mut resizer = fast_image_resize::Resizer::new();
        let opts = fast_image_resize::ResizeOptions::new()
            .resize_alg(fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear));
        let t_simd = Instant::now();
        resizer.resize(&src, &mut dst, Some(&opts)).unwrap();
        let simd_ms = t_simd.elapsed().as_secs_f64() * 1000.0;
        println!("  4k_resize_scalar   : {:.2} ms", scalar_ms);
        println!("  4k_resize_simd     : {:.2} ms ({:.1}x faster!)", simd_ms, scalar_ms / simd_ms);
    }
}
