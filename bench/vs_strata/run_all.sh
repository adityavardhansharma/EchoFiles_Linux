#!/usr/bin/env bash
# The full EchoFiles vs Strata suite, in order. Results: bench/results/vs_strata/*.jsonl
set -u
cd "$(dirname "$0")/../.."
R="python3 bench/vs_strata/run.py"
$R open   --rounds 5 --sizes 1000,10000,100000
$R scroll --rounds 5
$R thumbs --rounds 3
$R delete --rounds 3 --sizes 10000,100000
$R idle   --rounds 3
$R ops    --rounds 3 --sizes 10000,100000
echo "suite finished"
