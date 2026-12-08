#!/bin/bash
# An ORCA-bench VM made from the bench VM's disk snapshot (evals/remote.py runs this as root, once the repo is in
# $ROOT): the bench, Harbor, the tasks and the telemetry cache are on the disk already.
set -euo pipefail
ROOT=${ROOT:?}
# the evals code wants Python 3.11 or later (tomllib) and PyYAML; the disk's system Python is older
# a uv cut off mid-install (a spot VM preempted during setup) is an empty file that runs as a no-op and
# succeeds: check it says it is uv
uv --version 2>/dev/null | grep -q '^uv ' || { rm -f /usr/local/bin/uv /usr/local/bin/uvx; curl -LsSf https://astral.sh/uv/install.sh | env UV_INSTALL_DIR=/usr/local/bin sh >/dev/null; }
uv --version | grep -q '^uv '
# so is a Python uv was unpacking, and the tools made with it: a managed Python that doesn't run goes, and is
# fetched again
# (it must print: an empty file left mid-unpack runs as an empty shell script and exits 0, 2026-11-03)
for py in /opt/evals/python/cpython-*/bin/python3; do
  if [ -e "$py" ] && [ "$("$py" -c 'print(1)' 2>/dev/null)" != 1 ]; then rm -rf /opt/evals/python /opt/evals/venv /opt/evals/uv-tools /opt/evals/bin; fi
done
export UV_PYTHON_INSTALL_DIR=/opt/evals/python UV_CACHE_DIR=/opt/evals/uv-cache
[ "$(/opt/evals/venv/bin/python -c 'print(1)' 2>/dev/null)" = 1 ] || uv venv -q --clear --python 3.12 /opt/evals/venv
# a download cut off mid-write leaves a wheel uv's cache serves again as invalid: clear the cache and fetch it again
uv pip install -q --python /opt/evals/venv/bin/python pyyaml ||
  { uv cache clean -q; uv pip install -q --python /opt/evals/venv/bin/python pyyaml; }
shutdown -c 2>/dev/null || true      # a shutdown the snapshot's VM had scheduled
# OpenViking for its arm, at the version the builds pin, in /opt/evals/bin (evals/adapters/orca.py starts it)
export UV_TOOL_DIR=/opt/evals/uv-tools UV_TOOL_BIN_DIR=/opt/evals/bin
# The version is read from the package, not `openviking --version`: OpenViking's CLI refuses every command, --version
# included, until a user has picked a display language (`ov language en`), and root and the shard's user haven't.
ov_version() { /opt/evals/uv-tools/openviking/bin/python -c 'import importlib.metadata as m; print(m.version("openviking"))' 2>/dev/null || true; }
[ "$(ov_version)" = 0.4.23 ] || uv tool install -q --force --python 3.12 openviking==0.4.23
# Docker's address pools as /24s: 4,096 networks, not 31, so the networks a preempted VM's killed trials leave behind
# don't stop new trials (evals/remote/docker_pools.py). Set once: a VM started again keeps it.
pools=$(/opt/evals/venv/bin/python -I "$ROOT/evals/remote/docker_pools.py" /etc/docker/daemon.json)   # fails the setup if it fails
if [ "$pools" = changed ]; then systemctl restart docker; fi
# The memstore arms' servers run in this image (the Linux binary needs glibc 2.38; this disk is Ubuntu 22.04)
docker pull -q ubuntu:24.04 >/dev/null
# The snapshot may hold the recorded memstore-arm-1 and openviking-arm-1 serving, which would hold the ports the
# evals' servers and gateways use (8090, 8766-8768, 1933, 18181, 19000): stop it for good.
for u in orca-ms-gw-raw orca-ms-gw-gofe orca-ms-warm orca-kb-proxy orca-ov; do systemctl disable --now $u >/dev/null 2>&1 || systemctl stop $u >/dev/null 2>&1 || true; done
docker rm -f orca-ms-raw orca-ms-gofe >/dev/null 2>&1 || true
[ -d /opt/orca/ms/stack ] && (cd /opt/orca/ms/stack && docker compose -p orcams down >/dev/null 2>&1) || true
# the adapter reads the bench's commit as the shard's user; the checkout is root's
git config --system --add safe.directory /opt/orca/ORCA-bench
docker info >/dev/null
# The run's only key is OPENROUTER_API_KEY: evals/remote.py ships it over ssh (the pool's secret file) once this is
# done, and nothing reads /opt/orca/.env.full. The image's copy also holds the original bench's OpenAI key
# (JUDGE_OPENAI_API_KEY): every key in it but OPENROUTER_API_KEY goes, for good (evals/keys.py).
/opt/evals/venv/bin/python -I "$ROOT/evals/keys.py" strip /opt/orca/.env.full
/opt/evals/venv/bin/python -I "$ROOT/evals/keys.py" check /opt/orca/.env.full
[ "$(ov_version)" = 0.4.23 ]   # it installed
