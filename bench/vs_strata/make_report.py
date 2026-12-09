#!/usr/bin/env python3
"""bench/results/vs_strata/*.jsonl → bench/results/vs_strata/report.html (one page, charts
drawn in the browser from the medians embedded below)."""
import base64, io, json, os, statistics, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
RES = f"{ROOT}/bench/results/vs_strata"
APPS = ["EchoFiles", "Strata"]


def load(test):
    try:
        return [json.loads(l) for l in open(f"{RES}/{test}.jsonl") if l.strip()]
    except FileNotFoundError:
        return []


def agg(rows, key):
    vals = [r[key] for r in rows if r.get(key) is not None]
    if not vals:
        return None
    return {"med": statistics.median(vals), "min": min(vals), "max": max(vals), "n": len(vals), "all": len(rows)}


def series(rows, by, conds, key, scale=1.0):
    """[{cond, EchoFiles:{med,min,max,n}, Strata:{...}}] for one metric."""
    out = []
    for cond, label in conds:
        row = {"cond": label}
        for app in APPS:
            a = agg([r for r in rows if r["app"] == app and r.get(by) == cond], key)
            if a and scale != 1.0:
                a = {**a, "med": a["med"] * scale, "min": a["min"] * scale, "max": a["max"] * scale}
            row[app] = a
        if row["EchoFiles"] or row["Strata"]:
            out.append(row)
    return out


SIZES = [(1000, "1,000 entries"), (10000, "10,000 entries"), (100000, "100,000 entries")]
SCROLL = [("mixed", "mixed · 3,000"), ("images", "images · 1,200 PNG"), ("folders", "folders · 600")]
MEDIA = [("jpeg-2000", "2,000 JPEG"), ("jpg-png", "100 JPG + 100 PNG"), ("webp-tiff", "100 WebP + 100 TIFF"),
         ("mp4-webm", "4 MP4 + 4 WebM"), ("pdf", "40 PDF"), ("videos-jpegs", "4 videos + 100 JPEG")]
DEL = [(10000, "10,000 files"), (100000, "100,000 files")]
OPS = [("copy", "Copy"), ("move_xfs", "Move to another drive"), ("trash", "Move to Trash"), ("undo_trash", "Undo trash")]


