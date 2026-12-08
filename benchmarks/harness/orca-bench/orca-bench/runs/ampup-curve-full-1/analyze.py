#!/usr/bin/env python3
"""The full-size learning curve: the no-goal day-1 and day-2 checkpoints (session 2026-10-28-full-orca-curve) beside
the full run's none, k = 0 and batch notes (2026-10-22-full-orca-arms), with the mini's curve for the same points.

    python3 orca-bench/runs/ampup-curve-full-1/analyze.py [--json out.json]

The two sessions ran the same tasks, model, harness, judge and memstore search; a pair across them is marked
`same_session: false` (evals.stats.paired). Accuracy is over the 253 Medium and Hard tasks, false alarm over the 40
controls; each comparison is arm minus base per task, a bootstrap over the task's qid (50) and an exact sign test.
"""
import argparse
import json
import os
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import stats  # noqa: E402

CURVE, FULL = "2026-10-28-full-orca-curve", "2026-10-22-full-orca-arms"
POINTS = [   # (label, session, arm, runs learned, the mini's accuracy for the same point)
    ("none", FULL, "none", None, 13.6),
    ("k = 0", FULL, "ampup-nogoal-cold", 0, 11.4),
    ("day 1", CURVE, "ampup-nogoal-notes-day1-full", 135, 18.9),
    ("day 2", CURVE, "ampup-nogoal-notes-day2-full", 284, 34.8),
    ("batch (454)", FULL, "ampup-nogoal-notes", 454, 55.3),
]
PAIRS = [("day 1", "none"), ("day 2", "none"), ("day 2", "day 1"), ("batch (454)", "day 2"), ("day 1", "k = 0")]
MINI = os.path.join(ROOT, "evals", "splits", "orca-bench", "mini.txt")


def rows(session, arm):
    return [json.loads(x) for x in open(os.path.join(ROOT, "results", "orca-bench", session, f"{arm}.jsonl"))
            if x.strip()]


def rate(rs, metric, keep):
    v = [r["metrics"][metric] for r in rs if keep(r) and not r.get("error") and r["metrics"].get(metric) is not None]
    return {"pct": round(100 * sum(v) / len(v), 1), "n": len(v), "k": int(sum(v))} if v else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--json")
    a = ap.parse_args()
    mini = set(l.strip() for l in open(MINI) if l.strip() and not l.startswith("#"))
    parts = {"all": lambda r: not r["attrs"]["control"], "mini": lambda r: r["task"] in mini,
             "hard": lambda r: not r["attrs"]["control"] and r["task"] not in mini}
    data = {lab: rows(s, arm) for lab, s, arm, _, _ in POINTS}
    out = {"points": [], "pairs": []}
    print(f"{'point':<12} {'runs':>5}  {'253 tasks':>15}  {'mini 132':>13}  {'hard 121':>13}  {'mini session':>12}  "
          f"{'halluc.':>7}  {'empty':>6}  {'false alarm':>11}  {'steps':>5}  {'$/task':>7}")
    for lab, s, arm, runs, mini_acc in POINTS:
        rs = data[lab]
        p = {k: rate(rs, "accuracy", f) for k, f in parts.items()}
        h, e = rate(rs, "hallucinate", parts["all"]), rate(rs, "empty", parts["all"])
        fa = rate(rs, "false_alarm", lambda r: r["attrs"]["control"])
        ok = [r for r in rs if not r.get("error")]
        steps = sum(r["steps"] or 0 for r in ok) / len(ok)
        cost = sum(r["cost_usd"] or 0 for r in ok) / len(ok)
        out["points"].append({"point": lab, "session": s, "arm": arm, "runs": runs, **{f"acc_{k}": v for k, v in p.items()},
                              "hallucinate": h, "empty": e, "false_alarm": fa, "steps": round(steps, 1),
                              "cost_per_task": round(cost, 4), "mini_session_acc": mini_acc})
        print(f"{lab:<12} {'' if runs is None else runs:>5}  {p['all']['pct']:>5}% ({p['all']['k']:>2}/{p['all']['n']})  "
              f"{p['mini']['pct']:>5}% ({p['mini']['k']:>2})  {p['hard']['pct']:>5}% ({p['hard']['k']:>2})  "
              f"{mini_acc:>11}%  {h['pct']:>6}%  {e['pct']:>5}%  {fa['pct']:>5}% ({fa['k']}/{fa['n']})  {steps:>5.1f}  "
              f"${cost:.4f}")
    print()
    for arm, base in PAIRS:
        for part in ("all", "mini", "hard"):
            keep = parts[part]
            r = stats.paired([x for x in data[base] if keep(x)], [x for x in data[arm] if keep(x)], "accuracy")
            r = {k: (round(100 * v, 1) if k in ("base", "arm", "diff", "lo", "hi") else v) for k, v in r.items()}
            out["pairs"].append({"arm": arm, "base": base, "part": part, **r})
            print(f"{arm} - {base} ({part}, n={r['n']}): {r['diff']:+.1f} [{r['lo']:+.1f}, {r['hi']:+.1f}] "
                  f"{r['wins']}/{r['losses']} p={r['p']:.2g}{'' if r['same_session'] else ' (across sessions)'}")
    if a.json:
        with open(a.json, "w") as f:
            json.dump(out, f, indent=1)
            f.write("\n")


if __name__ == "__main__":
    main()
