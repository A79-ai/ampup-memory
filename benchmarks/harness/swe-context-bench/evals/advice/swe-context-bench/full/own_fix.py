#!/usr/bin/env python3
"""Own fix: is any Full target served something learned from a practice run on its own fix?

SWEContextBench pairs each target with related past cases, and 137 of Full's 357 targets (32 of Lite's 99) were fixed
by the very pull request a historical task is named after (`django__django-32450`, ticket 32450, was fixed by PR
14016, which is the historical task `django__django-14016`; repositories compared case-insensitively). That historical
task is a different id but the same fix, and for some targets the same issue word for word. Every learned memory here
learned from Haiku's practice runs on all 1,006 historical tasks, so a target can be served what was learned from the
practice run on its own fix. Checked three ways:

1. **Verbatim:** no served file holds an added line of its target's reference `patch` or `test_patch` (the leak scan's
   rule is over 20 characters; here also 12 to 20, for information).
2. **Provenance, openviking-learned:** each experience OpenViking distilled names the practice run(s) it came from
   (the trained build's session `memory_diff.json`, and a case's "Linked Experiences"); a served experience learned
   from the target's same-PR task is learned from its own fix.
3. **Provenance, AmpUp notes:** a note is learned from the practice runs assigned to its situation (the learned
   store's `advice/map` `assign`); the check counts the targets whose served note's situation holds the same-PR run.

    python3 evals/advice/swe-context-bench/full/own_fix.py sources --ws <trained ws> --goal-url URL --nogoal-url URL
    python3 evals/advice/swe-context-bench/full/own_fix.py check --cases '<vendor>/cases/SWEContextBench Full'

`sources` writes own-fix-sources.json (from the restored builds: openviking-learned ws-6b66c038 and the two learned
fold stores); `check` writes own-fix.json.
"""
import argparse
import collections
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SWE = os.path.dirname(HERE)
ROOT = os.path.abspath(os.path.join(SWE, "..", "..", ".."))
DATA = os.path.join(ROOT, "swe-context-bench", "data", "full")
SOURCES = os.path.join(HERE, "own-fix-sources.json")
REPORT = os.path.join(HERE, "own-fix.json")
NO_ADVICE = "No advice for this kind of question."
FOLDERS = {"goal-1-notes": "goal-1", "nogoal-1-notes": "nogoal-1", "openviking-learned": "openviking-learned"}


def ids(name):
    return [l.strip() for l in open(os.path.join(DATA, name)) if l.strip()]


SAME_ISSUE = 0.7   # issue-word Jaccard at or over which the same-PR historical task is the same issue


def sets(pull_numbers=None):
    """The analysis split, from the repo's data alone: every Full target's repository and issue (data/full/
    tasks.jsonl), the historical tasks (history_tasks.jsonl) and each target's fixing PR as upstream's case gives it
    (own-fix.json `pull_numbers`). {"all", "same_pr" (target -> historical task), "without_same_pr", "same_issue"}."""
    if pull_numbers is None:
        pull_numbers = json.load(open(REPORT))["pull_numbers"]
    hist = {}
    for l in open(os.path.join(DATA, "history_tasks.jsonl")):
        r = json.loads(l)
        hist[r["instance_id"]] = r["problem_statement"]
    lower = {h.lower(): h for h in hist}
    tasks = {}
    for l in open(os.path.join(DATA, "tasks.jsonl")):
        r = json.loads(l)
        tasks[r["instance_id"]] = r
    full = ids("full_ids.txt")
    pairs = {}
    for t in full:
        owner, name = tasks[t]["repo"].split("/")
        h = lower.get(f"{owner}__{name}-{pull_numbers[t]}".lower())
        if h:
            pairs[t] = h
    same_issue = {t for t, h in pairs.items() if jaccard(tasks[t]["problem_statement"], hist[h]) >= SAME_ISSUE}
    return {"all": sorted(full), "same_pr": dict(sorted(pairs.items())),
            "without_same_pr": sorted(set(full) - set(pairs)), "same_issue": sorted(same_issue)}


def same_pr(cases):
    """{target: the historical task named after the pull request that fixed it}."""
    hist = {h.lower(): h for h in ids("history_ids.txt")}
    out = {}
    for t in ids("full_ids.txt"):
        c = json.load(open(os.path.join(cases, f"{t}.json")))
        owner, name = c["repo"].split("/")
        h = hist.get(f"{owner}__{name}-{c['pull_number']}".lower())
        if h:
            out[t] = h
    return out


