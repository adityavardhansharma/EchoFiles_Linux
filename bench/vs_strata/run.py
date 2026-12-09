#!/usr/bin/env python3
"""EchoFiles vs Strata, both run locally on this machine, measured the same way.

    python3 bench/vs_strata/run.py TEST [--rounds N] [--sizes 1000,10000,100000] [--only APP]

Tests (results appended to bench/results/vs_strata/TEST.jsonl, one JSON object per run):

Strata's benchmarks
  open     Strata's performance baseline (docs/performance-baseline.md): open its 1k/10k/100k
           fixture folders. Window mapped, pixels stable (listing drawn), CPU settled, peak
           RSS/PSS, CPU time; plus each app's own startup/listing log lines.
  scroll   Strata's scripts/benchmark-scroll.py method on its mixed/images/folders fixtures:
           settle, warm pass, then 100 steps down + 100 up at 30/s (arrow keys), main-thread
           and process CPU per step; then 5 s idle: main-thread CPU % and wake-ups/s.
  thumbs   Strata's website chart: open a media folder (thumbnail view), time until the
           process tree's CPU settles, CPU time, peak memory.
  delete   Strata's scripts/benchmark-delete.sh tree (100k empty files in 256 folders),
           permanently deleted from the app (Shift+Delete, confirm): time until it's gone.

EchoFiles' benchmarks (bench/run_app.py, bench/run_ops.py), done through each app's window
  idle     A 100k folder open: 20 s idle (CPU, wake-ups, memory), then 30 s where a file is
           created and removed in it every second (live refresh cost).
  ops      Copy / move to another drive / trash / undo trash of N files, from the keyboard
           (Ctrl+A, Ctrl+C|X, Ctrl+L path, Ctrl+V, Delete, Ctrl+Z). Time from the key press to
           every file in place (filesystem), and to the app settling.

Rounds alternate the apps; one warm-up round is run first and not recorded.
"""
import argparse, json, os, re, statistics, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import harness as h

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = f"{ROOT}/bench/results/vs_strata"
SHOTS = f"{OUT}/shots"
OPS = f"{h.BASE}/ops"
XFS = "/dev/shm/vs-strata"


def record(test, r):
    os.makedirs(OUT, exist_ok=True)
    open(f"{OUT}/{test}.jsonl", "a").write(json.dumps(r) + "\n")
    brief = {k: (round(v, 1) if isinstance(v, float) else v) for k, v in r.items() if not isinstance(v, (dict, list))}
    print(json.dumps(brief), flush=True)


def num(pattern, text, last=False):
    m = re.findall(pattern, text)
    if not m:
        return None
    return float(m[-1] if last else m[0])


def app_log(app, text):
    """The apps' own timing lines (each measures from its own process start)."""
    if app == "EchoFiles":
        return {
            "log_first_frame_ms": num(r"startup: first frame ([\d.]+) ms", text),
            "log_names_ms": num(r"names ([\d.]+) ms", text, last=True),
            "log_sort_ms": num(r"sort ([\d.]+) ms", text, last=True),
            "log_metadata_ms": num(r"metadata ([\d.]+) ms", text, last=True),
        }
    return {
        "log_window_ms": num(r"application window presented elapsed_ms=(\d+)", text),
        "log_first_batch_ready_ms": num(r"first directory batch ready .*?elapsed_ms=(\d+)", text),
        "log_first_batch_rendered_ms": num(r"first directory batch rendered .*?elapsed_ms=(\d+)", text),
        "log_load_finished_ms": num(r"directory load finished .*?elapsed_ms=(\d+)", text),
        "log_publication_finished_ms": num(r"directory publication finished .*?elapsed_ms=(\d+)", text),
    }


WARMUP = True


def rounds(apps, n):
    """Warm-up round (not recorded), then n rounds alternating which app goes first."""
    if WARMUP:
        yield -1, list(apps)
    for r in range(n):
        yield r, list(apps) if r % 2 == 0 else list(reversed(apps))


def settle_quiet(win, meter, minimum=1.0):
    time.sleep(minimum)
    return h.wait_settled(win, meter)


# ---------------- Strata's benchmarks ----------------

def t_open(apps, a):
    for n in a.sizes:
        folder = f"{h.FIX}/{n}"
        for r, order in rounds(apps, a.rounds):
            for app in order:
                sc = h.scratch(app, f"open-{n}")
                win = h.launch(app, sc, [folder])
                m = h.Meter(win.pid)
                stable = h.wait_stable(win, m)
                settled = h.wait_settled(win, m)
                res = {"test": "open", "app": app, "n": n, "round": r, "window_ms": win.t_window, "stable_ms": stable,
                       "settled_ms": settled, "cpu_ms": m.cpu_ms(), "peak_rss_kb": m.peak_rss, "peak_pss_kb": m.peak_pss}
                if r == 0:
                    h.save_shot(win, f"{SHOTS}/open-{n}-{app}.png")
                h.close(win)
                res.update(app_log(app, h.read_log(sc)))
                if r >= 0:
                    record("open", res)


