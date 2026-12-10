#!/usr/bin/env python3
"""Write every benchmark table, the results chart and its alt text from benchmarks/numbers.json.

    python3 benchmarks/tools/render.py           # rewrite the generated blocks and benchmarks/results.svg
    python3 benchmarks/tools/render.py --check   # exit 1 if any of them differs from what numbers.json gives

The prose around the tables is written by hand. A generated block sits between two markers,
`<!-- generated:begin NAME -->` and `<!-- generated:end NAME -->`, and everything between them is replaced. The
numbers are printed with the digits numbers.json holds (it is read with Decimal), never recomputed or rounded again.
Which arms each table shows, and their short labels, are chosen here; every number comes from numbers.json.
"""
import json
import re
import sys
from decimal import Decimal
from html import escape
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BENCH = ROOT / "benchmarks"
LEDGER = BENCH / "numbers.json"
SVG = BENCH / "results.svg"
MINUS = "−"
TRACES_URL = "https://www.ampup.ai/contact?subject=AmpUp%20Memory%20benchmark%20traces#contact-form"


def load():
    return json.loads(LEDGER.read_text(), parse_float=Decimal)


def bench(d, slug):
    return d["benchmarks"][slug] if slug in d["benchmarks"] else d["memory_recall"][slug]


def arm(b, key):
    for a in b["arms"]:
        if a["key"] == key:
            return a
    raise KeyError(key)


def comparison(b, base, key):
    for c in b.get("comparisons", []):
        if c["baseline_arm"] == base and c["arm"] == key:
            return c
    return None


def results_path(per_task_file):
    """numbers.json names per-task files as they were built (per_task/...); they are published under results/."""
    return "results/" + per_task_file.split("/", 1)[1]


# --- formatting: the ledger's own digits

def num(v):
    s = str(v)
    return MINUS + s[1:] if s.startswith("-") else s


def signed(v):
    if v == 0:
        return "0.0" if "." in str(v) else "0"
    return ("+" + str(v)) if v > 0 else num(v)


def pct(v):
    return f"{num(v)}%"


def ci(c):
    lo, hi = c["ci95"]
    return f"[{signed(lo)}, {signed(hi)}]"


def usd(v):
    return "not measured" if v is None else f"${v}"


def noisy(c):
    lo, hi = c["ci95"]
    return lo <= 0 <= hi


def table(header, rows):
    out = ["| " + " | ".join(header) + " |", "|" + "|".join("---" for _ in header) + "|"]
    out += ["| " + " | ".join(r) + " |" for r in rows]
    return "\n".join(out)


def bold(s, on):
    return f"**{s}**" if on and s else s


class Notes:
    """Footnotes for comparisons that did not run beside their baseline (comparable = false in numbers.json)."""

    def __init__(self):
        self.lines = []

    def mark(self, c, label):
        if c is None or c.get("comparable", True):
            return ""
        self.lines.append(f"{label}: {c['reason']}.")
        return " ‡"

    def text(self):
        if not self.lines:
            return ""
        return "\n\n‡ Not run beside its baseline, so not a like-for-like comparison. " + " ".join(self.lines)


def arms_table(d, slug, base, rows, score="Score", versus="vs baseline", cost="Cost per task", extra=()):
    """One row per arm, each against the same baseline arm."""
    b = bench(d, slug)
    notes = Notes()
    header = ["Arm", score, f"{versus} [95% CI]", "Won / lost"] + [h for h, _ in extra] + ([cost] if cost else [])
    out = []
    for key, label, *flag in rows:
        a, strong = arm(b, key), bool(flag and flag[0])
        c = comparison(b, base, key) if key != base else None
        diff = f"{signed(c['diff'])} {ci(c)}" + notes.mark(c, label) if c else ""
        wl = f"{c['wins']} / {c['losses']}" if c else ""
        cols = [label, pct(c["value"] if c else a["accuracy"]), diff, wl] + [fn(a) for _, fn in extra]
        if cost:
            cols.append(usd(a.get("cost_per_task_usd")))
        out.append([cols[0], bold(cols[1], strong), bold(cols[2], strong and not (c and noisy(c)))] + cols[3:])
    return table(header, out) + notes.text()


