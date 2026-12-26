#!/usr/bin/env bash
# Checks memstore's model-call traces end to end, the way a reader sees them, before a change to them merges:
#
#   tools/dev/otel-traces/check.sh
#
# Starts a receiver (`serve --local`, no model), a stub model (stub.py) and a traced server whose model calls go to
# the stub and whose spans go to the receiver. Drives what makes model calls (a note's extraction, a session's end,
# its judges and decisions, background loops sped up), waits for the rounds to go quiet and the exporter to flush,
# then reads every trace back through `/browse` and lays it out with Studio's own code (check.ts):
#   - each trace has exactly one root span, and no span names a parent that never came;
#   - no model call is a root (one made in no unit of work);
#   - every call carries what it was sent and, when it answered, what it answered;
#   - its title (Studio's) reads as words, not a JSON body's `{`;
#   - each call's reply sits next to its prompt;
#   - the list's model-call count matches the trace's;
#   - each trace's kind (kinds.ts): a trace of every kind is sent to the receiver too (fixtures.ts: an outside
#     agent's turn, a fact check, an extraction, a request, a job of no kind), and each is listed as its kind, as
#     memstore's own extraction, fact check and requests are.
#   - the view each opens in on Studio's Traces (views.ts): its kind's own, or the generic one for a kind no view was
#     written for (a sixth fixture), with a one-line summary in the list that its own spans give too, and each
#     view's reading of its trace (a judge's table, an extraction's rows, an agent's folded and failed rows).
#     Three more fixtures hold what a deployment's traces showed: an agent's turn that names no kind (GenAI
#     dialect, a tool span named for its tool) is listed and read as an agent's; a record read for a kind of thing
#     it was offered (`extract_goal`) opens as an extraction, its rows found in its record; a question routed to a
#     line of advice opens in the advice view.
#     And a turn whose model calls carry no text (an agent SDK's) reads its question and reply from the turn's
#     own span.
#   - sessions and linked traces (sessions.ts): a session of three turns is sent too, with the extraction its last
#     turn caused and that extraction's fact check; the session lists its turns in order with the right totals,
#     every link resolves both ways, and memstore's own fact check links to its extraction, its extractions name
#     the record they read and a request made in a session names it.
#   - feedback (feedback.ts), on its own receiver alone: a reader's say on two judged items and on the fact-check
#     fixture itself reads back as Studio shows it, the list's row says "2 marked wrong", and a changed or withdrawn
#     say is gone from both.
#   - the tools a trace's page finds a problem with (tools.ts), on its own receiver's fixtures (fixtures2.ts): an
#     agent that calls agents folds each sub-agent into one row with its own question, answer and totals, and a
#     Task's sub-agent's steps sit under it in the conversation; every row's tokens and cost add up to the header's,
#     cached input tokens apart; a search inside a trace finds a span by name, attribute, input or output; and
#     the list's search (`q`) finds a trace by its id, service or root's name.
#   - two traces compared, an agent's graph and a running trace (compare.ts), on its own receiver's fixtures
#     (fixtures3.ts): two agent turns line up step by step with what changed marked and two fact checks by
#     statement; a graph's edges count what followed what; a trace whose top span has not come is listed as
#     unfinished and read as running, and no more once that span comes or nothing of it is recent.
#   - test sets and review queues (lists.ts), on its own receiver alone: a set of a judged span and a trace reads
#     back each item's input, output and expected reply or label, exports as JSON Lines and loses a removed item;
#     queues by a rule (failed traces, a judge's outcome) and by hand hold what they should, and Next, Skip, Done
#     and feedback move an item from waiting to taken to done as the Review tab shows it.
#   - trace monitoring (monitors.ts), on its own receiver alone: a scoring rule scores a failed tool run's span sent
#     after it (source "auto") and not one sent before; two versions of a prompt list newest first, the newer's bad
#     rate marked worse; a service's figures over a day read 24 hourly buckets, its four traces, the empty hours as
#     empty and grouped by model its one model; an alert rule on them fires once to a webhook on this machine (204,
#     no word of a trace in it), is read back among the firings, and is held when evaluated again.
#   - replaying a model call (replay.ts), on its own receiver alone, whose replay model is the stub and whose own calls
#     are traced back to itself: a fixture's call opens with its messages, model, parameters and original figures,
#     runs as edited on the stub with the stub's reply, tokens and cost beside the original's ("replay ok"), a span
#     never sent, a tool's span and a model not offered are refused, the API's refusal reaches the caller as a
#     fixed line and its status, with nothing of what it said, and the replay's own trace (generic) links to the
#     call it replayed.
#
# To look at the traces it checked in Studio, keep the receiver's store: OTEL_CHECK_KEEP=<dir> tools/dev/otel-traces/check.sh,
# then `ampup-memory serve --local <dir>` and open Traces.
#
# Against a deployment's receiver: tools/dev/otel-traces/check.sh --read <receiver URL> [service], with the
# reader's headers in MEMSTORE_HEADERS (`authorization=Bearer …,x-memstore-readers=…`).
#
# With real models and a real receiver: tools/dev/otel-traces/check.sh --real. No stub and no receiver of its own:
# the model keys (OPENROUTER_API_KEY, ...) and the exporter (OTEL_EXPORTER_OTLP_TRACES_ENDPOINT, _HEADERS,
# OTEL_SERVICE_NAME) come from the environment. It drives the same calls, stops the server once its calls are over
# (stopping sends every open round's span), and leaves the checking to --read, or to the Traces page, for that
# service.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
work="$(mktemp -d)"
mode="${1:-}"
if [ "$mode" != "--real" ]; then
  # Studio's own bundler, which its vite brings; the styles its pages import are left out.
  rolldown="$root/clients/studio/node_modules/.bin/rolldown"
  [ -x "$rolldown" ] || (cd "$root/clients/studio" && npm ci --silent)
  "$rolldown" "$here/cli.ts" --platform node --format esm --module-types .css:empty --log-level warn \
    --file "$work/cli.mjs" >/dev/null
