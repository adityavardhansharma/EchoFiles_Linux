#!/usr/bin/env bash
# After finish_ops.sh: redo the runs that were disturbed or invalid.
cd "$(dirname "$0")/../.."
R=bench/results/vs_strata
until grep -q "^suite finished" $R/run.log 2>/dev/null; do sleep 10; done
# 1. Copy 10k round 2 overlapped a manual check: drop it and run one clean round instead.
python3 - <<'EOF'
import json
p = "bench/results/vs_strata/ops.jsonl"
rows = [json.loads(l) for l in open(p) if l.strip()]
keep = [r for r in rows if not (r["op"] == "copy" and r["n"] == 10000 and r["round"] == 2)]
open(p, "w").write("".join(json.dumps(r) + "\n" for r in keep))
print("dropped", len(rows) - len(keep), "copy rows")
EOF
python3 bench/vs_strata/run.py ops --ops copy --sizes 10000 --rounds 1 --no-warmup >> $R/run.log 2>&1
# 2. EchoFiles opened the PDF folder as a list (no thumbnails): redo PDF for both apps.
python3 - <<'EOF'
import json
p = "bench/results/vs_strata/thumbs.jsonl"
rows = [json.loads(l) for l in open(p) if l.strip()]
keep = [r for r in rows if r["fixture"] != "pdf"]
open(p, "w").write("".join(json.dumps(r) + "\n" for r in keep))
print("dropped", len(rows) - len(keep), "pdf rows")
EOF
python3 bench/vs_strata/run.py thumbs --fixtures pdf --rounds 3 >> $R/run.log 2>&1
echo "followup finished" >> $R/run.log