def pairs_table(d, slug, rows, base_head="Baseline", arm_head="With the arm", cost="Cost per task"):
    """One row per comparison, each against its own baseline arm."""
    b = bench(d, slug)
    notes = Notes()
    header = ["Comparison", base_head, arm_head, "Difference [95% CI]", "Won / lost"] + ([cost] if cost else [])
    out = []
    for label, base, key, *flag in rows:
        c, strong = comparison(b, base, key), bool(flag and flag[0])
        cols = [label, pct(c["baseline"]), bold(pct(c["value"]), strong),
                bold(f"{signed(c['diff'])} {ci(c)}", strong) + notes.mark(c, label), f"{c['wins']} / {c['losses']}"]
        if cost:
            cols.append(f"{usd(arm(b, base).get('cost_per_task_usd'))} → {usd(arm(b, key).get('cost_per_task_usd'))}")
        out.append(cols)
    return table(header, out) + notes.text()


def reproduce(d, slug, harness, group=None):
    b = bench(d, slug)
    h = b["headline"]
    base, a = arm(b, h["baseline_arm"]), arm(b, h["arm"])
    folders = sorted({results_path(x["per_task_file"]).rsplit("/", 1)[0] for x in b["arms"]})
    cmd = (f"python3 benchmarks/tools/paired_bootstrap.py benchmarks/{results_path(base['per_task_file'])} "
           f"benchmarks/{results_path(a['per_task_file'])}" + (" --group-col group" if h["unit"] == "group" else ""))
    return (f"**Reproduce.** The harness, with what can't be rerun as published: [harness/{harness}/](harness/{harness}/). "
            f"Per-task scores for every arm: " + " and ".join(f"[{f}/]({f}/)" for f in folders)
            + f". The headline interval, {signed(h['diff'])} {ci(h)}:\n\n```bash\n{cmd}\n```")


# --- the summary: one row per benchmark, its headline

SUMMARY = [
    # slug, section anchor, name, what it measures ({n}: the headline's task count), what the baseline is
    ("orca-bench", "orca-bench", "ORCA-bench", "Incident root causes found, {n} tasks", "no memory"),
    ("dolphinbench", "dolphinbench", "DolphinBench", "Assistant requests done right, {n} tests both arms scored",
     "Haiku reading the files"),
    ("crmarena-pro", "crmarena-pro", "CRMArena-Pro", "CRM questions answered with SQL, {n}", "SQL only"),
    ("alfworld", "alfworld", "ALFWorld", "Household games solved, {n} unseen, Haiku through the OpenRouter API",
     "no memory"),
    ("swe-context-bench", "swe-contextbench", "SWE-ContextBench", "Software issues resolved, {n}", "no memory"),
    ("tau2-banking", "tau2-bench-banking", "τ²-bench banking", "Bank support conversations passed, {n}",
     "every policy as files"),
    ("longmemeval-s", "longmemeval-s", "LongMemEval-S", "Questions about a user's past chats, {n}, answered from "
     "goal facts", "the whole history"),
]
CHART = {   # the chart's second line for each benchmark
    "orca-bench": "incident root causes · vs no memory",
    "dolphinbench": "assistant requests · vs reading the files †",
    "crmarena-pro": "CRM questions in SQL · vs SQL only",
    "alfworld": "household games · vs no memory",
    "swe-context-bench": "GitHub issues resolved · vs no memory",
    "tau2-banking": "bank support tasks · vs every policy as files",
    "longmemeval-s": "{n} questions · facts vs the whole history",
}
# The setup a headline ran in, where the READMEs also show the benchmark in another setup ({n}: its task count): the
# root README's comparison runs ALFWorld through `claude -p`, and the recall table is a 120-question LongMemEval-S
# sample on Mem0's harness. Plain text: it goes into the chart and its alt text.
SETUP = {
    "alfworld": "Haiku through the OpenRouter API, not claude -p",
    "longmemeval-s": "{n} questions, facts vs the whole history, GPT-5.6 Luna answering",
}
DAGGER = "dolphinbench"


