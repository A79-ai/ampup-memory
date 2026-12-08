#!/usr/bin/env python3
"""The comparisons the ORCA full run reports (session 2026-10-22-full-orca-arms), each paired with 95% intervals,
with the mini's number for the same comparison beside it.

    python3 orca-bench/runs/full-orca-1/analyze.py [<session>] [--json out.json]

Accuracy is over the task runs every arm in the session scored (evals.stats.common_cells), as `evals report` counts
it; infrastructure failures are left out of every arm alike and reported as failed. Each comparison is
evals.stats.paired: arm minus base per task, a bootstrap over the row's unit (the task's qid, 50 in the full set) and
an exact sign test; beside it the same difference with a bootstrap over incidents (the qid's first two parts), as the
mini's analysis gave it (orca-bench/runs/ampup-split-1/analyze.py).

The mini's numbers come from the sessions that ran those arms on the 132 mini tasks:
- 2026-10-21-mini-orca-passages-split: none, openviking and the four AmpUp arms (in one session);
- 2026-10-21-mini-orca-ovlearned: openviking-learned with its own none (128 tasks). A mini pair of
  openviking-learned and another memory arm crosses those sessions, and is marked so.

The full set's parts: the 132 mini tasks (all Medium), the 121 Hard tasks, and the 40 healthy controls. Accuracy, the
primary metric, covers the 253 Medium and Hard tasks (a control has none, as `evals report` counts it). A control is
scored by its false alarm (claiming an incident in a healthy window; lower is better), compared on the controls every
arm scored. Cost per task is over all the task runs every arm scored (accuracy or false alarm), and the total over
every row, failed attempts' rows included.
"""
import argparse
import json
import os
import random
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import stats  # noqa: E402

SESSION = "2026-10-22-full-orca-arms"
ARMS = ["none", "openviking", "openviking-learned", "ampup-nogoal-notes", "ampup-goal-notes", "ampup-nogoal-cold",
        "ampup-goal-cold"]
MINI = {"split": "2026-10-21-mini-orca-passages-split", "ovl": "2026-10-21-mini-orca-ovlearned"}
PAIRS = [   # (section, label, arm, base)
    ("vs none", "openviking - none", "openviking", "none"),
    ("vs none", "openviking-learned - none", "openviking-learned", "none"),
    ("vs none", "AmpUp no goal (notes) - none", "ampup-nogoal-notes", "none"),
    ("vs none", "AmpUp goal (notes) - none", "ampup-goal-notes", "none"),
    ("vs none", "AmpUp no goal, cold - none", "ampup-nogoal-cold", "none"),
    ("vs none", "AmpUp goal, cold - none", "ampup-goal-cold", "none"),
    ("goal", "goal - no goal (notes)", "ampup-goal-notes", "ampup-nogoal-notes"),
    ("goal", "goal - no goal (cold, k = 0)", "ampup-goal-cold", "ampup-nogoal-cold"),
    ("memory", "openviking-learned - openviking", "openviking-learned", "openviking"),
    ("memory", "AmpUp no goal (notes) - openviking-learned", "ampup-nogoal-notes", "openviking-learned"),
    ("memory", "AmpUp goal (notes) - openviking-learned", "ampup-goal-notes", "openviking-learned"),
    ("memory", "no goal: notes - cold", "ampup-nogoal-notes", "ampup-nogoal-cold"),
    ("memory", "goal: notes - cold", "ampup-goal-notes", "ampup-goal-cold"),
]


def incident(unit):
    return "-".join(unit.split("-")[:2])


def by_incident(base, arm, iters=20000, seed=3):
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


def load(session):
    d = os.path.join(ROOT, "results", "orca-bench", session)
    return {f[:-6]: [json.loads(x) for x in open(os.path.join(d, f)) if x.strip()]
            for f in sorted(os.listdir(d)) if f.endswith(".jsonl")}


def common(rows, metric="accuracy"):
    cells = stats.common_cells(list(rows.values()), metric)
    return {k: stats.on_cells(v, cells) for k, v in rows.items()}, cells


