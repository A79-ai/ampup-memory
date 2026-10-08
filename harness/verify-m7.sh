#!/usr/bin/env bash
# M7 (portable core) verification: runs every M7 check on the harness stack and writes
# reports/m7.json. Exit code is 0 only when every check passes. Meant for the GCP VM
# (harness/vm.sh run 'harness/verify-m7.sh'); sizes are env-tunable for a laptop.
set -uo pipefail
B=./target/release/memstore
C=claude_corpora
N=${M7_EPISODES:-1000000}
mkdir -p reports "$C"
cargo build --release -q || exit 1
source harness/env.sh
results=()
check() { # name, command...
  local name=$1; shift
  local t0=$SECONDS out
  if out=$("$@" 2>&1); then status=pass; else status=fail; fi
  printf '%-24s %s (%ss)\n' "$name" "$status" $((SECONDS - t0))
  results+=("$(python3 -c 'import json,sys; print(json.dumps({"check":sys.argv[1],"status":sys.argv[2],"output":sys.argv[3][-3000:]}))' "$name" "$status" "$out")")
}
stack_reset() {
  (cd harness && docker compose down -v >/dev/null 2>&1 && docker compose up -d >/dev/null 2>&1) || return 1
  for _ in $(seq 120); do
    case $(cd harness && docker compose ps -a polaris-init --format '{{.State}} {{.ExitCode}}') in
      "exited 0") return 0 ;; exited*) return 1 ;; esac
    sleep 1
  done
  return 1
}
# Peak RSS via GNU time where available (the VM); plain run elsewhere.
with_rss() {
  if /usr/bin/time -f "%M" true >/dev/null 2>&1; then /usr/bin/time -f "max_rss_kb=%M" "$@"; else "$@"; fi
}

# Eval at scale: the gold questions of an N-episode corpus, every category, as their
# principals, after loading org plus every scope a question is asked in. Pass: every key
# answer right (incl. the owner control on permission questions), search recall@10 >= 0.95,
# warm p95 under NFR-1 (200 ms) for search and lookups.
eval_at_scale() {
  local dir="$C/c$N"
  [ -f "$dir/manifest.json" ] || $B gen 42 "$N" "$dir" >/dev/null || return 1
  export MEMSTORE_INDEX_URI="$PWD/$C/index-m7-$N"; rm -rf "$MEMSTORE_INDEX_URI"
  stack_reset || { echo "stack failed"; return 1; }
  local t=$SECONDS
  $B load "$dir" 50000 questions || return 1
  echo "load_s=$((SECONDS - t))"
  t=$SECONDS
  for s in $(python3 -c "import json;print(' '.join(sorted({json.loads(l)['scope'] for l in open('$dir/questions.jsonl')}|{'org'})))"); do
    $B index "$s" >/dev/null || return 1
  done
  echo "index_s=$((SECONDS - t))"
  with_rss $B eval "$dir" questions warm > /tmp/m7eval.json 2>/tmp/m7eval.time
  grep max_rss /tmp/m7eval.time
  python3 - /tmp/m7eval.json <<'PY'
import json, sys
t = open(sys.argv[1]).read(); j = json.loads(t[t.index("{"):t.rindex("}") + 1])
print(json.dumps({k: j[k] for k in ["by_category", "p50_ms", "p95_ms", "search_recall_at_10", "search_p50_ms", "search_p95_ms"]}))
wrong = {c: n - ok for c, (ok, n) in j["by_category"].items() if ok != n}
hit, n = j["search_recall_at_10"]
assert not wrong, f"wrong answers: {wrong} {j['failures'][:5]}"
assert hit >= 0.95 * n, f"search recall {hit}/{n}"
assert j["search_p95_ms"] < 200 and j["p95_ms"] < 200, "p95 over NFR-1"
PY
}

check eval-at-scale eval_at_scale

python3 - "${results[@]}" <<'PY'
import json, sys, datetime
checks = [json.loads(a) for a in sys.argv[1:]]
report = {"milestone": "M7", "at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
          "passed": all(c["status"] == "pass" for c in checks), "checks": checks}
open("reports/m7.json", "w").write(json.dumps(report, indent=2))
print("all passed" if report["passed"] else "FAILED")
sys.exit(0 if report["passed"] else 1)
PY
