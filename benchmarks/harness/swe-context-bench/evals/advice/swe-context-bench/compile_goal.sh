#!/usr/bin/env bash
# A goal's AIP procedures for SWE-ContextBench, compiled by memstore on Claude Opus 5.5 through OpenRouter, into a
# `serve --local` store of the historical cases alone (memstore's AIP: the goal's skill library and a step graph per
# skill, as documents under goals/<goal>/ in the store). The same script makes any goal's store: the `swe-context`
# goal's (AmpUp, goal) or a neutral goal's, from the same cases.
#
#   1. load the cases (the AmpUp no-goal build's prepared corpus: episodes.jsonl, sources `swe-context:<id>`) into a
#      new store, with extraction off and bge-small on the CPU: no model call;
#   2. `goal set` the goal file (its `sources` select `swe-context:` episodes only, so no run trace is compiled);
#   3. `goal compile` with Opus 5.5, every call through tools/meter.py, which logs its tokens and OpenRouter's charge;
#      a compile stopped part way resumes where it stopped (memstore records what it read);
#   4. then freeze the compiled store as <store>.pristine, by hand once the compile reports nothing failed (practice
#      runs are recorded into a copy of it: evals/advice/ampup_fold.sh).
# Nothing here reads a target task, a run or an outcome. Only OPENROUTER_KEY_FILE's key reaches memstore.
#
#   MEMSTORE_BIN=<memstore d449757> OPENROUTER_KEY_FILE=<key> evals/advice/swe-context-bench/compile_goal.sh \
#     <goal.json> <store dir> <corpus dir with episodes.jsonl> <log dir> [meter port]
# Optional: COMPILE_BATCH, COMPILE_BATCH_CHARS, COMPILE_MAX_TOKENS (memstore's MEMSTORE_COMPILE_BATCH, ...),
# COMPILE_LIMIT (at most this many sources this time: `goal compile --limit`), MAX_USD (stop once OpenRouter's charge
# in the meter's log passes it; default 40).
set -euo pipefail
GOAL=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
STORE=$2
CORPUS=$(cd "$3" && pwd)
LOG=$4
MPORT=${5:-9510}
BIN=${MEMSTORE_BIN:?MEMSTORE_BIN: memstore at evals/memstore.lock}
KEY=${OPENROUTER_KEY_FILE:?OPENROUTER_KEY_FILE: an OpenRouter key, in a file}
MAX_USD=${MAX_USD:-40}
HERE=$(cd "$(dirname "$0")" && pwd)
GID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$GOAL")
mkdir -p "$LOG"
# memstore gets no key but the file's, and no setting of the shell's
BASE_ENV=(env -i HOME="$HOME" PATH=/usr/bin:/bin TMPDIR="${TMPDIR:-/tmp}" MEMSTORE_EMBED=local MEMSTORE_EXTRACT=off
          MEMSTORE_ADVICE_LEARN=off MEMSTORE_JUDGE=off)

if [ ! -d "$STORE" ]; then
  echo "load $CORPUS -> $STORE"
  "${BASE_ENV[@]}" MEMSTORE_COMPILE=off "$BIN" load "$CORPUS" --local "$STORE" 2>&1 | tee -a "$LOG/load.log"
fi
echo "goal set $GID ($GOAL)"
"${BASE_ENV[@]}" MEMSTORE_COMPILE=off "$BIN" goal set org "$GOAL" --local "$STORE" 2>&1 | tee -a "$LOG/goal-set.log"

python3 "$HERE/tools/meter.py" "$MPORT" "$LOG/compile-usage.jsonl" >>"$LOG/meter.log" 2>&1 &
MPID=$!
trap 'kill $MPID 2>/dev/null || true' EXIT
sleep 1
spent() { python3 -c 'import json,sys
try: print(round(sum((json.loads(l).get("cost") or 0) for l in open(sys.argv[1])), 4))
except FileNotFoundError: print(0)' "$LOG/compile-usage.jsonl"; }
echo "compile $GID with anthropic/claude-opus-5.5 (spent so far: \$$(spent))"
"${BASE_ENV[@]}" MEMSTORE_COMPILE=openrouter MEMSTORE_COMPILE_MODEL=anthropic/claude-opus-5.5 \
  MEMSTORE_COMPILE_KEY_FILE="$KEY" MEMSTORE_COMPILE_URL="http://127.0.0.1:$MPORT/api/v1" \
  ${COMPILE_BATCH:+MEMSTORE_COMPILE_BATCH=$COMPILE_BATCH} ${COMPILE_BATCH_CHARS:+MEMSTORE_COMPILE_BATCH_CHARS=$COMPILE_BATCH_CHARS} \
  ${COMPILE_MAX_TOKENS:+MEMSTORE_COMPILE_MAX_TOKENS=$COMPILE_MAX_TOKENS} \
  "$BIN" goal compile org "$GID" --local "$STORE" ${COMPILE_LIMIT:+--limit $COMPILE_LIMIT} >>"$LOG/compile.log" 2>&1 &
CPID=$!   # env execs memstore: this is memstore's pid
while kill -0 $CPID 2>/dev/null; do
  sleep 20
  if python3 -c 'import sys; sys.exit(0 if float(sys.argv[1]) > float(sys.argv[2]) else 1)' "$(spent)" "$MAX_USD"; then
    echo "spent \$$(spent) > \$$MAX_USD: stopping the compile (it resumes where it stopped)" | tee -a "$LOG/compile.log"
    kill $CPID 2>/dev/null || true
    wait $CPID 2>/dev/null || true
    exit 3
  fi
done
wait $CPID
tail -1 "$LOG/compile.log"
echo "compiled: \$$(spent) on OpenRouter ($LOG/compile-usage.jsonl)"
echo "when it says 0 failed, freeze it: cp -cR $STORE $STORE.pristine"