def chart_note(d, slug):
    """A third line under a benchmark's name in the chart, where its headline needs one."""
    if slug == "longmemeval-s":
        return "at " + d["benchmarks"][slug]["extra_facts"]["answer_cost_ratio_display"]
    return ""   # its headline carries the disclosure (numbers.json `disclosure`)


def setup(d, slug):
    return SETUP[slug].format(n=d["benchmarks"][slug]["headline"]["n"]) if slug in SETUP else ""


def named(d, slug, name):
    """A benchmark's name, with the setup its headline ran in where the READMEs also show another."""
    return f"{name} ({setup(d, slug)})" if setup(d, slug) else name


def ordered(d):
    """Clear gains first, largest first; then the gains within noise."""
    rows = [(s, *rest) for s, *rest in SUMMARY]
    return sorted(rows, key=lambda r: (noisy(d["benchmarks"][r[0]]["headline"]),
                                       -d["benchmarks"][r[0]]["headline"]["diff"]))


def summary_table(d):
    out = []
    for slug, anchor, name, measures, base in ordered(d):
        h = d["benchmarks"][slug]["headline"]
        mark = " †" if slug == DAGGER else ""
        strong = not noisy(h)
        out.append([f"[{name}](#{anchor}){mark}", measures.format(n=h["n"]), f"{pct(h['baseline'])} ({base})",
                    f"**{pct(h['value'])}**", bold(f"{signed(h['diff'])} {ci(h)}", strong) + (" \\*" if not strong else ""),
                    f"{h['wins']} / {h['losses']}"])
    t = table(["Benchmark", "Measures", "Baseline", "With AmpUp Memory", "Difference [95% CI]", "Won / lost"], out)
    return (t + "\n\n\\* Within noise: the 95% interval includes zero.<br>\n† " + d["benchmarks"][DAGGER]["disclosure"])


WORDS = {5: "five", 6: "six", 7: "seven", 8: "eight", 9: "nine"}


def alt_text(d):
    parts = []
    for slug, _, name, _, _ in ordered(d):
        h = d["benchmarks"][slug]["headline"]
        held = comparison(d["benchmarks"][DAGGER], "haiku-files-r4session", "haiku-procedures-notes-round4")
        parts.append(f"{named(d, slug, name)} {pct(h['baseline'])} to {pct(h['value'])} ({signed(h['diff'])}"
                     + (", within noise" if noisy(h) else "")
                     + (f"; its search fixes were found on these test requests, and held out the gain is "
                        f"{signed(held['diff'])}" if slug == DAGGER else "")
                     + (f", {chart_note(d, slug)}" if chart_note(d, slug) else "") + ")")
    return f"Accuracy without and with AmpUp Memory on {WORDS.get(len(parts), len(parts))} public benchmarks. " + ". ".join(parts) + "."


def chart_block(d, src):
    return f'<p align="center">\n  <img alt="{escape(alt_text(d))}" src="{src}" width="860">\n</p>'


