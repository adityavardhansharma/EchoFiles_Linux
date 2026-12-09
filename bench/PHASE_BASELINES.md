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

## Phase Delivery Matrix (180 Commits Across 9 Stacked PRs)

| Phase | Branch | Base | Core Engineering Highlights |
|---|---|---|---|
| **0** | `perf/phase-0` | `feat/flea-parity` | Portable x86-64/ARM64 builds, `ef_core::hw` runtime hardware & storage-class probes, benchmark harnesses |
| **1** | `perf/phase-1` | `perf/phase-0` | Zero-idle floor (`inotify` + `needs_fast_tick()`), daemon leak fix, vendored `iced_wgpu` (no frame-1 font scan, bounded LRU, shrinkable atlas), O(1) cloud `Catalog` |
| **2** | `perf/phase-2` | `perf/phase-1` | Incremental per-file `inotify` patching, killed 1 px mouse-move & 240 Hz redraws, zero-I/O `view()`, single-pass SVG recolor, head-first EXIF thumbs + O(1) LRU |
| **3** | `perf/phase-3` | `perf/phase-2` | Adaptive NVMe/SSD/HDD SoA metadata & parallel copy/delete/trash, AVX2 SIMD/prefix/packed sort, fd-based xattrs, `fallocate`, single-pass archives, shared D-Bus `GetManagedObjects` |
| **4** | `perf/phase-4` | `perf/phase-3` | `mimalloc` + `EFIDX004` header BLAKE3 tag & O(1) open, 256-bit block trigram bloom filters, LSM live delta overlay, zero-stat `LsColors`, `ef dupes`/`ef batch`/`ef wait` |
| **5** | `perf/phase-5` | `perf/phase-4` | Zero-copy Android `MediaStore` FD receive, killed 24/7 `MulticastLock`/BT polling/idle Compose animations, batched MMS/Contacts, R8 shrinking, bounded desktop phone caches |
| **6** | `perf/phase-6` | `perf/phase-5` | `crates/echoproto` binary `FrameMux` & `EchoFS` wire protocol, `eventfd`+`poll(2)` sub-ms control link, Laptop↔Laptop P2P & USB priority, concurrent pipelined FUSE + server push invalidation |
| **7** | `perf/phase-7` | `perf/phase-6` | Two-way AI agent bridge (`ef phone send/get/ls/find/clip/notify/capture`), granular opt-in Settings switches, binary `postcard` photo index, updated `SKILL.md` |
| **8** | `perf/phase-8` | `perf/phase-7` | Static-dispatch `ef-vfs` `TransferStrategy` + Drive server-side folder copy, virtualized `results_view` & cached `FileList` row/grid strings, zero-clone `Palette`, opt-in LAN-first `RelayConfig`, bounded rclone/Avahi discovery, `bench/final_suite.sh` |

## Final Verification Command

```bash
bash bench/final_suite.sh
```