def build():
    op, sc, th, de, idle, ops = (load(t) for t in ("open", "scroll", "thumbs", "delete", "idle", "ops"))
    for r in idle:
        r["all"] = "100k"
    ops_conds = []
    for o, ol in OPS:
        for n, nl in [(10000, "10k"), (100000, "100k")]:
            ops_conds.append((f"{o}|{n}", f"{ol} · {nl} files"))
    for r in ops:
        r["key"] = f"{r['op']}|{r['n']}"
    MB = 1 / 1024
    groups = [
        {"id": "theirs", "title": "Strata's benchmarks", "intro": "Recreated from Strata's own repository and website, then run on both apps here.", "sections": [
            {"id": "open", "title": "Opening a big folder", "source": "Strata · docs/performance-baseline.md + scripts/generate-fixture.sh",
             "how": "Launch the app on Strata's fixture folder (1 directory per 20 entries, the rest empty .txt/.rs/.md/.json/.png/.log files). Fresh process and fresh settings every run.",
             "metrics": [
                 {"label": "Window on screen", "unit": "ms", "lower": True, "head": True, "data": series(op, "n", SIZES, "window_ms")},
                 {"label": "Listing drawn (pixels stop changing)", "unit": "ms", "lower": True, "head": True, "data": series(op, "n", SIZES, "stable_ms")},
                 {"label": "Work finished (CPU goes quiet)", "unit": "ms", "lower": True, "head": True, "data": series(op, "n", SIZES, "settled_ms")},
                 {"label": "CPU time used to get there", "unit": "ms", "lower": True, "head": True, "data": series(op, "n", SIZES, "cpu_ms")},
                 {"label": "Peak memory (PSS)", "unit": "MB", "lower": True, "head": True, "data": series(op, "n", SIZES, "peak_pss_kb", MB)},
             ]},
            {"id": "scroll", "title": "Scrolling", "source": "Strata · scripts/benchmark-scroll.py (its fixtures and method)",
             "how": "Settle, one warm-up pass, then 100 arrow-key steps down and 100 up at 30 per second. Then 5 seconds untouched. Strata's script drives the wheel on a headless X server; here both apps get the same arrow keys on the real Hyprland display.",
             "metrics": [
                 {"label": "Main-thread CPU per step", "unit": "ms", "lower": True, "head": True, "data": series(sc, "fixture", SCROLL, "main_cpu_per_step_ms")},
                 {"label": "Whole-process CPU per step", "unit": "ms", "lower": True, "head": True, "data": series(sc, "fixture", SCROLL, "tree_cpu_per_step_ms")},
                 {"label": "Idle main-thread wake-ups", "unit": "/s", "lower": True, "head": True, "data": series(sc, "fixture", SCROLL, "idle_main_wakeups_s")},
                 {"label": "Idle main-thread CPU", "unit": "%", "lower": True, "head": False, "data": series(sc, "fixture", SCROLL, "idle_main_cpu_percent")},
             ]},
            {"id": "thumbs", "title": "Thumbnails", "source": "Strata · website chart “CPU activity settled”",
             "how": "Open a media folder in grid/icon view with an empty thumbnail cache, and time until the whole process tree (decoders, sandboxes, thumbnailers) goes quiet. Folders made here with ffmpeg and ImageMagick; no camera RAW (none can be made here).",
             "metrics": [
                 {"label": "Thumbnails on screen (pixels stop changing)", "unit": "ms", "lower": True, "head": True, "data": series(th, "fixture", MEDIA, "stable_ms")},
                 {"label": "CPU activity settled", "unit": "ms", "lower": True, "head": True, "data": series(th, "fixture", MEDIA, "settled_ms")},
                 {"label": "CPU time used", "unit": "ms", "lower": True, "head": True, "data": series(th, "fixture", MEDIA, "cpu_ms")},
                 {"label": "Peak memory (PSS)", "unit": "MB", "lower": True, "head": True, "data": series(th, "fixture", MEDIA, "peak_pss_kb", MB)},
             ]},
            {"id": "delete", "title": "Deleting a big tree", "source": "Strata · scripts/benchmark-delete.sh (its tree layout)",
             "how": "Strata's tree: N empty files spread over 256 folders. Select it in the app, Shift+Delete, confirm. Timed from the confirm until the folder is gone from disk. Strata's script times its engine directly; this times both apps end to end.",
             "metrics": [
                 {"label": "Gone from disk", "unit": "ms", "lower": True, "head": True, "data": series(de, "n", DEL, "gone_ms")},
                 {"label": "App settled after", "unit": "ms", "lower": True, "head": False, "data": series(de, "n", DEL, "settled_ms")},
             ]},
        ]},
        {"id": "ours", "title": "EchoFiles' benchmarks", "intro": "From EchoFiles' own suite (bench/run_app.py, bench/run_ops.py), done through each app's window the way a person would.", "sections": [
            {"id": "idle", "title": "Sitting open on 100,000 files", "source": "EchoFiles · bench/run_app.py",
             "how": "Strata's 100,000-entry folder open and settled. 20 seconds untouched, then 30 seconds where a file appears and disappears in that folder every second (a busy Downloads folder).",
             "metrics": [
                 {"label": "Idle CPU", "unit": "ms/s", "lower": True, "head": True, "data": series(idle, "all", [("100k", "idle")], "idle_cpu_ms_per_s")},
                 {"label": "Idle wake-ups (all threads)", "unit": "/s", "lower": True, "head": True, "data": series(idle, "all", [("100k", "idle")], "idle_wakeups_s")},
                 {"label": "Memory while idle (PSS)", "unit": "MB", "lower": True, "head": True, "data": series(idle, "all", [("100k", "idle")], "idle_pss_kb", MB)},
                 {"label": "CPU while files change", "unit": "ms/s", "lower": True, "head": True, "data": series(idle, "all", [("100k", "1 change/s")], "churn_cpu_ms_per_s")},
                 {"label": "Wake-ups while files change", "unit": "/s", "lower": True, "head": False, "data": series(idle, "all", [("100k", "1 change/s")], "churn_wakeups_s")},
             ]},
            {"id": "ops", "title": "File operations from the keyboard", "source": "EchoFiles · bench/run_ops.py",
             "how": "Folders of 4 KiB files. Ctrl+A, Ctrl+C or Ctrl+X, Ctrl+L to the destination, Ctrl+V; Delete; Ctrl+Z. Timed from the key press until every file is in place on disk, then until the app goes quiet. List view in both apps.",
             "metrics": [
                 {"label": "Every file in place", "unit": "ms", "lower": True, "head": True, "data": series(ops, "key", ops_conds, "files_ms")},
                 {"label": "App settled after", "unit": "ms", "lower": True, "head": True, "data": series(ops, "key", ops_conds, "settled_ms")},
                 {"label": "CPU time used", "unit": "ms", "lower": True, "head": False, "data": series(ops, "key", ops_conds, "cpu_ms")},
             ]},
        ]},
    ]
    # App-reported timings (each app's own log, measured from its own process start).
    logs = {"EchoFiles": [("log_first_frame_ms", "First frame"), ("log_names_ms", "Read names"), ("log_sort_ms", "Sort"), ("log_metadata_ms", "Details")],
            "Strata": [("log_window_ms", "Window presented"), ("log_first_batch_ready_ms", "First batch read"), ("log_first_batch_rendered_ms", "First batch drawn"), ("log_load_finished_ms", "Listing read")]}
    applog = []
    for n, nl in SIZES:
        for app in APPS:
            for k, lab in logs[app]:
                a = agg([r for r in op if r["app"] == app and r["n"] == n], k)
                if a:
                    applog.append({"cond": nl, "app": app, "label": lab, "med": a["med"]})
    return groups, applog


def shot(name, crop_w=0.76):
    p = f"{RES}/shots/{name}"
    if not os.path.exists(p):
        return None
    out = subprocess.run(["magick", p, "-gravity", "NorthWest", "-crop", f"{int(crop_w * 100)}%x100%+0+0", "+repage",
                          "-resize", "1000x", "-quality", "78", "webp:-"], capture_output=True).stdout
    return "data:image/webp;base64," + base64.b64encode(out).decode()


def main():
    groups, applog = build()
    shots = []
    for name, cap in [("open-100000", "100,000 entries, the moment each listing settled"),
                      ("thumbs-jpeg-2000", "2,000 JPEGs, thumbnail view, when CPU settled"),
                      ("thumbs-mp4-webm", "4 MP4 + 4 WebM, thumbnail view")]:
        e, s = shot(f"{name}-EchoFiles.png"), shot(f"{name}-Strata.png")
        if e and s:
            shots.append({"cap": cap, "EchoFiles": e, "Strata": s})
    meta = json.load(open(f"{RES}/meta.json")) if os.path.exists(f"{RES}/meta.json") else {}
    data = json.dumps({"groups": groups, "applog": applog, "shots": shots, "meta": meta})
    tpl = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "report_template.html")).read()
    open(f"{RES}/report.html", "w").write(tpl.replace("/*__DATA__*/null", data))
    print(f"{RES}/report.html", os.path.getsize(f"{RES}/report.html") // 1024, "KiB")


if __name__ == "__main__":
    main()
