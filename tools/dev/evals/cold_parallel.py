"""Check a paired get_advice and search_memory replay, without storing request bodies.

    python3 tools/dev/evals/cold_parallel.py replay.csv
    python3 tools/dev/evals/cold_parallel.py direct.csv --direct --revision REV --rounds 5

CSV columns are revision, round (1-based), case, tool, ready_utc, client_start_utc,
client_ms, client_ok (True), server_ms, server_status (ok), server_after_ready_s
(start of the server call relative to readiness), plus one of the following.

* For traffic through a service, supply run (rollout or settled) and served_by
  (new or old). Old-pod calls count against latency but cannot prove overlap.
* For direct replays to one isolated pod per restart, supply pod and phase
  (cold, settled or resident). Each pod must be unique across rounds.

Replay the same cases on every restart, with at least one settled replay after
60 seconds. Additional resident-cache rounds are optional. Start/end session
failures also fail the run. Exit 0 for pass, 1 for failure, 2 for invalid input.
"""
import argparse
import csv
import json
import math
from collections import defaultdict
from datetime import datetime
from pathlib import Path

TOOLS = ("get_advice", "search_memory")
LIMIT_MS = 10_000


def number(s):
    n = float(s)
    if not math.isfinite(n) or n < 0:
        raise ValueError("invalid timing")
    return n


def timestamp(s):
    t = datetime.fromisoformat(s.replace("Z", "+00:00"))
    if t.tzinfo is None:
        raise ValueError("missing time zone")
    return t


def check(rows, rounds=3, pairs=7, *, direct=False):
    if min(rounds, pairs) < 1:
        raise ValueError("positive round and pair counts required")
    groups = defaultdict(dict)
    failures, breaches = [], []
    revisions, pods, ready = set(), defaultdict(set), defaultdict(set)
    for row in rows:
        revisions.add(row["revision"])
        rd, case, tool = row["round"], row["case"], row["tool"]
        if direct:
            run = {"cold": "rollout", "settled": "settled", "resident": "resident"}[row["phase"]]
            if not row["pod"]:
                raise ValueError("missing pod")
            pods[rd].add(row["pod"])
        else:
            run = row["run"]
            if run not in ("rollout", "settled"):
                raise ValueError("unknown run")
        key = run, rd, case
        ok = row["client_ok"] == "True" and row["server_status"] == "ok"
        if tool in ("start_session", "end_session"):
            if not ok:
                failures.append([*key, tool, "session setup or cleanup failed"])
            continue
        if tool not in TOOLS or not all(key) or tool in groups[key]:
            raise ValueError("unexpected tool, missing identifier or duplicate tool")
        client = number(row["client_ms"])
        server = number(row["server_ms"]) if row["server_ms"] else None
        if client >= LIMIT_MS or (server is not None and server >= LIMIT_MS):
            breaches.append([*key, tool, client, server])
        target = "new" if direct else row["served_by"]
        if not ok or target not in ("old", "new") or server is None:
            failures.append([*key, tool, "failed or unconfirmed"])
        when = timestamp(row["ready_utc"])
        ready[rd].add(when)
        start = (timestamp(row["client_start_utc"]) - when).total_seconds()
        span = None
        if target == "new" and server is not None and row["server_after_ready_s"]:
            t = number(row["server_after_ready_s"])
            span = t, t + server / 1000
        groups[key][tool] = start, span

    if len(revisions) != 1 or not all(revisions):
        failures.append("expected a single build")
    for values, field in [(ready, "readiness time"), (pods, "pod")]:
        if field == "pod" and not direct:
            continue
        if any(len(s) != 1 for s in values.values()) or len(set().union(*values.values())) != rounds:
            failures.append(f"expected a distinct {field} per restart")

    cases, overlap, early = defaultdict(set), defaultdict(int), set()
    for (run, rd, case), pair in groups.items():
        label = [run, rd, case]
        if set(pair) != set(TOOLS):
            failures.append(label + ["missing tool"])
            continue
        cohort = run, rd
        cases[cohort].add(case)
        starts, spans = zip(*pair.values())
        if min(starts) < 0 or max(starts) - min(starts) > .05:
            failures.append(label + ["invalid dispatch timing"])
        if run != "rollout" and min(starts) < 60:
            failures.append(label + ["repeat started before 60s"])
        if all(spans) and max(s[0] for s in spans) < min(s[1] for s in spans):
            overlap[cohort] += 1
            if max(starts) <= 5 and max(s[0] for s in spans) < 60:
                early.add(rd)
        elif direct or run != "rollout":
            failures.append(label + ["no overlapping pair on replacement"])

    expected = {str(i) for i in range(1, rounds + 1)}
    if {rd for run, rd in cases if run == "rollout"} != expected or set(ready) != expected:
        failures.append("missing or unexpected restarts")
    if not any(run == "settled" for run, _ in cases):
        failures.append("missing settled replay")
    if len({frozenset(c) for c in cases.values()}) != 1 or any(len(c) != pairs for c in cases.values()):
        failures.append("wrong pair count or inconsistent case sets")
    for rd in sorted(expected - early):
        failures.append([rd, "no overlapping replacement pair dispatched within 5s"])
    return dict(passed=not (breaches or failures), breaches=breaches, failures=failures,
                overlapping_new_pairs={"/".join(k): overlap[k] for k in sorted(cases)})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("csv", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--pairs", type=int, default=7)
    parser.add_argument("--revision", help="select one build from a comparison CSV")
    parser.add_argument("--direct", action="store_true", help="use the isolated-pod CSV format")
    args = parser.parse_args()
    try:
        with args.csv.open(newline="", encoding="utf-8-sig") as source:
            rows = csv.DictReader(source, strict=True)
            selected = (r for r in rows if args.revision is None or r["revision"] == args.revision)
            report = check(selected, args.rounds, args.pairs, direct=args.direct)
    except (ValueError, TypeError, AttributeError, OSError, KeyError, csv.Error) as exc:
        parser.error(str(exc))
    print(json.dumps(report, indent=2))
    raise SystemExit(0 if report["passed"] else 1)
