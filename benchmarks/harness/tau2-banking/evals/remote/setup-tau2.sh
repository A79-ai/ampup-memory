#!/bin/bash
# A τ²-bench runner VM (evals/remote.py runs this as root once the repo and tau2-bench are in $ROOT): what tau2-bench
# needs, its `files` arm's shell sandbox included (taubench/src/tau2/knowledge/sandbox_manager.py). On the pool's
# prebaked image (`python -m evals remote image tau2`) the system parts are there already and only `uv sync` runs.
set -euo pipefail
ROOT=${ROOT:?}
export DEBIAN_FRONTEND=noninteractive
if ! command -v bwrap rg socat node >/dev/null 2>&1 || ! python3 -c 'import yaml' 2>/dev/null; then
  # a spot VM's first fetches from the mirror sometimes stall: time out, retry, IPv4 only
  APT=(-o Acquire::Retries=5 -o Acquire::http::Timeout=20 -o Acquire::ForceIPv4=true)
  apt-get "${APT[@]}" update -qq
  apt-get "${APT[@]}" install -y -qq python3-yaml ripgrep bubblewrap socat nodejs npm >/dev/null
fi
# Ubuntu 24.04 denies bubblewrap the unprivileged user namespaces the sandbox runs in, unless this is off.
echo kernel.apparmor_restrict_unprivileged_userns=0 > /etc/sysctl.d/60-evals-bwrap.conf
sysctl -qw kernel.apparmor_restrict_unprivileged_userns=0
# 0.0.23 exactly: later ones break on Linux (sandbox_manager.py)
[ "$(srt --version 2>/dev/null)" = 0.0.23 ] || npm install -g --silent @anthropic-ai/sandbox-runtime@0.0.23
# a uv cut off mid-install (a spot VM preempted during setup) is an empty file that runs as a no-op and
# succeeds: check it says it is uv
uv --version 2>/dev/null | grep -q '^uv ' || { rm -f /usr/local/bin/uv /usr/local/bin/uvx; curl -LsSf https://astral.sh/uv/install.sh | env UV_INSTALL_DIR=/usr/local/bin sh >/dev/null; }
uv --version | grep -q '^uv '
# so is a Python uv was unpacking, and the tools made with it: a managed Python that doesn't run goes, and is
# fetched again
for py in /opt/evals/python/cpython-*/bin/python3; do
  if [ -e "$py" ] && ! "$py" -c 'import sys' 2>/dev/null; then rm -rf /opt/evals/python /opt/evals/venv /opt/evals/uv-tools /opt/evals/bin; fi
done
# tau2-bench wants Python 3.12 or later; uv installs it, and keeps its cache, where the shard's user can use them
export UV_PYTHON_INSTALL_DIR=/opt/evals/python UV_CACHE_DIR=/opt/evals/uv-cache
# OpenViking for its arm: openviking-server at the version the builds pin (evals/builds/*/openviking*.yaml), in
# /opt/evals/bin; the adapter starts one per arm over the VM's copy of the store
export UV_TOOL_DIR=/opt/evals/uv-tools UV_TOOL_BIN_DIR=/opt/evals/bin
# The version is read from the package, not `openviking --version`: OpenViking's CLI refuses every command, --version
# included, until a user has picked a display language (`ov language en`), and root and the shard's user haven't.
ov_version() { /opt/evals/uv-tools/openviking/bin/python -c 'import importlib.metadata as m; print(m.version("openviking"))' 2>/dev/null || true; }
[ "$(ov_version)" = 0.4.23 ] || uv tool install -q --force --python 3.12 openviking==0.4.23
cd "$ROOT/taubench"
uv sync --frozen --extra knowledge -q   # banking_knowledge needs the knowledge extra (retrievers, sandbox)
# tau2's CLI imports tau2.voice at start, which needs websockets; the voice extra also wants pyaudio (portaudio), so only
# websockets is added. The adapter runs .venv/bin/python as it is, with no sync that would take it out again.
uv pip install -q --python .venv/bin/python "websockets>=13.0"
[ "$(ov_version)" = 0.4.23 ]   # it installed
