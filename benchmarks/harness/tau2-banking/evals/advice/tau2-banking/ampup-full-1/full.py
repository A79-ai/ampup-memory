#!/usr/bin/env python3
"""τ²'s AmpUp arms at full size (all 97 tasks): the notes-alone arms, and the
check that no scored task is served anything learned from its own runs.

The mini's notes arms (`ampup-{goal,nogoal}-notes-full`, evals/advice/tau2-banking/ampup-curve-1) served the 74 mini
tasks the table arms' pinned answers (`ampup-{goal,nogoal}-1/served-repaired`) cut to the note alone. Those pinned
folders hold all 97 tasks: each fold's store routed every task of its fold, the 23 tasks outside the mini included
(with an opening from EX12's baseline, as they have no Haiku run). `notes` cuts all 97 with the mini's rule
(curve.py `notes_only`), and checks that the 74 mini files come out byte for byte as the mini served them. Nothing is
learned or routed again, and no model is called.

`crossfit` checks every arm of the full session that serves something learned from practice runs, and writes
`crossfit.json`:
- the notes arms: fold k's store (ampup-<goal>-1) recorded only runs of tasks outside fold k (`runs/fold<k>.jsonl`),
  and routed exactly fold k's tasks (`routes-fold<k>.json`); each served situation is one fold k's store learned
  (its `notes/fold<k>/index.md`) or one of the goal's compiled procedures (`skill:`), never another fold's;
- `openviking-learned`: each task's experiences come from its own fold's account (`served.json`), which was trained
  on runs of tasks outside that fold only (`commits-tau2-fold<k>.jsonl`), and each one it shows is in that account;
- the cold arms (k = 0): routed on the pristine compiled store with no runs (exp.json `cold`): every served file is a
  compiled procedure (`skill:<goal>/...`) or no advice;
- and that no practice run is of a task outside the mini (the 23 have none), so their notes all come from other folds.

    python3 evals/advice/tau2-banking/ampup-full-1/full.py notes
    python3 evals/advice/tau2-banking/ampup-full-1/full.py crossfit
"""
import argparse
import importlib.util
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
ADVICE = os.path.join(ROOT, "evals", "advice", "tau2-banking")
CURVE = os.path.join(ADVICE, "ampup-curve-1")
COLD = os.path.join(ADVICE, "ampup-cold-1")
LEARNED = os.path.join(ROOT, "evals", "builds", "tau2-banking", "learned")
FOLDS = os.path.join(ROOT, "evals", "splits", "tau2-banking", "folds.json")
MINI = os.path.join(ROOT, "evals", "splits", "tau2-banking", "mini.txt")
TASKS = os.path.join(ROOT, "data", "tau2-banking-knowledge", "tasks")
GOALS = {"goal": "ampup-goal-1", "nogoal": "ampup-nogoal-1"}
GOAL_IDS = {"goal": "banking-service", "nogoal": "neutral"}


