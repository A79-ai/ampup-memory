#!/usr/bin/env python3
"""The comparisons an ORCA session of the passages and split arms reports: each paired, with 95% intervals.

    python3 orca-bench/runs/ampup-split-1/analyze.py <session> [--json out.json]

Accuracy is over the tasks every arm in the session scored (evals.stats.common_cells), as `evals report` counts it.
Each comparison is evals.stats.paired: arm minus base per task, with a bootstrap over the row's unit (the task's qid,
the "incident" of the benchmark spec: about five mini tasks share one) and a sign test. As a sensitivity check, the
same difference with a bootstrap over the 13 underlying incidents (the qid's first two parts, e.g. `d3-d2dep`), as
goal-debug's analysis clustered it. Arms missing from the session are skipped.
"""
import argparse
import json
import os
import random
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import stats  # noqa: E402

ROW = ["none", "openviking", "ampup-nogoal-passages", "ampup-goal-passages"]
SPLIT = ["ampup-goal-notes", "ampup-nogoal-notes", "ampup-goal-procs", "ampup-nogoal-procs"]
COLD = ["ampup-goal-cold", "ampup-nogoal-cold"]
PAIRS = [   # (section, label, arm, base)
    ("row", "openviking vs none", "openviking", "none"),
    ("row", "AmpUp no goal (passages) vs none", "ampup-nogoal-passages", "none"),
    ("row", "AmpUp goal (passages) vs none", "ampup-goal-passages", "none"),
    ("row", "goal - no goal (passages)", "ampup-goal-passages", "ampup-nogoal-passages"),
    ("2x2", "goal-procs - nogoal-procs", "ampup-goal-procs", "ampup-nogoal-procs"),
    ("2x2", "goal-notes - nogoal-notes", "ampup-goal-notes", "ampup-nogoal-notes"),
    ("2x2", "goal-notes - goal full", "ampup-goal-notes", "ampup-goal-passages"),
    ("2x2", "nogoal-notes - nogoal full", "ampup-nogoal-notes", "ampup-nogoal-passages"),
    ("2x2", "goal-procs - none", "ampup-goal-procs", "none"),
    ("2x2", "nogoal-procs - none", "ampup-nogoal-procs", "none"),
    ("2x2", "goal-notes - none", "ampup-goal-notes", "none"),
    ("2x2", "nogoal-notes - none", "ampup-nogoal-notes", "none"),
    ("2x2", "goal-procs - goal full", "ampup-goal-procs", "ampup-goal-passages"),
    ("2x2", "nogoal-procs - nogoal full", "ampup-nogoal-procs", "ampup-nogoal-passages"),
    ("cold", "goal-cold - nogoal-cold", "ampup-goal-cold", "ampup-nogoal-cold"),
    ("cold", "goal-cold - none", "ampup-goal-cold", "none"),
    ("cold", "nogoal-cold - none", "ampup-nogoal-cold", "none"),
    ("cold", "goal-procs - goal-cold", "ampup-goal-procs", "ampup-goal-cold"),
    ("cold", "nogoal-procs - nogoal-cold", "ampup-nogoal-procs", "ampup-nogoal-cold"),
    ("cold", "goal full - goal-cold", "ampup-goal-passages", "ampup-goal-cold"),
    ("cold", "nogoal full - nogoal-cold", "ampup-nogoal-passages", "ampup-nogoal-cold"),
    # the apples session's names, so the script reproduces that session's row
    ("row", "AmpUp no goal vs none", "ampup-nogoal", "none"),
    ("row", "AmpUp goal vs none", "ampup-goal", "none"),
    ("row", "goal - no goal", "ampup-goal", "ampup-nogoal"),
]


def incident(unit):
    return "-".join(unit.split("-")[:2])


def by_incident(base, arm, iters=20000, seed=3):
    """Arm minus base, with a bootstrap over incidents (13 in the mini)."""
    a, b = stats.pooled(base, "accuracy"), stats.pooled(arm, "accuracy")
    cl = {}
    for t in sorted(a.keys() & b.keys()):
        cl.setdefault(incident(a[t]["unit"]), []).append(b[t]["value"] - a[t]["value"])
    keys, rng, boots = list(cl), random.Random(seed), []
    for _ in range(iters):
        pick = [rng.choice(keys) for _ in keys]
        boots.append(sum(sum(cl[k]) for k in pick) / sum(len(cl[k]) for k in pick))
    boots.sort()
    return {"incidents": len(keys), "lo": boots[int(0.025 * iters)], "hi": boots[int(0.975 * iters) - 1]}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("session")
    ap.add_argument("--json")
    a = ap.parse_args()
    d = os.path.join(ROOT, "results", "orca-bench", a.session)
    rows = {}
    for f in sorted(os.listdir(d)):
        if f.endswith(".jsonl"):
            rows[f[:-6]] = [json.loads(l) for l in open(os.path.join(d, f))]
    cells = stats.common_cells(list(rows.values()), "accuracy")
    rows = {k: stats.on_cells(v, cells) for k, v in rows.items()}
    out = {"session": a.session, "tasks": len(cells), "arms": {}, "pairs": []}
    print(f"orca-bench · {a.session} · {len(cells)} task runs every arm scored\n")
    print("| Arm | Accuracy | Hallucination | Empty report | Steps (mean) | Cost/task |")
    print("|---|---|---|---|---|---|")
    known = ROW + SPLIT + COLD + ["ampup-nogoal", "ampup-goal"]
    order = [x for x in known if x in rows] + sorted(set(rows) - set(known))
    for arm in order:
        r = rows[arm]

        def mean(metric):
            v = [stats.value(x, metric) for x in r if stats.value(x, metric) is not None]
            return sum(v) / len(v) if v else None
        s = {"n": len(r), "accuracy": mean("accuracy"), "hallucinate": mean("hallucinate"), "empty": mean("empty"),
             "steps": mean("steps"), "cost_per_task": mean("cost_usd"),
             "correct": int(sum(stats.value(x, "accuracy") for x in r))}
        out["arms"][arm] = s
        print(f"| `{arm}` | {100 * s['accuracy']:.1f}% ({s['correct']}/{s['n']}) | {100 * s['hallucinate']:.1f}% | "
              f"{100 * s['empty']:.1f}% | {s['steps']:.1f} | ${s['cost_per_task']:.4f} |")
    print("\n| Comparison | Diff (pp) | 95% CI, by qid (25) | 95% CI, by incident (13) | Wins/losses | Sign test p |")
    print("|---|---|---|---|---|---|")
    for sec, label, arm, base in PAIRS:
        if arm not in rows or base not in rows:
            continue
        p = stats.paired(rows[base], rows[arm], "accuracy")
        inc = by_incident(rows[base], rows[arm])
        rec = {"section": sec, "label": label, "arm": arm, "base": base, **{k: p[k] for k in (
            "n", "units", "base", "arm", "diff", "lo", "hi", "wins", "losses", "p")}, "incident": inc}
        out["pairs"].append(rec)
        print(f"| {label} | {100 * p['diff']:+.1f} | [{100 * p['lo']:+.1f}, {100 * p['hi']:+.1f}] | "
              f"[{100 * inc['lo']:+.1f}, {100 * inc['hi']:+.1f}] | {p['wins']}/{p['losses']} | {p['p']:.3g} |")
    if a.json:
        with open(a.json, "w") as f:
            json.dump(out, f, indent=1)


if __name__ == "__main__":
    main()
