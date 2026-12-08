#!/usr/bin/env python3
"""The comparisons τ²'s full-size session reports, each paired by task with a 95% interval (evals.stats.paired), with
the mini's number beside it.

    python3 evals/advice/tau2-banking/ampup-full-1/analyze.py [<session>] [--json out.json]

- **Accuracy** (`pass`) is over the task runs every arm scored (evals.stats.common_cells), as `evals report` counts it,
  a task's runs averaged first. Infra failures are counted per arm and left out of every arm alike.
- **Pairs in the session:** each arm against `files`; goal minus no goal (notes, cold); what the learned note adds over
  the cold start (notes minus cold, per goal); what OpenViking's trainer adds (openviking-learned minus openviking).
  Each also on the 74 mini tasks and on the 23 others.
- **The mini's number:** the same comparison in the mini session that ran that arm (74 tasks x 2), from its rows:
  `2026-10-20-mini-tau2-apples` (openviking), `2026-10-21-mini-tau2-ovruns` (openviking-learned),
  `2026-10-22-mini-tau2-skills-curve` (the notes arms, as `ampup-{goal,nogoal}-notes-full`). The cold arms have no mini.
- **By advice:** each AmpUp arm against `files` on the tasks its folder serves advice (a note, or a procedure) and on
  those it serves none.
"""
import argparse
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import results as R, specs, stats  # noqa: E402

SESSION = "2026-10-22-full-tau2-arms"
ARMS = ["files", "openviking", "openviking-learned", "ampup-goal-notes", "ampup-nogoal-notes", "ampup-goal-cold",
        "ampup-nogoal-cold"]
METRIC = "pass"
# arm -> (mini session, the arm's name there); the mini's baseline is that session's `files`
MINI = {"openviking": ("2026-10-20-mini-tau2-apples", "openviking"),
        "openviking-learned": ("2026-10-21-mini-tau2-ovruns", "openviking-learned"),
        "ampup-goal-notes": ("2026-10-22-mini-tau2-skills-curve", "ampup-goal-notes-full"),
        "ampup-nogoal-notes": ("2026-10-22-mini-tau2-skills-curve", "ampup-nogoal-notes-full")}
PAIRS = [(f"{a} - files", a, "files") for a in ARMS[1:]] + [
    ("goal - nogoal (notes)", "ampup-goal-notes", "ampup-nogoal-notes"),
    ("goal - nogoal (cold)", "ampup-goal-cold", "ampup-nogoal-cold"),
    ("notes - cold (goal)", "ampup-goal-notes", "ampup-goal-cold"),
    ("notes - cold (nogoal)", "ampup-nogoal-notes", "ampup-nogoal-cold"),
    ("openviking-learned - openviking", "openviking-learned", "openviking"),
    ("ampup-goal-notes - openviking-learned", "ampup-goal-notes", "openviking-learned"),
]


def mini_tasks():
    return [l.strip() for l in open(os.path.join(ROOT, "evals", "splits", "tau2-banking", "mini.txt")) if l.strip()]


def fmt(c):
    if c is None:
        return None
    return {k: (round(100 * v, 1) if k in ("base", "arm", "diff", "lo", "hi") else v) for k, v in c.items()
            if k not in ("base_sessions", "arm_sessions")}


def mini_pair(arm, base):
    """The same comparison in the mini: both arms from one mini session, else None."""
    if base == "files":
        if arm not in MINI:
            return None
        s, name = MINI[arm]
        return fmt(stats.paired(R.load("tau2-banking", s, "files"), R.load("tau2-banking", s, name), METRIC))
    if arm in MINI and base in MINI and MINI[arm][0] == MINI[base][0]:
        s = MINI[arm][0]
        return fmt(stats.paired(R.load("tau2-banking", s, MINI[base][1]), R.load("tau2-banking", s, MINI[arm][1]),
                                METRIC))
    return None


def mini_accuracy(arm):
    s, name = MINI.get(arm, (None, None)) if arm != "files" else (None, None)
    if not s:
        return None
    rs = R.load("tau2-banking", s, name)
    return round(100 * stats.summary(rs, METRIC), 1)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("session", nargs="?", default=SESSION)
    ap.add_argument("--json")
    a = ap.parse_args()
    got = {arm: R.load("tau2-banking", a.session, arm) for arm in ARMS}
    got = {k: v for k, v in got.items() if v}
    cells = stats.common_cells(list(got.values()), METRIC)
    on = {k: stats.on_cells(v, cells) for k, v in got.items()}
    mini = mini_tasks()
    others = sorted({r["task"] for rs in got.values() for r in rs} - set(mini))
    out = {"session": a.session, "common_cells": len(cells), "tasks_outside_mini": len(others), "arms": {},
           "pairs": {}}
    for arm, rs in got.items():
        scored = [r for r in rs if stats.value(r, METRIC) is not None]
        pending = [r for r in rs if (r.get("grader") or {}).get("pending")]
        failed = [r for r in rs if (r.get("metrics") or {}).get(METRIC) is None
                  and not (r.get("grader") or {}).get("pending")]
        costs = [r["cost_usd"] for r in rs if r.get("cost_usd")]
        out["arms"][arm] = {
            "rows": len(rs), "scored": len(scored), "pending": len(pending), "failed": len(failed),
            "accuracy": round(100 * stats.summary(on[arm], METRIC), 1),
            "accuracy_mini74": round(100 * stats.summary(on[arm], METRIC, tasks=mini), 1),
            "accuracy_other23": round(100 * stats.summary(on[arm], METRIC, tasks=others), 1),
            "mini_session_accuracy": mini_accuracy(arm),
            "cost_per_conversation": round(sum(costs) / len(costs), 4) if costs else None,
            "cost_total": round(sum(costs), 2)}
    for label, arm, base in PAIRS:
        if arm in on and base in on:
            out["pairs"][label] = {"all": fmt(stats.paired(on[base], on[arm], METRIC)),
                                   "mini74": fmt(stats.paired(on[base], on[arm], METRIC, tasks=mini)),
                                   "other23": fmt(stats.paired(on[base], on[arm], METRIC, tasks=others)),
                                   "mini_session": mini_pair(arm, base)}
    # each AmpUp arm against `files` on the tasks it served advice and on those it served none
    out["by_advice"] = {}
    for arm in ARMS:
        if not arm.startswith("ampup-") or arm not in on or "files" not in on:
            continue
        spec = specs.arm(specs.benchmark("tau2-banking"), arm)
        folder = os.path.join(ROOT, spec["advice"]["path"])
        served = {f[:-3] for f in os.listdir(folder)
                  if f.endswith(".md") and not open(os.path.join(folder, f)).read().startswith("No advice")}
        tasks = sorted({r["task"] for r in on[arm]})
        for label, subset in (("advice", [t for t in tasks if t in served]),
                              ("no advice", [t for t in tasks if t not in served])):
            out["by_advice"][f"{arm}, {label}"] = fmt(stats.paired(on["files"], on[arm], METRIC, tasks=subset))
    out["cost_total"] = round(sum(v["cost_total"] for v in out["arms"].values()), 2)
    print(json.dumps(out, indent=1, ensure_ascii=False))
    if a.json:
        with open(a.json, "w") as f:
            json.dump(out, f, indent=1, ensure_ascii=False)
            f.write("\n")


if __name__ == "__main__":
    main()
