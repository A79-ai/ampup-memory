#!/usr/bin/env python3
"""The ORCA full run's cross-fit check: no scored task is served anything learned from its own trials.

    python3 orca-bench/runs/full-orca-1/crossfit.py [--tasks-dir <orca-bench tasks>] [--ov-commits <commits.jsonl>]
                                                    [--out orca-bench/runs/full-orca-1/crossfit.json]

The full run scores all 293 tasks (the 132 mini tasks, the 121 other Medium and Hard tasks, and the 40 controls) in
every arm of session 2026-10-22-full-orca-arms. Its learned arms serve, per task, a file made before the run:

| Arm | Learned from | Served file |
|---|---|---|
| ampup-goal-notes, ampup-nogoal-notes | the fold store's practice runs (Opus 5.5 notes) | the note of the task's file in ampup-{goal,nogoal}-1/served-repaired |
| openviking-learned | OpenViking's trainer on the same practice runs, one user per fold | experiences of one fold's user |
| ampup-goal-cold, ampup-nogoal-cold | nothing (k = 0: the compiled store with no runs) | procedures only |

The practice runs are the recorded Haiku baseline's trials (full755-gcp), which include trials of scored tasks. So the
rule is the day folds' (orca-bench/runs/advice-1/split.py): a task of a fold-1 day (d1, d2, d5) is served only from
fold 2's learning (days d3, d4, d6), and the reverse. This checks, for every one of the 293 tasks and every learned
arm:

1. the fold: folds.json gives the task the fold whose days don't hold the task's day (task_meta.json's qid);
2. the routing: the task's served file was routed on that fold's store (routes-fold<k>.json; openviking-learned's
   routes.json user), and only there; a router repair re-rendered it from that same fold;
3. what that store learned from: runs/fold<k>.jsonl (what was posted to the store; the learner's log says it read
   exactly that many runs), all of fold k's days, holds no run of the task, of its question (qid), of its incident
   or of its day. For openviking-learned, every rollout committed to user orca-fold<k> is a run of fold k's learning
   set (the trainer's commits.jsonl, with --ov-commits);
4. the served bytes: the notes file is the note cut from the served-repaired file (ampup-split-1/split.py); the
   openviking-learned file is exactly its kept experiences of its fold's user, composed again; a cold file holds
   procedures only (no learned note), and the cold folders posted no runs at all;
5. the pins: each arm's folder hashes to its arm's sha256, which is the sha256 the mini session pinned;
6. with --tasks-dir: the leak scan (evals/advice/leak_scan.py's strings: each root-cause event time, four forms) of
   every served file against its own task's answer.

Exits 1 on any violation and writes crossfit.json (counts per arm and per part of the task set).
"""
import argparse
import collections
import importlib.util
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)

from evals import specs  # noqa: E402

RUNS = "orca-bench/runs"
SPLIT = f"{RUNS}/advice-1/split"
SUBSET = f"{RUNS}/memory-arms-1/subset_ids.txt"
MINI = "evals/splits/orca-bench/mini.txt"
META = "orca-bench/task_meta.json"
MINI_SESSIONS = {   # where each arm last ran, and what it pinned
    "results/orca-bench/2026-10-21-mini-orca-passages-split": ("openviking", "ampup-goal-notes", "ampup-nogoal-notes",
                                                               "ampup-goal-cold", "ampup-nogoal-cold"),
    "results/orca-bench/2026-10-21-mini-orca-ovlearned": ("openviking-learned",),
}
NOTES = {"ampup-goal-notes": "goal", "ampup-nogoal-notes": "nogoal"}
COLD = {"ampup-goal-cold": "goal", "ampup-nogoal-cold": "nogoal"}
OVL = "openviking-learned"
LEARNED = tuple(NOTES) + (OVL,) + tuple(COLD)


def _p(rel):
    return os.path.join(ROOT, rel)


def _lines(rel):
    return [x for x in open(_p(rel)).read().split() if x]


def _jsonl(rel):
    return [json.loads(x) for x in open(_p(rel)) if x.strip()]


def _load(rel, name):
    spec = importlib.util.spec_from_file_location(name, _p(rel))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def day(meta, t):
    return meta[t]["qid"].split("-")[0]


def incident(meta, t):
    return "-".join(meta[t]["qid"].split("-")[:2])


def part(meta, mini, t):
    if t in mini:
        return "mini"
    return "control" if meta[t]["control"] else "other Medium/Hard"


