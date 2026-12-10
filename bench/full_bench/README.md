# `ef-full-bench` — 100% Synthetic Subsystem Benchmark Suite

Measures EchoFiles' core, index, cloud, protocol, audio, and thumbnail subsystems using **only generated synthetic data** (zero personal files touched):

1. **Core 100k Sort** (`Name`, `Size`, `Modified`, `Kind` — requires synthetic corpus at `~/.cache/echofiles-bench/d100k` generated via `cargo run --release -p echofiles-core --bin mkcorpus -- ~/.cache/echofiles-bench/d100k 100000`).
2. **`EFIDX004` O(1) Open, `peek_header`, Precomputed Trigrams & Search** (100k synthetic entries).
3. **Cloud `Catalog` 100k O(1) Mutations + `redb` Binary Load/Save**.
4. **`EchoProto v1` `quinn` QUIC Loopback**: `EchoFS` `Stat` RPC RTT, 64 MiB single-stream BBR bulk throughput, 500 small-file `zstd` batch transfer, and Opus 20 ms DTX voice encode/decode latency & bitrate.
5. **4K (`3840×2160 → 256×144`) Thumbnail Resize**: runtime-dispatched `fast_image_resize` SIMD vs scalar `image::thumbnail`.

## Run

```bash
cargo run --release --manifest-path bench/full_bench/Cargo.toml
```
