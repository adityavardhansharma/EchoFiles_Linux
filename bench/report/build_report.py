#!/usr/bin/env python3
"""Build bench/report/index.html from the JSON-lines results in bench/report/data/.

Every number in the page comes from these files; nothing is typed in by hand.
Usage: python3 bench/report/build_report.py
"""
import json, os, glob, datetime

HERE = os.path.dirname(os.path.abspath(__file__))
rows = []
for f in sorted(glob.glob(os.path.join(HERE, "data", "*.jsonl"))):
    for line in open(f):
        line = line.strip()
        if line:
            rows.append(json.loads(line))
meta = json.load(open(os.path.join(HERE, "data", "meta.json")))
template = open(os.path.join(HERE, "template.html")).read()
html = template.replace("/*DATA*/null", json.dumps(rows)).replace("/*META*/null", json.dumps(meta))
open(os.path.join(HERE, "index.html"), "w").write(html)
print(f"{len(rows)} measurements → {os.path.join(HERE, 'index.html')}")