def check(tasks_dir=None, ov_commits=None):
    bad = []
    meta = json.load(open(_p(META)))
    tasks = _lines(SUBSET)
    mini = set(_lines(MINI))
    assert len(tasks) == len(set(tasks)) == 293, len(tasks)
    summary = json.load(open(_p(f"{SPLIT}/summary.json")))
    days = {int(k): set(v) for k, v in summary["days"].items()}
    folds = json.load(open(_p(f"{SPLIT}/folds.json")))
    parts = collections.Counter(part(meta, mini, t) for t in tasks)

    # 1. the fold of every task: the one whose learning days don't hold its day
    if set(folds) != set(tasks):
        bad.append(f"folds.json covers {len(folds)} tasks, not the 293")
    for t in tasks:
        want = next(k for k in (1, 2) if day(meta, t) not in days[k])
        if day(meta, t) in days[want] or folds.get(t) != want:
            bad.append(f"{t}: day {day(meta, t)} but fold {folds.get(t)}")
    for goal in ("goal", "nogoal"):   # the AmpUp arms' own copies of the split are advice-1's
        for f in os.listdir(_p(f"{SPLIT}")):
            if open(_p(f"{SPLIT}/{f}")).read() != open(_p(f"{RUNS}/ampup-{goal}-1/split/{f}")).read():
                bad.append(f"ampup-{goal}-1/split/{f} differs from advice-1's")

    # what each fold's store learned from
    learned = {}
    for goal in ("goal", "nogoal"):
        for k in (1, 2):
            runs = _jsonl(f"{RUNS}/ampup-{goal}-1/runs/fold{k}.jsonl")
            ids = [r["task"] for r in runs]
            if ids != _lines(f"{SPLIT}/fold{k}_learn.txt"):
                bad.append(f"ampup-{goal}-1 fold {k}: the posted runs aren't the fold's learning set")
            if any(day(meta, i) not in days[k] for i in ids):
                bad.append(f"ampup-{goal}-1 fold {k}: a posted run from another fold's day")
            log = open(_p(f"{RUNS}/ampup-{goal}-1/logs/learn-fold{k}.log")).read()
            n = json.loads(log[log.index("{"):].splitlines()[0])["learned"]["runs"]
            if n != len(ids):
                bad.append(f"ampup-{goal}-1 fold {k}: the learner read {n} runs, {len(ids)} were posted")
            learned[(goal, k)] = ids
    a = _jsonl(f"{RUNS}/ampup-goal-1/runs/fold1.jsonl") + _jsonl(f"{RUNS}/ampup-goal-1/runs/fold2.jsonl")
    b = _jsonl(f"{RUNS}/ampup-nogoal-1/runs/fold1.jsonl") + _jsonl(f"{RUNS}/ampup-nogoal-1/runs/fold2.jsonl")
    if [(r["task"], r["sha256"]) for r in a] != [(r["task"], r["sha256"]) for r in b]:
        bad.append("the goal and neutral stores weren't posted the same runs")

    def own(t, ids):
        """the task's own trials, or trials of its question, incident or day, among a store's runs"""
        return [i for i in ids if i == t or meta[i]["qid"] == meta[t]["qid"] or incident(meta, i) == incident(meta, t)
                or day(meta, i) == day(meta, t)]

    arms = {n: specs.arm(specs.benchmark("orca-bench"), n) for n in LEARNED}
    served = {n: arms[n]["advice"]["path"] for n in LEARNED}
    report = {"tasks": len(tasks), "parts": dict(parts), "fold_days": {k: sorted(v) for k, v in days.items()},
              "tasks_per_fold": dict(collections.Counter(folds[t] for t in tasks)), "arms": {}}
    no_advice_text = _load(f"{RUNS}/ampup-split-1/split.py", "ampup_split").NO_ADVICE
    splitter = _load(f"{RUNS}/ampup-split-1/split.py", "ampup_split2")

    # 2-4 for the AmpUp notes arms
    for name, goal in NOTES.items():
        src = f"{RUNS}/ampup-{goal}-1/served-repaired"
        routes = {k: json.load(open(_p(f"{RUNS}/ampup-{goal}-1/routes-fold{k}.json"))) for k in (1, 2)}
        changed = json.load(open(_p(f"{RUNS}/ampup-{goal}-1/changed.json")))["changed"]
        for c in changed:
            if c["fold"] != folds[c["task"]]:
                bad.append(f"{name} {c['task']}: repaired from fold {c['fold']}, scored by fold {folds[c['task']]}")
        for t in tasks:
            k = folds[t]
            if t not in routes[k] or t in routes[3 - k] or str(routes[k][t].get("fold")) != str(k):
                bad.append(f"{name} {t}: not routed on fold {k}'s store alone")
            hit = own(t, learned[(goal, k)])
            if hit:
                bad.append(f"{name} {t}: fold {k}'s store learned from its own day's runs {hit[:3]}")
            text = open(_p(f"{served[name]}/{t}.md")).read()
            if text != splitter.split(open(_p(f"{src}/{t}.md")).read())[0]:
                bad.append(f"{name} {t}: not the note of its served-repaired file")

    # 2-4 for openviking-learned
    from evals.builds import openviking_learned as ovl
    exp = ovl.experiences("orca-bench")
    routes = json.load(open(_p(f"{RUNS}/openviking-learned/routes.json")))["tasks_served"]
    for t in tasks:
        k = folds[t]
        r = routes.get(t)
        if not r or r["user"] != f"orca-fold{k}":
            bad.append(f"{OVL} {t}: served from {r and r['user']}, not orca-fold{k}")
            continue
        names = {n for n, _, _ in r["kept"]}
        if not names <= set(exp[r["user"]]):
            bad.append(f"{OVL} {t}: an experience not of {r['user']}")
        text, kept = ovl.compose([(n, s) for n, s, _ in r["kept"]], exp[r["user"]], 10 ** 9)
        if text != open(_p(f"{served[OVL]}/{t}.md")).read():
            bad.append(f"{OVL} {t}: its file isn't its kept experiences of {r['user']}")
        if own(t, learned[("goal", k)]):
            bad.append(f"{OVL} {t}: orca-fold{k} trained on its own day's runs")
    commits = None
    if ov_commits:
        commits = collections.Counter()
        for c in (json.loads(x) for x in open(ov_commits) if x.strip()):
            if c.get("status") != "completed":
                continue
            k = int(c["user"][-1])
            commits[c["user"]] += 1
            if c["id"] not in set(learned[("goal", k)]):
                bad.append(f"{OVL}: {c['user']} trained on {c['id']}, not a run of fold {k}'s learning set")
        if dict(commits) != {f"orca-fold{k}": len(learned[("goal", k)]) for k in (1, 2)}:
            bad.append(f"{OVL}: committed rollouts {dict(commits)}")

    # 2-4 for the cold arms: nothing learned
    for name, goal in COLD.items():
        d = f"{RUNS}/ampup-cold-1/{goal}"
        if not json.load(open(_p(f"{d}/exp.json"))).get("cold") or os.path.exists(_p(f"{d}/runs")):
            bad.append(f"{name}: not a cold store (runs posted)")
        routes = {k: json.load(open(_p(f"{d}/routes-fold{k}.json"))) for k in (1, 2)}
        for t in tasks:
            if t not in routes[folds[t]]:
                bad.append(f"{name} {t}: not routed")
            text = open(_p(f"{served[name]}/{t}.md")).read()
            if text != no_advice_text and ("\n# Advice:" in text or splitter.split(text)[2]["note"]):
                bad.append(f"{name} {t}: holds a learned note")

    # 5. pins, and what each arm serves on each part of the task set
    for sess, names in MINI_SESSIONS.items():
        pinned = {}
        for f in sorted(os.listdir(_p(sess))):
            if f.startswith("manifest-"):
                for n, b in json.load(open(_p(f"{sess}/{f}")))["builds"].items():
                    pinned.setdefault(n, set()).add(b["id"])
        for n in names:
            a = specs.arm(specs.benchmark("orca-bench"), n)
            want = specs.build(a)["id"]
            if pinned.get(n) != {want}:
                bad.append(f"{n}: pins {want}, the mini pinned {pinned.get(n)}")
    for n in LEARNED:
        a = arms[n]
        if specs.content_hash(a["advice"]["path"]) != a["advice"]["sha256"]:
            bad.append(f"{n}: its folder doesn't hash to its pin")
        files = {f[:-3] for f in os.listdir(_p(served[n])) if f.endswith(".md")}
        if not set(tasks) <= files:
            bad.append(f"{n}: no served file for {sorted(set(tasks) - files)[:5]}")
        none = collections.Counter(part(meta, mini, t) for t in tasks
                                   if open(_p(f"{served[n]}/{t}.md")).read() in (no_advice_text,
                                                                                 ovl.NO_ADVICE + "\n"))
        report["arms"][n] = {"path": served[n], "sha256": a["advice"]["sha256"], "files": len(files),
                             "no_advice": {p: none.get(p, 0) for p in parts}}
    practiced = set(learned[("goal", 1)]) | set(learned[("goal", 2)])
    report["checked"] = {"runs_per_fold": {k: len(learned[("goal", k)]) for k in (1, 2)},
                         # why the folds matter: a scored task's own trial is a practice run, in its own day's fold
                         "tasks_with_own_practice_trial": sum(t in practiced for t in tasks),
                         "ov_commits": dict(commits) if commits is not None else "not checked (no --ov-commits)"}

    # 6. the leak scan
    if tasks_dir:
        ls = _load("evals/advice/leak_scan.py", "leak_scan")
        hits = collections.Counter()
        for t in tasks:
            needles = ls.orca_strings(tasks_dir, t)
            for n in LEARNED:
                text = open(_p(f"{served[n]}/{t}.md")).read()
                for s in needles:
                    if s in text:
                        hits[n] += 1
                        bad.append(f"{n} {t}: its served file holds {s!r} from its answer")
        report["leak_scan"] = {n: hits.get(n, 0) for n in LEARNED}
    else:
        report["leak_scan"] = "not run (no --tasks-dir)"
    report["violations"] = len(bad)
    return report, bad


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--tasks-dir", help="ORCA-bench's tasks folder (each task's task.toml), for the leak scan")
    ap.add_argument("--ov-commits", help="openviking-learned's trainer log (commits.jsonl), to check its folds")
    ap.add_argument("--out", help="write the report here")
    a = ap.parse_args(argv)
    report, bad = check(a.tasks_dir and os.path.expanduser(a.tasks_dir), a.ov_commits)
    for b in bad:
        print("VIOLATION", b)
    print(json.dumps(report, indent=1))
    if a.out:
        with open(a.out, "w") as f:
            json.dump(report, f, indent=1)
            f.write("\n")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
