#!/bin/zsh
# The CRMArena advice experiment end to end, Haiku 5.5, raw runs and traces under results/crmarena-pro/<session>/raw/:
#   held   SQL on the learning set (660) and the held-out set (330); record + reward the learning runs in a fresh
#          memstore, learn advice, then SQL + memstore get_advice on the held-out set.
#   s20 / s50   the 14 types the SQL agent needs learning on, re-split 20/80 and 50/50: a fresh memstore learns
#          from the split's learning runs (reused from held), SQL + memstore answers its eval set.
# Then `python3 -m evals import crmarena` writes the rows.
#
#   OPENROUTER_API_KEY=... (or OR_KEY_FILE=<file holding it>) MEMSTORE_BIN=<ampup-memory> \
#   CRM_DS=<eval dir> CRM_DB=<b2b SQLite> evals/adapters/crmarena/advice_run.sh held|s20|s50
# CRM_DS defaults to ~/data/crmarena and CRM_DB to $CRM_DS/crmarenapro_b2b_data.db, as
# `python3 -m evals.adapters.crmarena.dataset fetch` writes them (the published runs read crmarena_b2b.db, an internal
# copy of the same eval directory).
set -e
STEP=$1
ROOT=${0:A:h:h:h:h}; cd $ROOT
OUT=results/crmarena-pro; HELD=$OUT/advice-haiku-held/raw
export OPENROUTER_API_KEY=${OPENROUTER_API_KEY:-$(cat $OR_KEY_FILE)}
CRM_DS=${CRM_DS:-$HOME/data/crmarena}; CRM_DB=${CRM_DB:-$CRM_DS/crmarenapro_b2b_data.db}
MEMSTORE_BIN=${MEMSTORE_BIN:-$(command -v ampup-memory || command -v memstore)}
WORK=${CRM_WORK:-$CRM_DS/work}; mkdir -p $WORK
csv() { python3 -c "import json,sys;print(','.join(json.load(open(sys.argv[1]))[sys.argv[2]]))" $1 $2; }
answer() { python3 -m evals.adapters.crmarena.advice_sql $CRM_DS $CRM_DB "$@" --conc 8; }
serve() {  # serve <store> <port>
  MEMSTORE_RUNS_PER_DAY=5000 MEMSTORE_LOG_PER_DAY=5000 MEMSTORE_METRICS_PORT=$(($2+1)) \
    MEMSTORE_EXTRACT_MODEL=anthropic/claude-haiku-5.5 $MEMSTORE_BIN serve --local $1 org $2 >> $1.serve.log 2>&1 &
  for i in $(seq 1 60); do curl -s -o /dev/null localhost:$2/ && return; sleep 1; done; echo "serve $1 did not start"; exit 1; }
stop() { pkill -f "serve --local $1 " || true; sleep 3; }
learn() {  # learn <store> <port> <idx csv>: record the learning runs, then memstore learns advice from them
  rm -rf $1; serve $1 $2
  python3 -m evals.adapters.crmarena.advice_record http://127.0.0.1:$2 $CRM_DS $WORK/pool.jsonl $WORK/pool_trace.jsonl $3
  stop $1
  MEMSTORE_ADVICE_MODEL=anthropic/claude-opus-5.5 $MEMSTORE_BIN advice org --local $1 > $1.learn.log 2>&1
  tail -3 $1.learn.log; }

if [[ $STEP == held ]]; then
  mkdir -p $HELD
  # sets.json is shipped: the practice and held-out ids cut from the internal split.json's train list (not public)
  [[ -f $HELD/sets.json ]] || python3 -m evals.adapters.crmarena.advice_sets held $CRM_DS $HELD/sets.json
  # a question already answered is skipped, so a rerun picks up where one stopped; its trace is written once
  [[ $(wc -l < $HELD/sql_learn.jsonl 2>/dev/null || echo 0) -ge 660 ]] || answer $HELD/sql_learn.jsonl --idx $(csv $HELD/sets.json learn) --trace $HELD/sql_learn_trace.jsonl
  [[ $(wc -l < $HELD/sql.jsonl 2>/dev/null || echo 0) -ge 330 ]] || answer $HELD/sql.jsonl --idx $(csv $HELD/sets.json held) --trace $HELD/sql_trace.jsonl
  cat $HELD/sql_learn.jsonl $HELD/sql.jsonl > $WORK/pool.jsonl; cat $HELD/sql_learn_trace.jsonl $HELD/sql_trace.jsonl > $WORK/pool_trace.jsonl
  learn $WORK/held-store 7821 $(csv $HELD/sets.json learn)
  serve $WORK/held-store 7821; echo "sha256:$(shasum -a 256 $MEMSTORE_BIN | cut -d' ' -f1)" > $HELD/build.txt
  answer $HELD/sql-memstore.jsonl --idx $(csv $HELD/sets.json held) --advice-url http://127.0.0.1:7821 --trace $HELD/sql-memstore_trace.jsonl
  stop $WORK/held-store
  python3 -m evals.adapters.crmarena.advice_sets splits $CRM_DS $HELD/sets.json $HELD/sql_learn.jsonl $HELD
else
  RAW=$OUT/advice-haiku-$STEP/raw; mkdir -p $RAW; P=$([[ $STEP == s20 ]] && echo 7831 || echo 7841)
  cp $HELD/$STEP.json $RAW/sets.json
  # the split's learning runs and SQL baseline answers are the held run's own (one SQL answer per question)
  python3 - $HELD $RAW <<'EOF'
import json, sys
held, raw = sys.argv[1:3]
s = json.load(open(f"{raw}/sets.json"))
rows = {str(r["idx"]): l for f in ("sql_learn", "sql") for l in open(f"{held}/{f}.jsonl") for r in [json.loads(l)]}
with open(f"{raw}/sql.jsonl", "w") as f:
    f.writelines(rows[i] for i in s["eval"])
EOF
  learn $WORK/$STEP-store $P $(csv $RAW/sets.json learn)
  serve $WORK/$STEP-store $P; echo "sha256:$(shasum -a 256 $MEMSTORE_BIN | cut -d' ' -f1)" > $RAW/build.txt
  answer $RAW/sql-memstore.jsonl --idx $(csv $RAW/sets.json eval) --advice-url http://127.0.0.1:$P --trace $RAW/sql-memstore_trace.jsonl
  stop $WORK/$STEP-store
fi
echo done $STEP
