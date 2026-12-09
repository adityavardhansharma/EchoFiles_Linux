# Optimization Program Baselines & Target Gates (Phases 0–8)

Recorded from existing repository runs (`bench/results/vs_strata/`, `bench/results/ops.jsonl`, `bench/results/app.log`, `bench/results/suite/`):

| Metric | Baseline (Pre-Phase 1) | Target After Phase 8 |
|---|---|---|
| Idle GUI CPU / wakeups | 3.5 ms/s · 44.7 wakeups/s (124 MB PSS) | < 0.2 ms/s · ~0 wakeups/s |
| Idle Daemon CPU / wakeups | 1.26 ms/s · 15.8 wakeups/s (39 MB RSS) | ~0 ms/s · ~0 wakeups/s (< 35 MB RSS) |
| 100k folder 1/s churn | 863 ms/s CPU · 1,008 wakeups/s | < 5 ms/s CPU · < 10 wakeups/s |
| GUI 10k `copy` | 11.6 s wall · 99.6 s CPU | < 2.0 s wall · < 5 s CPU |
| GUI 10k `undo_trash` | 10.8 s wall · 88.8 s CPU | < 1.5 s wall · < 4 s CPU |
| Engine 10k `copy_files` | 1.49 s | < 0.50 s (NVMe) / adaptive HDD |
| Thumbnails `webp-tiff` | 3,021 ms to first screen | < 500 ms |
| Index `EFIDX` open (1M) | Full mmap page-fault validation | < 0.1 ms O(1) open (header hash) |
| Index ≥3-char search (1M) | ~3–8 ms (full folded scan) | < 0.2 ms (block trigram bitsets) |
| EchoConnect control RTT | 50–100 ms (`read_timeout` poll) | < 1 ms LAN / < 0.4 ms USB (QUIC) |
| EchoConnect bulk receive | Sequential TCP+mTLS + 2× 8 KiB copy | Wire-speed QUIC + direct MediaStore FD |
| `ef phone photos 5` cold | Multi-second (per-photo TLS + fsync) | < 150 ms Wi-Fi / < 30 ms USB |