def ov_sources(ws):
    """{experience file: [practice tasks it was written or updated from]}, from the trained workspace."""
    base = os.path.join(ws, "viking", "default", "user", "swe-practice")
    out = collections.defaultdict(set)
    sessions = os.path.join(base, "sessions")
    for s in os.listdir(sessions):
        task = re.sub(r"^.*_e\d+_t\d+_", "", s)
        for root, _, files in os.walk(os.path.join(sessions, s)):
            if "memory_diff.json" in files:
                d = json.load(open(os.path.join(root, "memory_diff.json")))
                for items in (d.get("operations") or {}).values():
                    for it in items:
                        u = it.get("uri", "")
                        if "/memories/experiences/" in u:
                            out[u.rsplit("/", 1)[1]].add(task)
    cases = os.path.join(base, "memories", "cases")
    for f in os.listdir(cases):   # a case's Linked Experiences (covers an experience no diff names)
        text = open(os.path.join(cases, f)).read()
        for name in re.findall(r"\(\.\./experiences/([^)]+\.md)\)", text):
            out[name].add(f[:-3])
    every = {n for n in os.listdir(os.path.join(base, "memories", "experiences")) if n.endswith(".md")}
    for n in sorted(every - set(out)):   # a sibling no run names (`<name>_check.md`, a placeholder): its stem's runs
        for g, tasks in list(out.items()):
            if n.startswith(g[:-3] + "_"):
                out[n] |= tasks
    missing = sorted(every - set(out))
    if missing:
        raise SystemExit(f"experiences with no practice run: {missing[:5]}")
    return {k: sorted(v) for k, v in sorted(out.items()) if k in every}


def note_sources(url, goal):
    """{situation key: [practice tasks assigned to it]}, from a learned store's advice map."""
    sys.path.insert(0, os.path.dirname(SWE))
    import route_repair as RR
    m = json.loads(RR.Memstore(url).doc(RR.PREFIX + "map"))
    run_task = {}
    for l in open(os.path.join(SWE, goal, "runs", "fold1.jsonl")):
        if l.strip():
            r = json.loads(l)
            run_task[r["run_id"]] = r["task"]
    out = collections.defaultdict(set)
    for rid, (c, s) in m["assign"].items():
        out[RR.key(c, s)].add(run_task[rid])
    if sum(len(v) for v in out.values()) != len(run_task):
        raise SystemExit(f"{goal}: the map doesn't assign each practice run once")
    return {k: sorted(v) for k, v in sorted(out.items())}


def added(patch, lo):
    out = set()
    for line in (patch or "").splitlines():
        if line.startswith("+") and not line.startswith("+++"):
            s = line[1:].strip()
            if len(s) >= lo and len(re.findall(r"[A-Za-z]", s)) >= 6:
                out.add(s)
    return out


def jaccard(a, b):
    w = lambda s: set(re.findall(r"[a-z_][a-z0-9_]{2,}", s.lower()))
    a, b = w(a), w(b)
    return len(a & b) / max(1, len(a | b))


def served(folder, t):
    return open(os.path.join(HERE, folder, "served", f"{t}.md")).read()


def exposed(folder, t, h, src):
    """What `folder` serves target t that was learned from the practice run on h: experiences, or the note's
    situation."""
    text = served(folder, t)
    if text.strip() == NO_ADVICE:
        return []
    if folder == "openviking-learned":
        return [e for e in re.findall(r"^# Experience: (\S+)$", text, re.M) if h in src["openviking-learned"][e + ".md"]]
    m = re.match(r"Situation: `([^`]*)`", text)
    key = m.group(1) if m else None
    return [key] if key and h in src[FOLDERS[folder]].get(key, []) else []