fi

if [ "$mode" = "--read" ]; then
  exec node "$work/cli.mjs" "$2" "${3:-}"
fi

pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
up() {
  for _ in $(seq 1 90); do curl -sf "http://127.0.0.1:$1/ready" >/dev/null && return 0; sleep 2; done
  echo "port $1 never came up; the end of its log:"; tail -30 "$2"; exit 1
}

(cd "$root" && cargo build -q --features dylib)
bin="${CARGO_TARGET_DIR:-$root/target}/debug/ampup-memory"
# A dylib build's binary loads the dependencies' library and Rust's std at run time: cargo finds them for `cargo run`,
# but run directly on Linux it can't, and exits before it serves.
export LD_LIBRARY_PATH="$(dirname "$bin")/deps:$(rustc --print sysroot)/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
P=${OTEL_CHECK_PORT:-18610}; R=$P S=$((P + 10)) T=$((P + 20))
for p in $R $S $T; do
  ! curl -s -m2 -o /dev/null "http://127.0.0.1:$p/" || { echo "port $p is taken; set OTEL_CHECK_PORT to another base"; exit 1; }
done

# The traced server's loops sped up, and its episodes read for facts: off unless a scope's settings turn it on, which
# a local server has none of.
drive=(AMPUP_MEMORY_EXTRACT_GOAL_BLIND=1 AMPUP_MEMORY_ADVICE_SECS=20 AMPUP_MEMORY_CONTEXT_REVIEW_SECS=20
  AMPUP_MEMORY_AUTO_REVIEW_EVERY=20 AMPUP_MEMORY_AGGREGATE_SECS=20)
if [ "$mode" = "--real" ]; then
  : "${OTEL_EXPORTER_OTLP_TRACES_ENDPOINT:?--real exports where the environment says}"
  env "${drive[@]}" "$bin" serve --local "$work/traced" $T >"$work/traced.log" 2>&1 &
  pids+=($!)
  up $T "$work/traced.log"
else
# Its alerts checked only when monitors.ts asks (`evaluate`), never on a schedule that could fire one first.
# Its model is the stub, which replay.ts asks, and its own calls are traced to itself, as a service of their own:
# every role that can be off is.
python3 -I "$here/stub.py" $S >"$work/stub.log" 2>&1 &
pids+=($!)
env -u OPENROUTER_API_KEY -u OPENAI_API_KEY AMPUP_MEMORY_TEST=trace_alerts_secs=0 \
  AMPUP_MEMORY_LLM_URL=http://127.0.0.1:$S/v1 AMPUP_MEMORY_LLM_MODEL=stub-model AMPUP_MEMORY_LLM_KEY=stub \
  AMPUP_MEMORY_ADVICE=off AMPUP_MEMORY_ADVICE_ROUTE=off AMPUP_MEMORY_COMPILE=off AMPUP_MEMORY_DREAM=off \
  AMPUP_MEMORY_GRADE=off OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:$R/v1/traces \
  OTEL_EXPORTER_OTLP_TRACES_HEADERS="x-memstore-readers=group%3Alocal" OTEL_SERVICE_NAME=memstore-replay-check \
  "$bin" serve --local "$work/receiver" $R >"$work/receiver.log" 2>&1 &
