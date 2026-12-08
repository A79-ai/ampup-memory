#!/usr/bin/env python3
"""The learning curve of an ORCA skills-curve session: accuracy against the runs learned, per goal, paired.

    python3 orca-bench/runs/ampup-curve-1/analyze.py <session> [--split-session S] [--json out.json]

Accuracy is over the tasks every arm in the session scored (evals.stats.common_cells), as `evals report` counts it.
Each comparison is evals.stats.paired: arm minus base per task, a 95% bootstrap over the row's unit (the task's qid)
and a sign test; beside it, the same difference bootstrapped over the 13 incidents (ampup-split-1/analyze.py).
From the split session (default 2026-10-21-mini-orca-passages-split) it adds, paired across sessions on the same
tasks: the batch-learned notes arms (`ampup-{goal,nogoal}-notes`, every run learned at once), the k = 0 arms
(`ampup-{goal,nogoal}-cold`) and that session's `none`.
"""
import argparse
import json
import os
import random
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import stats  # noqa: E402

GOALS = ("goal", "nogoal")
ARMS = ["none"] + [f"ampup-{g}-notes-day{i}" for g in GOALS for i in (1, 2, 3)]


def _load(path, name):
    import importlib.util
    spec = importlib.util.spec_from_file_location(name, path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


SPLIT = _load(os.path.join(ROOT, "orca-bench", "runs", "ampup-split-1", "analyze.py"), "ampup_split_analyze")
NO_ADVICE = _load(os.path.join(ROOT, "orca-bench", "runs", "ampup-split-1", "split.py"), "ampup_split_split").NO_ADVICE


def rows_of(session):
    d = os.path.join(ROOT, "results", "orca-bench", session)
    return {f[:-6]: [json.loads(l) for l in open(os.path.join(d, f))] for f in sorted(os.listdir(d))
            if f.endswith(".jsonl")}


def experience():
    """Runs learned at each checkpoint: per fold, and over both folds, right and wrong."""
    out = {}
    for g in GOALS:
        for i in (1, 2, 3):
            folds = {}
            for k in (1, 2):
                p = os.path.join(HERE, g, f"day{i}", "learned", f"fold{k}.json")
                if os.path.exists(p):
                    s = json.load(open(p))
                    folds[k] = {"runs": s["runs"], "right": s["right"], "situations": s["situations"],
                                "notes": s["notes"], "learn_cost": s["learn_cost"]["cost"]}
            out[(g, i)] = folds
    return out


def interaction(rows, early, late, iters=20000, seed=11):
    """Whether the goal's effect shrinks as runs accumulate: per task, (goal - no goal at `early`) - (goal - no goal
    at `late`), on the tasks all four arms scored, with a bootstrap over questions (qid) and one over incidents."""
    pooled = {a: stats.pooled(rows[a], "accuracy") for a in (f"ampup-{g}-notes-day{i}" for g in GOALS
                                                              for i in (early, late))}
    shared = sorted(set.intersection(*(set(v) for v in pooled.values())))

    def gap(t, i):
        return pooled[f"ampup-goal-notes-day{i}"][t]["value"] - pooled[f"ampup-nogoal-notes-day{i}"][t]["value"]
    d = {t: gap(t, early) - gap(t, late) for t in shared}
    unit = {t: pooled[f"ampup-goal-notes-day{early}"][t]["unit"] for t in shared}
    out = {"early": early, "late": late, "n": len(shared), "diff": sum(d.values()) / len(shared)}
    for name, key in (("qid", lambda t: unit[t]), ("incident", lambda t: SPLIT.incident(unit[t]))):
        cl = {}
        for t in shared:
            cl.setdefault(key(t), []).append(d[t])
        keys, rng, boots = list(cl), random.Random(seed), []
        for _ in range(iters):
            pick = [rng.choice(keys) for _ in keys]
            boots.append(sum(sum(cl[k]) for k in pick) / sum(len(cl[k]) for k in pick))
        boots.sort()
        out[name] = {"clusters": len(keys), "lo": boots[int(0.025 * iters)], "hi": boots[int(0.975 * iters) - 1]}
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("session")
    ap.add_argument("--split-session", default="2026-10-21-mini-orca-passages-split")
    ap.add_argument("--json")
    a = ap.parse_args()
    rows = rows_of(a.session)
    cells = stats.common_cells(list(rows.values()), "accuracy")
    rows = {k: stats.on_cells(v, cells) for k, v in rows.items()}
    other = {k: v for k, v in rows_of(a.split_session).items()
             if k in ("none", "ampup-goal-notes", "ampup-nogoal-notes", "ampup-goal-cold", "ampup-nogoal-cold")}
    exp = experience()
    out = {"session": a.session, "tasks": len(cells), "arms": {}, "pairs": []}
    print(f"orca-bench · {a.session} · {len(cells)} task runs every arm scored\n")
    print("| Arm | Runs learned (fold 1 + fold 2) | Accuracy | Hallucination | Empty report | Steps | Cost/task |")
    print("|---|---|---|---|---|---|---|")
    for arm in [x for x in ARMS if x in rows] + sorted(set(rows) - set(ARMS)):
        r = rows[arm]

        def mean(metric):
            v = [stats.value(x, metric) for x in r if stats.value(x, metric) is not None]
            return sum(v) / len(v) if v else None
        s = {"n": len(r), "accuracy": mean("accuracy"), "hallucinate": mean("hallucinate"), "empty": mean("empty"),
             "steps": mean("steps"), "cost_per_task": mean("cost_usd"),
             "correct": int(sum(stats.value(x, "accuracy") for x in r))}
        learned = "0"
        if arm.startswith("ampup-"):
            g, i = arm.split("-")[1], int(arm[-1])
            f = exp[(g, i)]
            learned = " + ".join(str(f[k]["runs"]) for k in sorted(f)) + f" = {sum(v['runs'] for v in f.values())}"
            s["runs_learned"] = {k: v["runs"] for k, v in f.items()}
        out["arms"][arm] = s
        print(f"| `{arm}` | {learned} | {100 * s['accuracy']:.1f}% ({s['correct']}/{s['n']}) | "
              f"{100 * s['hallucinate']:.1f}% | {100 * s['empty']:.1f}% | {s['steps']:.1f} | ${s['cost_per_task']:.4f} |")

    pairs = []
    for g in GOALS:
        for i in (1, 2, 3):
            pairs.append(("vs none", f"{g} day {i} - none", f"ampup-{g}-notes-day{i}", "none", rows))
        pairs.append(("successive", f"{g} day 2 - day 1", f"ampup-{g}-notes-day2", f"ampup-{g}-notes-day1", rows))
        pairs.append(("successive", f"{g} day 3 - day 2", f"ampup-{g}-notes-day3", f"ampup-{g}-notes-day2", rows))
        pairs.append(("successive", f"{g} day 3 - day 1", f"ampup-{g}-notes-day3", f"ampup-{g}-notes-day1", rows))
    for i in (1, 2, 3):
        pairs.append(("goal", f"goal - no goal, day {i}", f"ampup-goal-notes-day{i}", f"ampup-nogoal-notes-day{i}",
                      rows))
    print("\n| Comparison | Diff (pp) | 95% CI, by qid | 95% CI, by incident | Wins/losses | Sign test p |")
    print("|---|---|---|---|---|---|")
    both = dict(rows)
    for k, v in other.items():
        both[f"{k}@split"] = v
    for g in GOALS:
        pairs.append(("cross", f"{g} day 3 - batch notes (split session)", f"ampup-{g}-notes-day3",
                      f"ampup-{g}-notes@split", both))
        pairs.append(("cross", f"{g} day 1 - k = 0 (split session)", f"ampup-{g}-notes-day1",
                      f"ampup-{g}-cold@split", both))
    pairs.append(("cross", "none - none (split session)", "none", "none@split", both))
    pairs.append(("cross", "goal - no goal, batch notes (split session)", "ampup-goal-notes@split",
                  "ampup-nogoal-notes@split", both))
    pairs.append(("cross", "goal - no goal, k = 0 (split session)", "ampup-goal-cold@split",
                  "ampup-nogoal-cold@split", both))
    def served(g, i):
        """The mini tasks checkpoint (g, i) served a note: not the notes-only rule's no-advice answer."""
        folder = os.path.join(HERE, g, f"day{i}", "notes")
        return {f[:-3] for f in os.listdir(folder) if open(os.path.join(folder, f)).read() != NO_ADVICE}
    for i in (1, 2, 3):   # the goal's comparison without the routing difference: tasks both checkpoints served a note
        pairs.append(("goal, both served a note", f"goal - no goal, day {i}, tasks both served a note",
                      f"ampup-goal-notes-day{i}", f"ampup-nogoal-notes-day{i}", rows,
                      served("goal", i) & served("nogoal", i)))
    for sec, label, arm, base, rs, *only in pairs:
        if arm not in rs or base not in rs:
            continue
        ra, rb = rs[arm], rs[base]
        if sec == "cross":   # the session's own cells, for the split session's arms too
            ra, rb = stats.on_cells(ra, cells), stats.on_cells(rb, cells)
        if only:
            ra, rb = [x for x in ra if x["task"] in only[0]], [x for x in rb if x["task"] in only[0]]
        p = stats.paired(rb, ra, "accuracy")
        inc = SPLIT.by_incident(rb, ra)
        out["pairs"].append({"section": sec, "label": label, "arm": arm, "base": base, **{k: p[k] for k in (
            "n", "units", "base", "arm", "diff", "lo", "hi", "wins", "losses", "p", "same_session")},
            "incident": inc})
        print(f"| {label} | {100 * p['diff']:+.1f} ({100 * p['arm']:.1f} vs {100 * p['base']:.1f}, n={p['n']}) | "
              f"[{100 * p['lo']:+.1f}, {100 * p['hi']:+.1f}] | [{100 * inc['lo']:+.1f}, {100 * inc['hi']:+.1f}] | "
              f"{p['wins']}/{p['losses']} | {p['p']:.3g} |")
    print("\n| Does the goal's effect shrink with runs? | (goal - no goal) early minus late (pp) | 95% CI, by qid | "
          "95% CI, by incident |")
    print("|---|---|---|---|")
    out["interaction"] = []
    for early, late in ((1, 3), (1, 2), (2, 3)):
        x = interaction(rows, early, late)
        out["interaction"].append(x)
        print(f"| day {early} vs day {late} | {100 * x['diff']:+.1f} (n={x['n']}) | [{100 * x['qid']['lo']:+.1f}, "
              f"{100 * x['qid']['hi']:+.1f}] | [{100 * x['incident']['lo']:+.1f}, {100 * x['incident']['hi']:+.1f}] |")
    # Day 1 under the goal routed 50 mini tasks to a compiled procedure, which the notes-only arm serves as no advice:
    # each arm's accuracy on the tasks its checkpoint served a note and on those it served none, and `none` on both.
    print("\n| Arm | Tasks served a note: arm / `none` | Tasks served no advice: arm / `none` |")
    print("|---|---|---|")
    out["by_advice"] = {}
    for arm in [x for x in ARMS if x in rows and x != "none"]:
        g, i = arm.split("-")[1], int(arm[-1])
        folder = os.path.join(HERE, g, f"day{i}", "notes")
        empty = {f[:-3] for f in os.listdir(folder) if open(os.path.join(folder, f)).read() == NO_ADVICE}
        acc = {}
        for side, keep in (("note", lambda t: t not in empty), ("none", lambda t: t in empty)):
            mine = [stats.value(x, "accuracy") for x in rows[arm] if keep(x["task"])]
            base = {x["task"]: stats.value(x, "accuracy") for x in rows["none"]}
            both = [base[x["task"]] for x in rows[arm] if keep(x["task"]) and x["task"] in base]
            acc[side] = {"n": len(mine), "arm": sum(mine) / len(mine) if mine else None,
                         "none": sum(both) / len(both) if both else None}
        out["by_advice"][arm] = acc

        def cell(s):
            return "–" if not s["n"] else f"{100 * s['arm']:.1f}% / {100 * s['none']:.1f}% (n={s['n']})"
        print(f"| `{arm}` | {cell(acc['note'])} | {cell(acc['none'])} |")
    if a.json:
        with open(a.json, "w") as f:
            json.dump(out, f, indent=1)


if __name__ == "__main__":
    main()
