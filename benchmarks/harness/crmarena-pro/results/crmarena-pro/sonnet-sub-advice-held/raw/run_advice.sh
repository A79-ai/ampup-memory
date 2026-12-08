#!/bin/zsh
# Sonnet 5.5's own advice, learned from its own practice runs and used on the held-out questions, as advice-haiku-held
# learned Haiku's (evals/adapters/crmarena/advice_run.sh held), every model call on the Claude Code subscription:
#   1. Sonnet's 660 learning-set runs (run_learn.sh), scored against the gold answers, go into a fresh local memstore
#      (`runs load`; each run as evals/adapters/crmarena/advice_record.py builds it: question + policy, condensed SQL
#      trace, answer, reward, and the gold answer as the reason of a wrong one);
#   2. memstore learns advice from them (`memstore advice`), Opus 5.5 the teacher;
#   3. Sonnet answers the 330 held-out questions with SQL + that memstore's get_advice (routing on Haiku 5.5).
# memstore's calls (teacher and routing) go to evals/claude_shim.py on port 18751, the agent's to the one on 18750:
#   python3 -m evals.claude_shim --port 18750 --workers 4 --stop-at 0.8 --log $R/shim.jsonl
#   python3 -m evals.claude_shim --port 18751 --workers 4 --stop-at 0.8 --timeout 600 --max-output-tokens 32000 \
#       --log $R/memstore-shim.jsonl
# memstore is the b33e9a2 build DolphinBench learned its advice with through the same shim (MEMSTORE_ADVICE_URL and
# MEMSTORE_ADVICE_ROUTE_URL); advice-haiku-held's binary calls OpenRouter only.
#
#   MEMSTORE_BIN=<ampup-memory> run_advice.sh   (the published run used memstore b33e9a2)
set -e
cd ${0:A:h:h:h:h:h}
# the eval directory `python3 -m evals.adapters.crmarena.dataset fetch` writes (the published run read an internal copy)
export CRM_DS=${CRM_DS:-$HOME/data/crmarena}; CRM_DB=${CRM_DB:-$CRM_DS/crmarenapro_b2b_data.db}
R=results/crmarena-pro/sonnet-sub-advice-held/raw
WORK=${CRM_WORK:-$HOME/data/crmarena-advice-sonnet/work}; mkdir -p $WORK
STORE=$WORK/held-store PORT=7851 MS=http://127.0.0.1:18751/api/v1
csv() { python3 -c "import json,sys;print(','.join(json.load(open(sys.argv[1]))[sys.argv[2]]))" $R/sets.json $1; }
# a local store with local embeddings and no extraction, as the DolphinBench advice runs; no OpenRouter key anywhere
ms() { env -u OPENROUTER_API_KEY MEMSTORE_EMBED=local MEMSTORE_EXTRACT=off MEMSTORE_RUNS_PER_DAY=100000 \
  MEMSTORE_LOG_PER_DAY=100000 MEMSTORE_SESSIONS_PER_DAY=100000 MEMSTORE_MODEL_TIMEOUT_SECS=900 MEMSTORE_ADVICE_URL=$MS MEMSTORE_ADVICE_KEY=local \
  MEMSTORE_ADVICE_ROUTE_URL=$MS MEMSTORE_ADVICE_ROUTE_KEY=local "$@"; }

[[ $(wc -l < $R/sql_learn.jsonl) -ge 660 ]] || { echo "the 660 practice runs aren't all done"; exit 1; }
if [[ ! -f $R/learn.out ]]; then
  rm -rf $STORE; mkdir -p $STORE
  python3 - $R <<'EOF'
import json, os, sys
from evals.adapters.crmarena.advice_record import run_item
R = sys.argv[1]
tasks = {str(t["idx"]): t for t in json.load(open(os.path.join(os.environ["CRM_DS"], "tasks_b2b.json")))}
rows = {str(r["idx"]): r for r in map(json.loads, open(f"{R}/sql_learn.jsonl"))}
traces = {str(t["idx"]): t for t in map(json.loads, open(f"{R}/sql_learn_trace.jsonl"))}
learn = json.load(open(f"{R}/sets.json"))["learn"]
assert all(i in rows and i in traces and not rows[i]["err"] for i in learn)
with open(f"{R}/runs.jsonl", "w") as f:
    for i in learn:
        f.write(json.dumps(run_item(tasks[i], rows[i], traces[i]), ensure_ascii=False) + "\n")
print(len(learn), "runs,", sum(rows[i]["ok"] for i in learn), "right")
EOF
  ms $MEMSTORE_BIN runs load org $R/runs.jsonl --local $STORE > $STORE.load.log 2>&1
  ms MEMSTORE_ADVICE=openrouter MEMSTORE_ADVICE_MODEL=anthropic/claude-opus-5.5 \
    $MEMSTORE_BIN advice org --local $STORE > $STORE.learn.log 2>&1
  tail -1 $STORE.learn.log | tee $R/learn.out
fi
echo "sha256:$(shasum -a 256 $MEMSTORE_BIN | cut -d' ' -f1)" > $R/build.txt
# every learned note is served: memstore's evidence bar counts trial sessions this run has none of (DolphinBench's)
ms MEMSTORE_ADVICE_ROUTE=openrouter MEMSTORE_ADVICE_LEARN=off MEMSTORE_ADVICE_EVIDENCE=0 \
  $MEMSTORE_BIN serve org $PORT --local $STORE >> $STORE.serve.log 2>&1 &
for i in $(seq 1 120); do curl -s -o /dev/null localhost:$PORT/ && break; sleep 1; done
CRM_API_URL=http://127.0.0.1:18750/api/v1/chat/completions OPENROUTER_API_KEY=no-key-claude-shim \
  python3 -m evals.adapters.crmarena.advice_sql $CRM_DS $CRM_DB \
  $R/sql-memstore.jsonl --idx $(csv held) --model anthropic/claude-sonnet-5.5 --conc 4 \
  --advice-url http://127.0.0.1:$PORT --trace $R/sql-memstore_trace.jsonl
pkill -f "serve org $PORT --local $STORE" || true
python3 -c "
import json; r=[json.loads(l) for l in open('$R/sql-memstore.jsonl')]
print('held', len(r), 'rows,', sum(1 for x in r if x['err']), 'errors,', round(100*sum(x['ok'] for x in r)/len(r), 1), '% ok,',
      round(sum(x['cost'] for x in r)/len(r), 4), 'USD per question (agent only)')"
