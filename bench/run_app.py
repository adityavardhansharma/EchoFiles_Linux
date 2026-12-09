#!/usr/bin/env python3
"""The running app: EchoFiles `main` vs this branch (and Nautilus' background service),
started in the background the way it runs after login, with a home folder of N files.

    python3 bench/run_app.py [--sizes 1,1000,10000,1000000] [--idle 30] [--churn 60]

Per variant and size, in a scratch HOME/XDG/runtime dir (so it runs beside the installed
EchoFiles and never touches real settings):
- index_ready_ns: start → the home index file is written (first index).
- Idle window: CPU used (ns, kernel per-process CPU clock, children included), thread
  wake-ups (context switches), RSS.
- Churn window: a file is created and deleted in ~/Downloads every second (a busy
  download folder); CPU, wake-ups and bytes written while the app keeps its index fresh.
Results: bench/results/app.jsonl.
"""
import argparse, json, os, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MAIN = os.environ.get("EF_MAIN", os.path.expanduser("~/.cache/ef-main"))
APP = {"main": f"{MAIN}/target/release/echofiles", "branch": f"{ROOT}/target/release/echofiles"}
EFBENCH = f"{ROOT}/bench/ops/target/release/efbench"
BASE = os.path.expanduser("~/.cache/ef-bench-app")
OUT = os.environ.get("EFBENCH_OUT", f"{ROOT}/bench/results/app.jsonl")
REAL_RUNTIME = os.environ["XDG_RUNTIME_DIR"]


def tree_pids(pid):
    """pid and all its descendants."""
    pids, frontier = [pid], [pid]
    while frontier:
        p = frontier.pop()
        try:
            for t in os.listdir(f"/proc/{p}/task"):
                for c in open(f"/proc/{p}/task/{t}/children").read().split():
                    pids.append(int(c)); frontier.append(int(c))
        except OSError:
            pass
    return pids


class Meter:
    """CPU ns, context switches and written bytes of a process tree, sampled often so
    short-lived children (the index worker) are counted too."""
    def __init__(self, pid):
        self.pid, self.cpu, self.ctx, self.wbytes = pid, {}, {}, {}

    def sample(self):
        for p in tree_pids(self.pid):
            try:
                self.cpu[p] = time.clock_gettime_ns(((~p) << 3) | 2)
                switches = 0
                for t in os.listdir(f"/proc/{p}/task"):
                    for line in open(f"/proc/{p}/task/{t}/status"):
                        if line.startswith(("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches")):
                            switches += int(line.split()[1])
                self.ctx[p] = max(self.ctx.get(p, 0), switches)
                for line in open(f"/proc/{p}/io"):
                    if line.startswith("write_bytes:"):
                        self.wbytes[p] = int(line.split()[1])
            except (OSError, ValueError):
                pass

    def totals(self):
        return sum(self.cpu.values()), sum(self.ctx.values()), sum(self.wbytes.values())


