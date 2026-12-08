#!/bin/bash
# Same as run_arms.sh with the agent model taken from MODEL (used for the Sonnet runs).
#   TASKS=/opt/orca/tasks/sonnet-base-main JOB=sonnet-base-main N=12 MAX_TURNS=150 MODEL=openrouter/anthropic/claude-sonnet-5.5 /opt/orca/run_arms_model.sh
# Recorded-only (evals/MINI.md, The one key): this launched recorded runs, whose rubric judge (check_prediction.py)
# called api.openai.com with an OpenAI key (the image's JUDGE_OPENAI_API_KEY, which setup-orca.sh removes). Runs go through
# `python -m evals run orca-bench` (evals/adapters/orca.py): the agent through OpenRouter, the judge after the run,
# on the laptop, through Codex. Kept to show how the recorded runs ran.
echo "recorded-only: $0 judged at api.openai.com; run python -m evals run orca-bench instead (evals/MINI.md)" >&2
exit 1
set -uo pipefail
: "${TASKS:?}" "${JOB:?}" "${MODEL:?}"
N=${N:-12}
MAX_TURNS=${MAX_TURNS:-150}
exec >> "/opt/orca/run_$JOB.log" 2>&1
set -a; source /opt/orca/.env.full; set +a
unset OPENAI_BASE_URL OPENAI_API_KEY
export LITELLM_MODE=PRODUCTION
if [ -d "/opt/orca/jobs/$JOB" ]; then echo "[run] job dir exists, refusing to overwrite"; exit 1; fi
iptables -t mangle -C FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu 2>/dev/null \
  || iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu
shutdown -h +1440 "orca backstop" || true
CACHE_DIR=/root/.cache/sre-snapshot-cache/be93ba8e48d4
export SNAPSHOT_CACHE_HOST_DIR="$CACHE_DIR"
MOUNTS=$(printf '[{"type":"bind","source":"%s","target":"%s","read_only":true}]' "$CACHE_DIR" "$CACHE_DIR")
cd /opt/orca/ORCA-bench
echo "[run] $(date -u +%FT%TZ) start $JOB model=$MODEL tasks=$TASKS n=$N max_turns=$MAX_TURNS"
.venv/bin/harbor run -y -q --mounts-json "$MOUNTS" -p "$TASKS" \
  -a terminus-2 -m "$MODEL" \
  --ak temperature=1 --ak reasoning_effort=medium --ak "llm_kwargs={\"max_tokens\": 16384}" --ak max_turns="$MAX_TURNS" \
  --ve OPENAI_API_KEY="$JUDGE_OPENAI_API_KEY" --ve OPENAI_BASE_URL=https://api.openai.com/v1 \
  -o /opt/orca/jobs --job-name "$JOB" -n "$N"
echo "[run] $(date -u +%FT%TZ) harbor exited with $?"
touch "/opt/orca/jobs/$JOB/RUN_DONE"
shutdown -c || true
shutdown -h +60 "orca run finished" || true
