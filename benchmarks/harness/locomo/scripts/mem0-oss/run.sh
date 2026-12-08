#!/bin/bash
# run.sh locomo|longmemeval <project name> [extra harness flags]
# Mem0 OSS on :8888 (docker compose), claude -p endpoint on :18711. Same flags as the memstore runs' facts arms.
W=$(cd "$(dirname "$0")/.." && pwd)
bench=$1; name=$2; shift 2
if [ "$bench" = longmemeval ]; then extra=(--mode answerer --per-type 20 --seed 42 --max-workers 24); else extra=(--max-workers 10); fi
cd $W && OPENAI_BASE_URL=http://127.0.0.1:18711/v1 OPENAI_API_KEY=local \
  exec venv/bin/python bench/run_mem0_oss.py $W/memory-benchmarks $bench -- \
  --project-name $name --answerer-model claude-opus-5-5 --judge-model claude-opus-5-5 --provider openai \
  --backend oss --mem0-host http://127.0.0.1:8888 --top-k 200 --top-k-cutoffs 200 \
  --output-dir $W/runs/$bench-mem0 "${extra[@]}" "$@"
