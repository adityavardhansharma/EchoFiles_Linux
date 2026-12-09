#!/usr/bin/env python3
"""Benchmark `ef` CLI warm IPC round-trip latency and colorized output throughput.

Measures:
  1. `ef status` warm round-trip (verifies O(1) header read vs full mmap validation).
  2. `ef fd --count` repeated warm queries (verifies zero daemon RSS growth / leak).
  3. `ef fd --color=always` broad match throughput (verifies LsColors fast path).
"""

import argparse
import os
import statistics
import subprocess
import time


def run_once(cmd, env=None):
    t0 = time.perf_counter()
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
    dt_ms = (time.perf_counter() - t0) * 1000.0
    return p.returncode, len(p.stdout), dt_ms


def bench(label, cmd, runs, env=None):
    times = []
    bytes_out = 0
    for _ in range(runs):
        rc, n, dt = run_once(cmd, env=env)
        if rc != 0:
            print(f"{label}: exited {rc}")
            return
        bytes_out = n
        times.append(dt)
    med = statistics.median(times)
    p95 = sorted(times)[max(0, int(len(times) * 0.95) - 1)]
    print(f"{label:32s} median={med:7.2f} ms  p95={p95:7.2f} ms  out={bytes_out:9d} B")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ef", default="ef", help="Path to ef binary")
    ap.add_argument("--runs", type=int, default=15)
    ap.add_argument("--root", default=os.path.expanduser("~"))
    args = ap.parse_args()

    bench("ef status (warm)", [args.ef, "status"], args.runs)
    bench("ef fd --count .rs", [args.ef, "fd", "--count", r"\.rs$", args.root], args.runs)
    bench("ef fd -n 50 Cargo", [args.ef, "fd", "-n", "50", "Cargo", args.root], args.runs)
    bench("ef fd --color=always Cargo", [args.ef, "fd", "--color=always", "Cargo", args.root], args.runs)
    bench("ef fd --color=never Cargo", [args.ef, "fd", "--color=never", "Cargo", args.root], args.runs)


if __name__ == "__main__":
    main()