def check(cases):
    src = json.load(open(SOURCES))
    full, lite = ids("full_ids.txt"), set(ids("lite_ids.txt"))
    pairs = same_pr(cases)
    hist = {}
    for l in open(os.path.join(DATA, "history_tasks.jsonl")):
        r = json.loads(l)
        hist[r["instance_id"]] = r["problem_statement"]
    case = {t: json.load(open(os.path.join(cases, f"{t}.json"))) for t in full}
    sim = {t: round(jaccard(case[t]["problem_statement"], hist[h]), 3) for t, h in pairs.items()}
    pulls = {t: str(case[t]["pull_number"]) for t in full}
    split = sets(pulls)
    if split["same_pr"] != pairs:
        raise SystemExit("the split from the repo's data isn't the one from upstream's cases")
    out = {"targets": len(full), "pull_numbers": pulls,
           "split": {"same_pr": len(pairs), "without_same_pr": len(split["without_same_pr"]),
                     "same_issue": len(split["same_issue"]), "lite_same_pr": sum(t in lite for t in pairs),
                     "lite_without_same_pr": sum(t in lite for t in split["without_same_pr"]),
                     "same_issue_rule": f"issue-word Jaccard >= {SAME_ISSUE}", "same_issue_targets": split["same_issue"]},
           "same_pr": {"all": len(pairs), "lite": sum(t in lite for t in pairs),
                       "rest": sum(t not in lite for t in pairs),
                       "same_issue_text": sum(s >= SAME_ISSUE for s in sim.values()),
                       "pairs": {t: {"historical": h, "issue_word_jaccard": sim[t]} for t, h in sorted(pairs.items())}},
           "without_same_pr": sorted(set(full) - set(pairs)),
           "folders": {}}
    for folder in FOLDERS:
        verb = collections.defaultdict(list)
        exp = {"lite": {}, "rest": {}}
        advised = {"lite": 0, "rest": 0}
        for t in full:
            text = served(folder, t)
            grp = "same_pr" if t in pairs else "other"
            for kind in ("patch", "test_patch"):
                for s in sorted(added(case[t][kind], 12)):
                    if s in text:
                        verb[f"{grp}:{'over_20' if len(s) > 20 else '12_to_20'}"].append([t, kind, s[:80]])
            if t in pairs:
                part = "lite" if t in lite else "rest"
                advised[part] += text.strip() != NO_ADVICE
                e = exposed(folder, t, pairs[t], src)
                if e:
                    exp[part][t] = e
        out["folders"][folder] = {
            "verbatim": {k: v for k, v in sorted(verb.items())},
            "verbatim_over_20": sum(len(v) for k, v in verb.items() if k.endswith("over_20")),
            "same_pr_targets_advised": advised,
            "learned_from_own_fix": {k: len(v) for k, v in exp.items()},
            "learned_from_own_fix_targets": {**exp["lite"], **exp["rest"]}}
    out["rule"] = ("own fix: a target's same-PR historical task is its own fix under another id; nothing learned from "
                   "the practice run on it may be served to the target (openviking-learned: no experience whose "
                   "practice runs include it). AmpUp's notes are each learned from every run of their situation, "
                   "so they are reported, not excluded (README.md, Cross-fit).")
    with open(REPORT, "w") as f:
        json.dump(out, f, indent=1)
        f.write("\n")
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("sources")
    s.add_argument("--ws", required=True, help="the restored openviking-learned workspace (<work>/ws)")
    s.add_argument("--goal-url", required=True, help="memstore serving goal-1's learned fold store")
    s.add_argument("--nogoal-url", required=True, help="memstore serving nogoal-1's learned fold store")
    c = sub.add_parser("check")
    c.add_argument("--cases", required=True, help="upstream SWEContextBench's cases/SWEContextBench Full")
    a = ap.parse_args(argv)
    if a.cmd == "sources":
        out = {"openviking-learned": ov_sources(a.ws), "goal-1": note_sources(a.goal_url, "goal-1"),
               "nogoal-1": note_sources(a.nogoal_url, "nogoal-1"),
               "from": {"openviking-learned": "build swe-context-bench/openviking-learned (ws-6b66c038): sessions' "
                                             "memory_diff.json and cases' Linked Experiences",
                        "goal-1": "goal-1 swe-context.fold1.tgz (c964a770): advice/map assign + runs/fold1.jsonl",
                        "nogoal-1": "nogoal-1 swe-context.fold1.tgz (96371bf8): advice/map assign + runs/fold1.jsonl"}}
        with open(SOURCES, "w") as f:
            json.dump(out, f, indent=1)
            f.write("\n")
        print({k: len(v) for k, v in out.items()})
        return 0
    out = check(a.cases)
    print(json.dumps({k: v for k, v in out["split"].items() if k != "same_issue_targets"}))
    for k, v in out["folders"].items():
        print(k, json.dumps({x: y for x, y in v.items() if x not in ("verbatim", "learned_from_own_fix_targets")}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