def scroll_pass(win, steps, rate):
    gap = str(int(1000 / rate))
    for key in ("Down", "Up"):
        args = []
        for i in range(steps):
            args += ["-k", key] + (["-s", gap] if i < steps - 1 else [])
        h.keys(win, *args)


def t_scroll(apps, a):
    steps, rate, idle_s = 100, 30.0, 5.0
    for fixture in (a.fixtures or ["mixed", "images", "folders"]):
        folder = f"{h.FIX}/scroll/{fixture}"
        for r, order in rounds(apps, a.rounds):
            for app in order:
                sc = h.scratch(app, f"scroll-{fixture}")
                win = h.launch(app, sc, [folder])
                m = h.Meter(win.pid)
                time.sleep(4.0)
                h.wait_settled(win, m)
                h.focus(win)
                scroll_pass(win, steps, rate)          # warm pass
                settle_quiet(win, m)
                main0, proc0, tree0 = h.main_thread_ms(win.pid), h.process_ms(win.pid), m.cpu_ms()
                t0 = time.perf_counter()
                scroll_pass(win, steps, rate)
                secs = time.perf_counter() - t0
                m.sample()
                main1, proc1, tree1 = h.main_thread_ms(win.pid), h.process_ms(win.pid), m.cpu_ms()
                settle_quiet(win, m)
                im0, iw0, aw0 = h.main_thread_ms(win.pid), h.main_thread_wakeups(win.pid), h.all_wakeups(win.pid)
                time.sleep(idle_s)
                im1, iw1, aw1 = h.main_thread_ms(win.pid), h.main_thread_wakeups(win.pid), h.all_wakeups(win.pid)
                if r == 0:
                    h.save_shot(win, f"{SHOTS}/scroll-{fixture}-{app}.png")
                h.close(win)
                res = {"test": "scroll", "app": app, "fixture": fixture, "round": r, "steps": 2 * steps, "scroll_s": secs,
                       "main_cpu_per_step_ms": (main1 - main0) / (2 * steps), "process_cpu_per_step_ms": (proc1 - proc0) / (2 * steps),
                       "tree_cpu_per_step_ms": (tree1 - tree0) / (2 * steps), "main_cpu_percent": (main1 - main0) / 10 / secs,
                       "idle_main_cpu_percent": (im1 - im0) / 10 / idle_s, "idle_main_wakeups_s": (iw1 - iw0) / idle_s,
                       "idle_all_wakeups_s": h.wake_delta(aw0, aw1) / idle_s}
                if r >= 0:
                    record("scroll", res)


MEDIA = ["jpeg-2000", "jpg-png", "webp-tiff", "mp4-webm", "pdf", "videos-jpegs"]


def thumbs_made(sc):
    n = 0
    for root, _, files in os.walk(f"{sc['home']}/.cache"):
        n += sum(1 for f in files if f.endswith((".png", ".jpg", ".webp", ".thumb")))
    return n


def t_thumbs(apps, a):
    for fixture in (a.fixtures or MEDIA):
        folder = f"{h.FIX}/media/{fixture}"
        for r, order in rounds(apps, a.rounds):
            for app in order:
                sc = h.scratch(app, f"thumbs-{fixture}", view="grid")
                win = h.launch(app, sc, [folder])
                m = h.Meter(win.pid)
                if app == "EchoFiles" and fixture == "pdf":
                    # The installed build opens a folder with no images as a list despite the
                    # Grid setting; switch it to grid at once (counted in its time from launch).
                    h.keys(win, "-M", "ctrl", "-k", "2", "-m", "ctrl")
                stable = h.wait_stable(win, m, timeout=180)
                settled = h.wait_settled(win, m, timeout=300)
                res = {"test": "thumbs", "app": app, "fixture": fixture, "round": r, "window_ms": win.t_window,
                       "stable_ms": stable, "settled_ms": settled, "cpu_ms": m.cpu_ms(),
                       "peak_rss_kb": m.peak_rss, "peak_pss_kb": m.peak_pss, "thumb_files": thumbs_made(sc)}
                if r == 0:
                    h.save_shot(win, f"{SHOTS}/thumbs-{fixture}-{app}.png")
                h.close(win)
                if r >= 0:
                    record("thumbs", res)


