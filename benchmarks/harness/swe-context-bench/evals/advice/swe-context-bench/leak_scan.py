#!/usr/bin/env python3
"""The leak scan of an AmpUp arm's served advice, before its sha256 is pinned (evals/advice/swe-context-bench/README.md).

No served file may hold its target's answer: the target's id, its issue or pull-request number (as `#N`, `issues/N`,
`pull/N`, `PR N`, `issue N` or `<repo>-N`), or any added line of its reference `patch` or `test_patch` longer than 20
characters. The reference cases are read here alone, from upstream SWEContextBench's `cases/SWEContextBench Full/`.
Hits are written to <served>/../leak-scan.json; with --fix each file with a hit is replaced by the no-advice answer
(what get_advice says when no note fits), so every target still has its file.

    python3 evals/advice/swe-context-bench/leak_scan.py <arm dir>/served --cases '<vendor>/cases/SWEContextBench Full' [--fix]
"""
import argparse
import ast
import json
import os
import re
import sys

NO_ADVICE = "No advice for this kind of question."
MIN_LINE = 20


def _numbers(case):
    out = {str(case.get("pull_number") or "").strip()}
    raw = case.get("issue_numbers") or []
    if isinstance(raw, str):
        try:
            raw = ast.literal_eval(raw)
        except (ValueError, SyntaxError):
            raw = re.findall(r"\d+", raw)
    out |= {str(n).strip() for n in raw}
    return sorted(n for n in out if n.isdigit())


def _added(patch):
    return {line[1:].strip() for line in (patch or "").splitlines()
            if line.startswith("+") and not line.startswith("+++") and len(line[1:].strip()) > MIN_LINE}


HISTORY = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "swe-context-bench", "data",
                       "full", "history_ids.txt")
CASE_ID = re.compile(r"(?:swe-context:)?[\w.-]+__[\w.-]+-\d+")


def _history():
    with open(HISTORY) as f:
        return {l.strip() for l in f if l.strip()}


def cited(text, history):
    """`text` without the historical case ids it cites (`swe-context:<id>`, or the bare id): those cases are the
    memory itself, which every memory arm searches, so a target's number inside one says nothing about the target.
    SWEContextBench pairs each target with related past cases, and a target's fixing PR can be a past case's id."""
    return CASE_ID.sub(lambda m: "<case>" if m.group(0).removeprefix("swe-context:") in history else m.group(0), text)


def hits(task, text, case, history=None):
    out = []
    if task.lower() in text.lower():
        out.append(f"its id {task}")
    repo = case["repo"].split("/")[-1]
    bare = cited(text, _history() if history is None else history)
    for n in _numbers(case):
        pat = rf"(#|issues?/|pull/|\bPR\s*#?|\bissue\s*#?|{re.escape(repo)}[-_]){n}\b"
        if re.search(pat, bare, re.I):
            out.append(f"its issue or PR number {n}")
    allowed = [n for n in _numbers(case) if n in text and n not in bare]
    if allowed:
        out_allowed = f"cites historical case(s) numbered {', '.join(allowed)} (allowed: the memory's own cases)"
        hits.allowed.setdefault(task, []).append(out_allowed)
    for kind in ("patch", "test_patch"):
        for line in sorted(_added(case.get(kind))):
            if line in text:
                out.append(f"a line of its {kind}: {line[:80]}")
    return out


hits.allowed = {}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("served")
    ap.add_argument("--cases", required=True)
    ap.add_argument("--fix", action="store_true")
    a = ap.parse_args()
    found, n = {}, 0
    for f in sorted(os.listdir(a.served)):
        if not f.endswith(".md"):
            continue
        task, n = f[:-3], n + 1
        case = json.load(open(os.path.join(a.cases, f"{task}.json")))
        text = open(os.path.join(a.served, f)).read()
        h = hits(task, text, case)
        if h:
            found[task] = h
            if a.fix:
                with open(os.path.join(a.served, f), "w") as out:
                    out.write(NO_ADVICE + "\n")
    report = {"files": n, "with_hits": len(found), "fixed": bool(a.fix), "hits": found,
              "allowed": hits.allowed,
              "rule": "a target's id, its issue or PR number outside a cited historical case id, or an added line of "
                      "its patch or test_patch over 20 characters"}
    with open(os.path.join(os.path.dirname(os.path.abspath(a.served)), "leak-scan.json"), "w") as out:
        json.dump(report, out, indent=1)
        out.write("\n")
    print(f"{n} served files, {len(found)} with a hit" + (" (replaced by the no-advice answer)" if a.fix and found else ""))
    for t, h in found.items():
        print(f"  {t}: {'; '.join(h)}")
    for t, h in hits.allowed.items():
        print(f"  {t}: {'; '.join(h)}")
    return 1 if found and not a.fix else 0


if __name__ == "__main__":
    sys.exit(main())