def scored(r):
    return stats.value(r, "accuracy") is not None or stats.value(r, "false_alarm") is not None


def mini_rows():
    """arm -> (rows, session) for the mini's number of each arm, every arm on its session's common task runs."""
    out = {}
    split, _ = common({k: v for k, v in load(MINI["split"]).items() if k in ARMS})
    ovl, _ = common(load(MINI["ovl"]))
    for k, v in split.items():
        out[k] = (v, MINI["split"])
    out["openviking-learned"] = (ovl["openviking-learned"], MINI["ovl"])
    out["none@ovl"] = (ovl["none"], MINI["ovl"])
    return out


def mini_pair(mini, arm, base):
    if arm == "openviking-learned" and base == "none":
        b, a = mini["none@ovl"][0], mini[arm][0]
    elif arm in mini and base in mini:
        b, a = mini[base][0], mini[arm][0]
    else:
        return None
    p = stats.paired(b, a, "accuracy")
    return p and {k: p[k] for k in ("n", "diff", "lo", "hi", "wins", "losses", "same_session")}


def fmt(p, inc=None):
    s = f"{100 * p['diff']:+.1f} [{100 * p['lo']:+.1f}, {100 * p['hi']:+.1f}]"
    return s + (f" / [{100 * inc['lo']:+.1f}, {100 * inc['hi']:+.1f}]" if inc else "")


