#!/usr/bin/env python3
"""Build bench/results/report.html from the benchmark results — every number comes from
the result files; nothing is typed in by hand.

    python3 bench/make_report.py

Inputs (bench/results/): ops.jsonl (run_ops.py), app.jsonl (run_app.py), compare.json
(compare_versions.py), suite/*.txt (`cargo bench` output), index_compare.log.
"""
import datetime, glob, json, os, platform, re, statistics, subprocess

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RES = f"{ROOT}/bench/results"

TESTS = [
    # id, area, title, what is measured, what changed on the branch
    ("copy_files", "Copy & move", "Copy N files", "Select N files, copy, paste into another folder on the same disk. The clock runs from paste until the files are safely on disk.",
     "The old engine synced the whole filesystem and wrote and fsynced a recovery note for every single file. The new one makes the batch durable once (one filesystem sync, or a per-file fsync for 64 files or fewer)."),
    ("copy_folder", "Copy & move", "Copy a folder of N files", "Copy one folder that holds N files. It is a single item, so the old per-item cost is paid only once.",
     "The same single durability barrier. With one item the old engine was already close, so expect a small gain here."),
    ("move_files", "Copy & move", "Move N files (same disk)", "Move N selected files to another folder on the same disk: a rename for each.",
     "A rename needs no copy, yet the old engine still made a staging folder, a recovery note, an fsync and a filesystem sync for every item. The new one just renames."),
    ("move_files_xfs", "Copy & move", "Move N files to another drive", "Move N files from the home disk to another filesystem (/dev/shm): copy, make durable, then delete the originals.",
     "The old engine fails here: its safety snapshot added a trailing slash to a file path (“Not a directory”), so no single file could move across drives. The new one moves them, with one sync before any original is deleted."),
    ("merge_replace", "Copy & move", "Merge a folder, replace all", "Paste a folder of N files onto a folder with the same name and the same N file names; choose Merge and Replace for all.",
     "The old engine created a hidden recovery folder for every replaced file (1,000 files left 1,000 folders). The new one shares one staging folder per destination folder and syncs once."),
    ("undo_copy", "Undo", "Undo a copy of N files", "Ctrl+Z right after copying N files. EchoFiles moves the copies to the Trash. Nautilus asks “Permanently delete?” (answered automatically) and deletes them.",
     "Undo of a run of copies is one batch: the Trash is found once, trash names continue from the last one used, and there is one flush instead of one per file."),
    ("undo_move_xfs", "Undo", "Undo a move to another drive", "Ctrl+Z after moving N files to another drive: copy them back, make durable, remove the moved copies.",
     "The old engine can't do the move in the first place (see above). The new undo is batched: renames first, then one sync per filesystem."),
    ("undo_merge", "Undo", "Undo a merge that replaced N files", "Ctrl+Z after the merge: put back the N replaced files and remove the copies.",
     "The new engine restores the replaced files in one batch and removes its recovery folders afterwards. The old one restored the files but left every recovery folder behind."),
    ("trash_files", "Trash", "Move N files to the Trash", "Select N files and press Delete.",
     "The old engine looked up the Trash and fsynced a .trashinfo for every item. The new one finds the Trash once, writes every .trashinfo, flushes once, then moves the items."),
    ("restore_trash", "Trash", "Restore N files from the Trash", "Ctrl+Z after trashing N files.",
     "Unchanged on the branch. A control: old and new should be about equal."),
    ("trash_samename", "Trash", "Trash N files with one name", "Trash N files all called README.md (one per folder). Each needs its own name in the Trash: README.md, README.2.md, …",
     "The old engine checked README.md, README.2.md, README.3.md … from 1 for every item, so it got slower with every file (quadratic). The new one carries on from the last number it used."),
    ("duplicate_name", "Naming", "Paste a copy among N copies", "Paste photo.jpg into its own folder where “photo (copy).jpg” … “photo (copy N).jpg” already exist. Finding the next free name is the work.",
     "The old engine tried each name in turn (N checks). The new one doubles, then binary-searches: about 2·log₂ N checks (around 40 for a million)."),
    ("index_build", "Index", "Index N files", "Crawl N files and save the search index. For Nautilus: GNOME’s indexer (localsearch/Tracker), timed until it reports idle.",
     "Same crawl on the branch. In the app the crawl now runs in a short-lived child process (see “The running app”)."),
    ("index_rebuild_unchanged", "Index", "Rebuild an unchanged index", "The periodic re-index when nothing changed: crawl again and save.",
     "The new engine compares the new index with the file on disk and skips the write and fsync when they are identical."),
    ("search_e", "Search", "Search “e” (everything matches)", "Everywhere search for one letter, answered from the index: the first keystroke of most searches. Every name matches.",
     "The old code turned every match into a result object (path, name, folder) and sorted them all, then showed 300. The new one keeps only the best 300 while still counting every match."),
    ("search_report", "Search", "Search “report” (1 in 16 match)", "A typical word search. One name in 16 contains “report”.",
     "The same top-300 selection. The query is also parsed once instead of once per result while sorting."),
    ("search_none", "Search", "Search “zqxj” (no matches)", "A search with no hits: the pure cost of scanning the index.",
     "No difference expected: the scan itself didn't change."),
    ("phone_search", "Phone & CLI", "Search with the offline phone index", "Type “report” one letter at a time with N phone file names cached offline. Each keystroke is timed; the total is shown.",
     "The old code re-read and re-parsed every JSONL cache file on each keystroke. The new one keeps them parsed in memory until a file changes."),
    ("cli_find", "Phone & CLI", "ef find e --limit 50", "The command-line search, end to end: process start, index map, search, print, exit.",
     "Each indexed folder is asked only for its best 50 instead of every match."),
]

