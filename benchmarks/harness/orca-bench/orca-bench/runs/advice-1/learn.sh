#!/usr/bin/env bash
# One fold's advice, start to end, on a `memstore serve --local` store (as the CRMArena run did):
#   1. record the fold's practice runs (record_run + reward_run over HTTP), on a server with no model;
#   2. learn advice from them with Opus 5.5 (`memstore advice org --local`; one process owns a store, so the
#      server is stopped first);
#   3. route every task the fold scores through get_advice (POST /advice) on a server whose routing model is
#      memstore's default extraction model (Claude Haiku 5.5), and export the notes.
#
#   MEMSTORE_BIN=<the ampup-memory binary> OPENROUTER_KEY_FILE=<key> TASKS=<orca-bench tasks> \
#     orca-bench/runs/advice-1/learn.sh <fold> <store dir>
# Reruns resume: recorded runs and routed tasks are skipped, and learning rewrites only notes whose runs changed.
set -euo pipefail
K=$1
STORE=$2
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${MEMSTORE_BIN:?MEMSTORE_BIN: the ampup-memory binary}
KEY=${OPENROUTER_KEY_FILE:?OPENROUTER_KEY_FILE: an OpenRouter key, in a file}
TASKS=${TASKS:?TASKS: the orca-bench task packages}
PORT=$((8095 + K))
URL=http://127.0.0.1:$PORT
LOG=$HERE/logs
mkdir -p "$LOG" "$STORE"

serve() {   # serve the store with the given environment; waits until it answers
  env "$@" MEMSTORE_RUNS_PER_DAY=100000 MEMSTORE_LOG_PER_DAY=100000 \
    "$BIN" serve org $PORT --local "$STORE" >>"$LOG/serve-fold$K.log" 2>&1 &
  PID=$!
  for _ in $(seq 120); do curl -s -o /dev/null "$URL/" && return 0; sleep 1; done
  echo "the server didn't come up: $LOG/serve-fold$K.log" >&2
  return 1
}
stop() { kill "$PID" 2>/dev/null || true; wait "$PID" 2>/dev/null || true; }
trap stop EXIT

echo "fold $K: record ($("$BIN" --version 2>/dev/null || true))"
serve MEMSTORE_EXTRACT=off MEMSTORE_EMBED=local
python3 "$HERE/advice_runs.py" record "$K" --tasks-dir "$TASKS" --url "$URL"
stop

echo "fold $K: learn"
MEMSTORE_ADVICE=openrouter MEMSTORE_ADVICE_MODEL=anthropic/claude-opus-5.5 MEMSTORE_ADVICE_KEY_FILE="$KEY" \
  MEMSTORE_EXTRACT=off MEMSTORE_EMBED=local "$BIN" advice org --local "$STORE" 2>&1 | tee -a "$LOG/learn-fold$K.log"

echo "fold $K: route"
serve MEMSTORE_EXTRACT=openrouter MEMSTORE_EXTRACT_KEY_FILE="$KEY" MEMSTORE_EMBED=local
python3 "$HERE/advice_runs.py" route "$K" --tasks-dir "$TASKS" --url "$URL"
python3 "$HERE/advice_runs.py" export "$K" --url "$URL"
stop
echo "fold $K: done"
