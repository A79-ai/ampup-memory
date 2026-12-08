#!/bin/bash
# A SWE-ContextBench runner VM (evals/remote.py runs this as root once the repo is in $ROOT): Docker for the task
# containers, the Linux Codex CLI the agent runs as, and the benchmark's own grader (upstream SWEContextBench at the
# pinned commit). The task images are pulled from Docker Hub by the adapter as tasks start (anonymous pulls: 100 an
# hour per VM, each VM its own IP); nothing here holds a key. Downloads are cached in /opt/evals/cache, so a VM set up
# again after a preemption only checks them.
set -euo pipefail
ROOT=${ROOT:?}
USER_=${EVALS_USER:-evals}
CACHE=/opt/evals/cache
mkdir -p "$CACHE"
export DEBIAN_FRONTEND=noninteractive

# 1. Docker and the evals' Python (Ubuntu 24.04's python3 is 3.12; the evals need PyYAML alone)
if ! command -v docker >/dev/null 2>&1 || ! python3 -c 'import yaml' 2>/dev/null || ! command -v git >/dev/null 2>&1; then
  APT=(-o Acquire::Retries=5 -o Acquire::http::Timeout=20 -o Acquire::ForceIPv4=true)
  apt-get "${APT[@]}" update -qq
  apt-get "${APT[@]}" install -y -qq docker.io python3-yaml git ca-certificates curl >/dev/null
fi
# GCP's VPC MTU is 1460: the default bridge at 1500 stalls TLS from the task containers (the agent's calls to
# OpenRouter, the grader's pip installs), so the bridge uses 1460 and SYNs are clamped to the path MTU.
mkdir -p /etc/docker
cat > /etc/docker/daemon.json.new <<'EOF'
{"mtu": 1460, "max-concurrent-downloads": 6, "log-driver": "json-file", "log-opts": {"max-size": "20m", "max-file": "2"}}
EOF
if ! cmp -s /etc/docker/daemon.json.new /etc/docker/daemon.json; then
  mv /etc/docker/daemon.json.new /etc/docker/daemon.json
  systemctl restart docker
else
  rm -f /etc/docker/daemon.json.new
fi
systemctl enable --now docker >/dev/null 2>&1 || true
iptables -t mangle -C FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu 2>/dev/null || \
  iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu
id "$USER_" >/dev/null 2>&1 && usermod -aG docker "$USER_"
docker info >/dev/null

# 2. The Linux Codex CLI 0.161.0, npm's tarball checked by sha256 (the one every recorded run used: its bin/codex is
# sha256 9a820c17...), unpacked where the adapter mounts it read-only into each task container
CODEX_TGZ_SHA=d50e02c2755be551b576527b2b13c6b6a4af3340149afdf792d5491e5d899978
CODEX_BIN_SHA=9a820c17865fa825d04db416818679a9d63bd72e50835c396f496e5684626c9c
TGZ="$CACHE/codex-0.161.0-linux-x64.tgz"
if ! echo "$CODEX_TGZ_SHA  $TGZ" | sha256sum -c --quiet 2>/dev/null; then
  rm -f "$TGZ"
  curl -fsSL --retry 5 -o "$TGZ.part" https://registry.npmjs.org/@openai/codex/-/codex-0.161.0-linux-x64.tgz
  echo "$CODEX_TGZ_SHA  $TGZ.part" | sha256sum -c --quiet
  mv "$TGZ.part" "$TGZ"
fi
mkdir -p "$ROOT/swe-context-bench/.cache/codex"
tar xzf "$TGZ" -C "$ROOT/swe-context-bench/.cache/codex"
echo "$CODEX_BIN_SHA  $ROOT/swe-context-bench/.cache/codex/package/vendor/x86_64-unknown-linux-musl/bin/codex" | sha256sum -c --quiet

