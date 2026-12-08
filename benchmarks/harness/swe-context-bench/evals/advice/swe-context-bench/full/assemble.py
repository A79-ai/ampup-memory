#!/usr/bin/env python3
"""SWE-ContextBench Full: the three advice arms' served folders (one file per Full target) and their checks.

Each folder is the Lite mini's pinned folder, byte for byte, for Lite's 99 targets, plus the 258 targets outside Lite,
made the same way from the same learned memory:

| Folder (full/…)                 | Lite's 99 from (pinned in the mini's arm)  | The other 258 from                               |
|---------------------------------|--------------------------------------------|--------------------------------------------------|
| goal-1-notes/served             | ../goal-1-notes/served (fd3ebdf4…)         | goal-1/served-routed: route_full.py, leak-scanned |
|                                 |                                            | with --fix, then cut to the note (notes_only)     |
| nogoal-1-notes/served           | ../nogoal-1-notes/served (47a68bc9…)       | nogoal-1/served-routed, the same                  |
| openviking-learned/served       | ../openviking-learned/served (97b807b1…)   | openviking-learned/served-rendered (render --full)|

Each final folder is leak-scanned again (its leak-scan.json, --fix; Lite's files must come out unchanged), and
crossfit.json records the cross-fit checks (README.md): no target is a practice task or in any learned memory's runs,
no served file holds its target's id, PR or issue number or a line of its reference patch or test patch, and, for
information, how often a served file cites the historical case whose PR fixed its target or names one of the
target's FAIL_TO_PASS tests.

    python3 evals/advice/swe-context-bench/full/assemble.py --cases '<vendor>/cases/SWEContextBench Full'
"""
import argparse
import ast
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SWE = os.path.dirname(HERE)
ROOT = os.path.abspath(os.path.join(SWE, "..", "..", ".."))
sys.path.insert(0, SWE)
sys.path.insert(0, ROOT)
import split_served as S  # noqa: E402
from evals import specs  # noqa: E402

DATA = os.path.join(ROOT, "swe-context-bench", "data", "full")
ARMS = {   # final folder -> (the mini's arm whose pinned folder gives Lite's 99, folder of the other 258, cut)
    "goal-1-notes": ("ampup-goal-notes", "goal-1/served-routed", S.notes_only),
    "nogoal-1-notes": ("ampup-nogoal-notes", "nogoal-1/served-routed", S.notes_only),
    "openviking-learned": ("openviking-learned", "openviking-learned/served-rendered", None),
}
CASE_ID = re.compile(r"(?:swe-context:)?([\w.-]+__[\w.-]+-\d+)")


def ids(name):
    return [l.strip() for l in open(os.path.join(DATA, name)) if l.strip()]


def files(d):
    return {f[:-3]: open(os.path.join(d, f)).read() for f in sorted(os.listdir(d)) if f.endswith(".md")}


def leak_scan(served, cases, fix=True):
    cmd = [sys.executable, os.path.join(SWE, "leak_scan.py"), served, "--cases", cases] + (["--fix"] if fix else [])
    subprocess.run(cmd, check=True)
    return json.load(open(os.path.join(os.path.dirname(served), "leak-scan.json")))


def mini_folder(arm):
    a = specs.arm(specs.benchmark("swe-context-bench"), arm)
    path, pin = a["advice"]["path"], a["advice"]["sha256"]
    if specs.content_hash(path) != pin:
        raise SystemExit(f"{path} isn't the folder the mini's {arm} pinned")
    return os.path.join(ROOT, path), pin


def assemble(name, cases):
    arm, rest_dir, cut = ARMS[name]
    lite, full = set(ids("lite_ids.txt")), ids("full_ids.txt")
    lite_dir, lite_pin = mini_folder(arm)
    rest_dir = os.path.join(HERE, rest_dir)
    rest_scan = None
    if cut:   # the full answers are leak-scanned as the mini's were, before the note is cut out of them
        rest_scan = {k: v for k, v in leak_scan(rest_dir, cases).items() if k != "allowed"}
    lite_files, rest_files = files(lite_dir), files(rest_dir)
    if set(lite_files) != lite or set(rest_files) != set(full) - lite:
        raise SystemExit(f"{name}: the sources don't hold Lite's 99 and the other 258 targets")
    out = os.path.join(HERE, name, "served")
    if os.path.isdir(out):
        shutil.rmtree(out)
    os.makedirs(out)
    for t in full:
        text = lite_files[t] if t in lite else (cut(rest_files[t]) if cut else rest_files[t])
        with open(os.path.join(out, f"{t}.md"), "w") as f:
            f.write(text)
    scan = leak_scan(out, cases)
    after = files(out)
    if any(after[t] != lite_files[t] for t in lite):
        raise SystemExit(f"{name}: the leak scan changed a Lite file")
    no = S.NO_ADVICE
    meta = {"lite_from": os.path.relpath(lite_dir, ROOT), "lite_sha256": lite_pin, "lite_files": len(lite),
            "rest_from": os.path.relpath(rest_dir, ROOT), "rest_from_sha256": specs.content_hash(os.path.relpath(rest_dir, ROOT)),
            "rest_files": len(full) - len(lite),
            "rest_cut": "split_served.notes_only (the Situation line, memstore's note-only preface, the note)" if cut else None,
            "rest_leak_scan": rest_scan,
            "files": len(after), "no_advice": sum(v == no for v in after.values()),
            "no_advice_lite": sum(after[t] == no for t in lite),
            "no_advice_rest": sum(after[t] == no for t in after if t not in lite),
            "leak_scan_hits": scan["with_hits"],
            "sha256": specs.content_hash(os.path.relpath(out, ROOT))}
    with open(os.path.join(HERE, name, "assembly.json"), "w") as f:
        json.dump(meta, f, indent=1)
        f.write("\n")
    return meta


