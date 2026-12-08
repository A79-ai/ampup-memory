#!/usr/bin/env python3
"""LongMemEval's full run's tables (BRIEF-full.md): each arm against the baseline, goal against no goal, the mini's
number beside each, on all 399 sealed questions.

    python3 evals/advice/longmemeval/full-1/analyze.py --session 2026-10-22-full-lme-arms \
        [--json results/longmemeval/2026-10-22-full-lme-arms/summary.json]

Every comparison is paired by question, over the questions every arm of the session scored (stats.common_cells: an
infra failure is left out of every arm, never counted wrong), with a 95% bootstrap interval over questions and the
questions better/worse (evals/stats.py). The mini's numbers are its own sessions' (each arm against the `none` it was
compared with there), on the 120 mini questions.
"""
import argparse
import json
import os
import random
import statistics
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import results as R  # noqa: E402
from evals import stats as S  # noqa: E402

BENCH = "longmemeval"
ARMS = ("none", "openviking", "openviking-learned", "ampup-goal-notes", "ampup-nogoal-notes", "ampup-notes-k0")
CURVE = "2026-10-22-mini-lme-skills-curve"
MAIN = "2026-10-20-mini-lme-2"
OVRUNS = "2026-10-21-mini-lme-ovruns-advice"
# full arm: (mini session, mini arm, mini session and arm of the `none` it was compared with)
MINI = {"none": (CURVE, "none", None),
        "openviking": (MAIN, "openviking", (MAIN, "none")),
        "openviking-learned": (OVRUNS, "openviking-learned", (MAIN, "none")),
        "ampup-goal-notes": (CURVE, "ampup-goal-notes-full", (CURVE, "none")),
        "ampup-nogoal-notes": (CURVE, "ampup-nogoal-notes-full", (CURVE, "none")),
        "ampup-notes-k0": (CURVE, "ampup-notes-k0", (CURVE, "none"))}
NO_ADVICE = "No advice for this kind of question.\n"
SHORT = {"knowledge-update": "KU", "multi-session": "MS", "single-session-assistant": "SSA",
         "single-session-preference": "SSP", "single-session-user": "SSU", "temporal-reasoning": "TR"}


def ids(path):
    return [x.strip() for x in open(os.path.join(ROOT, path)) if x.strip()]


def load(session, arms=None):
    rows = [r for r in R.load(BENCH, session) if arms is None or r["arm"] in arms]
    for r in rows:
        r.pop("_group", None)
    return rows


def pct(x):
    return "–" if x is None else f"{100 * x:.1f}%"


def d(c):
    if not c:
        return "–"
    return f"{100 * c['diff']:+.1f} [{100 * c['lo']:+.1f}, {100 * c['hi']:+.1f}], {c['wins']}/{c['losses']}"


def acc_ci(rows, tasks=None, iters=4000, seed=7):
    """(accuracy, lo, hi): per-question means, bootstrapped over questions."""
    vals = [p["value"] for p in S.pooled(rows, "correct", tasks=tasks).values()]
    if not vals:
        return None
    rng = random.Random(seed)
    means = sorted(statistics.fmean(rng.choice(vals) for _ in vals) for _ in range(iters))
    return statistics.fmean(vals), means[int(0.025 * iters)], means[int(0.975 * iters) - 1]


def served(name, tasks):
    import yaml
    a = yaml.safe_load(open(os.path.join(ROOT, "evals", "arms", BENCH, f"{name}.yaml")))
    if not a.get("advice"):
        return None
    f = os.path.join(ROOT, a["advice"]["path"])
    return {t: open(os.path.join(f, f"{t}.md")).read() for t in tasks}


def mini_numbers(arm):
    sess, name, base = MINI[arm]
    rows = [r | {"arm": arm} for r in load(sess, {name})]
    acc = acc_ci(rows)
    c = None
    if base:
        c = S.paired([r for r in load(base[0], {base[1]})], rows, "correct")
    return {"session": sess, "arm": name, "accuracy": acc and acc[0], "ci": acc and acc[1:], "vs_none": c,
            "none_session": base and base[0]}


