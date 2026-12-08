#!/usr/bin/env python3
"""Two folds of days for memstore's advice on ORCA-bench, so no task is scored with advice learned from its incidents.

ORCA-bench's 755 public tasks come from six days of one shop's telemetry (`d1` ... `d6`, the first part of a task's
`qid`). Within a day the qids share root-cause events: a flag change at a given time is an answer to many qids of
that day, from Easy to Hard and the controls. No event is shared across days (checked below). A split by qid would
let a practice run's reward reason ("expected: paymentFailure changed at 20:16 UTC") answer a scored task of
another qid on the same day, so the split is by day.

The six days are dealt into two folds of three: the partition that best balances the 293-task subset between the
folds. A fold:
- learns from the recorded baseline trials of its own days (full755-gcp, the trials with a verdict);
- is scored on the 293-task subset's tasks of the other fold's days.
So all 293 tasks are scored, each with advice learned only from days it doesn't belong to.

    python3 orca-bench/runs/advice-1/split.py <orca-bench tasks dir>    # writes split/
"""
import collections
import itertools
import json
import os
import sys
import tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
SUBSET = os.path.join(ROOT, "orca-bench", "runs", "memory-arms-1", "subset_ids.txt")
BASE = os.path.join(ROOT, "results", "orca-bench", "full755-gcp", "base.jsonl")


def day(meta):
    return meta["qid"].split("-")[0]


def main(tasks_dir):
    meta = {}
    for h in sorted(os.listdir(tasks_dir)):
        with open(os.path.join(tasks_dir, h, "task.toml"), "rb") as f:
            meta[h] = tomllib.load(f)["metadata"]
    # A root-cause event (its id and time) belongs to one day only.
    days_of = collections.defaultdict(set)
    for m in meta.values():
        for e in m.get("events") or []:
            days_of[(e["event_id"], e["event_time"])].add(day(m))
    shared = [e for e, ds in days_of.items() if len(ds) > 1]
    if shared:
        raise SystemExit(f"events shared across days: {shared[:3]}")
    subset = set(open(SUBSET).read().split())
    scored = set()
    for line in open(BASE):
        r = json.loads(line)
        if r["metrics"].get("depth") is not None:
            scored.add(r["task"])
    days = sorted({day(m) for m in meta.values()})
    size = collections.Counter(day(meta[h]) for h in subset)
    # The most even partition of the days into two groups of equal count (ties: the first in sorted order).
    best = min((c for c in itertools.combinations(days, len(days) // 2) if days[0] in c),
               key=lambda c: abs(sum(size[d] for d in c) - sum(size[d] for d in days if d not in c)))
    fold = {d: 1 if d in best else 2 for d in days}
    out = os.path.join(HERE, "split")
    os.makedirs(out, exist_ok=True)
    summary = {"days": {str(k): [d for d in days if fold[d] == k] for k in (1, 2)}}
    for k in (1, 2):
        learn = sorted(h for h in meta if fold[day(meta[h])] == k and h in scored)
        score = sorted(h for h in subset if fold[day(meta[h])] != k)
        with open(os.path.join(out, f"fold{k}_learn.txt"), "w") as f:
            f.write("".join(f"{h}\n" for h in learn))
        with open(os.path.join(out, f"fold{k}_score.txt"), "w") as f:
            f.write("".join(f"{h}\n" for h in score))
        summary[f"fold{k}"] = {
            "learn": len(learn), "learn_by_tier": {d: sum(meta[h]["difficulty"] == d for h in learn)
                                                   for d in ("easy", "medium", "hard")},
            "learn_controls": sum(not meta[h].get("events") for h in learn),
            "score": len(score), "score_controls": sum(not meta[h].get("events") for h in score)}
    # Each scored task's advice fold: the fold of the days it doesn't belong to.
    with open(os.path.join(out, "folds.json"), "w") as f:
        json.dump({h: 2 if fold[day(meta[h])] == 1 else 1 for h in sorted(subset)}, f, indent=0, sort_keys=True)
        f.write("\n")
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
        f.write("\n")
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main(sys.argv[1])
