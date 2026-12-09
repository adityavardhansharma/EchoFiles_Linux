#!/usr/bin/env bash
# After the 10k file operations of run_all.sh, stop it and run the 100k ones once each.
cd "$(dirname "$0")/../.."
R=bench/results/vs_strata
B=/media/data106/Projects/strata-bench
until [ "$(grep -c '"op": "undo_trash", "n": 10000' $R/ops.jsonl 2>/dev/null)" -ge 6 ]; do sleep 5; done
pkill -f "bench/vs_strata/run_all.sh"
pkill -f "bench/vs_strata/run.py ops"
sleep 2
# Bench app windows only: their command lines name the bench folders, the installed app's doesn't.
pkill -f "$B/(ops|fixtures)|$B/strata-1"
sleep 2
pkill -9 -f "$B/(ops|fixtures)|$B/strata-1"
rm -rf "$B/ops" /dev/shm/vs-strata
echo "10k ops done, starting 100k" >> $R/run.log
python3 bench/vs_strata/run.py ops --rounds 1 --no-warmup --sizes 100000 --timeout 900 >> $R/run.log 2>&1
echo "suite finished" >> $R/run.log