def rss_kb(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("VmRSS:"):
            return int(line.split()[1])
    return 0


def window(meter, seconds, action=None):
    meter.sample()
    c0, x0, w0 = meter.totals()
    end, tick = time.time() + seconds, 0
    while time.time() < end:
        if action and time.time() >= tick:
            action(); tick = time.time() + 1
        meter.sample()
        time.sleep(0.005)
    meter.sample()
    c1, x1, w1 = meter.totals()
    return {"cpu_ns": c1 - c0, "wakeups": x1 - x0, "written_bytes": w1 - w0, "seconds": seconds}


def run(variant, n, idle, churn):
    work = f"{BASE}/{variant}-{n}"
    subprocess.run(["rm", "-rf", work])
    home = f"{work}/home"
    for d in ("Downloads", ".config/echofiles", ".cache", ".local/share", ".local/state"):
        os.makedirs(f"{home}/{d}", exist_ok=True)
    subprocess.run([EFBENCH, "mk", "tree", f"{home}/Documents/corpus", str(n)], check=True)
    runtime = f"{work}/run"
    os.makedirs(runtime, mode=0o700)
    env = dict(os.environ, HOME=home, XDG_CONFIG_HOME=f"{home}/.config", XDG_CACHE_HOME=f"{home}/.cache", XDG_DATA_HOME=f"{home}/.local/share", XDG_STATE_HOME=f"{home}/.local/state",
               XDG_RUNTIME_DIR=runtime, WAYLAND_DISPLAY=os.path.join(REAL_RUNTIME, os.environ.get("WAYLAND_DISPLAY", "wayland-1")), ECHOFILES_APP_ID="echofiles-bench")
    index = None
    t0 = time.perf_counter_ns()
    proc = subprocess.Popen([APP[variant], "--background"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    meter = Meter(proc.pid)
    r = {"variant": variant, "n": n}
    try:
        deadline = time.time() + 1800
        while time.time() < deadline and proc.poll() is None:
            meter.sample()
            files = [f for f in os.listdir(f"{home}/.cache/echofiles/index")] if os.path.isdir(f"{home}/.cache/echofiles/index") else []
            if any(f.endswith(".efidx") for f in files):
                r["index_ready_ns"] = time.perf_counter_ns() - t0
                break
            time.sleep(0.001)
        # Let startup work finish before measuring idle.
        time.sleep(5)
        r["rss_kb_after_index"] = rss_kb(proc.pid)
        r["idle"] = window(meter, idle)
        r["rss_kb_idle"] = rss_kb(proc.pid)
        k = [0]
        def touch():
            p = f"{home}/Downloads/download-{k[0]}.part"
            open(p, "w").write("x"); os.remove(p); k[0] += 1
        r["churn"] = window(meter, churn, touch)
        r["rss_kb_end"] = rss_kb(proc.pid)
    finally:
        os.killpg(proc.pid, 15)
        try:
            proc.wait(10)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, 9)
        subprocess.run(["rm", "-rf", work])
    return r


def nautilus_idle(idle):
    """Nautilus' background service (what runs after login), idle."""
    work = f"{BASE}/nautilus"
    subprocess.run(["rm", "-rf", work])
    home = f"{work}/home"
    os.makedirs(home)
    env = dict(os.environ, HOME=home, XDG_CONFIG_HOME=f"{home}/.config", XDG_CACHE_HOME=f"{home}/.cache", XDG_DATA_HOME=f"{home}/.local/share", XDG_STATE_HOME=f"{home}/.local/state")
    code = f"""
import subprocess, time, json, sys
sys.path.insert(0, {os.path.join(ROOT, 'bench')!r})
from run_app import Meter, window, rss_kb
p = subprocess.Popen(["nautilus", "--gapplication-service"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(8)
m = Meter(p.pid)
r = {{"variant": "nautilus", "n": 0, "rss_kb_idle": rss_kb(p.pid), "idle": window(m, {idle})}}
p.terminate()
print("\\n" + json.dumps(r))
"""
    res = subprocess.run(["dbus-run-session", "--", "python3", "-c", code], env=env, capture_output=True, text=True)
    out = res.stdout
    if "{" not in out: sys.stderr.write(res.stderr[-1500:])
    subprocess.run(["rm", "-rf", work])
    import re
    m = re.findall(r'\{"variant": "nautilus".*\}', out)
    if m:
        return json.loads(m[-1])
    return {"variant": "nautilus", "failed": True}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sizes", default="1,1000,10000,1000000")
    ap.add_argument("--idle", type=int, default=30)
    ap.add_argument("--churn", type=int, default=60)
    a = ap.parse_args()
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    for n in [int(s) for s in a.sizes.split(",")]:
        for variant in ("main", "branch"):
            r = run(variant, n, a.idle, a.churn)
            open(OUT, "a").write(json.dumps(r) + "\n")
            print(json.dumps(r), flush=True)
    r = nautilus_idle(a.idle)
    open(OUT, "a").write(json.dumps(r) + "\n")
    print(json.dumps(r), flush=True)


if __name__ == "__main__":
    main()