def svg(d):
    rows = ordered(d)
    x = lambda v: f"{300 + float(v) * 4.3:.1f}"   # 0% at 300, 100% at 730
    top, step, extra = 84, 52, 14   # a row with a third line under its name takes `extra` more
    third = lambda slug: chart_note(d, slug) or setup(d, slug)
    ys = [top]
    for slug, *_ in rows[:-1]:
        ys.append(ys[-1] + step + (extra if third(slug) else 0))
    last = ys[-1]
    grid_bottom = last + 32
    axis = grid_bottom + 20
    height = axis + 58
    desc = "; ".join(
        f"{named(d, slug, name)}: {pct(h['baseline'])} baseline, {pct(h['value'])} with AmpUp Memory ({signed(h['diff'])} points"
        + (", within noise" if noisy(h) else "") + (f", {chart_note(d, slug)}" if chart_note(d, slug) else "") + ")"
        for slug, _, name, _, _ in rows for h in [d["benchmarks"][slug]["headline"]])
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="860" height="{height}" viewBox="0 0 860 {height}" '
         'font-family="-apple-system,BlinkMacSystemFont,Segoe UI,Helvetica,Arial,sans-serif" role="img" '
         'aria-labelledby="t d">',
         f'<title id="t">Accuracy without and with AmpUp Memory on {WORDS.get(len(rows), len(rows))} public benchmarks</title>',
         f'<desc id="d">{escape(desc)}. {escape(d["benchmarks"][DAGGER]["disclosure"])}</desc>',
         "<style>",
         ".t1{fill:#1f2328}.t2{fill:#59636e}.mu{fill:#818b98}.grid{stroke:#d1d9e0}.base{fill:#818b98}"
         ".ours{fill:#2a78d6}.link{stroke:#9ec2ee}.ring{stroke:#ffffff}",
         "@media (prefers-color-scheme: dark){.t1{fill:#f0f6fc}.t2{fill:#9198a1}.mu{fill:#7d8590}"
         ".grid{stroke:#30363d}.base{fill:#7d8590}.ours{fill:#3987e5}.link{stroke:#1f4b80}.ring{stroke:#0d1117}}",
         "text{font-size:13px}.h{font-size:15px;font-weight:600}.n{font-weight:600}"
         ".v{font-size:12px;font-variant-numeric:tabular-nums}.d{font-weight:600;font-variant-numeric:tabular-nums}",
         "</style>",
         '<text class="t1 h" x="0" y="22">Same agent, same tasks: only what memory serves changes</text>',
         '<circle class="base" cx="6" cy="48" r="5"/><text class="t2" x="17" y="52">Baseline</text>',
         '<circle class="ours" cx="96" cy="48" r="6"/><text class="t2" x="108" y="52">With AmpUp Memory</text>',
         '<text class="t2" x="860" y="52" text-anchor="end">gain, points</text>']
    for p in (0, 25, 50, 75, 100):
        o.append(f'<line class="grid" x1="{x(p)}" x2="{x(p)}" y1="68" y2="{grid_bottom}" stroke-width="1"/>')
        o.append(f'<text class="mu v" x="{x(p)}" y="{axis}" text-anchor="middle">{p}%</text>')
    for y, (slug, _, name, _, _) in zip(ys, rows):
        h = d["benchmarks"][slug]["headline"]
        bx, ox = x(h["baseline"]), x(h["value"])
        o.append(f'<text class="t1 n" x="0" y="{y}">{escape(name)}</text><text class="t2" x="0" y="{y + 17}" '
                 f'style="font-size:12px">{escape(CHART[slug].format(n=h["n"]))}</text>')
        if third(slug):
            o.append(f'<text class="t2" x="0" y="{y + 31}" style="font-size:12px">{escape(third(slug))}</text>')
        o.append(f'<line class="link" x1="{bx}" x2="{ox}" y1="{y + 2}" y2="{y + 2}" stroke-width="2" '
                 'stroke-linecap="round"/>')
        o.append(f'<circle class="base ring" cx="{bx}" cy="{y + 2}" r="5" stroke-width="2"/>')
        o.append(f'<circle class="ours ring" cx="{ox}" cy="{y + 2}" r="6.5" stroke-width="2"/>')
        o.append(f'<text class="t2 v" x="{float(bx) - 10:.1f}" y="{y + 6}" text-anchor="end">{num(h["baseline"])}</text>')
        o.append(f'<text class="t1 v" x="{float(ox) + 11:.1f}" y="{y + 6}">{num(h["value"])}</text>')
        if noisy(h):
            o.append(f'<text class="mu d" x="860" y="{y + 6}" text-anchor="end">{signed(h["diff"])}*</text>')
        else:
            o.append(f'<text class="t1 d" x="860" y="{y + 6}" text-anchor="end">{signed(h["diff"])}</text>')
    o.append(f'<text class="mu" x="0" y="{axis + 34}" style="font-size:11px">* within noise (95% interval includes '
             'zero). Intervals, costs and method for each benchmark are below the chart.</text>')
    dh = comparison(d["benchmarks"][DAGGER], "haiku-files-r4session", "haiku-procedures-notes-round4")
    o.append(f'<text class="mu" x="0" y="{axis + 50}" style="font-size:11px">† The search fixes behind this arm were '
             f'found on these test requests. Held out, the gain is {signed(dh["diff"])} {ci(dh)}.</text>')
    o.append("</svg>")
    return "\n".join(o) + "\n"


