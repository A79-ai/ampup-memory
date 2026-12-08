#!/bin/bash
# run_locomo.sh <arm: facts|full> <project name>
S=${BENCH_DIR:?set BENCH_DIR to the work folder (see README)}
arm=$1; name=$2
if [ "$arm" = full ]; then K=100000; else K=200; fi
cd $S && OPENAI_BASE_URL=http://127.0.0.1:18710/v1 OPENAI_API_KEY=local BENCH_ARM=$arm MEMSTORE_URL=${MEMSTORE_URL:-http://127.0.0.1:18800} \
  exec venv/bin/python bench/run_mem0h.py $S/ext/memory-benchmarks locomo $S/locomo-corpus/episodes.jsonl -- \
  --project-name $name --answerer-model ${MODEL:-claude-opus-5-5} --judge-model ${MODEL:-claude-opus-5-5} --provider openai \
  --top-k $K --top-k-cutoffs $K --max-workers 10 --output-dir $S/runs/locomo-$arm${TAG} --dataset-path $S/data/locomo10.json "${@:3}"
