#!/bin/bash
# Sonnet 5.5's own advice on ORCA-bench: both folds, learned (Opus 5.5) and routed (Haiku 5.5) through a claude -p shim
# on port 18760 (evals/claude_shim.py, the subscription), with memstore b33e9a2, on the neutral goal's compiled store.
set -uo pipefail
cd "$(dirname "$0")/../../.."
S=orca-bench/runs/ampup-nogoal-sonnet-1
: "${MEMSTORE_BIN:?MEMSTORE_BIN: the ampup-memory binary (the published run used engine b33e9a2)}"
export OPENROUTER_KEY_FILE=$PWD/$S/logs/dummy-key METER_UPSTREAM=http://127.0.0.1:18760 ADVICE_PORT_BASE=8560
export ADVICE_ARGS="--tasks-dir ${AMPUP_BENCH_CHECKOUTS}/orca-bench/tasks/orca-bench"
for k in 1 2; do
  echo "$(date '+%F %T') fold $k starts"
  bash evals/advice/ampup_fold.sh $S $k ${AMPUP_BENCH_HOME}/sonnet1/orca || { echo "fold $k failed: $?"; exit 1; }
  echo "$(date '+%F %T') fold $k done"
done
echo LEARN_DONE
