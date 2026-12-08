#!/usr/bin/env python3
"""Did each scored trial of an advice arm run get_advice and see its own task's served file?

    python3 orca-bench/runs/full-orca-1/advice_printed.py [<session>] [--json out.json]

For each scored row (accuracy, or false alarm on a control) of an arm with `advice:` (the notes, cold and
openviking-learned arms), it reads the graded trial's trajectory (the trial its grader's ref names; else the attempt
with no exception.txt, so a trial graded after the agent's one-hour timeout counts too) and joins the
terminal output the agent saw. The terminal wraps long lines, and terminus-2 shows about 10 KB of a long output (its
head and tail), so lines are compared with all whitespace removed, and a trial counts as seeing its file when it ran
get_advice and the file's first and last lines of 30 characters or more are both in that output. The share of the
file's lines it saw is reported too.
"""
import argparse
import collections
import glob
import json
import os
import re
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import specs  # noqa: E402

W = re.compile(r"\s+")


def output(trajectory):
    t = json.load(open(trajectory))
    text = "".join(c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)
                   for st in t["steps"] for c in (res.get("content") for res in
                                                   (st.get("observation") or {}).get("results") or []))
    return W.sub("", text), "get_advice" in json.dumps(t["steps"])


def seen(served, text):
    lines = [W.sub("", x) for x in served.splitlines() if len(x.strip()) >= 30] or [W.sub("", served)]
    return lines[0] in text and lines[-1] in text, sum(x in text for x in lines) / len(lines)


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("session", nargs="?", default="2026-10-22-full-orca-arms")
    ap.add_argument("--json")
    a = ap.parse_args(argv)
    sdir = os.path.join(ROOT, "results", "orca-bench", a.session)
    bench = specs.benchmark("orca-bench")
    out = {}
    for f in sorted(glob.glob(os.path.join(sdir, "*.jsonl"))):
        arm = os.path.basename(f)[:-6]
        adv = specs.arm(bench, arm).get("advice")
        if not adv:
            continue
        c, shares = collections.Counter(), []
        for r in map(json.loads, open(f)):
            if r["metrics"].get("accuracy") is None and r["metrics"].get("false_alarm") is None:
                continue
            ref = (r.get("grader") or {}).get("ref") or ""   # the graded trial: .../trials/<arm>/run<k>/<trial>/...
            m = re.search(r"(trials/[^/]+/run\d+/[^/]+)/", ref)
            tr = [os.path.join(sdir, m.group(1), "agent", "trajectory.json")] if m else []
            tr = [p for p in tr if os.path.exists(p)] or [
                p for p in glob.glob(os.path.join(sdir, "trials", arm, f"run{r['run']}", f"{r['task']}-*", "agent",
                                                  "trajectory.json"))
                if not os.path.exists(os.path.join(os.path.dirname(os.path.dirname(p)), "exception.txt"))]
            if not tr:
                c["no trajectory"] += 1
                continue
            text, called = output(sorted(tr)[-1])
            ok, share = seen(open(specs.path(f"{adv['path']}/{r['task']}.md")).read(), text)
            shares.append(share)
            c["saw its own file" if called and ok else ("ran get_advice, file not found in output" if called
                                                        else "never ran get_advice")] += 1
        out[arm] = {**c, "median_share_of_lines_seen": sorted(shares)[len(shares) // 2] if shares else None}
        print(f"{arm}: " + ", ".join(f"{n} {k}" for k, n in sorted(c.items())) +
              f"; median share of the file's lines seen {out[arm]['median_share_of_lines_seen']}")
    if a.json:
        with open(a.json, "w") as fh:
            json.dump(out, fh, indent=1)
            fh.write("\n")
    return out


if __name__ == "__main__":
    main()