VARIANTS = [("main", "Old (main)"), ("branch", "New (this branch)"), ("nautilus", "Nautilus 50")]


def med(v):
    return statistics.median(v) if v else None


def load_ops():
    rows = []
    path = f"{RES}/ops.jsonl"
    if os.path.exists(path):
        rows = [json.loads(l) for l in open(path) if l.strip()]
    cells = {}
    for r in rows:
        cells.setdefault((r["test"], r["variant"], r["n"]), []).append(r)
    out = {}
    for (test, variant, n), rs in cells.items():
        ok = [r for r in rs if "ns" in r and not r.get("timeout") and not r.get("failed")]
        bad_checks = sorted({str(r["check"]) for r in rs if r.get("check") not in (None, "ok")})
        c = {"n": n, "reps": len(rs), "samples": [r["ns"] for r in ok]}
        if ok:
            c["ns"] = med([r["ns"] for r in ok])
            c["min"], c["max"] = min(r["ns"] for r in ok), max(r["ns"] for r in ok)
            for k in ("durable_ns", "dialogs", "dialog_ns", "leftover_recovery_entries", "shown", "total", "save_bytes", "first_ns", "later_mean_ns", "entries", "crawl_ns", "save_ns", "plan_ns", "execute_ns"):
                vals = [r[k] for r in ok if isinstance(r.get(k), (int, float)) and not isinstance(r.get(k), bool)]
                if vals:
                    c[k] = med(vals)
            if any(r.get("errors") for r in ok):
                c["errors"] = max(r.get("errors", 0) for r in ok)
                fe = next((r.get("first_error") for r in ok if r.get("first_error")), None)
                if fe:
                    c["first_error"] = fe
        if any(r.get("timeout") for r in rs):
            c["status"] = "timeout"
        elif any(r.get("skipped") for r in rs):
            s = next(r for r in rs if r.get("skipped"))
            c["status"], c["why"] = "skipped", s.get("why", "")
            if s.get("projected_ns"):
                c["projected_ns"] = s["projected_ns"]
        elif not ok:
            c["status"] = "failed"
            err = next((r.get("stderr", "") for r in rs if r.get("stderr")), "")
            if variant == "nautilus" and "connection is closed" in err:
                c["status"], c["why"] = "unmeasurable", "a million file paths don’t fit in one D-Bus message, so Nautilus’ engine couldn’t be handed this selection (its window wasn’t measured)"
                out.setdefault(test, {}).setdefault(variant, []).append(c)
                continue
            m = re.search(r"Some\(\"(.*?)\"\)", err) or re.search(r"panicked at [^\n]*\n(.*)", err)
            c["why"] = (m.group(1) if m else err.strip().splitlines()[-1] if err.strip() else "no result")[:220]
        elif bad_checks or c.get("errors"):
            c["status"] = "wrong"
            c["why"] = "; ".join(bad_checks) or c.get("first_error", "")
        else:
            c["status"] = "ok"
        out.setdefault(test, {}).setdefault(variant, []).append(c)
    for t in out.values():
        for v in t.values():
            v.sort(key=lambda c: c["n"])
    return out, len(rows)


