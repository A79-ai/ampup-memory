#!/bin/bash
# ORCA-bench public set (755 tasks), terminus-2 + Claude Haiku 5.5 at reasoning effort medium.
# Agent via OpenRouter; judge (in-container check_prediction.py, GPT-5.4) via api.openai.com.
# The local snapshot tag has tmux + asciinema preinstalled (/opt/orca/tmux-image); the
# original image is tagged ...-orig. The snapshot cache was staged from the original.
# Recorded-only (evals/MINI.md, The one key): this launched recorded runs, whose rubric judge (check_prediction.py)
# called api.openai.com with an OpenAI key (the image's JUDGE_OPENAI_API_KEY, which setup-orca.sh removes). Runs go through
# `python -m evals run orca-bench` (evals/adapters/orca.py): the agent through OpenRouter, the judge after the run,
# on the laptop, through Codex. Kept to show how the recorded runs ran.
echo "recorded-only: $0 judged at api.openai.com; run python -m evals run orca-bench instead (evals/MINI.md)" >&2
exit 1
set -uo pipefail
JOB=${JOB:-full755-haiku55-medium}
N=${N:-12}
exec >> /opt/orca/run_full.log 2>&1
set -a; source /opt/orca/.env.full; set +a
unset OPENAI_BASE_URL OPENAI_API_KEY
# LiteLLM loads the nearest .env at import in its default DEV mode; keep it from doing so.
export LITELLM_MODE=PRODUCTION
if [ -d "/opt/orca/jobs/$JOB" ]; then echo "[run] job dir exists, refusing to overwrite"; exit 1; fi
# Backstop: power off after 24 h whatever happens.
shutdown -h +1440 "orca backstop" || true
CACHE_DIR=/root/.cache/sre-snapshot-cache/be93ba8e48d4
export SNAPSHOT_CACHE_HOST_DIR="$CACHE_DIR"
MOUNTS=$(printf '[{"type":"bind","source":"%s","target":"%s","read_only":true}]' "$CACHE_DIR" "$CACHE_DIR")
echo "[run] $(date -u +%FT%TZ) job=$JOB n=$N cache=$CACHE_DIR"
cd /opt/orca/ORCA-bench
.venv/bin/harbor run -y -q --mounts-json "$MOUNTS" \
  -p /opt/orca/tasks/full \
  -a terminus-2 -m openrouter/anthropic/claude-haiku-5.5 \
  --ak temperature=1 --ak reasoning_effort=medium --ak "llm_kwargs={\"max_tokens\": 16384}" \
  --ve OPENAI_API_KEY="$JUDGE_OPENAI_API_KEY" --ve OPENAI_BASE_URL=https://api.openai.com/v1 \
  -o /opt/orca/jobs --job-name "$JOB" -n "$N"
echo "[run] $(date -u +%FT%TZ) harbor exited with $?"
touch "/opt/orca/jobs/$JOB/RUN_DONE"
shutdown -c || true
shutdown -h +60 "orca run finished" || true