def analyze(session, out=print):
    rows = load(session, set(ARMS))
    planned = {a: len([r for r in rows if r["arm"] == a]) for a in ARMS}
    cells = S.common_cells([[r for r in rows if r["arm"] == a] for a in ARMS], "correct")
    by = {a: S.on_cells([r for r in rows if r["arm"] == a], cells) for a in ARMS}
    tasks = sorted({t for t, _ in cells})
    mini, test = set(ids("evals/splits/longmemeval/mini.txt")), ids("data/longmemeval/test.txt")
    new = set(test) - mini
    summ = {"session": session, "questions": len(tasks), "rows": planned, "arms": {}, "goal_minus_nogoal": {},
            "subsets": {}, "per_type": {}}
    out(f"## Accuracy per arm ({len(tasks)} of {len(test)} questions every arm scored)\n")
    out("| Arm | Accuracy [95% CI] | vs `none` | Mini: accuracy | Mini: vs `none` | Cost per question |")
    out("|---|---|---|---|---|---|")
    for a in ARMS:
        acc = acc_ci(by[a])
        vs = S.paired(by["none"], by[a], "correct") if a != "none" else None
        costs = [r["cost_usd"] for r in by[a] if r.get("cost_usd") is not None]
        cost = statistics.fmean(costs) if costs else None
        m = mini_numbers(a)
        out(f"| `{a}` | {pct(acc[0])} [{100 * acc[1]:.1f}, {100 * acc[2]:.1f}] | {d(vs)} | {pct(m['accuracy'])} | "
            f"{d(m['vs_none'])} | ${cost:.4f} |")
        summ["arms"][a] = {"accuracy": acc[0], "ci": acc[1:], "vs_none": vs, "cost_per_question": cost,
                           "cost_total": sum(costs), "mini": m}

    out("\n## Goal − no goal\n")
    out("| | Goal (`ampup-goal-notes`) | No goal (`ampup-nogoal-notes`) | Goal − no goal |")
    out("|---|---|---|---|")
    c = S.paired(by["ampup-nogoal-notes"], by["ampup-goal-notes"], "correct")
    out(f"| full, {c['n']} questions | {pct(c['arm'])} | {pct(c['base'])} | {d(c)} |")
    summ["goal_minus_nogoal"]["full"] = c
    mg = [r for r in load(CURVE, {"ampup-goal-notes-full"})]
    mn = [r for r in load(CURVE, {"ampup-nogoal-notes-full"})]
    cm = S.paired(mn, mg, "correct")
    out(f"| mini ({CURVE}), {cm['n']} questions | {pct(cm['arm'])} | {pct(cm['base'])} | {d(cm)} |")
    summ["goal_minus_nogoal"]["mini"] = cm

    out("\n## The mini's 120 questions and the other 279\n")
    out("Each arm on the mini's questions (where it showed exactly what the mini's arm showed: "
        "`full-1/contexts-<arm>.json`) and on the 279 questions the mini didn't have.\n")
    out("| Arm | Mini's 120 here | The mini session | Other 279 | vs `none` on the 120 | vs `none` on the 279 |")
    out("|---|---|---|---|---|---|")
    for a in ARMS:
        on_mini = acc_ci(by[a], tasks=mini)
        on_new = acc_ci(by[a], tasks=new)
        vm = S.paired(by["none"], by[a], "correct", tasks=mini) if a != "none" else None
        vn = S.paired(by["none"], by[a], "correct", tasks=new) if a != "none" else None
        out(f"| `{a}` | {pct(on_mini and on_mini[0])} | {pct(summ['arms'][a]['mini']['accuracy'])} | "
            f"{pct(on_new and on_new[0])} | {d(vm)} | {d(vn)} |")
        summ["subsets"][a] = {"mini_120": on_mini, "new_279": on_new, "vs_none_mini": vm, "vs_none_new": vn}

    out("\n## The notes, against memstore search alone (`ampup-notes-k0`)\n")
    out("All questions, then only those whose notes file is a note (the rest are served k0's exact text).\n")
    out("| Arm | vs k0, all | Questions with a note | k0 on them | Arm on them | Difference |")
    out("|---|---|---|---|---|---|")
    for a in ("ampup-goal-notes", "ampup-nogoal-notes"):
        allc = S.paired(by["ampup-notes-k0"], by[a], "correct")
        sv = served(a, tasks)
        noted = {t for t in tasks if sv[t] != NO_ADVICE}
        c = S.paired(by["ampup-notes-k0"], by[a], "correct", tasks=noted) if noted else None
        out(f"| `{a}` | {d(allc)} | {len(noted)} | {pct(c and c['base'])} | {pct(c and c['arm'])} | {d(c)} |")
        summ["arms"][a]["vs_k0"] = allc
        summ["arms"][a]["noted_vs_k0"] = c
        summ["arms"][a]["with_note"] = len(noted)
    c = S.paired(by["openviking"], by["openviking-learned"], "correct")
    out(f"\n`openviking-learned` − `openviking` (the learned experiences, the same search): {d(c)}.")
    summ["arms"]["openviking-learned"]["vs_openviking"] = c

    types = sorted({r["attrs"]["type"] for r in rows})
    out("\n## Per question type (accuracy, %)\n")
    out("| Arm | " + " | ".join(f"{SHORT.get(t, t)} (n={len({r['task'] for r in by['none'] if r['attrs']['type'] == t})})"
                              for t in types) + " |")
    out("|---|" + "---|" * len(types))
    for a in ARMS:
        vals = {t: S.summary(by[a], "correct", where={"type": t}) for t in types}
        summ["per_type"][a] = vals
        out(f"| `{a}` | " + " | ".join("–" if v is None else f"{100 * v:.0f}" for v in vals.values()) + " |")
    return summ


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--session", required=True)
    ap.add_argument("--json")
    a = ap.parse_args()
    s = analyze(a.session)
    if a.json:
        with open(a.json, "w") as f:
            json.dump(s, f, indent=1, default=lambda x: sorted(x) if isinstance(x, set) else str(x))
            f.write("\n")


if __name__ == "__main__":
    main()
