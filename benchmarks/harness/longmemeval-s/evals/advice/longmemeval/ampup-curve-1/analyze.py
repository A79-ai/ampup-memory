#!/usr/bin/env python3
"""The LongMemEval notes curve's tables (BRIEF-skills C): accuracy against the share of practice runs learned, per goal.

    python3 evals/advice/longmemeval/ampup-curve-1/analyze.py --session 2026-10-22-mini-lme-skills-curve \
        [--json results/longmemeval/<session>/summary.json]

Every comparison is paired by question, over the questions every arm of the session scored (stats.common_cells), with
a 95% bootstrap interval over questions and the questions better/worse (evals/stats.py). Cross-session comparisons
pair the same questions across sessions and say so.
"""
import argparse
import json
import os
import statistics
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import results as R  # noqa: E402
from evals import stats as S  # noqa: E402

BENCH = "longmemeval"
GOALS = ("goal", "nogoal")
POINTS = ("k0", "third1", "third2", "full")
RUNS = {"k0": 0, "third1": 34, "third2": 67, "full": 101}
MAIN = "2026-10-20-mini-lme-2"                         # the row's main session: ampup-{goal,nogoal}, note + procedures
MAIN_REPAIR = "2026-10-21-mini-lme-2-nogoal-repair"    # its 16 router-repaired ampup-nogoal answers
ABLATION = "2026-10-21-lme-ablation"                   # abl-pass-none-full: the same passages, no advice, 2 runs
NO_ADVICE = "No advice for this kind of question.\n"


def arm(goal, point):
    return "ampup-notes-k0" if point == "k0" else f"ampup-{goal}-notes-{point}"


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


def acc_ci(rows, iters=4000, seed=7):
    """(accuracy, lo, hi): per-question means, bootstrapped over questions."""
    import random
    vals = [p["value"] for p in S.pooled(rows, "correct").values()]
    if not vals:
        return None
    rng = random.Random(seed)
    means = sorted(statistics.fmean(rng.choice(vals) for _ in vals) for _ in range(iters))
    return statistics.fmean(vals), means[int(0.025 * iters)], means[int(0.975 * iters) - 1]


def advice_folder(name):
    spec = os.path.join(ROOT, "evals", "arms", BENCH, f"{name}.yaml")
    import yaml
    a = yaml.safe_load(open(spec))
    return os.path.join(ROOT, a["advice"]["path"])


def served(name, tasks):
    """{task: served notes text} of an arm."""
    f = advice_folder(name)
    return {t: open(os.path.join(f, f"{t}.md")).read() for t in tasks}


