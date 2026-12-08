#!/usr/bin/env python3
"""Did each scored trial of a skills-curve arm print its own checkpoint's note?

    python3 orca-bench/runs/ampup-curve-1/tools/advice_printed.py <session>

For each scored row of an `ampup-{goal,nogoal}-notes-day<i>` arm, it reads the scored trial's trajectory (the attempt
with no exception.txt) and joins the terminal output the agent saw. The terminal wraps long lines and can cut a long
output, so lines are compared with all whitespace removed. For each of the goal's three checkpoints it takes the
share of the note's lines (30 characters or more) that appear in that output. A trial counts as printing its own note
when it ran get_advice, its own checkpoint's share is at least half, and no other checkpoint's share is higher. (A
note kept from one checkpoint to the next is the same text, so they tie.)
"""
import collections
import glob
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
W = re.compile(r"\s+")


def output(trajectory):
    t = json.load(open(trajectory))
    text = "".join(c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)
                   for st in t["steps"] for c in (res.get("content") for res in
                                                   (st.get("observation") or {}).get("results") or []))
    return W.sub("", text), "get_advice" in json.dumps(t["steps"])


def share(note, text):
    lines = [W.sub("", x) for x in note.splitlines() if len(x.strip()) >= 30]
    return sum(x in text for x in lines) / len(lines) if lines else float(W.sub("", note) in text)


def main(session):
    sdir = os.path.join(ROOT, "results", "orca-bench", session)
    counts = collections.Counter()
    for f in sorted(glob.glob(os.path.join(sdir, "ampup-*-notes-day*.jsonl"))):
        arm = os.path.basename(f)[:-6]
        g, d = arm.split("-")[1], int(arm[-1])
        for r in map(json.loads, open(f)):
            if r["metrics"].get("accuracy") is None:
                continue
            tr = [p for p in glob.glob(os.path.join(sdir, "trials", arm, f"run{r['run']}", f"{r['task']}-*",
                                                    "agent", "trajectory.json"))
                  if not os.path.exists(os.path.join(os.path.dirname(os.path.dirname(p)), "exception.txt"))]
            if not tr:
                counts[(arm, "no trajectory")] += 1
                continue
            text, called = output(sorted(tr)[-1])
            s = {i: share(open(os.path.join(HERE, g, f"day{i}", "notes", f"{r['task']}.md")).read(), text)
                 for i in (1, 2, 3)}
            ok = called and s[d] >= 0.5 and s[d] >= max(s.values())
            counts[(arm, "printed its own note" if ok else "did not")] += 1
    for (arm, k), n in sorted(counts.items()):
        print(f"{arm}: {n} {k}")
    return counts


if __name__ == "__main__":
    main(sys.argv[1])
