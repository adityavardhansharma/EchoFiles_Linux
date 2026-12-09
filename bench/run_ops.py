#!/usr/bin/env python3
"""EchoFiles `main` vs this branch vs Nautilus: file operations, index and search at
1, 1,000, 10,000 and 1,000,000 files. Results go to bench/results/ops.jsonl (one JSON
object per measurement, times in nanoseconds); `bench/ops_report.py` turns them into tables.

    python3 bench/run_ops.py [--sizes 1,1000,10000,1000000] [--only test,test] [--cap 1800]

Needs: bench/ops built against both checkouts (efbench), the `main` worktree at
$EF_MAIN (default /tmp/ef-main) with `ef` built, nautilus, dbus-run-session, Hyprland.

- EchoFiles is timed through its engine crates (bench/ops/src/main.rs runs the same calls
  as the app), Nautilus through its own engine over D-Bus (bench/nautilus_op.py).
- Each measurement gets a fresh fixture on the btrfs home disk (~/.cache/ef-bench), a
  scratch Trash/XDG dirs, and a `sync` before the clock starts. Cross-filesystem moves go to
  /dev/shm (tmpfs); at 1M files those fixtures are empty files to fit in RAM.
- Variants alternate within each repetition. A size is skipped when the previous size
  timed out or its median, scaled linearly, would exceed --cap seconds; that projection is
  recorded instead.
- Resumable: measurements already in ops.jsonl are not repeated.
"""
import argparse, json, os, re, shutil, statistics, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MAIN = os.environ.get("EF_MAIN", os.path.expanduser("~/.cache/ef-main"))
BIN = {"main": f"{MAIN}/bench/ops/target/release/efbench", "branch": f"{ROOT}/bench/ops/target/release/efbench"}
EF = {"main": f"{MAIN}/target/release/ef", "branch": f"{ROOT}/target/release/ef"}
NAUT = f"{ROOT}/bench/nautilus_op.py"
BASE = os.path.expanduser("~/.cache/ef-bench")
XFS = "/dev/shm/ef-bench"
OUT = os.environ.get("EFBENCH_OUT", f"{ROOT}/bench/results/ops.jsonl")
REPS = json.loads(os.environ["EFBENCH_REPS"]) if "EFBENCH_REPS" in os.environ else {1: 7, 1000: 5, 10000: 3, 1000000: 1}
ALL3 = ["main", "branch", "nautilus"]
EF2 = ["main", "branch"]

# id: (description, variants)
TESTS = {
    "copy_files": ("Copy N selected files to another folder (same disk)", ALL3),
    "copy_folder": ("Copy one folder holding N files (same disk)", ALL3),
    "move_files": ("Move N selected files to another folder (same disk)", ALL3),
    "move_files_xfs": ("Move N selected files to another drive (home → /dev/shm)", ALL3),
    "merge_replace": ("Paste a folder of N files onto a same-named folder: Merge, Replace all", ALL3),
    "undo_copy": ("Undo copying N files", ALL3),
    "undo_move_xfs": ("Undo moving N files to another drive", ALL3),
    "undo_merge": ("Undo a merge that replaced N files", ALL3),
    "trash_files": ("Move N selected files to the Trash", ALL3),
    "restore_trash": ("Undo trashing N files (restore from Trash)", ALL3),
    "trash_samename": ("Trash N files that share one name (README.md in N folders)", ALL3),
    "duplicate_name": ("Paste a copy where N earlier copies exist (naming the new copy)", ALL3),
    "index_build": ("Index N files (crawl + save; Nautilus: localsearch until idle)", ALL3),
    "index_rebuild_unchanged": ("Rebuild + save the index of N unchanged files", EF2),
    "search_e": ("Everywhere search, one letter “e” (every name matches)", ALL3),
    "search_report": ("Everywhere search “report” (1 in 16 names match)", ALL3),
    "search_none": ("Everywhere search “zqxj” (no match)", ALL3),
    "phone_search": ("Type “report” into search with the offline phone index of N names", EF2),
    "cli_find": ("`ef find e --limit 50` end to end (process start to exit)", EF2),
}


def sh(*cmd, env=None, timeout=None, check=True):
    return subprocess.run(cmd, env=env, timeout=timeout, check=check, capture_output=True, text=True)


