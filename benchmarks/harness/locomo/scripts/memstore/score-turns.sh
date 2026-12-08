#!/bin/bash
# score.sh <store> <port> <project>: serve a memstore store and run LoCoMo's facts arm on it, as run_locomo.sh did on
# Nov 24 (Mem0's harness with its client swapped for memstore search, k = 200, Opus 5.5 answering and judging).
W=${BENCH_DIR:?set BENCH_DIR to the work folder (see README)}; M=$W/memstore; st=$1; port=$2; name=$3
cd $M && source ${SCORE_ENV:-env.sh}   # SCORE_ENV=env-oai.sh: Mem0's embedder
if lsof -nP -iTCP:$port -sTCP:LISTEN >/dev/null; then echo "port $port is taken"; exit 1; fi
AMPUP_MEMORY_SERVE_ANY_SCOPE=1 AMPUP_MEMORY_EXTRACT=off ./ampup-memory serve org $port local --local $st > serve-$st.log 2>&1 &
srv=$!; trap "kill $srv" EXIT
until curl -s -m 2 -X POST "localhost:$port/search?scope=team:locomo_c0" -H 'content-type: application/json' \
  -d '{"calls":[["x",1,null,0]]}' | grep -q replies; do kill -0 $srv 2>/dev/null || { echo "server exited"; exit 1; }; sleep 2; done
lsof -nP -a -p $srv -iTCP:$port -sTCP:LISTEN >/dev/null || { echo "port $port is not ours"; exit 1; }
cd $W && OPENAI_BASE_URL=http://127.0.0.1:18711/v1 OPENAI_API_KEY=local BENCH_ARM=facts MEMSTORE_URL=http://127.0.0.1:$port \
  venv/bin/python bench/run_mem0h.py $W/memory-benchmarks locomo $M/locomo-corpus/episodes.jsonl -- \
  --project-name $name --answerer-model claude-opus-5-5 --judge-model claude-opus-5-5 --provider openai \
  --top-k 200 --top-k-cutoffs 200 --max-workers 10 --output-dir $W/runs/locomo-memstore-$name \
  --run-id $name --resume