def part(r, mini_tasks):
    if r["task"] in mini_tasks:
        return "mini"
    return "control" if r["attrs"].get("control") else "hard"


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("session", nargs="?", default=SESSION)
    ap.add_argument("--json")
    a = ap.parse_args(argv)
    raw = {k: v for k, v in load(a.session).items() if k in ARMS}
    rows, cells = common(raw)
    ctrl, ccells = common(raw, "false_alarm")
    every = set.intersection(*({(r["task"], r["run"]) for r in v if scored(r)} for v in raw.values()))
    mini_tasks = set(open(os.path.join(ROOT, "evals/splits/orca-bench/mini.txt")).read().split())
    mini = mini_rows()
    out = {"session": a.session, "task_runs": len(cells), "controls": len(ccells), "all_scored": len(every),
           "arms": {}, "pairs": [], "control_pairs": [], "parts": {}}
    order = [x for x in ARMS if x in rows]

    print(f"orca-bench · {a.session} · accuracy over the {len(cells)} Medium and Hard task runs every arm scored; "
          f"false alarm over {len(ccells)} controls; cost over {len(every)} task runs\n")
    print("| Arm | Scored / failed | Accuracy | Hallucination | Empty report | False alarm (controls) | Steps | "
          "Cost/task | Mini accuracy |")
    print("|---|---|---|---|---|---|---|---|---|")
    for arm in order:
        r = rows[arm]

        def mean(metric, rs=r):
            v = [stats.value(x, metric) for x in rs if stats.value(x, metric) is not None]
            return sum(v) / len(v) if v else None
        failed = sum(1 for x in raw[arm] if not scored(x))
        cost_all = [x["cost_usd"] for x in raw[arm] if x.get("cost_usd") is not None]
        on_every = stats.on_cells(raw[arm], every)
        m = mini.get(arm, (None,))[0]
        s = {"n": len(r), "rows": len(raw[arm]), "failed": failed, "accuracy": mean("accuracy"),
             "correct": int(sum(stats.value(x, "accuracy") for x in r)), "hallucinate": mean("hallucinate"),
             "empty": mean("empty", on_every), "false_alarm": mean("false_alarm", ctrl[arm]),
             "false_alarms": int(sum(stats.value(x, "false_alarm") for x in ctrl[arm])), "controls": len(ctrl[arm]),
             "steps": mean("steps", on_every), "cost_per_task": mean("cost_usd", on_every),
             "cost_total_all_rows": sum(cost_all),
             "mini_accuracy": m and sum(stats.value(x, "accuracy") for x in m) / len(m), "mini_n": m and len(m)}
        out["arms"][arm] = s
        fa = "–" if s["false_alarm"] is None else f"{100 * s['false_alarm']:.1f}% ({s['false_alarms']}/{s['controls']})"
        print(f"| `{arm}` | {len(raw[arm]) - failed} / {failed} | {100 * s['accuracy']:.1f}% ({s['correct']}/{s['n']}) "
              f"| {100 * s['hallucinate']:.1f}% | {100 * s['empty']:.1f}% | {fa} | {s['steps']:.1f} | "
              f"${s['cost_per_task']:.4f} | {100 * s['mini_accuracy']:.1f}% ({s['mini_n']}) |")

    print("\n| Comparison | Full: diff [95% CI by qid] / [by incident] | W/L | Sign p | Mini: diff [95% CI by qid] |")
    print("|---|---|---|---|---|")
    for sec, label, arm, base in PAIRS:
        if arm not in rows or base not in rows:
            continue
        p = stats.paired(rows[base], rows[arm], "accuracy")
        inc = by_incident(rows[base], rows[arm])
        mp = mini_pair(mini, arm, base)
        rec = {"section": sec, "label": label, "arm": arm, "base": base,
               **{k: p[k] for k in ("n", "units", "base", "arm", "diff", "lo", "hi", "wins", "losses", "p")},
               "incident": inc, "mini": mp}
        out["pairs"].append(rec)
        ms = "–" if not mp else fmt(mp) + ("" if mp["same_session"] else " (across sessions)") + f", n={mp['n']}"
        print(f"| {label} | {fmt(p, inc)} | {p['wins']}/{p['losses']} | {p['p']:.2g} | {ms} |")

    print("\n### Controls: false alarm (lower is better), arm minus base\n")
    print("| Comparison | Diff [95% CI by qid] | More / fewer false alarms | Sign p |")
    print("|---|---|---|---|")
    for sec, label, arm, base in PAIRS:
        if arm not in ctrl or base not in ctrl or not ctrl[arm]:
            continue
        p = stats.paired(ctrl[base], ctrl[arm], "false_alarm")
        out["control_pairs"].append({"label": label, "arm": arm, "base": base, **{
            k: p[k] for k in ("n", "units", "base", "arm", "diff", "lo", "hi", "wins", "losses", "p")}})
        print(f"| {label} | {fmt(p)} | {p['wins']}/{p['losses']} | {p['p']:.2g} |")

    print("\n### By part of the task set (within this session): accuracy\n")
    print("| Arm | mini, Medium (132) | Hard (121) |")
    print("|---|---|---|")
    for arm in order:
        cols = []
        for pt in ("mini", "hard"):
            rs = [x for x in rows[arm] if part(x, mini_tasks) == pt]
            acc = sum(stats.value(x, "accuracy") for x in rs) / len(rs) if rs else None
            out["parts"].setdefault(pt, {})[arm] = {"n": len(rs), "accuracy": acc,
                                                    "correct": int(sum(stats.value(x, "accuracy") for x in rs))}
            cols.append("–" if acc is None else f"{100 * acc:.1f}% ({int(sum(stats.value(x, 'accuracy') for x in rs))}/{len(rs)})")
        print(f"| `{arm}` | " + " | ".join(cols) + " |")
    print("\n| Comparison | mini, Medium (132) | Hard (121) |")
    print("|---|---|---|")
    for sec, label, arm, base in PAIRS:
        if arm not in rows or base not in rows:
            continue
        cols = []
        for pt in ("mini", "hard"):
            ts = {x["task"] for x in rows[arm] if part(x, mini_tasks) == pt}
            p = stats.paired(rows[base], rows[arm], "accuracy", tasks=ts) if ts else None
            out["parts"].setdefault(pt, {}).setdefault("pairs", {})[label] = p and {
                k: p[k] for k in ("n", "diff", "lo", "hi", "wins", "losses")}
            cols.append("–" if not p else f"{fmt(p)} {p['wins']}/{p['losses']}")
        print(f"| {label} | " + " | ".join(cols) + " |")
    if a.json:
        with open(a.json, "w") as f:
            json.dump(out, f, indent=1, default=sorted)
            f.write("\n")


if __name__ == "__main__":
    main()