# --- the blocks each file holds

def recall_table(d):
    out = []
    for slug, name in (("locomo", "LoCoMo"), ("longmemeval-s-120", "LongMemEval-S, 120-question sample")):
        b = d["memory_recall"][slug]
        by = {p["role"]: p for p in b["published"]}
        out.append([name, f"{b['n']:,}", pct(by["full_context"]["accuracy"]), pct(by["mem0"]["accuracy"]),
                    pct(by["ampup"]["accuracy"])])
    return table(["Benchmark", "Questions", "Full context (no memory)", "Mem0 (self-hosted)", "AmpUp Memory"], out)


def benchmark_blocks(d):
    lme_tokens = lambda a: f"{d['benchmarks']['longmemeval-s']['extra_facts']['median_context_tokens'][a['key']]:,}"
    return {
        "chart": chart_block(d, "results.svg"),
        "results-table": summary_table(d),
        "orca-bench-arms": arms_table(d, "orca-bench", "haiku-none", [
            ("haiku-none", "No memory"),
            ("haiku-openviking", "OpenViking search"),
            ("haiku-openviking-learned", "OpenViking, with its own learning"),
            ("haiku-ampup-procedure-only", "AmpUp Memory, procedure only (no runs yet)"),
            ("haiku-ampup-notes", "AmpUp Memory notes", True),
            ("haiku-ampup-notes-goal", "AmpUp Memory notes, with a goal"),
            ("haiku-openviking-runs", "OpenViking given the practice runs"),
            ("haiku-mem0-runs", "Mem0 Platform given the practice runs"),
        ], score="Root causes found", versus="vs no memory"),
        "orca-bench-curve": table(["Practice behind the notes", "Root causes found"], [
            [label, pct(arm(d["benchmarks"]["orca-bench"], key)["accuracy"])] for label, key in (
                ("No memory", "haiku-none"), ("Procedure only, no runs", "haiku-ampup-procedure-only"),
                (f"Notes after {d['benchmarks']['orca-bench']['extra_facts']['practice_runs_day1']} runs",
                 "haiku-ampup-notes-day1"),
                (f"Notes after {d['benchmarks']['orca-bench']['extra_facts']['practice_runs_day2']} runs",
                 "haiku-ampup-notes-day2"),
                (f"Notes after {d['benchmarks']['orca-bench']['extra_facts']['practice_runs']} runs",
                 "haiku-ampup-notes"))]),
        "orca-bench-larger": pairs_table(d, "orca-bench", [
            ("Haiku with notes vs Haiku alone", "mini-haiku-none", "mini-haiku-ampup-notes"),
            ("Haiku with notes vs Sonnet 5.5 alone", "mini-sonnet-none", "mini-haiku-ampup-notes"),
        ]),
        "orca-bench-reproduce": reproduce(d, "orca-bench", "orca-bench"),
        "dolphinbench-arms": pairs_table(d, "dolphinbench", [
            ("AmpUp Memory notes, search fixed on these test requests †", "haiku-files-main",
             "haiku-notes-current-search", True),
            ("AmpUp Memory notes, held out (round 4)", "haiku-files-r4session", "haiku-procedures-notes-round4"),
            ("AmpUp Memory search", "haiku-files-climb", "haiku-memstore-search"),
            ("AmpUp Memory search + compiled procedures", "haiku-files-climb", "haiku-procedures-aip"),
            ("Mem0 Platform given the history and graded runs", "haiku-files-mem0session", "haiku-mem0-runs"),
            ("OpenViking given the history and graded runs", "haiku-files-ovrunssession", "haiku-openviking-runs"),
            ("OpenViking search", "haiku-files-ovsearchsession", "haiku-openviking-search"),
            ("Sonnet 5.5 + AmpUp Memory notes", "sonnet-files-climbsession", "sonnet-notes-current-search"),
        ], base_head="Reading the files, same session", cost="Cost per task, files → arm"),
        "dolphinbench-larger": pairs_table(d, "dolphinbench", [
            ("Haiku with notes vs Sonnet 5.5 reading the files", "sonnet-files", "haiku-notes-current-search"),
            ("Sonnet 5.5 with notes vs Opus 5.5 reading the files", "opus-files", "sonnet-notes-current-search"),
            ("Learned notes vs the compiled procedures they started from", "haiku-procedures-aip",
             "haiku-procedures-notes-round4"),
        ]),
        "dolphinbench-reproduce": reproduce(d, "dolphinbench", "dolphinbench"),
        "crmarena-pro-arms": arms_table(d, "crmarena-pro", "haiku-sql", [
            ("haiku-sql", "SQL only"),
            ("haiku-sql-memory", "SQL + AmpUp Memory notes", True),
            ("haiku-mem0-runs", "SQL + Mem0 Platform given the practice runs"),
            ("haiku-openviking-runs", "SQL + OpenViking given the practice runs"),
            ("haiku-openviking-search", "SQL + OpenViking search"),
        ], score="Right", versus="vs SQL only", cost="Cost per question", extra=(
            ("Exact match", lambda a: pct(a["exact_match"]) if "exact_match" in a else ""),
            ("Steps per question", lambda a: num(a["steps_per_question"]) if "steps_per_question" in a else ""))),
        "crmarena-pro-larger": pairs_table(d, "crmarena-pro", [
            ("Haiku with notes vs Sonnet 5.5 alone", "sonnet-sql", "haiku-sql-memory"),
            ("Haiku with notes vs Opus 5.5 alone", "opus-sql", "haiku-sql-memory"),
            ("Sonnet 5.5 with notes vs Sonnet 5.5 alone", "sonnet-sql", "sonnet-sql-memory"),
        ], cost="Cost per question"),
        "crmarena-pro-reproduce": reproduce(d, "crmarena-pro", "crmarena-pro"),
        "alfworld-arms": arms_table(d, "alfworld", "frozen-none", [
            ("frozen-none", "No memory"),
            ("frozen-raw-history", "Search over the training runs (BM25)"),
            ("frozen-ampup", "AmpUp Memory advice", True),
            ("mem0-runs-openrouter", "Mem0 Platform given the training runs"),
            ("openviking-runs-openrouter", "OpenViking given the training runs"),
        ], score="Solved", versus="vs no memory", cost="Cost per game",
            extra=(("Decisions per game", lambda a: num(a["mean_decisions"]) if "mean_decisions" in a else ""),)),
        "alfworld-claude-p": arms_table(d, "alfworld", "claudep-none", [
            ("claudep-none", "No memory"),
            ("claudep-ampup", "AmpUp Memory advice", True),
            ("claudep-openviking-learned", "OpenViking, with its own learning"),
            ("claudep-mem0-runs", "Mem0 Platform given the training runs"),
        ], score="Solved", versus="vs no memory", cost="Cost per game"),
        "alfworld-reproduce": reproduce(d, "alfworld", "alfworld"),
        "swe-context-bench-arms": arms_table(d, "swe-context-bench", "haiku-none", [
            ("haiku-none", "No memory"),
            ("haiku-openviking", "OpenViking search"),
            ("haiku-openviking-learned", "OpenViking, with its own learning"),
            ("haiku-ampup-notes-goal", "AmpUp Memory notes, with a goal"),
            ("haiku-ampup-notes", "AmpUp Memory notes", True),
        ], score="Resolved", versus="vs no memory", cost="Cost per run"),
        "swe-context-bench-all": arms_table(d, "swe-context-bench", "haiku-none__all354", [
            ("haiku-none__all354", "No memory"),
            ("haiku-openviking__all354", "OpenViking search"),
            ("haiku-openviking-learned__all354", "OpenViking, with its own learning"),
            ("haiku-ampup-notes-goal__all354", "AmpUp Memory notes, with a goal"),
            ("haiku-ampup-notes__all354", "AmpUp Memory notes"),
        ], score="Resolved", versus="vs no memory", cost="Cost per run"),
        "swe-context-bench-larger": pairs_table(d, "swe-context-bench", [
            ("Sonnet 5.5 alone vs Haiku with notes, 217 issues", "haiku-ampup-notes", "sonnet-none"),
            ("Sonnet 5.5 alone vs Haiku with notes, all 354", "haiku-ampup-notes__all354", "sonnet-none__all354"),
        ], arm_head="Sonnet 5.5 alone", cost="Cost per run"),
        "swe-context-bench-reproduce": reproduce(d, "swe-context-bench", "swe-context-bench"),
        "tau2-banking-arms": arms_table(d, "tau2-banking", "haiku-files", [
            ("haiku-files", "All documents as files"),
            ("haiku-openviking-search", "OpenViking search"),
            ("haiku-openviking-learned", "OpenViking, with its own learning"),
            ("haiku-ampup-nogoal-procedure-cold", "AmpUp Memory, procedure only"),
            ("haiku-ampup-goal-procedure-cold", "AmpUp Memory, procedure only, with a goal"),
            ("haiku-ampup-goal-notes", "AmpUp Memory notes, with a goal"),
            ("haiku-ampup-nogoal-notes", "AmpUp Memory notes", True),
        ], score="Passed", versus="vs files", cost="Cost per conversation"),
        "tau2-banking-procedures": pairs_table(d, "tau2-banking", [
            ("Notes vs the procedure they started from", "haiku-ampup-nogoal-procedure-cold",
             "haiku-ampup-nogoal-notes"),
            ("The same, with a goal", "haiku-ampup-goal-procedure-cold", "haiku-ampup-goal-notes"),
        ], base_head="Procedure only", arm_head="Notes", cost=None),
        "tau2-banking-reproduce": reproduce(d, "tau2-banking", "tau2-banking"),
        "longmemeval-s-arms": arms_table(d, "longmemeval-s", "whole-history", [
            ("whole-history", "The whole history"),
            ("best-passages", "Best passages"),
            ("generic-facts", "Generic facts"),
            ("goal-facts", "Goal facts", True),
        ], score="Right", versus="vs the whole history", cost="Answering cost per question",
            extra=(("Median tokens", lme_tokens),)),
        "longmemeval-s-facts": pairs_table(d, "longmemeval-s", [
            ("Goal facts vs generic facts", "generic-facts", "goal-facts"),
            ("Goal facts vs best passages", "best-passages", "goal-facts"),
        ], base_head="Other arm", arm_head="Goal facts", cost=None),
        "longmemeval-s-reproduce": reproduce(d, "longmemeval-s", "longmemeval-s"),
        "recall-table": recall_table(d),
    }


