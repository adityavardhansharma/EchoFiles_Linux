#!/usr/bin/env bash
# Phase 8 final verification: re-run every Phase 0 suite in order, then build the reports.
# Each step is independent; a failing step is logged and the suite carries on.
#   bench/final_suite.sh [--quick]     (--quick: small sizes only, minutes instead of hours)
# Logs: bench/results/final_suite.log. Needs a release build (cargo build --release).
set -u
cd "$(dirname "$0")/.."
LOG=bench/results/final_suite.log
mkdir -p bench/results
: > "$LOG"
QUICK=0; [ "${1:-}" = "--quick" ] && QUICK=1
SIZES=1,1000,10000,1000000; [ $QUICK = 1 ] && SIZES=1,1000

step() {
    local name=$1; shift
    echo "== $name: $*" | tee -a "$LOG"
    local t0=$(date +%s)
    if "$@" >>"$LOG" 2>&1; then
        echo "   ok ($(( $(date +%s) - t0 )) s)" | tee -a "$LOG"
    else
        echo "   FAILED ($(( $(date +%s) - t0 )) s), see $LOG" | tee -a "$LOG"
    fi
}

step "engine benches"   bash -c 'mkdir -p bench/results/suite && for c in echofiles-core echofiles-index; do cargo bench -p $c 2>&1 | tee bench/results/suite/$c.txt; done'
step "index vs find/fd" python3 bench/index_compare.py
step "ef fd parity"     python3 bench/parity/fd_parity.py
step "ef vs fd speed"   python3 bench/parity/speed.py
step "file operations"  python3 bench/run_ops.py --sizes "$SIZES"
step "running app"      python3 bench/run_app.py --sizes "$SIZES"
[ $QUICK = 0 ] && step "vs Strata" bash bench/vs_strata/run_all.sh
step "ops report"       python3 bench/make_report.py
step "vs Strata report" python3 bench/vs_strata/make_report.py
echo "suite finished; log: $LOG"