def make_delete_tree(root, n):
    """Strata's create_delete_benchmark_tree: n empty files spread over 256 folders."""
    os.makedirs(root)
    for d in range(min(256, max(n, 1))):
        os.mkdir(f"{root}/dir-{d}")
    for i in range(n):
        open(f"{root}/dir-{i % 256}/item-{i}", "w").close()
    os.sync()


def wait_until(cond, timeout):
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < timeout:
        if cond():
            return True
        time.sleep(0.02)
    return False


def t_delete(apps, a):
    for n in a.sizes:
        for r, order in rounds(apps, a.rounds):
            for app in order:
                parent = f"{OPS}/delete"
                subprocess.run(["rm", "-rf", parent])
                target = f"{parent}/benchmark-tree"
                make_delete_tree(target, n)
                sc = h.scratch(app, "delete", view="list")
                win = h.launch(app, sc, [parent])
                m = h.Meter(win.pid)
                time.sleep(1.0)
                h.wait_settled(win, m)
                h.focus(win)
                select_first(win, app)
                h.wait_settled(win, m)
                h.keys(win, "-M", "shift", "-k", "Delete", "-m", "shift")
                time.sleep(0.6)
                h.wait_settled(win, m)
                if a.trial:
                    h.save_shot(win, f"{SHOTS}/trial-delete-confirm-{app}.png")
                if app == "EchoFiles":
                    h.hover(win, 915, 450)   # "Delete permanently" (its dialog has no default key)
                m0 = m.cpu_ms()
                t0 = time.perf_counter()
                if app == "EchoFiles":
                    h.press(win)
                else:
                    h.keys(win, "-k", "Return")
                gone = wait_until(lambda: not os.path.exists(target), a.timeout)
                t_gone = (time.perf_counter() - t0) * 1000
                done = h.wait_settled(win, m, start=t0)
                res = {"test": "delete", "app": app, "n": n, "round": r, "gone_ms": t_gone if gone else None,
                       "settled_ms": done, "cpu_ms": m.cpu_ms() - m0}
                if a.trial:
                    h.save_shot(win, f"{SHOTS}/trial-delete-after-{app}.png")
                h.close(win)
                subprocess.run(["rm", "-rf", parent])
                if r >= 0:
                    record("delete", res)


def select_first(win, app):
    """Put the keyboard cursor on the first item of the listing."""
    h.keys(win, "-k", "Home")
    time.sleep(0.2)
    if app == "EchoFiles":
        # Home moves EchoFiles' cursor; Space would toggle preview, so nothing else needed.
        pass


# ---------------- EchoFiles' benchmarks ----------------

def t_idle(apps, a):
    folder = f"{h.FIX}/100000"
    for r, order in rounds(apps, a.rounds):
        for app in order:
            sc = h.scratch(app, "idle")
            win = h.launch(app, sc, [folder])
            m = h.Meter(win.pid)
            time.sleep(2.0)
            h.wait_settled(win, m)
            time.sleep(3.0)
            def window(seconds, action=None):
                m.sample(memory=True)
                c0, w0 = m.cpu_ms(), h.all_wakeups(win.pid)
                end, tick = time.time() + seconds, 0
                while time.time() < end:
                    if action and time.time() >= tick:
                        action(); tick = time.time() + 1
                    m.sample(memory=True)
                    time.sleep(0.1)
                m.sample(memory=True)
                return (m.cpu_ms() - c0), h.wake_delta(w0, h.all_wakeups(win.pid)) / seconds
            m.peak_rss = m.peak_pss = 0
            idle_cpu, idle_wk = window(20)
            rss_idle, pss_idle = m.peak_rss, m.peak_pss
            k = [0]
            def churn():
                p = f"{folder}/zz-download-{k[0]}.part"
                open(p, "w").write("x")
                time.sleep(0.4)
                os.remove(p); k[0] += 1
            churn_cpu, churn_wk = window(30, churn)
            h.close(win)
            res = {"test": "idle", "app": app, "round": r, "idle_cpu_ms_per_s": idle_cpu / 20, "idle_wakeups_s": idle_wk,
                   "idle_rss_kb": rss_idle, "idle_pss_kb": pss_idle, "churn_cpu_ms_per_s": churn_cpu / 30, "churn_wakeups_s": churn_wk}
            if r >= 0:
                record("idle", res)


def make_flat(d, n):
    os.makedirs(d)
    body = b"x" * 4096
    for i in range(n):
        with open(f"{d}/file-{i:06d}.dat", "wb") as f:
            f.write(body)