def analyze(session, out=print):
    rows = load(session)
    arms = sorted({r["arm"] for r in rows})
    cells = S.common_cells([[r for r in rows if r["arm"] == a] for a in arms], "correct")
    by = {a: S.on_cells([r for r in rows if r["arm"] == a], cells) for a in arms}
    tasks = sorted({t for t, _ in cells})
    summ = {"session": session, "questions": len(tasks), "arms": {}, "curve": {}, "goal_minus_nogoal": {},
            "cross_session": {}}

    out(f"## Accuracy per arm ({len(tasks)} questions every arm scored)\n")
    out("| Arm | Runs learned | Questions with a note | Accuracy [95% CI] | vs `none` | vs `ampup-notes-k0` | Cost per question |")
    out("|---|---|---|---|---|---|---|")
    for a in ["none"] + [arm(g, p) for p in POINTS for g in GOALS if not (p == "k0" and g == "nogoal")]:
        if a not in by:
            continue
        acc = acc_ci(by[a])
        vs_none = S.paired(by["none"], by[a], "correct") if a != "none" else None
        vs_k0 = S.paired(by["ampup-notes-k0"], by[a], "correct") if a not in ("none", "ampup-notes-k0") else None
        cost = statistics.fmean(r["cost_usd"] for r in by[a] if r.get("cost_usd") is not None)
        if a == "none":
            learned, noted = "–", "–"
        else:
            p = a.rsplit("-", 1)[1]
            learned = RUNS[p]
            noted = sum(v != NO_ADVICE for v in served(a, tasks).values())
        out(f"| `{a}` | {learned} | {noted} | {pct(acc[0])} [{100 * acc[1]:.1f}, {100 * acc[2]:.1f}] | {d(vs_none)} | "
            f"{d(vs_k0)} | ${cost:.4f} |")
        summ["arms"][a] = {"accuracy": acc[0], "ci": acc[1:], "runs_learned": learned, "with_note": noted,
                           "vs_none": vs_none, "vs_k0": vs_k0, "cost_per_question": cost}

    out("\n## The curve per goal: each point against the one before it\n")
    out("| Goal | 0 → 34 runs (k0 → third1) | 34 → 67 (third1 → third2) | 67 → 101 (third2 → full, batch-learned) | "
        "0 → 101 (k0 → full) |")
    out("|---|---|---|---|---|")
    for g in GOALS:
        steps = [("k0", "third1"), ("third1", "third2"), ("third2", "full"), ("k0", "full")]
        cs = [S.paired(by[arm(g, a)], by[arm(g, b)], "correct") for a, b in steps]
        out(f"| {g} | " + " | ".join(d(c) for c in cs) + " |")
        summ["curve"][g] = {f"{a}->{b}": c for (a, b), c in zip(steps, cs)}

    out("\n## Goal − no goal at each point\n")
    out("| Point | Runs learned | Goal | No goal | Goal − no goal |")
    out("|---|---|---|---|---|")
    out(f"| k0 | 0 | the same arm | the same arm | 0 by construction |")
    for p in POINTS[1:]:
        c = S.paired(by[arm("nogoal", p)], by[arm("goal", p)], "correct")
        out(f"| {p} | {RUNS[p]} | {pct(c['arm'])} | {pct(c['base'])} | {d(c)} |")
        summ["goal_minus_nogoal"][p] = c

    out("\n## Only the questions a note reached\n")
    out("Each point against k0 on the questions whose served notes file is a note (not the no-advice line): the rest "
        "are served the same text as k0.\n")
    out("| Arm | Questions with a note | k0 on them | Arm on them | Difference |")
    out("|---|---|---|---|---|")
    for p in POINTS[1:]:
        for g in GOALS:
            a = arm(g, p)
            sv = served(a, tasks)
            noted = [t for t in tasks if sv[t] != NO_ADVICE]
            c = S.paired(by["ampup-notes-k0"], by[a], "correct", tasks=set(noted)) if noted else None
            out(f"| `{a}` | {len(noted)} | {pct(c and c['base'])} | {pct(c and c['arm'])} | {d(c)} |")
            summ["arms"][a]["noted_vs_k0"] = c

    types = sorted({r["attrs"]["type"] for r in rows})
    short = {"knowledge-update": "KU", "multi-session": "MS", "single-session-assistant": "SSA",
             "single-session-preference": "SSP", "single-session-user": "SSU", "temporal-reasoning": "TR"}
    out("\n## Per question type (accuracy, %)\n")
    out("| Arm | " + " | ".join(f"{short.get(t, t)} (n={len({r['task'] for r in by['none'] if r['attrs']['type'] == t})})"
                              for t in types) + " |")
    out("|---|" + "---|" * len(types))
    summ["per_type"] = {}
    for a in ["none"] + [arm(g, p) for p in POINTS for g in GOALS if not (p == "k0" and g == "nogoal")]:
        if a not in by:
            continue
        vals = {t: S.summary(by[a], "correct", where={"type": t}) for t in types}
        summ["per_type"][a] = vals
        out(f"| `{a}` | " + " | ".join("–" if v is None else f"{100 * v:.0f}" for v in vals.values()) + " |")

    # Cross-session: the full point against the row's main session (note + procedures) and against no advice.
    main = [r for r in load(MAIN, {"ampup-goal", "ampup-nogoal", "none"})]
    rep = {r["task"]: r for r in load(MAIN_REPAIR)}
    main = [rep[r["task"]] | {"arm": "ampup-nogoal"} if r["arm"] == "ampup-nogoal" and r["task"] in rep else r
            for r in main]
    abl = load(ABLATION, {"abl-pass-none-full"})
    out("\n## Cross-session\n")
    out(f"Paired by question across sessions (`{MAIN}`, its ampup-nogoal router-repaired; `{ABLATION}`, 2 runs).\n")
    out("| This session's arm | Against | Difference |")
    out("|---|---|---|")
    comps = [("ampup-goal-notes-full", MAIN, "ampup-goal", main),
             ("ampup-nogoal-notes-full", MAIN, "ampup-nogoal", main),
             ("none", MAIN, "none", main),
             ("ampup-notes-k0", ABLATION, "abl-pass-none-full", abl)]
    for mine, sess, theirs, rs in comps:
        other = [r for r in rs if r["arm"] == theirs]
        c = S.paired(other, by[mine], "correct", tasks=set(tasks))
        out(f"| `{mine}` | `{theirs}` ({sess}) | {d(c)} |")
        summ["cross_session"][f"{mine} vs {sess}/{theirs}"] = c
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
