#!/usr/bin/env python3
"""bench/compare.py (window open → stable listing, RSS, CPU) for EchoFiles `main`, this
branch and Nautilus. Each EchoFiles build runs with a scratch runtime/state/cache dir (so it
doesn't hand off to the installed instance) and the index off, so only opening and listing
are measured.

    python3 bench/compare_versions.py [runs]     → bench/results/compare.json
"""
import json, os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compare

ROOT = compare.ROOT
MAIN = os.environ.get("EF_MAIN", os.path.expanduser("~/.cache/ef-main"))
SCRATCH = os.path.expanduser("~/.cache/ef-bench-compare")
WAYLAND = os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ.get("WAYLAND_DISPLAY", "wayland-1"))


def echofiles(binary, tag):
    base = f"{SCRATCH}/{tag}"
    for d in ("run", "state", "cache", "config/echofiles"):
        os.makedirs(f"{base}/{d}", exist_ok=True)
    os.chmod(f"{base}/run", 0o700)
    with open(f"{base}/config/echofiles/settings.toml", "w") as f:
        f.write("[search]\nindex = false\n")
    env = [f"XDG_RUNTIME_DIR={base}/run", f"WAYLAND_DISPLAY={WAYLAND}", f"XDG_STATE_HOME={base}/state", f"XDG_CACHE_HOME={base}/cache", f"XDG_CONFIG_HOME={base}/config"]
    return lambda d: ["env", *env, binary, d]


compare.APPS = {
    "EchoFiles main": echofiles(f"{MAIN}/target/release/echofiles", "main"),
    "EchoFiles branch": echofiles(f"{ROOT}/target/release/echofiles", "branch"),
    "Nautilus": compare.APPS["Nautilus"],
}
compare.RUNS = int(sys.argv[1]) if len(sys.argv) > 1 else 3
results_path = os.path.join(ROOT, "bench/results.json")
saved = open(results_path).read() if os.path.exists(results_path) else None
compare.main()
# compare.main writes bench/results.json; keep the old file and move this run's to results/.
os.makedirs(os.path.join(ROOT, "bench/results"), exist_ok=True)
os.replace(results_path, os.path.join(ROOT, "bench/results/compare.json"))
if saved is not None:
    open(results_path, "w").write(saved)