COMPARE = [
    # benchmark (link anchor, what it measures), the session ({base}: the baseline's score), and (baseline arm, arm)
    # for AmpUp Memory, Mem0 and OpenViking; None where that memory wasn't run on the benchmark
    ("orca-bench", "orca-bench", "ORCA-bench", "vs no memory",
     ("haiku-none", "haiku-ampup-notes"), ("haiku-none", "haiku-mem0-runs"),
     ("haiku-none", "haiku-openviking-learned")),
    ("dolphinbench", "dolphinbench", "DolphinBench", "vs reading the files, in each arm's own session; AmpUp held out",
     ("haiku-files-r4session", "haiku-procedures-notes-round4"), ("haiku-files-mem0session", "haiku-mem0-runs"),
     ("haiku-files-ovrunssession", "haiku-openviking-runs")),
    ("crmarena-pro", "crmarena-pro", "CRMArena-Pro", "vs SQL only",
     ("haiku-sql", "haiku-sql-memory"), ("haiku-sql", "haiku-mem0-runs"), ("haiku-sql", "haiku-openviking-runs")),
    ("swe-context-bench", "swe-contextbench", "SWE-ContextBench", "vs no memory",
     ("haiku-none", "haiku-ampup-notes"), None, ("haiku-none", "haiku-openviking-learned")),
    ("tau2-banking", "tau2-bench-banking", "τ²-bench banking", "vs every policy as files",
     ("haiku-files", "haiku-ampup-nogoal-notes"), None, ("haiku-files", "haiku-openviking-learned")),
    ("alfworld", "alfworld", "ALFWorld", "through `claude -p`, vs no memory at {base}",
     ("claudep-none", "claudep-ampup"), ("claudep-none", "claudep-mem0-runs"),
     ("claudep-none", "claudep-openviking-learned")),
]


