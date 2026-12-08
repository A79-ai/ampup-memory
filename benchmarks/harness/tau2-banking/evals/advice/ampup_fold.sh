#!/usr/bin/env bash
# The AmpUp goal arm's advice for one fold, on a `memstore serve --local` store whose goal is compiled:
#   0. reset the store to its compiled state (<store>.pristine), so a fold learns from its own runs only;
#   1. record the fold's practice runs (POST /runs + /runs/reward), on a server that calls no model;
#   2. learn advice from them with Opus 5.5 (`memstore advice org --local`), which links each situation to the goal's
#      AIP procedures and writes its note with them in view;
#   3. route every task the fold scores through get_advice (POST /advice, never MCP get_advice, which would open a
#      session) with Claude Haiku 5.5, and export the notes;
#   4. archive the store (it must be restored at the same path: a local store records absolute paths).
# Every model call goes through OpenRouter, through a metering pass-through that logs each call's tokens and cost.
#
#   MEMSTORE_BIN=<memstore d449757> OPENROUTER_KEY_FILE=<key> [ADVICE_ARGS="--tasks-dir <orca tasks>"] [ADVICE_PORT_BASE=8460] \
#     evals/advice/ampup_fold.sh <dir with advice_runs.py> <fold> <store dir>
#
# A goal experiment's folder (evals/advice/exp_runs.py init: it holds exp.json) changes two steps, and nothing else:
#   - rewards "judge": the runs are recorded unrewarded, and between 1 and 2 memstore's own judge rewards them
#     (MEMSTORE_ADVICE_JUDGE=on, on the server's advice timer, which is told never to learn): its model sees each run
#     with the scope's active goals' statements, never the grader ([JUDGE_TIMEOUT=3600] seconds at most);
#     (judge_only: stop there, the answer log saved, to compare the judge with the grader: exp_runs.py agreement);
#   - cold: k = 0. Steps 1, 2 and 4 are skipped: the fold's tasks are routed on the compiled store as it is.
# and, with router_repair, a routed key the router shortened is served as the key it meant (route_repair.py); with
# goal_file, the store's goal is set from that file after the reset (same id: the compiled library stays, and the
# learner, judge and router read the new version).
# It refuses to overwrite a fold archive. Serve it on its own copy of the store (evals/advice/relocate_store.py).
set -euo pipefail
DIR=$(cd "$1" && pwd)
K=$2
STORE=$3
BIN=${MEMSTORE_BIN:?MEMSTORE_BIN: memstore at d449757}
KEY=${OPENROUTER_KEY_FILE:?OPENROUTER_KEY_FILE: an OpenRouter key, in a file}
ARGS=${ADVICE_ARGS:-}
BASE=${ADVICE_PORT_BASE:-8460}   # one base per store served at once; 8181 is taken by the local catalog
PORT=$((BASE + K))
METER=$((BASE + 10 + K))
URL=http://127.0.0.1:$PORT
LOG=$DIR/logs
mkdir -p "$LOG"
[ -d "$STORE.pristine" ] || { echo "no $STORE.pristine: freeze the compiled store first (cp -cR)" >&2; exit 1; }
EXP=$DIR/exp.json
knob() { python3 -c 'import json, sys; v = json.load(open(sys.argv[1])).get(sys.argv[2]); print("" if v in (None, False) else v)' "$EXP" "$1"; }
REWARDS=grader COLD= JUDGE_MODEL= GOAL_FILE=
if [ -f "$EXP" ]; then
  REWARDS=$(knob rewards); COLD=$(knob cold); JUDGE_MODEL=$(knob judge_model); GOAL_FILE=$(knob goal_file)
  case "$GOAL_FILE" in ""|/*) ;; *) GOAL_FILE=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/$GOAL_FILE ;; esac
  echo "fold $K: goal experiment $(knob name): rewards ${REWARDS:-grader}${COLD:+, cold start}"
  if [ -z "$COLD" ] && [ -e "$STORE.fold$K.tgz" ]; then echo "$STORE.fold$K.tgz exists: never overwritten" >&2; exit 1; fi
  if [ -e "$DIR/runs/fold$K.jsonl" ] || [ -e "$DIR/routes-fold$K.json" ]; then
    echo "$DIR has fold $K's runs or routes already: an experiment's fold runs once, on a fresh store" >&2; exit 1
  fi
fi

python3 "$DIR/tools/meter.py" $METER "$LOG/usage-fold$K.jsonl" >>"$LOG/meter-fold$K.log" 2>&1 &
MPID=$!
OFF="MEMSTORE_EMBED=local MEMSTORE_EXTRACT=off MEMSTORE_COMPILE=off MEMSTORE_ADVICE_LEARN=off MEMSTORE_JUDGE=off
     MEMSTORE_RUNS_PER_DAY=100000 MEMSTORE_LOG_PER_DAY=100000"
N=0
serve() {   # serve the store with the given environment; waits until this server (not another on the port) answers
  N=$((N + 1))
  SLOG="$LOG/serve-fold$K-$N.log"
  env $OFF "$@" "$BIN" serve org $PORT --local "$STORE" >"$SLOG" 2>&1 &
  PID=$!
  for _ in $(seq 120); do
    kill -0 $PID 2>/dev/null || { echo "the server exited: $SLOG" >&2; return 1; }
    grep -q "serving memory_org on 127.0.0.1:$PORT" "$SLOG" && curl -s -o /dev/null "$URL/" && return 0
    sleep 1
  done
  echo "the server didn't come up: $SLOG" >&2
  return 1
}
stop() {   # memstore serve --local logs "shutting down" on SIGTERM and may then hang: everything it was sent is
           # committed by then, so after 20 s it is killed
  [ -n "${PID:-}" ] || return 0
  kill "$PID" 2>/dev/null || true
  for _ in $(seq 20); do kill -0 "$PID" 2>/dev/null || break; sleep 1; done
  kill -9 "$PID" 2>/dev/null || true
  wait "$PID" 2>/dev/null || true
  PID=
}
trap 'stop; kill $MPID 2>/dev/null || true' EXIT
ROUTE_ENV="MEMSTORE_ADVICE_EVIDENCE=0 MEMSTORE_ADVICE_ROUTE=openrouter MEMSTORE_ADVICE_ROUTE_MODEL=anthropic/claude-haiku-5.5
     MEMSTORE_ADVICE_ROUTE_KEY_FILE=$KEY MEMSTORE_ADVICE_ROUTE_URL=http://127.0.0.1:$METER/api/v1"

echo "fold $K: reset $STORE"
rm -rf "$STORE" && cp -cR "$STORE.pristine" "$STORE"
if [ -n "$GOAL_FILE" ]; then   # a new version of the goal, the library left as compiled (MEMSTORE_COMPILE=off)
  echo "fold $K: goal set from $GOAL_FILE"
  env $OFF "$BIN" goal set org "$GOAL_FILE" --local "$STORE" >>"$LOG/goal-set-fold$K.log" 2>&1
fi

if [ -n "$COLD" ]; then
  echo "fold $K: route (cold start: no runs, every compiled procedure a candidate)"
  serve $ROUTE_ENV
  export ADVICE_SERVE_LOG=$SLOG   # where the router's shortened keys are read from (exp_runs.py router_repair)
  python3 "$DIR/advice_runs.py" route "$K" --url "$URL" $ARGS
  stop
  echo "fold $K: done"
  exit 0
fi

echo "fold $K: record"
serve MEMSTORE_ADVICE_ROUTE=off
python3 "$DIR/advice_runs.py" record "$K" --url "$URL" $ARGS
stop

if [ "$REWARDS" = judge ]; then
  # Only the judge's timer runs: the advice model is named because the timer needs one, and it never learns here
  # (MEMSTORE_ADVICE_MIN_NEW is out of reach); `memstore advice` learns below, as for every arm.
  WANT=$(python3 -c 'import json, sys; print(sum(json.loads(l).get("reward") is None for l in open(sys.argv[1])))' \
    "$DIR/runs/fold$K.jsonl")
  echo "fold $K: judge $WANT runs with memstore's judge (${JUDGE_MODEL:?exp.json names no judge_model})"
  serve MEMSTORE_ADVICE_ROUTE=off MEMSTORE_ADVICE_LEARN=on MEMSTORE_ADVICE_SECS=5 MEMSTORE_ADVICE_MIN_NEW=1000000000 \
    MEMSTORE_ADVICE=openrouter MEMSTORE_ADVICE_MODEL=anthropic/claude-opus-5.5 MEMSTORE_ADVICE_KEY_FILE="$KEY" \
    MEMSTORE_ADVICE_URL=http://127.0.0.1:$METER/api/v1 \
    MEMSTORE_ADVICE_JUDGE=on MEMSTORE_ADVICE_JUDGE_AFTER_SECS=0 MEMSTORE_ADVICE_JUDGE_MAX=100000 \
    MEMSTORE_JUDGE=openrouter MEMSTORE_JUDGE_MODEL="$JUDGE_MODEL" MEMSTORE_JUDGE_KEY_FILE="$KEY" \
    MEMSTORE_JUDGE_URL=http://127.0.0.1:$METER/api/v1
  python3 - "$SLOG" "$WANT" "${JUDGE_TIMEOUT:-3600}" "$LOG/judge-fold$K.json" <<'PY'
import json, re, sys, time
slog, want, timeout, out = sys.argv[1], int(sys.argv[2]), float(sys.argv[3]), sys.argv[4]
t0, total = time.time(), {}
while True:
    total = {"runs": 0, "right": 0, "wrong": 0, "unsure": 0, "written": 0, "unavailable": 0}
    for line in open(slog, errors="replace"):
        m = re.match(r"advice .*?: (\{.*\})\s*$", line)
        if m:
            for k, v in (json.loads(m.group(1)).get("judged") or {}).items():
                total[k] = total.get(k, 0) + v
    if total["runs"] >= want:
        break
    if time.time() - t0 > timeout:
        sys.exit(f"the judge answered {total['runs']} of {want} runs in {timeout:.0f} s: {slog}")
    time.sleep(5)
json.dump({"want": want, **total, "seconds": round(time.time() - t0)}, open(out, "w"))
print(f"judged {total['runs']}: {total['right']} right, {total['wrong']} wrong, {total['unsure']} can't tell")
PY
  stop
  env $OFF "$BIN" qa-log org --local "$STORE" > "$LOG/qa-log-fold$K.jsonl"   # the judge's rewards and reasons
  if [ -n "$(knob judge_only)" ]; then echo "fold $K: judged only (exp_runs.py agreement $DIR)"; exit 0; fi
fi

echo "fold $K: learn"
env $OFF MEMSTORE_ADVICE=openrouter MEMSTORE_ADVICE_MODEL=anthropic/claude-opus-5.5 MEMSTORE_ADVICE_KEY_FILE="$KEY" \
  MEMSTORE_ADVICE_URL=http://127.0.0.1:$METER/api/v1 \
  "$BIN" advice org --local "$STORE" 2>&1 | tee -a "$LOG/learn-fold$K.log"

echo "fold $K: route"
serve $ROUTE_ENV
if [ -f "$EXP" ]; then export ADVICE_SERVE_LOG=$SLOG; fi
python3 "$DIR/advice_runs.py" route "$K" --url "$URL" $ARGS
python3 "$DIR/advice_runs.py" export "$K" --url "$URL"
stop

echo "fold $K: archive"
tar -C "$(dirname "$STORE")" -czf "$STORE.fold$K.tgz" "$(basename "$STORE")"
shasum -a 256 "$STORE.fold$K.tgz" | tee -a "$LOG/archives.txt"
echo "fold $K: done"
