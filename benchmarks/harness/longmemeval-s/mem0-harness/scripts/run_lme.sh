#!/bin/bash
# run_lme.sh <arm: facts|full> <project name> [extra harness flags, e.g. --all-questions | --per-type 5]
S=${BENCH_DIR:?set BENCH_DIR to the work folder}
arm=$1; name=$2; shift 2
if [ "$arm" = full ]; then K=100000; else K=200; fi
# run_mem0h.py is LoCoMo's (harness/locomo/scripts/run_mem0h.py, the same file both runs used)
H=${LOCOMO_SCRIPTS:-$(cd "$(dirname "$0")/../../../locomo/scripts" && pwd)}
cd $S && OPENAI_BASE_URL=http://127.0.0.1:18710/v1 OPENAI_API_KEY=local BENCH_ARM=$arm MEMSTORE_URL=${MEMSTORE_URL:-http://127.0.0.1:18801} \
  exec venv/bin/python $H/run_mem0h.py $S/ext/memory-benchmarks longmemeval $S/lme-corpus/episodes.jsonl -- \
  --project-name $name --answerer-model ${MODEL:-claude-opus-5-5} --judge-model ${MODEL:-claude-opus-5-5} --provider openai --mode answerer \
  --top-k $K --top-k-cutoffs $K --max-workers 8 --output-dir $S/runs/lme-$arm --dataset-path ${DATA:-$S/data/longmemeval_s_cleaned.json} "$@"