def to_ns(value, unit):
    return float(value) * {"ns": 1, "µs": 1e3, "us": 1e3, "ms": 1e6, "s": 1e9}[unit]


def load_suite():
    """divan tables: {crate: {bench: {variant: median_ns}}}."""
    suite = {}
    for f in sorted(glob.glob(f"{RES}/suite/*.txt")):
        variant, crate = os.path.basename(f)[:-4].split("-", 1)
        group = None
        for line in open(f):
            line = line.rstrip()
            m = re.match(r"^([│ ]*)[├╰]─ (\S+)\s*(.*)$", line)
            if not m:
                continue
            indent, name, rest = m.groups()
            cols = [c.strip() for c in rest.split("│")]
            nums = [re.match(r"^([\d.]+) (ns|µs|ms|s)$", c) for c in cols]
            if len(indent) == 0:
                group = name
            if len(nums) >= 3 and nums[2]:
                key = name if len(indent) == 0 else f"{group} · {name}"
                suite.setdefault(crate, {}).setdefault(key, {})[variant] = to_ns(*nums[2].groups())
    return suite


def load_app():
    path = f"{RES}/app.jsonl"
    return [json.loads(l) for l in open(path) if l.strip()] if os.path.exists(path) else []


def load_compare():
    path = f"{RES}/compare.json"
    if not os.path.exists(path):
        return []
    out = []
    for key, samples in json.load(open(path)).items():
        folder, app = key.split("|")
        if samples:
            m = lambda i: statistics.median(s[i] for s in samples)
            out.append({"folder": folder, "app": app, "window_ms": m(0), "stable_ms": m(1), "rss_mb": m(2), "cpu_ms": m(3), "runs": len(samples)})
    return out


def load_index_compare():
    path = f"{RES}/index_compare.log"
    return open(path).read().strip() if os.path.exists(path) else ""


def machine():
    cpu = next((l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")), "?")
    mem = next((int(l.split()[1]) for l in open("/proc/meminfo") if l.startswith("MemTotal")), 0) / 1048576
    naut = subprocess.run(["nautilus", "--version"], capture_output=True, text=True).stdout.strip()
    fs = subprocess.run(["findmnt", "-no", "FSTYPE,OPTIONS", "-T", os.path.expanduser("~")], capture_output=True, text=True).stdout.strip().split()
    branch = subprocess.run(["git", "-C", ROOT, "rev-parse", "--abbrev-ref", "HEAD"], capture_output=True, text=True).stdout.strip()
    main_rev = subprocess.run(["git", "-C", os.environ.get("EF_MAIN", os.path.expanduser("~/.cache/ef-main")), "rev-parse", "--short", "HEAD"], capture_output=True, text=True).stdout.strip()
    return {"cpu": cpu, "cores": os.cpu_count(), "ram_gb": round(mem, 1), "kernel": platform.release(), "fs": fs[0] if fs else "?", "fs_opts": fs[1] if len(fs) > 1 else "",
            "nautilus": naut, "branch": branch, "main_rev": main_rev, "date": datetime.datetime.now().strftime("%-d %B %Y, %H:%M")}


def main():
    ops, nrows = load_ops()
    data = {"tests": [dict(zip(("id", "area", "title", "what", "why"), t)) for t in TESTS if t[0] in ops], "ops": ops, "rows": nrows,
            "suite": load_suite(), "app": load_app(), "compare": load_compare(), "index_compare": load_index_compare(), "machine": machine(),
            "variants": [{"id": v, "label": l} for v, l in VARIANTS]}
    html = open(f"{ROOT}/bench/report_template.html").read().replace("/*__DATA__*/null", json.dumps(data))
    out = f"{RES}/report.html"
    open(out, "w").write(html)
    print(f"{nrows} operation measurements, {len(data['app'])} app runs → {out}")


if __name__ == "__main__":
    main()