def rm(path):
    if os.path.lexists(path):
        subprocess.run(["rm", "-rf", "--one-file-system", path], check=False)


def mk(kind, path, n, empty=False):
    sh(BIN["branch"], "mk", kind, path, str(n), *(["--empty"] if empty else []))


def count(path):
    try:
        with os.scandir(path) as it:
            return sum(1 for _ in it)
    except FileNotFoundError:
        return 0


def last_json(text):
    for line in reversed(text.strip().splitlines()):
        m = re.search(r"\{.*\}\s*$", line)
        if m:
            try:
                return json.loads(m.group(0))
            except json.JSONDecodeError:
                continue
    return None


def env_for(work, variant, home=None):
    e = dict(os.environ)
    if variant == "nautilus":
        h = home or f"{work}/home"
        os.makedirs(h, exist_ok=True)
        e.update(HOME=h, XDG_DATA_HOME=f"{work}/xdg/data", XDG_CONFIG_HOME=f"{work}/xdg/config", XDG_CACHE_HOME=f"{work}/xdg/cache", XDG_STATE_HOME=f"{work}/xdg/state")
    else:
        e.update(XDG_DATA_HOME=f"{work}/data", XDG_CONFIG_HOME=f"{work}/config", XDG_CACHE_HOME=f"{work}/cache", XDG_STATE_HOME=f"{work}/state")
    return e


def run_variant(variant, op, args, env, cap):
    if variant == "nautilus":
        env = dict(env, EFBENCH_TIMEOUT=str(cap))
        cmd = ["dbus-run-session", "--", "python3", NAUT, op, *args]
    else:
        cmd = [BIN[variant], "op", op, *args]
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
    try:
        out, err = p.communicate(timeout=cap + 120)
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, 9)
        p.communicate()
        return {"timeout": True}
    r = last_json(out)
    if r is None:
        return {"failed": True, "stderr": err[-800:]}
    return r


# ----------------------------------------------------------------------------- tests

def file_op(test, n, variant, work, cap):
    """Fresh-fixture tests. Returns the result with a `check` of the end state."""
    src, dst = f"{work}/src", f"{work}/dst"
    xdst = f"{XFS}/{os.path.basename(work)}"
    os.makedirs(dst, exist_ok=True)
    e = env_for(work, variant)
    check = None
    if test in ("copy_files", "move_files", "undo_copy", "trash_files", "restore_trash"):
        mk("flat", src, n)
        op = {"copy_files": "copy", "move_files": "move", "undo_copy": "undo_copy", "trash_files": "trash", "restore_trash": "restore"}[test]
        args = [src] if op in ("trash", "restore") else [src, dst]
        r = run_variant(variant, op, args, e, cap)
        want = {"copy": (n, n), "move": (0, n), "undo_copy": (n, 0), "trash": (0, 0), "restore": (n, 0)}[op]
        check = (count(src), count(dst)) == want or f"src={count(src)} dst={count(dst)}, expected {want}"
    elif test == "copy_folder":
        mk("flat", f"{src}/folder", n)
        r = run_variant(variant, "copy1", [f"{src}/folder", dst], e, cap)
        check = count(f"{dst}/folder") == n or f"copied {count(f'{dst}/folder')}"
    elif test in ("move_files_xfs", "undo_move_xfs"):
        mk("flat", src, n, empty=n >= 1_000_000)
        os.makedirs(xdst, exist_ok=True)
        op = "move" if test == "move_files_xfs" else "undo_move"
        r = run_variant(variant, op, [src, xdst], e, cap)
        want = (0, n) if op == "move" else (n, 0)
        check = (count(src), count(xdst)) == want or f"src={count(src)} dst={count(xdst)}, expected {want}"
    elif test in ("merge_replace", "undo_merge"):
        mk("flat", f"{src}/music", n)
        mk("flat", f"{dst}/music", n)
        old = sorted(os.listdir(f"{dst}/music"))[0]
        old_ino = os.stat(f"{dst}/music/{old}").st_ino
        r = run_variant(variant, "merge" if test == "merge_replace" else "undo_merge", [f"{src}/music", dst], e, cap)
        names = os.listdir(f"{dst}/music") if os.path.isdir(f"{dst}/music") else []
        landed = sum(not x.startswith(".") for x in names)
        r_left = sum(x.startswith(".echofiles-") for x in names)
        try:
            ino = os.stat(f"{dst}/music/{old}").st_ino
        except FileNotFoundError:
            ino = None
        if r_left:
            r["leftover_recovery_entries"] = r_left
        if test == "merge_replace":
            check = (landed == n and ino not in (None, old_ino)) or f"dst holds {landed} files; first file replaced: {ino not in (None, old_ino)}"
        else:
            check = (landed == n and ino == old_ino) or f"after undo dst/music holds {landed} of the {n} original files"
    elif test == "trash_samename":
        mk("samename", src, n)
        r = run_variant(variant, "trash_samename", [src], e, cap)
        left = sum(os.path.exists(f"{src}/{d}/README.md") for d in os.listdir(src)) if os.path.isdir(src) else 0
        check = left == 0 or f"{left} not trashed"
    elif test == "duplicate_name":
        mk("copies-nautilus" if variant == "nautilus" else "copies", src, n)
        r = run_variant(variant, "duplicate", [src], e, cap)
        check = count(src) == n + 2 or f"{count(src)} entries, expected {n + 2}"
    else:
        raise ValueError(test)
    rm(xdst)
    if check is not True and not r.get("timeout"):
        r["check"] = check
    elif check is True:
        r["check"] = "ok"
    return r


