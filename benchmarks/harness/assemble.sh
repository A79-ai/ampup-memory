#!/usr/bin/env bash
# Assemble a runnable harness tree: harness/common plus one or more benchmark folders, copied into one directory.
#
#   harness/assemble.sh <out dir> <benchmark folder> [<benchmark folder> ...]
#   e.g. harness/assemble.sh ~/ampup-bench orca-bench && cd ~/ampup-bench && python3 -m evals run orca-bench ...
#
# Each benchmark folder keeps its files at the paths the published runs used (evals/adapters/..., evals/arms/...,
# orca-bench/scripts/..., suites/...), so specs and scripts find each other once the folders are laid over
# harness/common. A folder's own README.md stays out of the assembled tree. locomo and alfworld run on their own
# scripts from their folder; crmarena-pro's scripts run as `python3 -m evals.adapters.crmarena.*` in an assembled tree.
set -euo pipefail
out="${1:?usage: assemble.sh <out dir> <benchmark folder>...}"
shift
here="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$out"
for d in common "$@"; do
  src="$here/$d"
  [ -d "$src" ] || { echo "assemble: no folder $src" >&2; exit 1; }
  (cd "$src" && find . -type f ! -path './README.md' ! -name '.manifest.tsv' -print0 |
    while IFS= read -r -d '' f; do
      mkdir -p "$out/$(dirname "$f")"
      cp -p "$f" "$out/$f"
    done)
done
# The harness pins its own commit in every run's manifest: make the assembled tree a git checkout if it isn't one.
if [ ! -d "$out/.git" ]; then
  git -C "$out" init -q && git -C "$out" add -A && git -C "$out" -c user.name=bench -c user.email=bench@localhost \
    commit -qm "assembled harness: common $*" || true
fi
echo "assembled common $* into $out"