def navigate(win, m, path):
    h.keys(win, "-M", "ctrl", "-k", "l", "-m", "ctrl")
    time.sleep(0.4)
    h.keys(win, "-M", "ctrl", "-k", "a", "-m", "ctrl")
    h.keys(win, path)
    h.keys(win, "-k", "Return")
    time.sleep(0.8)
    h.wait_settled(win, m)


def t_ops(apps, a):
    for n in a.sizes:
        for opname in (a.ops or ["copy", "move_xfs", "trash", "undo_trash"]):
            for r, order in rounds(apps, a.rounds):
                for app in order:
                    res = one_op(app, opname, n, r, a)
                    if r >= 0 and res:
                        record("ops", res)


def one_op(app, opname, n, r, a):
    src, dst = f"{OPS}/src", (f"{XFS}/dst" if opname == "move_xfs" else f"{OPS}/dst")
    subprocess.run(["rm", "-rf", OPS, XFS])
    make_flat(src, n)
    os.makedirs(dst)
    os.sync()
    sc = h.scratch(app, f"ops-{opname}", view="list")
    win = h.launch(app, sc, [src])
    m = h.Meter(win.pid)
    time.sleep(1.0)
    h.wait_settled(win, m)
    h.focus(win)
    res = {"test": "ops", "app": app, "op": opname, "n": n, "round": r}
    try:
        if opname in ("copy", "move_xfs"):
            h.keys(win, "-M", "ctrl", "-k", "a", "-m", "ctrl")
            time.sleep(0.3); h.wait_settled(win, m)
            h.keys(win, "-M", "ctrl", "-k", "c" if opname == "copy" else "x", "-m", "ctrl")
            time.sleep(0.3); h.wait_settled(win, m)
            navigate(win, m, dst)
            if a.trial:
                h.save_shot(win, f"{SHOTS}/trial-{opname}-before-{app}.png")
            m0 = m.cpu_ms(); t0 = time.perf_counter()
            h.keys(win, "-M", "ctrl", "-k", "v", "-m", "ctrl")
            if opname == "copy":
                ok = wait_until(lambda: h.count(dst) >= n, a.timeout)
            else:
                ok = wait_until(lambda: h.count(dst) >= n and h.count(src) == 0, a.timeout)
        elif opname in ("trash", "undo_trash"):
            h.keys(win, "-M", "ctrl", "-k", "a", "-m", "ctrl")
            time.sleep(0.3); h.wait_settled(win, m)
            m0 = m.cpu_ms(); t0 = time.perf_counter()
            h.keys(win, "-k", "Delete")
            ok = wait_until(lambda: h.count(src) == 0, a.timeout)
            if opname == "undo_trash":
                h.wait_settled(win, m)
                if a.trial:
                    h.save_shot(win, f"{SHOTS}/trial-undo-before-{app}.png")
                m0 = m.cpu_ms(); t0 = time.perf_counter()
                h.keys(win, "-M", "ctrl", "-k", "z", "-m", "ctrl")
                ok = wait_until(lambda: h.count(src) >= n, a.timeout)
        t_files = (time.perf_counter() - t0) * 1000
        settled = h.wait_settled(win, m, start=t0)
        res.update({"files_ms": t_files if ok else None, "settled_ms": settled, "cpu_ms": m.cpu_ms() - m0,
                    "done": ok, "dst": h.count(dst), "src": h.count(src)})
        if a.trial:
            h.save_shot(win, f"{SHOTS}/trial-{opname}-after-{app}.png")
    finally:
        h.close(win)
        subprocess.run(["rm", "-rf", OPS, XFS] + ([] if a.trial else [sc["root"]]))
    return res


TESTS = {"open": t_open, "scroll": t_scroll, "thumbs": t_thumbs, "delete": t_delete, "idle": t_idle, "ops": t_ops}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("test", choices=list(TESTS))
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--sizes", default="1000,10000,100000")
    ap.add_argument("--only", choices=list(h.APPS))
    ap.add_argument("--fixtures", default="")
    ap.add_argument("--ops", default="")
    ap.add_argument("--timeout", type=float, default=600)
    ap.add_argument("--trial", action="store_true", help="save step screenshots")
    ap.add_argument("--no-warmup", action="store_true")
    a = ap.parse_args()
    global WARMUP
    WARMUP = not a.no_warmup
    a.sizes = [int(s) for s in a.sizes.split(",")]
    a.fixtures = [f for f in a.fixtures.split(",") if f]
    a.ops = [o for o in a.ops.split(",") if o]
    os.makedirs(SHOTS, exist_ok=True)
    apps = [a.only] if a.only else list(h.APPS)
    TESTS[a.test](apps, a)


if __name__ == "__main__":
    main()