def _curve():
    spec = importlib.util.spec_from_file_location("tau2_curve", os.path.join(CURVE, "curve.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def rel(p):
    return os.path.relpath(p, ROOT)


def content_hash(folder):
    sys.path.insert(0, ROOT)
    from evals import specs
    return specs.content_hash(rel(folder))


def all_tasks():
    return sorted(f[:-5] for f in os.listdir(TASKS) if re.match(r"task_\d+\.json$", f))


def mini():
    return [l.strip() for l in open(MINI) if l.strip()]


def folds():
    return {int(k): v for k, v in json.load(open(FOLDS))["folds"].items()}


def fold_of():
    return {t: k for k, ts in folds().items() for t in ts}


def notes(a):
    """<goal>/notes/<task>.md for all 97 tasks: the pinned served-repaired answer cut to the note alone."""
    C = _curve()
    ss = C._split_served()
    tasks = all_tasks()
    out_meta = {}
    for goal, arm in GOALS.items():
        src = os.path.join(ADVICE, arm, "served-repaired")
        have = sorted(f[:-3] for f in os.listdir(src) if f.endswith(".md"))
        if have != tasks:
            raise SystemExit(f"{src}: {len(have)} files, not the {len(tasks)} tasks")
        out = os.path.join(HERE, goal, "notes")
        os.makedirs(out, exist_ok=True)
        counts = {"files": 0, "note": 0, "no_advice": 0, "from_no_advice": 0, "procedures_dropped": 0,
                  "mini_note": 0, "outside_mini_note": 0}
        m = set(mini())
        for t in tasks:
            text = open(os.path.join(src, f"{t}.md")).read()
            cut = C.notes_only(text, ss)
            counts["files"] += 1
            has = cut != C.NO_ADVICE + "\n"
            counts["note"] += has
            counts["no_advice"] += not has
            counts["from_no_advice"] += text == C.NO_ADVICE + "\n"
            counts["procedures_dropped"] += "\n## Procedure:" in text
            counts["mini_note" if t in m else "outside_mini_note"] += has
            with open(os.path.join(out, f"{t}.md"), "w") as f:
                f.write(cut)
        # the 74 mini files are the mini's own, byte for byte
        mini_dir = os.path.join(CURVE, goal, "full", "notes")
        for t in m:
            if open(os.path.join(out, f"{t}.md")).read() != open(os.path.join(mini_dir, f"{t}.md")).read():
                raise SystemExit(f"{goal} {t}: differs from the mini's {rel(mini_dir)}")
        meta = {"from": rel(src), "from_sha256": content_hash(src), "rule": "ampup-curve-1/curve.py notes_only: "
                + " ".join(C.notes_only.__doc__.split(":", 1)[1].split()), "script": rel(os.path.abspath(__file__)),
                **counts, "mini_files_identical_to": rel(mini_dir), "sha256": content_hash(out)}
        with open(os.path.join(HERE, goal, "split.json"), "w") as f:
            json.dump(meta, f, indent=1)
            f.write("\n")
        out_meta[goal] = meta
        print(json.dumps({"goal": goal, **counts, "sha256": meta["sha256"]}))
    return out_meta


def _situation(text):
    m = re.match(r"Situation: `([^`]+)`", text)
    return m.group(1) if m else None


def _index_keys(path):
    return set(re.findall(r"^- `([^`]+)`", open(path).read(), re.M))


def check_notes(goal):
    """The notes arm under `goal`: each task served from its own fold's store, which learned from no run of it."""
    arm = os.path.join(ADVICE, GOALS[goal])
    F, of = folds(), fold_of()
    problems, per_fold = [], {}
    for k, scored in F.items():
        runs = [json.loads(l) for l in open(os.path.join(arm, "runs", f"fold{k}.jsonl"))]
        recorded = {r["task"] for r in runs}
        keys = {r["key"].split("/")[0] for r in runs}
        if recorded != keys:
            problems.append(f"fold {k}: a run's task differs from its key")
        own = sorted(recorded & set(scored))
        if own:
            problems.append(f"fold {k}'s store recorded runs of its own tasks: {own[:5]}")
        routes = json.load(open(os.path.join(arm, f"routes-fold{k}.json")))
        if sorted(routes) != sorted(scored) or any(v["fold"] != k for v in routes.values()):
            problems.append(f"fold {k}'s store routed other tasks than fold {k}'s")
        learned = _index_keys(os.path.join(arm, "notes", f"fold{k}", "index.md"))
        per_fold[k] = {"tasks": len(scored), "runs_recorded": len(runs), "tasks_recorded": len(recorded),
                       "own_tasks_recorded": len(own), "situations_learned": len(learned)}
    served = os.path.join(HERE, goal, "notes")
    kinds = {"note": 0, "no_advice": 0}
    for t, k in sorted(of.items()):
        text = open(os.path.join(served, f"{t}.md")).read()
        s = _situation(text)
        if s is None:
            kinds["no_advice"] += 1
            continue
        kinds["note"] += 1
        if s.startswith("skill:"):
            problems.append(f"{t}: a note under a compiled procedure's key {s}")
        elif s not in _index_keys(os.path.join(arm, "notes", f"fold{k}", "index.md")):
            problems.append(f"{t} (fold {k}): situation {s} isn't one its fold's store learned")
    return {"arm": f"ampup-{goal}-notes", "store_per_fold": per_fold, "served": kinds, "problems": problems}


def check_openviking_learned():
    served = json.load(open(os.path.join(LEARNED, "served.json")))["tasks"]
    F, of = folds(), fold_of()
    problems, per_fold = [], {}
    trained = {}
    for k in F:
        keys = [json.loads(l)["key"] for l in open(os.path.join(LEARNED, f"commits-tau2-fold{k}.jsonl"))]
        trained[k] = {x.split("/")[0] for x in keys}
        own = sorted(trained[k] & set(F[k]))
        if own:
            problems.append(f"account tau2-fold{k} was trained on runs of its own fold's tasks: {own[:5]}")
        names = {f[:-3] for f in os.listdir(os.path.join(LEARNED, f"tau2-fold{k}")) if f.endswith(".md")}
        per_fold[k] = {"tasks": len(F[k]), "rollouts_committed": len(keys), "tasks_trained": len(trained[k]),
                       "own_tasks_trained": len(own), "experiences": len(names)}
    if sorted(served) != sorted(of):
        problems.append(f"served.json has {len(served)} tasks, not the {len(of)}")
    shown = 0
    for t, s in served.items():
        k = of.get(t)
        if s.get("fold") != k or s.get("account") != f"tau2-fold{k}":
            problems.append(f"{t}: served from {s.get('account')}, not its fold's account tau2-fold{k}")
            continue
        names = {f[:-3] for f in os.listdir(os.path.join(LEARNED, f"tau2-fold{k}")) if f.endswith(".md")}
        for name, *_ in s.get("shown") or []:
            shown += 1
            if name not in names:
                problems.append(f"{t}: shows {name}, not an experience of tau2-fold{k}")
    return {"arm": "openviking-learned", "account_per_fold": per_fold, "experiences_shown": shown,
            "problems": problems}


def check_cold(goal):
    here = os.path.join(COLD, goal)
    exp = json.load(open(os.path.join(here, "exp.json")))
    problems = []
    if not exp.get("cold"):
        problems.append("exp.json isn't a cold start")
    if os.path.exists(os.path.join(here, "runs")):
        problems.append("a cold folder recorded runs")
    served = os.path.join(here, "served")
    if not os.path.isdir(served):
        return {"arm": f"ampup-{goal}-cold", "routed": False, "problems": problems}
    kinds = {"procedure": 0, "no_advice": 0}
    prefix = f"skill:{GOAL_IDS[goal]}/"
    tasks = all_tasks()
    have = sorted(f[:-3] for f in os.listdir(served) if f.endswith(".md"))
    if have != tasks:
        problems.append(f"{len(have)} served files, not the {len(tasks)} tasks")
    for f in have:
        s = _situation(open(os.path.join(served, f"{f}.md")).read())
        if s is None:
            kinds["no_advice"] += 1
        elif s.startswith(prefix):
            kinds["procedure"] += 1
        else:
            problems.append(f"{f}: served {s}, not one of the goal's compiled procedures")
    return {"arm": f"ampup-{goal}-cold", "routed": True, "served": kinds, "problems": problems}


def check_practice():
    """The practice runs are of mini tasks only: a task outside the mini has none, in any store."""
    out, m = {}, set(mini())
    for goal, arm in GOALS.items():
        tasks = set()
        for k in folds():
            tasks |= {json.loads(l)["task"] for l in open(os.path.join(ADVICE, arm, "runs", f"fold{k}.jsonl"))}
        out[goal] = {"tasks_with_practice_runs": len(tasks), "outside_mini": sorted(tasks - m)}
    return out


def crossfit(a=None):
    report = {"rule": "no scored task is served anything learned from its own runs (BRIEF-full.md, cross-fit)",
              "folds": rel(FOLDS), "tasks": len(all_tasks()), "mini": len(mini()),
              "practice": check_practice(),
              "arms": [check_notes("goal"), check_notes("nogoal"), check_openviking_learned(),
                       check_cold("goal"), check_cold("nogoal")]}
    bad = [p for x in report["arms"] for p in x["problems"]]
    bad += [f"{g}: practice runs of tasks outside the mini {v['outside_mini'][:5]}"
            for g, v in report["practice"].items() if v["outside_mini"]]
    report["ok"] = not bad
    if a is not None:
        with open(os.path.join(HERE, "crossfit.json"), "w") as f:
            json.dump(report, f, indent=1)
            f.write("\n")
        print(json.dumps({"ok": report["ok"], "problems": bad[:20]}, indent=1))
    return report


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("notes")
    sub.add_parser("crossfit")
    a = ap.parse_args()
    {"notes": notes, "crossfit": crossfit}[a.cmd](a)


if __name__ == "__main__":
    main()