def shared_tree(n):
    """A read-only tree of N files shared by the index and search tests."""
    home = f"{BASE}/shared-{n}/home"
    tree = f"{home}/tree"
    if not os.path.exists(f"{tree}/.done"):
        rm(f"{BASE}/shared-{n}")
        mk("tree", tree, n)
        open(f"{tree}/.done", "w").close()
    return home, tree


QUERIES = {"search_e": "e", "search_report": "report", "search_none": "zqxj"}


def read_op(test, n, variant, work, cap):
    home, tree = shared_tree(n)
    reps = "5" if n < 1_000_000 else "3"
    if test in ("index_build", "index_rebuild_unchanged"):
        if variant == "nautilus":
            return run_variant(variant, "index", [tree], env_for(work, variant), cap)
        r = run_variant(variant, "index", [tree, f"{work}/idx.efidx"], env_for(work, variant), cap)
        if test == "index_rebuild_unchanged" and "rebuild_ns" in r:
            r = {"ns": r["rebuild_ns"], "crawl_ns": r["rebuild_crawl_ns"], "save_ns": r["rebuild_save_ns"], "save_bytes": r["rebuild_save_bytes"], "entries": r["entries"]}
        return r
    if test in QUERIES:
        if variant == "nautilus":
            return run_variant(variant, "search", [QUERIES[test], reps, tree], env_for(work, variant, home=home), cap)
        idx = f"{BASE}/shared-{n}/{variant}.efidx"
        if not os.path.exists(idx):
            run_variant(variant, "index", [tree, idx], env_for(work, variant), cap)
        return run_variant(variant, "search", [idx, tree, QUERIES[test], reps], env_for(work, variant), cap)
    if test == "phone_search":
        e = env_for(work, variant)
        mk("phone", f"{work}/state/echofiles/phone-index", n)
        return run_variant(variant, "phone", ["report"], e, cap)
    if test == "cli_find":
        e = env_for(work, variant)
        os.makedirs(f"{work}/config/echofiles", exist_ok=True)
        with open(f"{work}/config/echofiles/settings.toml", "w") as f:
            f.write(f'[search]\nroots = ["{tree}"]\n')
        run_variant(variant, "index", [tree, "auto"], e, cap)
        cmd = [EF[variant], "find", "e", "--limit", "50"]
        subprocess.run(cmd, env=e, capture_output=True)  # warm-up
        times, lines = [], 0
        for _ in range(int(reps)):
            t = time.perf_counter_ns()
            p = subprocess.run(cmd, env=e, capture_output=True)
            times.append(time.perf_counter_ns() - t)
            lines = p.stdout.count(b"\n")
        return {"ns": sorted(times)[len(times) // 2], "times_ns": times, "shown": lines}
    raise ValueError(test)


# ------------------------------------------------------------------------------ main

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sizes", default="1,1000,10000,1000000")
    ap.add_argument("--only", default="")
    ap.add_argument("--variants", default="main,branch,nautilus")
    ap.add_argument("--cap", type=float, default=1800.0, help="seconds per measurement")
    a = ap.parse_args()
    sizes = [int(s) for s in a.sizes.split(",")]
    tests = [t for t in TESTS if not a.only or t in a.only.split(",")]
    variants = a.variants.split(",")
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    done = {}
    if os.path.exists(OUT):
        for line in open(OUT):
            r = json.loads(line)
            done.setdefault((r["test"], r["variant"], r["n"]), []).append(r)
    os.makedirs(BASE, exist_ok=True)
    os.makedirs(XFS, exist_ok=True)
    for test in tests:
        desc, allowed = TESTS[test]
        for i, n in enumerate(sizes):
            for rep in range(int(REPS[str(n)] if str(n) in REPS else REPS[n])):
                for variant in [v for v in variants if v in allowed]:
                    have = done.get((test, variant, n), [])
                    if len(have) > rep:
                        continue
                    skip = None
                    # Project only from >= 1,000 files: at 1 file fixed costs dominate.
                    if i > 0 and sizes[i - 1] >= 1000:
                        prev = done.get((test, variant, sizes[i - 1]), [])
                        if any(p.get("timeout") or p.get("skipped") for p in prev):
                            skip = {"skipped": True, "why": f"{sizes[i - 1]:,} files already timed out or was skipped"}
                        else:
                            vals = [p["ns"] for p in prev if "ns" in p]
                            if vals:
                                proj = statistics.median(vals) * n / sizes[i - 1]
                                if proj > a.cap * 1e9:
                                    skip = {"skipped": True, "projected_ns": int(proj), "why": f"projected {proj / 1e9:,.0f} s from {sizes[i - 1]:,} files (cap {a.cap:.0f} s)"}
                    # The old engine: don't spend minutes on sizes it's known to be slow at;
                    # project them from the previous size instead (quadratic for same-name trash).
                    if variant == "main" and not skip and i > 0 and sizes[i - 1] >= 1000:
                        vals = [p["ns"] for p in done.get((test, variant, sizes[i - 1]), []) if "ns" in p]
                        if vals:
                            k = (n / sizes[i - 1]) ** (2 if test == "trash_samename" else 1)
                            proj = statistics.median(vals) * k
                            if proj > 60e9:
                                skip = {"skipped": True, "projected_ns": int(proj), "why": f"old engine not re-run: projected {proj / 1e9:,.0f} s from {sizes[i - 1]:,} files ({'quadratic' if k > n / sizes[i - 1] else 'linear'})"}
                    # Nautilus at 1M: estimated from its 10k result rather than run.
                    if n >= 1_000_000 and variant == "nautilus" and not skip:
                        vals = [p["ns"] for p in done.get((test, variant, 10_000), []) if "ns" in p]
                        skip = {"skipped": True, "why": "Nautilus at 1M is estimated from its 10,000-file result (×100, linear), not run"}
                        if vals:
                            skip["projected_ns"] = int(statistics.median(vals) * 100)
                    if n >= 1_000_000 and not skip and shutil.disk_usage(os.path.expanduser("~")).free < 6e9:
                        skip = {"skipped": True, "why": "less than 6 GB free on the home disk"}
                    work = f"{BASE}/{test}-{n}-{variant}-{rep}"
                    rm(work)
                    os.makedirs(work)
                    t0 = time.time()
                    if skip:
                        r = skip
                    elif test.startswith(("index", "search", "phone", "cli")):
                        r = read_op(test, n, variant, work, a.cap)
                    else:
                        r = file_op(test, n, variant, work, a.cap)
                    rm(work)
                    row = {"test": test, "variant": variant, "n": n, "rep": rep, **r}
                    with open(OUT, "a") as f:
                        f.write(json.dumps(row) + "\n")
                    done.setdefault((test, variant, n), []).append(row)
                    shown = f"{r['ns'] / 1e6:,.3f} ms" if "ns" in r else ("timeout" if r.get("timeout") else ("skipped" if r.get("skipped") else "FAILED"))
                    print(f"{time.strftime('%H:%M:%S')} {test:24} {variant:8} n={n:<8,} rep {rep}: {shown}  {r.get('check', '')}  ({time.time() - t0:.0f} s wall)", flush=True)
            # Shared trees are reused across tests; free 1M ones once the test moves on.
    for n in sizes:
        if n >= 1_000_000:
            rm(f"{BASE}/shared-{n}")


if __name__ == "__main__":
    main()
