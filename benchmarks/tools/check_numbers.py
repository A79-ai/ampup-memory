#!/usr/bin/env python3
"""Fail if a benchmark figure in the READMEs isn't in benchmarks/numbers.json.

    python3 benchmarks/tools/check_numbers.py

Reads README.md, its translations in docs/readme/, benchmarks/README.md and clients/plugins/*/README.md and pulls out every figure of the kinds a
benchmark claim is made of: a percentage (35.2%), a signed difference (+28.9, −7.6), a 95% interval ([+20.4, +37.5]), a
dollar amount ($0.0242), a ratio (15.9×) and a count of points (1.5 points). Each must be a value numbers.json holds, as
a number or written in one of its texts (caveats, disclosures, notes and display strings; not session names or dates);
an interval must be one of its intervals, both ends together. Within a benchmark's own section of benchmarks/README.md, only that benchmark's values (and the
cross-benchmark ones) count. Code blocks, inline code and link targets are skipped. A figure that isn't a benchmark
result goes in ALLOW below, with the reason.

render.py --check guards the generated tables digit for digit; this guards the prose written around them.
"""
import json
import re
import sys
from decimal import Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LEDGER = ROOT / "benchmarks" / "numbers.json"

# Figures that aren't benchmark results: (file, the figure as written, why it is allowed).
ALLOW = [
    ("benchmarks/README.md", "95%", "the confidence level every interval is computed at"),
    ("README.md", "95%", "the confidence level every interval is computed at"),
    *(("docs/readme/" + f, "95%", "the confidence level every interval is computed at")
      for f in ("README.zh-CN.md", "README.ja.md", "README.ko.md")),
]

NUM = r"\d[\d,]*(?:\.\d+)?"
SIGN = "+−-"
PATTERNS = [
    ("interval", re.compile(rf"\[\s*([{SIGN}]?{NUM})\s*,\s*([{SIGN}]?{NUM})\s*\]")),
    ("percent", re.compile(rf"(?<![\w.$]){NUM}(?=\s?%)")),
    ("dollars", re.compile(rf"\$({NUM})")),
    ("ratio", re.compile(rf"(?<![\w.]){NUM}(?=\s?×)")),
    ("points", re.compile(rf"(?<![\w.]){NUM}(?= points?\b)")),
    ("signed", re.compile(rf"(?:(?<=^)|(?<=[\s(\[/,]))[{SIGN}]{NUM}(?![\w.%])")),
]
# Benchmark sections of benchmarks/README.md: heading -> the numbers.json subtrees their figures come from.
SECTIONS = {
    "ORCA-bench": [("benchmarks", "orca-bench")],
    "DolphinBench": [("benchmarks", "dolphinbench")],
    "CRMArena-Pro": [("benchmarks", "crmarena-pro")],
    "ALFWorld": [("benchmarks", "alfworld")],
    "SWE-ContextBench": [("benchmarks", "swe-context-bench")],
    "tau2-bench banking": [("benchmarks", "tau2-banking")],
    "LongMemEval-S": [("benchmarks", "longmemeval-s")],
    "Memory recall: LoCoMo and LongMemEval": [("memory_recall",)],
}


def dec(s):
    s = s.replace(",", "").replace("−", "-")
    return Decimal(s)


class Values:
    """The figures a part of numbers.json holds: its numbers (not the unrounded `raw` ones), every number written in
    its texts, and its intervals."""

    def __init__(self):
        self.numbers, self.intervals = set(), set()

    def add(self, node, key=""):
        if key == "raw" or key.endswith("_raw"):
            return
        if isinstance(node, dict):
            for k, v in node.items():
                self.add(v, k)
        elif isinstance(node, list):
            if key == "ci95" and len(node) == 2:
                self.intervals.add((Decimal(str(node[0])), Decimal(str(node[1]))))
            for v in node:
                self.add(v, key)
        elif isinstance(node, bool) or node is None:
            pass
        elif isinstance(node, (int, Decimal)):
            self.numbers.add(Decimal(str(node)))
        elif isinstance(node, str) and (key in ("caveats", "disclosure", "note") or key.endswith(("_note", "_display"))):
            for lo, hi in PATTERNS[0][1].findall(node):
                self.intervals.add((dec(lo), dec(hi)))
            for m in re.findall(rf"[{SIGN}]?{NUM}", node):
                self.numbers.add(dec(m))

    def has(self, kind, text):
        if kind == "interval":
            lo, hi = PATTERNS[0][1].fullmatch(text).groups()
            return (dec(lo), dec(hi)) in self.intervals
        v = dec(text.lstrip("$"))
        if kind == "signed" and text[0] in "-−":
            return v in self.numbers
        return v in self.numbers or -v in self.numbers


def scope(ledger, paths):
    v = Values()
    for path in paths:
        node = ledger
        for k in path:
            node = node[k]
        v.add(node)
    v.add(ledger["cross_benchmark"])
    for k in ("method", "comparable_rule", "cost_rule", "rounding"):
        v.add(ledger[k])
    return v


def prose(line):
    """The line without inline code, link targets and HTML attributes other than alt."""
    line = re.sub(r"`[^`]*`", " ", line)
    line = re.sub(r"\]\([^)]*\)", "] ", line)
    line = re.sub(r'\b(?:src|href|width|height)="[^"]*"', " ", line)
    return line


def figures(line):
    taken = []
    for kind, rx in PATTERNS:
        for m in rx.finditer(line):
            span = m.span()
            if any(a <= span[0] < b for a, b in taken):
                continue
            taken.append(span)
            yield kind, m.group(0)


def check(path, ledger, everything):
    rel = path.relative_to(ROOT).as_posix()
    allowed = {fig for f, fig, _ in ALLOW if f == rel}
    bad, fenced, values = [], False, everything
    for n, raw in enumerate(path.read_text().splitlines(), 1):
        if raw.lstrip().startswith("```"):
            fenced = not fenced
            continue
        if fenced:
            continue
        h = re.match(r"^##\s+(.*?)\s*$", raw)
        if h and rel == "benchmarks/README.md":
            values = scope(ledger, SECTIONS[h.group(1)]) if h.group(1) in SECTIONS else everything
        for kind, fig in figures(prose(raw)):
            shown = fig + ("%" if kind == "percent" else "")
            if shown in allowed or values.has(kind, fig):
                continue
            bad.append(f"{rel}:{n}: {kind} {shown!r} is not in benchmarks/numbers.json"
                       + ("" if values is everything else " (for this benchmark)"))
    return bad


def main():
    ledger = json.loads(LEDGER.read_text(), parse_float=Decimal)
    everything = Values()
    everything.add(ledger)
    files = [ROOT / "README.md", *sorted(ROOT.glob("docs/readme/README.*.md")), ROOT / "benchmarks" / "README.md",
             *sorted(ROOT.glob("clients/plugins/*/README.md"))]
    bad = [b for p in files for b in check(p, ledger, everything)]
    for b in bad:
        print(b)
    print(f"{len(bad)} figure(s) not in numbers.json" if bad else
          f"every benchmark figure in {len(files)} READMEs is in numbers.json")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
