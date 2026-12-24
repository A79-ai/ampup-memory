#!/bin/bash
# drive.sh record|replay SCENARIO [SESSIONS]: one scenario against a fresh local `ampup-memory serve`, then check.py
# on what it recorded. `record` runs Claude Code live (CLAUDE_CODE_OAUTH_TOKEN or a logged-in Claude) and writes
# cassettes/SCENARIO.json; `replay` plays that back with no Claude Code or model.
#
#   BIN=target/debug/ampup-memory PY=.venv/bin/python tools/dev/sdk-replay/drive.sh replay oneshot
#
# BIN is the server binary, PY a Python with ampup-memory[tracing] and claude-agent-sdk installed. OUT (default
# /tmp/sdk-replay) holds each run's home, store and logs; it must be outside your home folder, as Claude Code loads
# every CLAUDE.md above the folder a run starts in (and the recorder refuses a recording that names your home).
set -u
MODE=$1; S=$2; SESSIONS=${3:-1}
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${BIN:?the ampup-memory binary}; PY=${PY:?a python with ampup-memory and claude-agent-sdk}
OUT=${OUT:-/tmp/sdk-replay}; D=$OUT/$MODE-$S; rm -rf "$D"; mkdir -p "$D/home/.claude" "$D/home/tmp"
PORT=${PORT:-$((7900 + RANDOM % 90))}
env -i PATH="$PATH" HOME="$D/home" DYLD_LIBRARY_PATH="${DYLD_LIBRARY_PATH:-}" \
  "$BIN" serve --local "$D/store" org "$PORT" > "$D/serve.log" 2>&1 &
SERVE=$!
trap 'kill $SERVE 2>/dev/null; wait $SERVE 2>/dev/null' EXIT
for _ in $(seq 1 120); do curl -s -o /dev/null "http://127.0.0.1:$PORT/health" && break; sleep 1; done
curl -s -o /dev/null "http://127.0.0.1:$PORT/health" || { echo "the server did not start: see $D/serve.log"; tail -3 "$D/serve.log"; exit 2; }
mkdir -p "$D/work"
CASSETTE=$HERE/cassettes/$S.json
in_run() {  # a command in the run's own folder and home
  (cd "$D/work" && env -i PATH="$PATH" HOME="$D/home" CLAUDE_CONFIG_DIR="$D/home/.claude" TMPDIR="$D/home/tmp" \
    PYTHONPATH="$HERE" INSTRUMENT_FIRST="${INSTRUMENT_FIRST:-}" FAST="${FAST:-}" CLAUDE_CODE_OAUTH_TOKEN="${CLAUDE_CODE_OAUTH_TOKEN:-}" \
    SDK_REPLAY_MODE="$MODE" SDK_REPLAY_CASSETTE="$CASSETTE" SDK_REPLAY_STATE="$D/state" \
    SDK_REPLAY_CLAUDE="${CLAUDE:-}" "$@") >> "$D/run.log" 2>&1
}
if [ -n "${TS:-}" ]; then
  # The TypeScript SDK, which runs claude.py in place of Claude Code; its recordings are its own.
  [ -f "$HERE/cassettes/ts/$S.json" ] || [ "$MODE" = record ] && CASSETTE=$HERE/cassettes/ts/$S.json
  mkdir -p "$D/state" "$(dirname "$CASSETTE")"
  printf '#!/bin/sh\nexec "%s" "%s" "$@"\n' "$PY" "$HERE/ts/claude.py" > "$D/claude"; chmod +x "$D/claude"
  # What it imports is resolved from beside it: this checkout's SDK, and the packages that has installed.
  mkdir -p "$D/ts/node_modules"; cp "$HERE/ts/run.mjs" "$D/ts/"
  for m in "$TS"/node_modules/* "$TS"/node_modules/.bin; do ln -s "$m" "$D/ts/node_modules/"; done
  rm -f "$D/ts/node_modules/ampup-memory"; ln -s "$TS" "$D/ts/node_modules/ampup-memory"
  in_run node "$D/ts/run.mjs" "$S" "http://127.0.0.1:$PORT" "$D/claude"; RUN=$?
  if [ "$MODE" = record ]; then in_run "$PY" "$HERE/ts/claude.py" save "$CASSETTE" "$D/home"
  else in_run "$PY" "$HERE/ts/claude.py" problems "$CASSETTE" "$D/home"; fi || RUN=1
else
  in_run "$PY" "$HERE/run.py" "$MODE" "$S" "$CASSETTE" "http://127.0.0.1:$PORT" "$D/home"; RUN=$?
fi
sleep 8  # the server writes an ended session within seconds; traces export in a batch
"$PY" "$HERE/check.py" "$CASSETTE" "http://127.0.0.1:$PORT" "$SESSIONS"
CHECK=$?
# A live run that disagrees keeps its recording beside its logs, as the next record of it overwrites the cassette.
[ "$MODE" = record ] && [ $CHECK -ne 0 ] && cp "$CASSETTE" "$D/cassette.json"
[ $RUN -ne 0 ] && { echo "run failed ($RUN): see $D/run.log"; tail -5 "$D/run.log"; }
exit $((RUN || CHECK))