def test_names(case):
    """The target's FAIL_TO_PASS tests by their last name (`test_combine_and_empty`), names of 8+ characters."""
    raw = case.get("FAIL_TO_PASS") or "[]"
    try:
        tests = ast.literal_eval(raw) if isinstance(raw, str) else raw
    except (ValueError, SyntaxError):
        tests = []
    out = set()
    for t in tests:
        t = str(t).split(" (")[0].split("::")[-1].split("[")[0].strip().rstrip("()")
        t = re.split(r"[ /.]", t)[-1] if re.search(r"[ /]", t) else t
        if len(t) >= 8 and re.search(r"[A-Za-z]", t):
            out.add(t)
    return out


def crossfit(cases):
    full, lite = ids("full_ids.txt"), set(ids("lite_ids.txt"))
    history = set(ids("history_ids.txt"))
    runs = {}
    for g in ("goal-1", "nogoal-1"):
        runs[g] = [json.loads(l)["task"] for l in open(os.path.join(SWE, g, "runs", "fold1.jsonl")) if l.strip()]
    out = {"targets": len(full), "history": len(history), "history_and_targets": sorted(history & set(full)),
           "practice_runs": {g: {"runs": len(r), "tasks": len(set(r)), "targets_among_them": sorted(set(r) & set(full)),
                                 "all_historical": set(r) <= history} for g, r in runs.items()},
           "openviking_learned_trained_on": "evals/advice/swe-context-bench/goal-1/runs/fold1.jsonl (its build spec)",
           "same_runs_goal_nogoal": sorted(runs["goal-1"]) == sorted(runs["nogoal-1"])}
    same_pr, f2p = {}, {}
    lower = {h.lower(): h for h in history}   # repositories compared case-insensitively (own_fix.py)
    for t in full:
        c = json.load(open(os.path.join(cases, f"{t}.json")))
        owner, name = c["repo"].split("/")
        h = lower.get(f"{owner}__{name}-{c['pull_number']}".lower())
        if h:
            same_pr[t] = h
        f2p[t] = test_names(c)
    out["targets_fixed_by_a_historical_cases_pr"] = {"all": len(same_pr), "lite": sum(t in lite for t in same_pr),
                                                     "rest": sum(t not in lite for t in same_pr)}
    arms = {}
    for name in ARMS:
        served = files(os.path.join(HERE, name, "served"))
        cites, names = {"lite": [], "rest": []}, {"lite": [], "rest": []}
        for t, text in served.items():
            part = "lite" if t in lite else "rest"
            if t in same_pr and same_pr[t] in {m.group(1) for m in CASE_ID.finditer(text)}:
                cites[part].append(t)
            hit = sorted(n for n in f2p[t] if re.search(rf"\b{re.escape(n)}\b", text))
            if hit:
                names[part].append({"task": t, "tests": hit})
        scan = json.load(open(os.path.join(HERE, name, "leak-scan.json")))
        arms[name] = {"files": len(served), "leak_scan_hits": scan["with_hits"],
                      "cite_the_historical_case_of_their_fixing_pr": {k: len(v) for k, v in cites.items()},
                      "name_a_fail_to_pass_test_of_their_target": {k: len(v) for k, v in names.items()},
                      "naming": names}
    out["arms"] = arms
    out["rule"] = ("own runs: no target is a historical (practice) task, and every learned memory learned only from "
                   "the 1,006 historical tasks' runs; own fix: no served file holds its target's id, issue or PR "
                   "number (outside a cited historical case id) or an added line over 20 characters of its "
                   "reference patch or test patch (leak_scan.py, the mini's rule). The same-PR and FAIL_TO_PASS "
                   "counts are for information: SWEContextBench pairs targets with related past cases by design; "
                   "own-fix.json checks what each arm serves the same-PR targets (own_fix.py).")
    with open(os.path.join(HERE, "crossfit.json"), "w") as f:
        json.dump(out, f, indent=1)
        f.write("\n")
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--cases", required=True, help="upstream SWEContextBench's cases/SWEContextBench Full")
    ap.add_argument("--only", choices=sorted(ARMS))
    a = ap.parse_args(argv)
    for name in [a.only] if a.only else ARMS:
        meta = assemble(name, a.cases)
        print(f"{name}: {meta['files']} files ({meta['no_advice']} no advice: {meta['no_advice_lite']} Lite, "
              f"{meta['no_advice_rest']} other), leak-scan hits {meta['leak_scan_hits']}, sha256 {meta['sha256']}")
    if not a.only:
        cf = crossfit(a.cases)
        print(json.dumps({k: v for k, v in cf.items() if k != "arms"}))
        for k, v in cf["arms"].items():
            print(k, json.dumps({x: y for x, y in v.items() if x != "naming"}))


if __name__ == "__main__":
    sys.exit(main())
