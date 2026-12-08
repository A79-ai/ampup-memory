#!/usr/bin/env python3
r"""Split an AmpUp arm's pinned served advice into a notes-only folder and a procedures-only folder (goal-debug E2):
no compile, no learning, no routing, no model call. Each target keeps its routed situation; only what it is served of
it changes.

    python3 evals/advice/swe-context-bench/split_served.py --source served-repaired evals/advice/swe-context-bench/goal-1
    # writes goal-1-notes/served/ and goal-1-procs/served/ from goal-1/served-repaired/, each with its split.json

A served file is what memstore's POST /advice answered: `Situation: <key>`, a blank line, a preface naming what
follows, a blank line, then the learned note (`# Advice: …`) and/or the linked procedures (each `## Procedure: …`), or
the no-advice answer alone. memstore writes one of three prefaces, by what it serves (PREFACE). The rule, mechanical:

- **notes:** the Situation line, memstore's note-only preface, and the note: the text before the first
  `\n## Procedure:`, byte for byte. A file with no note gets the no-advice answer.
- **procedures:** the Situation line, memstore's procedures-only preface, and every procedure section from the first
  `## Procedure:` to the end, byte for byte. A file with no procedure gets the no-advice answer.

So a split file is exactly what memstore itself serves for a situation that has only a note, or only procedures. The
note's own text is never edited, so a note that names a procedure it was learned beside still names it.
"""
import argparse
import hashlib
import json
import os
import re
import sys

NO_ADVICE = "No advice for this kind of question.\n"
PREFACE = {
    (True, True): "Below are the lessons learned from this organization's past runs of this kind of task, then the "
                  "procedure compiled from its documents. Follow them unless the data contradicts them.",
    (True, False): "Below are the lessons learned from this organization's past runs of this kind of task. Follow them "
                   "unless the data contradicts them.",
    (False, True): "Below is the procedure compiled from this organization's documents for this kind of task. Follow "
                   "it unless the data contradicts it.",
}
PROCEDURE = re.compile(r"^## Procedure:", re.M)


def parse(text):
    """(situation line, note or None, procedures or None) of a served file; (None, None, None) for no advice."""
    if text == NO_ADVICE:
        return None, None, None
    situation, blank, preface, blank2, body = text.split("\n", 4)
    if not situation.startswith("Situation: `") or blank or blank2:
        raise ValueError(f"not a served advice file: {text[:80]!r}")
    m = PROCEDURE.search(body)
    note = (body[:m.start()] if m else body).removesuffix("\n").removesuffix("\n") or None
    procs = body[m.start():] if m else None
    if preface != PREFACE.get((note is not None, procs is not None)):
        raise ValueError(f"preface doesn't match what follows it: {preface!r}")
    if note is not None and not note.startswith("# Advice:"):
        raise ValueError(f"a note starts {note[:40]!r}")
    if procs is not None and not procs.endswith("\n"):
        raise ValueError("procedures don't end with a newline")
    # the parse is exact: the pieces put back together are the file
    joined = f"{situation}\n\n{preface}\n\n" + "\n\n".join(x.removesuffix("\n") for x in (note, procs) if x) + "\n"
    if joined != text:
        raise ValueError("the pieces don't reassemble the file")
    return situation, note, procs


def notes_only(text):
    situation, note, _ = parse(text)
    return f"{situation}\n\n{PREFACE[(True, False)]}\n\n{note}\n" if note else NO_ADVICE


def procedures_only(text):
    situation, _, procs = parse(text)
    return f"{situation}\n\n{PREFACE[(False, True)]}\n\n{procs}" if procs else NO_ADVICE


SPLITS = {"notes": notes_only, "procs": procedures_only}


def content_hash(folder):
    """evals.specs.content_hash, without importing the evals package (run from anywhere)."""
    sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".."))
    from evals import specs
    return specs.content_hash(folder)


def split(arm_dir, source="served"):
    """`<arm_dir>/<source>` split into `<arm_dir>-notes/served` and `<arm_dir>-procs/served`."""
    arm_dir = os.path.abspath(arm_dir.rstrip("/"))
    served = os.path.join(arm_dir, source)
    files = sorted(f for f in os.listdir(served) if f.endswith(".md"))
    out = {}
    for kind, fn in SPLITS.items():
        dest = f"{arm_dir}-{kind}"
        os.makedirs(os.path.join(dest, "served"), exist_ok=True)
        counts = {"files": 0, "no_advice": 0, "from_no_advice": 0}
        for f in files:
            text = open(os.path.join(served, f)).read()
            got = fn(text)
            counts["files"] += 1
            counts["no_advice"] += got == NO_ADVICE
            counts["from_no_advice"] += text == NO_ADVICE
            with open(os.path.join(dest, "served", f), "w") as w:
                w.write(got)
        meta = {"from": os.path.relpath(served, os.path.dirname(arm_dir)), "from_sha256": content_hash(served),
                "split": kind, "rule": (__doc__.split("The rule, mechanical:")[1].split("So a split")[0]).strip(),
                "script": "evals/advice/swe-context-bench/split_served.py",
                "script_sha256": hashlib.sha256(open(os.path.abspath(__file__), "rb").read()).hexdigest(),
                **counts, "sha256": content_hash(os.path.join(dest, "served"))}
        with open(os.path.join(dest, "split.json"), "w") as w:
            json.dump(meta, w, indent=1)
            w.write("\n")
        out[kind] = meta
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("arm_dirs", nargs="+")
    ap.add_argument("--source", default="served", help="the arm's served folder to split (served-repaired: the "
                                                         "router's shortened keys repaired, evals/advice/route_repair.py)")
    a = ap.parse_args()
    for d in a.arm_dirs:
        for kind, meta in split(d, a.source).items():
            print(f"{d}-{kind}: {meta['files']} files, {meta['no_advice']} no advice "
                  f"({meta['from_no_advice']} already), sha256 {meta['sha256']}")


if __name__ == "__main__":
    main()
