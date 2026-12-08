#!/bin/bash
# The router's shortened keys repaired (evals/advice/repair_pinned.py), each fold on its own store as archived after
# it routed, served with no model call.
set -euo pipefail
cd "$(dirname "$0")/../../.."
S=orca-bench/runs/ampup-nogoal-sonnet-1
BIN=${MEMSTORE_BIN:?MEMSTORE_BIN: the ampup-memory binary (the published run used engine b33e9a2)}
OFF="MEMSTORE_EMBED=local MEMSTORE_EXTRACT=off MEMSTORE_COMPILE=off MEMSTORE_ADVICE_LEARN=off MEMSTORE_JUDGE=off MEMSTORE_ADVICE=off"
for k in 1 2; do
  rm -rf ${AMPUP_BENCH_HOME}/sonnet1/orca
  tar xzf ${AMPUP_BENCH_HOME}/sonnet1/orca.fold$k.tgz -C ${AMPUP_BENCH_HOME}/sonnet1
  env $OFF "$BIN" serve org 8590 --local ${AMPUP_BENCH_HOME}/sonnet1/orca > $S/logs/repair-serve-fold$k.log 2>&1 &
  PID=$!
  for _ in $(seq 120); do grep -q "serving memory_org on 127.0.0.1:8590" $S/logs/repair-serve-fold$k.log && curl -s -o /dev/null http://127.0.0.1:8590/ && break; sleep 1; done
  python3 evals/advice/repair_pinned.py fold $S $k --url http://127.0.0.1:8590
  kill $PID; sleep 3; kill -9 $PID 2>/dev/null || true
done
