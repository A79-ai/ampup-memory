#!/bin/bash
# A VM grading SWE-ContextBench's recorded historical attempts (pool swe-history, evals/adapters/swe_history.py): the
# swe pool's setup (Docker on GCP's 1460 MTU; its Codex and upstream checkout go unused here), plus the official
# SWE-bench harness in a virtualenv of its own, which the adapter runs as its `harness.python`. The task images are
# pulled from Docker Hub by the harness as tasks start and removed once graded; nothing here holds a key. A VM set up
# again after a preemption only checks what it has.
set -euo pipefail
ROOT=${ROOT:?}
bash "$ROOT/evals/remote/setup-swe.sh"
VENV=/opt/evals/swebench
SWEBENCH=5.0.2
have() { "$VENV/bin/python" -c 'import importlib.metadata as m; print(m.version("swebench"))' 2>/dev/null || true; }
if [ "$(have)" != "$SWEBENCH" ]; then
  if ! python3 -m venv --help >/dev/null 2>&1 || ! dpkg -s python3-venv >/dev/null 2>&1; then
    APT=(-o Acquire::Retries=5 -o Acquire::http::Timeout=20 -o Acquire::ForceIPv4=true)
    DEBIAN_FRONTEND=noninteractive apt-get "${APT[@]}" install -y -qq python3-venv python3-pip >/dev/null
  fi
  rm -rf "$VENV"
  python3 -m venv "$VENV"
  "$VENV/bin/pip" install -q --upgrade pip
  "$VENV/bin/pip" install -q "swebench==$SWEBENCH"
fi
[ "$(have)" = "$SWEBENCH" ]
"$VENV/bin/python" -c 'import swebench.harness.run_evaluation, pyarrow, docker'
"$VENV/bin/pip" freeze > /opt/evals/swebench-freeze.txt