# 3. OpenViking for the openviking arm: openviking-server at the version its build pins (evals/builds/swe-context-bench/
# openviking.yaml), in /opt/evals/bin, where the memory gateway (evals/adapters/drivers/swe_memory_gateway.py) starts it
# over the VM's copy of the workspace. uv installs it with its own Python 3.12, and keeps both where the shard's user
# can run them. A uv cut off mid-install (a spot VM preempted during setup) is an empty file that runs as a no-op and
# succeeds: check it says it is uv. So is a Python uv was unpacking, and the tools made with it.
uv --version 2>/dev/null | grep -q '^uv ' || { rm -f /usr/local/bin/uv /usr/local/bin/uvx; curl -LsSf https://astral.sh/uv/install.sh | env UV_INSTALL_DIR=/usr/local/bin sh >/dev/null; }
uv --version | grep -q '^uv '
for py in /opt/evals/python/cpython-*/bin/python3; do
  if [ -e "$py" ] && ! "$py" -c 'import sys' 2>/dev/null; then rm -rf /opt/evals/python /opt/evals/uv-tools /opt/evals/bin; fi
done
export UV_PYTHON_INSTALL_DIR=/opt/evals/python UV_CACHE_DIR=/opt/evals/uv-cache UV_TOOL_DIR=/opt/evals/uv-tools UV_TOOL_BIN_DIR=/opt/evals/bin
# The version is read from the package, not `openviking --version`: OpenViking's CLI refuses every command, --version
# included, until a user has picked a display language (`ov language en`), and root and the shard's user haven't.
ov_version() { /opt/evals/uv-tools/openviking/bin/python -c 'import importlib.metadata as m; print(m.version("openviking"))' 2>/dev/null || true; }
[ "$(ov_version)" = 0.4.23 ] || uv tool install -q --force --python 3.12 openviking==0.4.23
[ "$(ov_version)" = 0.4.23 ]   # it installed
[ -x /opt/evals/bin/openviking-server ]
# (uv uses Ubuntu 24.04's own Python 3.12 when it can, so /opt/evals/python may not exist)
for d in /opt/evals/python /opt/evals/uv-tools /opt/evals/bin; do [ ! -d "$d" ] || chmod -R a+rX "$d"; done

# 4. Upstream SWEContextBench at the commit the benchmark pins: the task cases and the official grader
UPSTREAM=12ad6ab14e18e9378e1e293c9edbc3f7ce43d27b
V="$CACHE/SWEContextBench"
if [ "$(git -C "$V" rev-parse HEAD 2>/dev/null)" != "$UPSTREAM" ] || [ -n "$(git -C "$V" status --porcelain 2>/dev/null)" ]; then
  rm -rf "$V"
  git init -q "$V"
  git -C "$V" remote add origin https://github.com/jiayuanz3/SWEContextBench
  git -C "$V" fetch -q --depth 1 origin "$UPSTREAM"
  git -C "$V" checkout -q FETCH_HEAD
fi
[ "$(git -C "$V" rev-parse HEAD)" = "$UPSTREAM" ]
mkdir -p "$ROOT/swe-context-bench/vendor"
rm -rf "$ROOT/swe-context-bench/vendor/SWEContextBench"
cp -a "$V" "$ROOT/swe-context-bench/vendor/SWEContextBench"
git config --system safe.directory '*'
# Full's three ripgrep targets have lowercase ids (burntsushi__ripgrep-2095) and upstream's case files don't
# (BurntSushi__…): Linux names are case-sensitive, so the grader found no case (2026-10-22-full-swe-smoke). Link each
# such id to the one case file whose name differs only in case and whose instance_id is the id, as Luna's Full run
# did (swe-context-bench/scripts/prepare_case_aliases.py, which isn't shipped); no tracked file changes.
python3 - "$ROOT/swe-context-bench/vendor/SWEContextBench/cases/SWEContextBench Full" \
  "$ROOT/swe-context-bench/data/full/full_ids.txt" <<'PY'
import json, os, sys
d, ids = sys.argv[1], open(sys.argv[2]).read().split()
real = [n for n in os.listdir(d) if n.endswith(".json") and not os.path.islink(os.path.join(d, n))]
for t in ids:
    if os.path.exists(os.path.join(d, t + ".json")):
        continue
    src = [n for n in real if n.lower() == (t + ".json").lower()]
    assert len(src) == 1 and json.load(open(os.path.join(d, src[0])))["instance_id"] == t, t
    os.symlink(src[0], os.path.join(d, t + ".json"))
PY
chown -R "$USER_:$USER_" "$ROOT/swe-context-bench" 2>/dev/null || true