def compare_table(d):
    """AmpUp Memory, Mem0 and OpenViking, each as a gain over its baseline; only like-for-like gains get a number."""
    def cell(b, pair, strong=False):
        if pair is None:
            return "not run"
        c = comparison(b, *pair)
        if not c.get("comparable", True):
            return "not beside its baseline"
        return bold(f"{signed(c['diff'])} {ci(c)}", strong and not noisy(c)) + (" \\*" if noisy(c) else "")

    out = []
    for slug, anchor, name, versus, ours, mem0, ov in COMPARE:
        b = d["benchmarks"][slug]
        versus = versus.format(base=pct(comparison(b, *ours)["baseline"]))
        out.append([f"[{name}](benchmarks/README.md#{anchor}), {versus}", cell(b, ours, True), cell(b, mem0),
                    cell(b, ov)])
    # ALFWorld ran through two connections; the chart shows the other one, so say which is which.
    b = d["benchmarks"]["alfworld"]
    h, cp = b["headline"], comparison(b, "claudep-none", "claudep-ampup")
    alfworld = (f"ALFWorld ran the same games two ways. Through the OpenRouter API, the chart's run, Haiku alone solves "
                f"{pct(h['baseline'])} and with AmpUp Memory {pct(h['value'])}, {signed(h['diff'])}. Through "
                f"`claude -p` on a Claude Code subscription, the run in this table and the one where OpenViking ran beside its baseline, Haiku alone "
                f"already solves {pct(cp['baseline'])} and with AmpUp Memory {pct(cp['value'])}, {signed(cp['diff'])}.")
    return (table(["Benchmark", "AmpUp Memory", "Mem0 Platform", "OpenViking, learning from the same runs"], out)
            + "\n\n\\* Within noise: the 95% interval includes zero.\n\n" + alfworld)


