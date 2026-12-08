#!/bin/bash
# Recorded-only (evals/MINI.md, The one key): this launched recorded runs, whose rubric judge (check_prediction.py)
# called api.openai.com with an OpenAI key (the image's JUDGE_OPENAI_API_KEY, which setup-orca.sh removes). Runs go through
# `python -m evals run orca-bench` (evals/adapters/orca.py): the agent through OpenRouter, the judge after the run,
# on the laptop, through Codex. Kept to show how the recorded runs ran.
echo "recorded-only: $0 judged at api.openai.com; run python -m evals run orca-bench instead (evals/MINI.md)" >&2
exit 1
set -euo pipefail
exec > >(tee -a /opt/orca/run_smoke5.log) 2>&1
source /opt/orca/.env
IMAGE=orcabench/sre-otel-snapshot:data-0418-harbor-template-v2
echo "[run] $(date -u +%FT%TZ) waiting for snapshot staging..."
until grep -q "\[stage_snapshot_cache\] Done" /opt/orca/stage.log 2>/dev/null; do sleep 30; done
IMG_ID="$(docker image inspect "$IMAGE" -f "{{.Id}}" | cut -d: -f2 | cut -c1-12)"
CACHE_DIR="/root/.cache/sre-snapshot-cache/$IMG_ID"
echo "[run] $(date -u +%FT%TZ) cache ready at $CACHE_DIR ($(du -sh "$CACHE_DIR" | cut -f1))"
export SNAPSHOT_CACHE_HOST_DIR="$CACHE_DIR"
MOUNTS=$(printf "[{\"type\":\"bind\",\"source\":\"%s\",\"target\":\"%s\",\"read_only\":true}]" "$CACHE_DIR" "$CACHE_DIR")
cd /opt/orca/ORCA-bench
.venv/bin/harbor run -y -q --mounts-json "$MOUNTS" \
  -p /opt/orca/tasks/smoke5 \
  -a terminus-2 -m openrouter/anthropic/claude-haiku-5.5 \
  --ak temperature=1 --ak "llm_kwargs={\"max_tokens\": 16384}" \
  --ve OPENAI_API_KEY="$OPENAI_API_KEY" --ve OPENAI_BASE_URL="$OPENAI_BASE_URL" \
  -o /opt/orca/jobs --job-name smoke5-haiku -n 5
echo "[run] $(date -u +%FT%TZ) harbor finished with exit $?"
touch /opt/orca/RUN_DONE
