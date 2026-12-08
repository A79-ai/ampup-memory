#!/bin/bash
# A LongMemEval-S runner VM (evals/remote.py runs this as root once the repo is in $ROOT and the dataset beside it):
# Python 3.11+ with PyYAML for the evals, and openviking-server for the OpenViking arm. The pool's image is τ²'s
# prebaked one (evals/vms.yaml), which has all of it, so this only checks; on a plain Ubuntu 24.04 it installs them.
# memstore's Linux bundle and a memory arm's store come with the run (evals/remote.py stores), not from here.
set -euo pipefail
ROOT=${ROOT:?}
export DEBIAN_FRONTEND=noninteractive
if ! python3 -c 'import sys, yaml, tomllib' 2>/dev/null; then
  # a spot VM's first fetches from the mirror sometimes stall: time out, retry, IPv4 only
  APT=(-o Acquire::Retries=5 -o Acquire::http::Timeout=20 -o Acquire::ForceIPv4=true)
  apt-get "${APT[@]}" update -qq
  apt-get "${APT[@]}" install -y -qq python3-yaml >/dev/null
fi
# a uv cut off mid-install (a spot VM preempted during setup) is an empty file that runs as a no-op and
# succeeds: check it says it is uv
uv --version 2>/dev/null | grep -q '^uv ' || { rm -f /usr/local/bin/uv /usr/local/bin/uvx; curl -LsSf https://astral.sh/uv/install.sh | env UV_INSTALL_DIR=/usr/local/bin sh >/dev/null; }
uv --version | grep -q '^uv '
# so is a Python uv was unpacking, and the tools made with it: a managed Python that doesn't run goes, and is
# fetched again
for py in /opt/evals/python/cpython-*/bin/python3; do
  if [ -e "$py" ] && ! "$py" -c 'import sys' 2>/dev/null; then rm -rf /opt/evals/python /opt/evals/venv /opt/evals/uv-tools /opt/evals/bin; fi
done
export UV_PYTHON_INSTALL_DIR=/opt/evals/python UV_CACHE_DIR=/opt/evals/uv-cache
# OpenViking for its arm, at the version the builds pin, in /opt/evals/bin; the adapter starts one server per arm over
# the VM's copy of the build. The version is read from the package, not `openviking --version`: OpenViking's CLI refuses
# every command, --version included, until a user has picked a display language (`ov language en`), and root and the
# shard's user haven't.
export UV_TOOL_DIR=/opt/evals/uv-tools UV_TOOL_BIN_DIR=/opt/evals/bin
ov_version() { /opt/evals/uv-tools/openviking/bin/python -c 'import importlib.metadata as m; print(m.version("openviking"))' 2>/dev/null || true; }
[ "$(ov_version)" = 0.4.23 ] || uv tool install -q --force --python 3.12 openviking==0.4.23
[ "$(ov_version)" = 0.4.23 ]   # it installed
/opt/evals/bin/openviking-server --help >/dev/null
# the dataset is there, as evals/remote.py unpacked it (the adapter checks its sha256 again before the first question)
test -s "$ROOT/data/longmemeval/longmemeval_s_cleaned.json"
python3 -c 'import yaml, tomllib'