pids+=($!)
env -u OPENROUTER_API_KEY -u OPENAI_API_KEY -u AMPUP_MEMORY_LLM \
  AMPUP_MEMORY_LLM_URL=http://127.0.0.1:$S/v1 AMPUP_MEMORY_LLM_MODEL=stub-model AMPUP_MEMORY_LLM_KEY=stub \
  AMPUP_MEMORY_DECIDE=openai AMPUP_MEMORY_DECIDE_URL=http://127.0.0.1:$S/decisions AMPUP_MEMORY_DECIDE_KEY=stub \
  "${drive[@]}" \
  OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:$R/v1/traces \
  OTEL_EXPORTER_OTLP_TRACES_HEADERS="x-memstore-readers=group%3Alocal" OTEL_SERVICE_NAME=memstore-check \
  "$bin" serve --local "$work/traced" $T >"$work/traced.log" 2>&1 &
pids+=($!)
up $R "$work/receiver.log"; up $T "$work/traced.log"
fi

B=http://127.0.0.1:$T
run=$RANDOM$RANDOM # Text new to this run: extraction answers text it has read before from its cache, calling nothing.
for i in 1 2 3; do
  curl -sf "$B/remember" -o /dev/null -d "{\"source\":\"note:check-$run-$i\",\"body\":\"Note $i of run $run: Sam is on call for the payments API this week; Kim backs up and owns release $i. Rollbacks go through the on-call channel.\"}"
  sid=$(curl -sf "$B/sessions" -d "{\"context\":\"deploy payments $i ($run)\",\"harness\":\"check\"}" | python3 -c 'import sys,json;print(json.load(sys.stdin)["session_id"])')
  echo "advice: $(curl -s -w ' %{http_code}' "$B/advice" -d "{\"question\":\"how do I deploy the payments API? ($run)\",\"session_id\":\"$sid\"}" | tail -c 200)"
  curl -sf "$B/sessions/end" -o /dev/null -d "{\"session_id\":\"$sid\",\"transcript\":\"User: deploy payments $i (run $run)\\nAssistant: deployed from CI; it went fine. User: always deploy from CI, never a laptop.\",\"outcome\":\"deployed\",\"reward\":1}"
done
# A pull request's text: what is written down from one is judged statement by statement (the fact check), a trace
# of its own.
curl -sf "$B/ingest" -o /dev/null -d "{\"episodes\":[{\"source\":\"github:acme/widgets#$run\",\"occurred_at\":$(date +%s)000000,\"acl\":[\"group:local\"],\"body\":\"Pull request $run. The deploy job retries a failed step three times. The gateway times a request out after 30 seconds. CI ran green on the branch.\"}]}"

if [ "$mode" = "--real" ]; then
  # Until the server has logged nothing for 90 s (its calls and their rounds are over), at most 10 min; then stop
  # it, which sends every open round's span before it exits.
  size=-1 still=0
  for _ in $(seq 1 60); do
    n=$(wc -c <"$work/traced.log"); if [ "$n" = "$size" ]; then still=$((still + 10)); else still=0; size=$n; fi
    [ "$still" -ge 90 ] && break
    sleep 10
  done
  grep -E "^traces:|extracted|model call" "$work/traced.log" | grep -v "exporting a span" | tail -20 || true
  kill -TERM "${pids[0]}"; wait "${pids[0]}" || true
  pids=()
  echo "done: check service ${OTEL_SERVICE_NAME:-memstore} with --read, or on the Traces page"
  exit 0
fi

# Until the stub has answered both kinds of call and no span has come for 90 s (a round ends 60 s after its last
# call; the exporter sends every 5 s): at most 10 min.
count() { curl -s "http://127.0.0.1:$R/browse" -d '{"op":"otel_traces","days":1}' | python3 -c 'import sys,json;v=json.load(sys.stdin);print(sum(t["spans"] for t in v.get("traces",[])))'; }
last=-1 still=0
for _ in $(seq 1 60); do
  n=$(count); if [ "$n" = "$last" ]; then still=$((still + 10)); else still=0; last=$n; fi
  if [ "$still" -ge 90 ] && grep -q /chat/ "$work/stub.log" && grep -q /decisions "$work/stub.log"; then break; fi
  sleep 10
done
grep "traces:" "$work/traced.log" | grep -v "exporting a span" || true
echo "model calls the stub answered: $(grep -c /chat/ "$work/stub.log") chat, $(grep -c /decisions "$work/stub.log") decisions; spans received: $last"
status=0
OTEL_CHECK_NEED=1 OTEL_CHECK_FIXTURES=1 MEMSTORE_HEADERS="" node "$work/cli.mjs" "http://127.0.0.1:$R" memstore-check || status=$?
if [ -n "${OTEL_CHECK_KEEP:-}" ]; then
  # The receiver's store, kept to look at in Studio: `ampup-memory serve --local "$OTEL_CHECK_KEEP"`, then Traces.
  kill -TERM "${pids[0]}"; wait "${pids[0]}" 2>/dev/null || true
  rm -rf "$OTEL_CHECK_KEEP"; cp -R "$work/receiver" "$OTEL_CHECK_KEEP"
  echo "kept the checked traces in $OTEL_CHECK_KEEP"
fi
exit $status
