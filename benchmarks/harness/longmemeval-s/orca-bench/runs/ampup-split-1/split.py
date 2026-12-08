#!/usr/bin/env python3
"""Split an AmpUp arm's pinned served advice into a notes-only and a procedures-only folder (goal-debug E1+E2).

    python3 orca-bench/runs/ampup-split-1/split.py orca-bench/runs/ampup-goal-1/served orca-bench/runs/ampup-split-1/goal
    python3 orca-bench/runs/ampup-split-1/split.py orca-bench/runs/ampup-nogoal-1/served orca-bench/runs/ampup-split-1/nogoal

writes <out>-notes/<task>.md and <out>-procs/<task>.md for every <task>.md of the served folder. No model call, no
new routing: each file is cut from the task's own served file, which is what memstore d449757's get_advice printed:

    Situation: `<key>`                       (server/mod.rs)
    <one line on what follows>               (advice.rs compose(): one of the three INTRO lines below)
    <the note>                               (if the situation has one; it starts `# Advice:`)
    ## Procedure: ...                         (each linked AIP procedure, then maybe a line naming other procedures)

The rule:
- **notes:** the text before the first `\\n## Procedure:`, with the line on what follows replaced by the line memstore
  prints for a note with no procedures (INTRO[NOTE]). A file with no note gets memstore's no-advice answer.
- **procs:** the `Situation:` line, the line memstore prints for procedures with no note (INTRO[PROCS]), and the text
  from the first `## Procedure:` to the end (the procedures, and the line naming other procedures if there is one).
  A file with no procedure gets the no-advice answer.
- A no-advice file stays the no-advice answer in both.

So each half reads exactly as memstore would print that half alone, and nothing is added: the note and the
procedures are the served bytes, and putting the halves back together gives the served file again (checked for
every file). Prints a summary; exits 1 if a file doesn't have the shape above.
"""
import argparse
import json
import os
import sys

NO_ADVICE = "No advice for this kind of question.\n"
BOTH, NOTE, PROCS = "both", "note", "procs"
INTRO = {   # the AmpUp Memory engine at d449757 (then private), src/advice.rs compose(), Format::Notes
    BOTH: "Below are the lessons learned from this organization's past runs of this kind of task, then the procedure "
          "compiled from its documents. Follow them unless the data contradicts them.",
    NOTE: "Below are the lessons learned from this organization's past runs of this kind of task. Follow them unless "
          "the data contradicts them.",
    PROCS: "Below is the procedure compiled from this organization's documents for this kind of task. Follow it unless "
           "the data contradicts it.",
}
CUT = "\n## Procedure:"


def split(text):
    """(notes, procs, parts) for one served file: the two halves' texts, and {situation, note, procs} as cut."""
    if text == NO_ADVICE:
        return NO_ADVICE, NO_ADVICE, {"situation": None, "note": "", "procs": ""}
    head, _, rest = text.partition("\n\n")
    if not (head.startswith("Situation: `") and head.endswith("`") and "\n" not in head):
        raise ValueError(f"no Situation line: {head[:80]!r}")
    intro = next((k for k in (BOTH, PROCS) if rest.startswith(INTRO[k] + "\n\n")), None)
    if not intro:
        raise ValueError(f"not a line get_advice prints: {rest[:120]!r}")
    i = text.find(CUT)
    before, after = (text, "") if i < 0 else (text[:i], text[i + 1:])
    note = before[len(head) + 2 + len(INTRO[intro]):].strip()
    procs = after.strip()
    if intro == PROCS and note:
        raise ValueError("text between the procedures-only line and the first procedure")
    if intro == BOTH and not note:
        raise ValueError("a note-and-procedures line with no note")
    whole = f"{head}\n\n{INTRO[intro]}\n\n" + "\n\n".join(p for p in (note, procs) if p) + "\n"
    if whole != text:
        raise ValueError("the halves don't give the served file back")
    notes_text = f"{head}\n\n{INTRO[NOTE]}\n\n{note}\n" if note else NO_ADVICE
    procs_text = f"{head}\n\n{INTRO[PROCS]}\n\n{procs}\n" if procs else NO_ADVICE
    return notes_text, procs_text, {"situation": head[len("Situation: `"):-1], "note": note, "procs": procs}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("served", help="the pinned served folder: <task>.md, as get_advice printed it")
    ap.add_argument("out", help="prefix of the two folders written: <out>-notes and <out>-procs")
    a = ap.parse_args(argv)
    names = sorted(f for f in os.listdir(a.served) if f.endswith(".md"))
    dirs = {k: f"{a.out}-{k}" for k in ("notes", "procs")}
    for d in dirs.values():
        os.makedirs(d, exist_ok=True)
        stale = set(os.listdir(d)) - set(names)
        if stale:
            raise SystemExit(f"{d} has files the served folder doesn't: {sorted(stale)[:3]}")
    counts = {"files": 0, "notes": 0, "procs": 0, "both": 0, "no_advice": {"notes": 0, "procs": 0}}
    bad = []
    for n in names:
        text = open(os.path.join(a.served, n)).read()
        try:
            notes, procs, parts = split(text)
        except ValueError as e:
            bad.append(f"{n}: {e}")
            continue
        counts["files"] += 1
        counts["notes"] += bool(parts["note"])
        counts["procs"] += bool(parts["procs"])
        counts["both"] += bool(parts["note"] and parts["procs"])
        for k, t in (("notes", notes), ("procs", procs)):
            counts["no_advice"][k] += t == NO_ADVICE
            with open(os.path.join(dirs[k], n), "w") as f:
                f.write(t)
    for b in bad:
        print(b, file=sys.stderr)
    print(json.dumps({"served": a.served, **{f"{k}_dir": d for k, d in dirs.items()}, **counts}))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