FILES = {
    BENCH / "README.md": benchmark_blocks,
    ROOT / "README.md": lambda d: {"chart": chart_block(d, "benchmarks/results.svg"), "compare": compare_table(d)},
}
BLOCK = re.compile(r"(<!-- generated:begin (?P<name>[\w-]+) -->\n)(?P<body>.*?)(<!-- generated:end (?P=name) -->)", re.S)


def fill(text, blocks, path):
    seen = set()

    def sub(m):
        name = m.group("name")
        if name not in blocks:
            raise SystemExit(f"{path}: no generator for block {name!r}")
        seen.add(name)
        return m.group(1) + blocks[name] + "\n" + m.group(4)

    out = BLOCK.sub(sub, text)
    missing = set(blocks) - seen
    if missing:
        raise SystemExit(f"{path}: blocks with no markers: {', '.join(sorted(missing))}")
    return out


def main():
    check = "--check" in sys.argv[1:]
    d = load()
    wanted = {p: fill(p.read_text(), gen(d), p) for p, gen in FILES.items()}
    wanted[SVG] = svg(d)
    stale = [p for p, t in wanted.items() if not p.exists() or p.read_text() != t]
    if check:
        for p in stale:
            print(f"{p.relative_to(ROOT)}: differs from what numbers.json gives; run python3 benchmarks/tools/render.py")
        sys.exit(1 if stale else 0)
    for p in stale:
        p.write_text(wanted[p])
        print(f"wrote {p.relative_to(ROOT)}")
    if not stale:
        print("up to date")


if __name__ == "__main__":
    main()
