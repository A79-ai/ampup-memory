#!/usr/bin/env python3
"""Turn ../numbers.json into numbers.tex (one \\newcommand per printed number) and
the generated tables in tables/*.tex.

Rules:
  * Every value is printed exactly as numbers.json stores it (already rounded once,
    half-up, from raw values). Formatting only pads; an assertion refuses any value
    that formatting would re-round.
  * Differences are never computed here or in TeX: each diff, interval and W/L comes
    from its own comparison record.
  * Derived values (a ratio already stored, per-1,000 costs, excluded counts) are
    computed with Decimal from stored values and say so in their macro comment.
  * Memory-recall benchmarks expose only their `published` arms.

Usage: python3 gen_numbers.py [path/to/numbers.json]
"""
from __future__ import annotations

import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from decimal import Decimal

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "numbers.json")

from numfmt import DIGITS, MINUS_TEX, MINUS_TXT, _dec, camel, cents, ci, fmt1, intc, sig3, signed  # noqa: E402

# ----------------------------------------------------------------------------
# names
# ----------------------------------------------------------------------------

BENCH = {
    "orca-bench": "Orca",
    "dolphinbench": "Dol",
    "crmarena-pro": "Crm",
    "swe-context-bench": "Swe",
    "tau2-banking": "Tau",
    "longmemeval-s": "Lme",
    "alfworld": "Alf",
}
RECALL = {"locomo": "Locomo", "longmemeval-s-120": "Recall"}

ARM = {
    "orca-bench": {
        "haiku-none": "None", "haiku-openviking": "OvSearch", "haiku-openviking-learned": "OvLearned",
        "haiku-ampup-procedure-only": "Proc", "haiku-ampup-procedure-only-goal": "ProcGoal",
        "haiku-ampup-notes": "Notes", "haiku-ampup-notes-goal": "NotesGoal",
        "haiku-ampup-notes-day1": "DayOne", "haiku-ampup-notes-day2": "DayTwo",
        "haiku-openviking-runs": "OvRuns", "haiku-mem0-runs": "MemZero",
        "sonnet-none": "Sonnet", "sonnet-ampup-notes": "SonnetNotes", "opus-none": "Opus",
        "mini-haiku-none": "MiniNone", "mini-haiku-ampup-notes": "MiniNotes",
        "mini-haiku-ampup-notes-plus-procedures": "MiniNotesProc",
        "mini-haiku-ampup-procedures-only": "MiniProc", "mini-sonnet-none": "MiniSonnet",
    },
    "dolphinbench": {
        "haiku-files-main": "Files", "haiku-notes-current-search": "Notes",
        "haiku-files-climb": "FilesClimb", "haiku-files-r4session": "FilesHeld",
        "haiku-memstore-search": "Search", "haiku-procedures-aip": "Proc",
        "haiku-procedures-notes-round4": "Held", "sonnet-files": "SonnetFiles",
        "sonnet-files-climbsession": "SonnetFilesSame", "sonnet-notes-current-search": "SonnetNotes",
        "opus-files": "OpusFiles", "haiku-files-mem0session": "FilesMemZero",
        "haiku-mem0-runs": "MemZero", "haiku-files-ovrunssession": "FilesOvRuns",
        "haiku-openviking-runs": "OvRuns", "haiku-files-ovsearchsession": "FilesOvSearch",
        "haiku-openviking-search": "OvSearch",
    },
    "crmarena-pro": {
        "haiku-sql": "Sql", "haiku-sql-memory": "Notes", "sonnet-sql": "Sonnet",
        "sonnet-sql-memory": "SonnetNotes", "opus-sql": "Opus", "haiku-mem0-runs": "MemZero",
        "haiku-openviking-runs": "OvRuns", "haiku-openviking-search": "OvSearch",
    },
    "swe-context-bench": {
        "haiku-none": "None", "haiku-ampup-notes": "Notes", "haiku-ampup-notes-goal": "NotesGoal",
        "haiku-openviking": "OvSearch", "haiku-openviking-learned": "OvLearned", "sonnet-none": "Sonnet",
        "haiku-none__all354": "AllNone", "haiku-ampup-notes__all354": "AllNotes",
        "haiku-ampup-notes-goal__all354": "AllNotesGoal", "haiku-openviking__all354": "AllOvSearch",
        "haiku-openviking-learned__all354": "AllOvLearned", "sonnet-none__all354": "AllSonnet",
    },
    "tau2-banking": {
        "haiku-files": "Files", "haiku-ampup-nogoal-notes": "Notes", "haiku-ampup-goal-notes": "NotesGoal",
        "haiku-ampup-nogoal-procedure-cold": "Proc", "haiku-ampup-goal-procedure-cold": "ProcGoal",
        "haiku-openviking-search": "OvSearch", "haiku-openviking-learned": "OvLearned",
        "sonnet-files": "SonnetFiles", "sonnet-memstore-search": "SonnetSearch", "opus-files": "OpusFiles",
    },
    "longmemeval-s": {
        "whole-history": "Whole", "goal-facts": "Goal", "generic-facts": "Generic", "best-passages": "Passages",
    },
    "alfworld": {
        "frozen-none": "None", "frozen-ampup": "Notes", "frozen-raw-history": "Bm",
        "mem0-runs-openrouter": "MemZero", "openviking-runs-openrouter": "OvRuns",
        "claudep-none": "CcNone", "claudep-ampup": "CcNotes", "claudep-openviking-learned": "CcOvLearned",
        "claudep-mem0-runs": "CcMemZero", "claudep-sonnet-none": "Sonnet", "claudep-opus-none": "Opus",
        "claudep-sonnet-ampup": "SonnetNotes",
    },
}

CONN_SHORT = {
    "OpenRouter API": "OpenRouter API",
    "Claude Code subscription (claude -p)": "Claude Code subscription",
}

# ----------------------------------------------------------------------------
# emit helpers
# ----------------------------------------------------------------------------

MACROS: dict[str, str] = {}
NOTES: dict[str, str] = {}


def tex_escape(s: str) -> str:
    s = s.replace("\\", r"\textbackslash{}")
    for a, b in (("&", r"\&"), ("%", r"\%"), ("$", r"\$"), ("#", r"\#"), ("_", r"\_"),
                 ("{", r"\{"), ("}", r"\}"), ("~", r"\textasciitilde{}"), ("^", r"\textasciicircum{}")):
        s = s.replace(a, b)
    s = s.replace("\u2192", r"\ensuremath{\rightarrow}")
    s = re.sub(r"(?<=\s)-(?=\d)", lambda _m: MINUS_TEX, s)
    return s


def put(name: str, body: str, note: str = "") -> None:
    assert re.fullmatch(r"[A-Za-z]+", name), name
    assert name not in MACROS or MACROS[name] == body, f"duplicate macro {name}: {MACROS[name]} vs {body}"
    MACROS[name] = body
    if note:
        NOTES[name] = note


def need(rx: str, text: str, group: int = 1) -> str:
    m = re.search(rx, text)
    assert m, f"pattern {rx!r} not found in {text!r}"
    return m.group(group)


J = json.load(open(SRC))


def arm_by_key(bench: dict, key: str) -> dict:
    for a in bench["arms"]:
        if a["key"] == key:
            return a
    raise KeyError(key)


def comp(bkey: str, base: str, arm: str) -> dict:
    for c in J["benchmarks"][bkey]["comparisons"]:
        if c["baseline_arm"] == base and c["arm"] == arm:
            return c
    raise KeyError((bkey, base, arm))


def cname(bkey: str, c: dict) -> str:
    a = ARM[bkey]
    return BENCH[bkey] + a[c["arm"]] + "Vs" + a[c["baseline_arm"]]


def reason_text(c: dict) -> str:
    """Reader-facing reason a comparison is not like for like."""
    r = c.get("reason", "")
    if c["comparable"]:
        return "same session"
    if "134 of 293" in r:
        days = need(r"ran (\d+) days later", r)
        k = need(r"(\d+) of (\d+) tasks", r)
        n = need(r"(\d+) of (\d+) tasks", r, 2)
        return (f"ran {days} days later, through the Claude Code subscription at medium effort, and "
                f"{k} of {n} tasks hit the one-hour timeout")
    if "lower bound" in r:
        gap = need(r"scores ([\d.]+) points below", r)
        return ("other session and connection; on the Medium tasks this Sonnet run scores "
                f"{gap} points below Sonnet through the OpenRouter API")
    if "tasks ran in separate sessions" in r:
        k = need(r"(\d+) of the (\d+) tasks", r)
        n = need(r"(\d+) of the (\d+) tasks", r, 2)
        return f"{k} of the {n} requests ran in another session"
    if "different connection" in r:
        return "other session and connection"
    if r.startswith("different sessions"):
        return "other session"
    raise AssertionError(f"unmapped reason: {r}")


# ----------------------------------------------------------------------------
# method
# ----------------------------------------------------------------------------

m = J["method"]
put("BootSeed", need(r"seed (\d+)", m), "bootstrap seed (method)")
put("BootResamples", need(r"([\d,]+) resamples", m), "bootstrap resamples (method)")
put("CILevel", need(r"percentile (\d+)% interval", m), "interval level (method)")
put("AlfGroups", need(r"ALFWorld by source task \((\d+) groups", m))
put("OrcaQidGroups", need(r"(\d+) on the 253 tasks", m))
put("OrcaQidGroupsMedium", need(r"(\d+) on the 132 Medium", m))
put("TauConvPerTask", need(r"by task \((\d+) conversations each", m))
put("SweRunsPerTask", need(r"mean of its (\d+) runs", m))

# ----------------------------------------------------------------------------
# task benchmarks
# ----------------------------------------------------------------------------

for bkey, B in BENCH.items():
    b = J["benchmarks"][bkey]
    put(B + "N", intc(b["n"]))
    for a in b["arms"]:
        A = B + ARM[bkey][a["key"]]
        put(A + "Acc", fmt1(a["accuracy"]))
        put(A + "N", intc(a["n"]))
        if a.get("cost_per_task_usd") is not None:
            put(A + "Cost", cents(a["cost_per_task_usd"]), "cents per task, measured")
        put(A + "Conn", CONN_SHORT[a["connection"]])
    for c in b["comparisons"]:
        P = cname(bkey, c)
        put(P + "Base", fmt1(c["baseline"]))
        put(P + "Val", fmt1(c["value"]))
        put(P + "Diff", signed(c["diff"]))
        put(P + "CI", ci(*c["ci95"]))
        put(P + "Lo", signed(c["ci95"][0]))
        put(P + "Hi", signed(c["ci95"][1]))
        put(P + "Wins", intc(c["wins"]))
        put(P + "Losses", intc(c["losses"]))
        put(P + "N", intc(c["n"]))
        put(P + "Why", tex_escape(reason_text(c)))
        if "task_wins" in c:
            put(P + "TaskWins", intc(c["task_wins"]))
            put(P + "TaskLosses", intc(c["task_losses"]))
    h = b["headline"]
    P = cname(bkey, h)
    for suf in ("Base", "Val", "Diff", "CI", "Lo", "Hi", "Wins", "Losses", "N"):
        put(B + "Head" + suf, "\\" + P + suf)

    # extra_facts: every numeric leaf, auto-named
    def walk(prefix: str, v) -> None:
        if isinstance(v, bool):
            return
        if isinstance(v, (int, float)):
            name = B + "X" + prefix
            if isinstance(v, int):
                put(name, intc(v))
            elif _dec(v).as_tuple().exponent >= -1:
                put(name, fmt1(v))
            else:
                put(name, format(_dec(v), "f"))
        elif isinstance(v, dict):
            for k, vv in v.items():
                walk(prefix + camel(k), vv)
        elif isinstance(v, list):
            for i, vv in enumerate(v):
                walk(prefix + DIGITS[i], vv)
        elif isinstance(v, str) and re.fullmatch(r"\d+/\d+", v):
            x, y = v.split("/")
            put(B + "X" + prefix + "Of", x)
            put(B + "X" + prefix + "Den", y)

    for k, v in b["extra_facts"].items():
        if k in ("files_baseline_resolution", "practice_note", "homepage_hero_pair") or k.endswith("_raw"):
            continue
        if isinstance(v, dict):
            v = {kk: vv for kk, vv in v.items() if not kk.endswith("_raw")}
            v = {kk: ({k3: v3 for k3, v3 in vv.items() if k3 != "raw"} if isinstance(vv, dict) else vv)
                 for kk, vv in v.items()}
        walk(camel(k), v)

# hand-picked strings and derived values -------------------------------------------------

orca = J["benchmarks"]["orca-bench"]
mz = arm_by_key(orca, "haiku-mem0-runs")["agent_timeouts"]
put("OrcaMemZeroTimeouts", need(r"^(\d+) of (\d+) tasks", mz))
put("OrcaMemZeroTasksRun", need(r"^(\d+) of (\d+) tasks", mz, 2))
put("OrcaMemZeroScoredTimeouts", need(r"\((\d+) of the (\d+) scored\)", mz))
put("OrcaMemZeroDaysLater", need(r"ran (\d+) days later", comp("orca-bench", "haiku-none", "haiku-mem0-runs")["reason"]))
put("OrcaOpusTimeouts", need(r"^(\d+) of (\d+)", arm_by_key(orca, "opus-none")["agent_timeouts"]))
put("OrcaOpusScoredTimeouts", need(r"\((\d+) scored\)", arm_by_key(orca, "opus-none")["agent_timeouts"]))
put("OrcaSonnetGapOpenRouter", need(r"scores ([\d.]+) points below",
                                     comp("orca-bench", "sonnet-none", "haiku-ampup-notes")["reason"]))
put("OrcaPublicTasks", need(r"random sample of the (\d+)\)", " ".join(orca["caveats"])))

dol = J["benchmarks"]["dolphinbench"]
for a in dol["arms"]:
    if "excluded" in a:
        put("Dol" + ARM["dolphinbench"][a["key"]] + "Excluded", need(r"^(\d+) of", a["excluded"]))
put("DolExcludedRange", need(r"drop (\d+-\d+) requests", " ".join(dol["caveats"])).replace("-", "--"))
put("DolHeadUnpairedArm", intc(comp("dolphinbench", "haiku-files-main", "haiku-notes-current-search")["unpaired"]["only_arm"]))
# per-1,000 cost (derived: stored per-task USD x 1000)
for key in ("haiku-files-main", "sonnet-files", "haiku-notes-current-search"):
    usd = _dec(arm_by_key(dol, key)["cost_per_task_usd"]) * 1000
    put("Dol" + ARM["dolphinbench"][key] + "PerThousand", sig3(usd), "derived: USD per task x 1,000")

crm = J["benchmarks"]["crmarena-pro"]
cl = need(r"widens the headline interval to (\[[^\]]+\])", " ".join(crm["caveats"]))
lo, hi = re.findall(r"[+-]?\d+\.\d", cl)
put("CrmHeadClusterCI", ci(float(lo), float(hi)))
put("CrmQuestionTypes", need(r"share the same (\d+) question types", " ".join(crm["caveats"])))
put("CrmSplitHeld", need(r"The (\d+)/(\d+) split", " ".join(crm["caveats"])))
put("CrmSplitPractice", need(r"The (\d+)/(\d+) split", " ".join(crm["caveats"]), 2))

swe = J["benchmarks"]["swe-context-bench"]
ef = swe["extra_facts"]
put("SweSamePr", intc(ef["targets_total"] - ef["subset_rule_targets"]), "derived: targets_total - subset_rule_targets")

lme = J["benchmarks"]["longmemeval-s"]
put("LmeCostRatioDisplay", tex_escape(lme["extra_facts"]["answer_cost_ratio_display"]))
put("LmeGoalTokensDisplay", tex_escape(lme["extra_facts"]["median_context_tokens_display"]["goal-facts"]))
put("LmeWholeTokensDisplay", tex_escape(lme["extra_facts"]["median_context_tokens_display"]["whole-history"]))
hr = lme["extra_facts"]["haiku_reader_note"]
put("LmeHaikuReaderMemLo", need(r"memory arms ([\d.]+)-([\d.]+)%", hr))
put("LmeHaikuReaderMemHi", need(r"memory arms ([\d.]+)-([\d.]+)%", hr, 2))
put("LmeHaikuReaderMargin", need(r"beats every memory arm by (\d+-\d+) points", " ".join(lme["caveats"])).replace("-", "--"))

alf = J["benchmarks"]["alfworld"]

# cross-benchmark -------------------------------------------------------------
xb = J["cross_benchmark"]
lo, hi = xb["ampup_gain_over_haiku_alone_fig5_benchmarks"]["range"]
put("GainRangeLo", fmt1(lo))
put("GainRangeHi", fmt1(hi))
r = xb["sonnet_cost_over_haiku_ampup_cost"]
put("XSonnetCostOverAmpupCrm", fmt1(r["crmarena-pro"]))
put("XSonnetCostOverAmpupDol", fmt1(r["dolphinbench"]))
put("XSonnetCostOverAmpupAlf", fmt1(r["alfworld"]))
put("XSonnetCostOverAmpupOrcaMini", fmt1(r["orca-bench_mini132_openrouter"]))
r = xb["sonnet_ampup_cost_as_pct_of_opus"]
put("XSonnetAmpupPctOpusCrm", fmt1(r["crmarena-pro"]))
put("XSonnetAmpupPctOpusDol", fmt1(r["dolphinbench"]))
put("XSonnetAmpupPctOpusAlf", fmt1(r["alfworld"]))

# ----------------------------------------------------------------------------
# memory recall: published arms only
# ----------------------------------------------------------------------------

ROLE = {"full_context": "Full", "mem0": "MemZero", "ampup": "Ampup"}
for rkey, R in RECALL.items():
    rb = J["memory_recall"][rkey]
    put(R + "N", intc(rb["n"]))
    for p in rb["published"]:
        put(R + ROLE[p["role"]] + "Acc", fmt1(p["accuracy"]))
    ef = rb["extra_facts"]
    put(R + "TopK", intc(ef["top_k"]))
    put(R + "Sessions", str(len({tuple(p["sessions"]) for p in rb["published"]})))
put("RecallPerType", intc(J["memory_recall"]["longmemeval-s-120"]["extra_facts"]["per_type"]))
put("RecallFullSize", need(r"not the full (\d+)", " ".join(J["memory_recall"]["longmemeval-s-120"]["caveats"])))
put("RecallOneQuestionPts", need(r"one question = ([\d.]+) points", " ".join(J["memory_recall"]["longmemeval-s-120"]["caveats"])))


# short aliases for extra facts used in prose ---------------------------------
ALIAS = {
    "OrcaInventedNone": "OrcaXInventedRootCausesPctHaikuNone",
    "OrcaInventedNotes": "OrcaXInventedRootCausesPctHaikuAmpupNotes",
    "OrcaInventedOvLearned": "OrcaXInventedRootCausesPctHaikuOpenvikingLearned",
    "OrcaInventedOvSearch": "OrcaXInventedRootCausesPctHaikuOpenviking",
    "OrcaInventedProc": "OrcaXInventedRootCausesPctHaikuAmpupProcedureOnly",
    "OrcaFalseNone": "OrcaXFalseAlarmsOnFourZeroHealthyControlsHaikuNoneOf",
    "OrcaFalseNotes": "OrcaXFalseAlarmsOnFourZeroHealthyControlsHaikuAmpupNotesOf",
    "OrcaFalseOvLearned": "OrcaXFalseAlarmsOnFourZeroHealthyControlsHaikuOpenvikingLearnedOf",
    "OrcaControls": "OrcaXHealthyControls",
    "OrcaMediumTasks": "OrcaXMediumTasks", "OrcaHardTasks": "OrcaXHardTasks",
    "OrcaMediumNone": "OrcaXByTierMediumOneThreeTwoNonePct", "OrcaHardNone": "OrcaXByTierHardOneTwoOneNonePct",
    "OrcaMediumNotes": "OrcaXByTierMediumOneThreeTwoNotesPct", "OrcaHardNotes": "OrcaXByTierHardOneTwoOneNotesPct",
    "OrcaMediumSonnet": "OrcaXByTierMediumOneThreeTwoSonnetClaudePPct",
    "OrcaHardSonnet": "OrcaXByTierHardOneTwoOneSonnetClaudePPct",
    "OrcaMediumSonnetNotes": "OrcaXByTierMediumOneThreeTwoSonnetAmpupClaudePPct",
    "OrcaHardSonnetNotes": "OrcaXByTierHardOneTwoOneSonnetAmpupClaudePPct",
    "OrcaMediumOpus": "OrcaXByTierMediumOneThreeTwoOpusClaudePPct",
    "OrcaHardOpus": "OrcaXByTierHardOneTwoOneOpusClaudePPct",
    "OrcaMiniPerThousandNotes": "OrcaXMiniOneThreeTwoCostPerOneZeroZeroZeroTasksUsdHaikuAmpupNotes",
    "OrcaMiniPerThousandSonnet": "OrcaXMiniOneThreeTwoCostPerOneZeroZeroZeroTasksUsdSonnetAloneOpenrouter",
    "OrcaMiniCostRatio": "OrcaXMiniOneThreeTwoSonnetVsNotesCostRatio",
    "OrcaNotesCheaperPct": "OrcaXNotesCostLowerThanNonePct",
    "OrcaPracticeRuns": "OrcaXPracticeRuns", "OrcaRunsDayOne": "OrcaXPracticeRunsDayOne",
    "OrcaRunsDayTwo": "OrcaXPracticeRunsDayTwo",
    "CrmExactSql": "CrmXExactMatchPctHaikuSql", "CrmExactNotes": "CrmXExactMatchPctHaikuSqlMemory",
    "CrmStepsSql": "CrmXStepsPerQuestionHaikuSql", "CrmStepsNotes": "CrmXStepsPerQuestionHaikuSqlMemory",
    "CrmCheaperPct": "CrmXCostLowerPctMemoryVsSql", "CrmPracticeRuns": "CrmXPracticeRuns",
    "DolPracticeRuns": "DolXPracticeRuns", "DolTestRequests": "DolXTestRequests",
    "DolSonnetCostRatio": "DolXCostRatioSonnetFilesOverHaikuNotes",
    "LmeGoalTokens": "LmeXMedianContextTokensGoalFacts", "LmeWholeTokens": "LmeXMedianContextTokensWholeHistory",
    "LmeCostRatio": "LmeXAnswerCostRatioWholeOverGoal", "LmeHaikuReaderWhole": "LmeXHaikuReaderWholeHistoryPct",
    "AlfStepsNone": "AlfXMeanDecisionsNone", "AlfStepsNotes": "AlfXMeanDecisionsAmpup",
    "AlfStepsBm": "AlfXMeanDecisionsRawHistory", "AlfTrainingGames": "AlfXTrainingGames",
    "AlfTrainingRuns": "AlfXTrainingRuns",
    "SweTargets": "SweXTargetsTotal", "SweScored": "SweXTargetsScored",
    "SweSubsetTargets": "SweXSubsetRuleTargets", "SweSubsetScored": "SweXSubsetScored",
    "TauTasks": "TauXTasks", "TauDocs": "TauXDocuments",
}
for short, long in ALIAS.items():
    assert long in MACROS, f"alias target missing: {long}"
    put(short, "\\" + long)

# ----------------------------------------------------------------------------
# tables (they reference macros only)
# ----------------------------------------------------------------------------

TAB = os.path.join(HERE, "tables")
os.makedirs(TAB, exist_ok=True)


def M(name: str) -> str:
    assert name in MACROS, f"table uses undefined macro {name}"
    return "\\" + name


def mark(bkey: str, ref: str, key: str) -> str:
    """Dagger if the arm ran in another session than `ref`; double dagger if also another connection."""
    b = J["benchmarks"][bkey]
    a, r_ = arm_by_key(b, key), arm_by_key(b, ref)
    if a["sessions"] == r_["sessions"] and a["connection"] == r_["connection"]:
        return ""
    if a["connection"] != r_["connection"]:
        return r"\rlap{$^{\ddagger}$}"
    return r"\rlap{$^{\dagger}$}"


# Table: larger models (context). One row per benchmark, arms + cost.
LARGER = [
    ("orca-bench", "ORCA-bench", "haiku-none", "haiku-ampup-notes", "sonnet-none", "sonnet-ampup-notes", "opus-none"),
    ("crmarena-pro", "CRMArena-Pro", "haiku-sql", "haiku-sql-memory", "sonnet-sql", "sonnet-sql-memory", "opus-sql"),
    ("dolphinbench", "DolphinBench", "haiku-files-main", "haiku-notes-current-search", "sonnet-files",
     "sonnet-notes-current-search", "opus-files"),
    ("alfworld", "ALFWorld", "frozen-none", "frozen-ampup", "claudep-sonnet-none", "claudep-sonnet-ampup",
     "claudep-opus-none"),
]
rows = []
for bkey, label, *keys in LARGER:
    ref = keys[0]
    cells_acc, cells_cost = [], []
    for i, k in enumerate(keys):
        B, A = BENCH[bkey], ARM[bkey][k]
        acc = M(B + A + "Acc")
        if i == 1:
            acc = r"\textbf{" + acc + "}"
        cells_acc.append(acc + mark(bkey, ref, k))
        cost = B + A + "Cost"
        cells_cost.append(r"{\footnotesize " + (M(cost) + r"\textcent}" if cost in MACROS else r"n/m}"))
    rows.append(label + " & " + " & ".join(cells_acc) + r" \\")
    rows.append(r"\quad cost per task & " + " & ".join(cells_cost) + r" \\[2pt]")
open(os.path.join(TAB, "larger.tex"), "w").write("\n".join(rows) + "\n")

# Table: what each memory adds (procedure only vs learned advice), from comparisons.
ADDS = [
    ("orca-bench", "ORCA-bench", "haiku-none", "haiku-ampup-procedure-only", "haiku-ampup-notes"),
    ("dolphinbench", "DolphinBench", "haiku-files-climb", "haiku-procedures-aip", "haiku-procedures-notes-round4"),
    ("tau2-banking", r"\tautwo{} banking", "haiku-files", "haiku-ampup-nogoal-procedure-cold", "haiku-ampup-nogoal-notes"),
]
rows = []
for bkey, label, base, proc, notes in ADDS:
    B, a = BENCH[bkey], ARM[bkey]
    c = comp(bkey, proc, notes)
    P = cname(bkey, c)
    mk = "" if c["comparable"] else r"$^{\dagger}$"
    rows.append(" & ".join([label, M(B + a[base] + "Acc"), M(B + a[proc] + "Acc"), r"\textbf{" + M(B + a[notes] + "Acc") + "}",
                            M(P + "Diff") + "{} " + M(P + "CI") + mk, M(P + "Wins") + "/" + M(P + "Losses")]) + r" \\")
open(os.path.join(TAB, "adds.tex"), "w").write("\n".join(rows) + "\n")

# Table: generic memories vs AmpUp Memory, comparable pairs only (selected by flag).
GENERIC = [
    ("orca-bench", "ORCA-bench", [("haiku-none", "haiku-openviking", "OpenViking search"),
                                  ("haiku-none", "haiku-openviking-learned", "OpenViking, own learning"),
                                  ("haiku-none", "haiku-openviking-runs", "OpenViking, given the runs"),
                                  ("haiku-none", "haiku-mem0-runs", "Mem0, given the runs"),
                                  ("haiku-none", "haiku-ampup-notes", "AmpUp Memory")]),
    ("dolphinbench", "DolphinBench", [("haiku-files-ovsearchsession", "haiku-openviking-search", "OpenViking search"),
                                      ("haiku-files-ovrunssession", "haiku-openviking-runs", "OpenViking, given the runs"),
                                      ("haiku-files-mem0session", "haiku-mem0-runs", "Mem0, given the runs"),
                                      ("haiku-files-r4session", "haiku-procedures-notes-round4", "AmpUp Memory, held out"),
                                      ("haiku-files-main", "haiku-notes-current-search", r"AmpUp Memory$^{\S}$")]),
    ("crmarena-pro", "CRMArena-Pro", [("haiku-sql", "haiku-openviking-search", "OpenViking search"),
                                      ("haiku-sql", "haiku-openviking-runs", "OpenViking, given the runs"),
                                      ("haiku-sql", "haiku-mem0-runs", "Mem0, given the runs"),
                                      ("haiku-sql", "haiku-sql-memory", "AmpUp Memory")]),
    ("swe-context-bench", "SWE-ContextBench", [("haiku-none", "haiku-openviking", "OpenViking search"),
                                               ("haiku-none", "haiku-openviking-learned", "OpenViking, own learning"),
                                               ("haiku-none", "haiku-ampup-notes", "AmpUp Memory")]),
    ("tau2-banking", r"\tautwo{} banking", [("haiku-files", "haiku-openviking-search", "OpenViking search"),
                                            ("haiku-files", "haiku-openviking-learned", "OpenViking, own learning"),
                                            ("haiku-files", "haiku-ampup-nogoal-notes", "AmpUp Memory")]),
    ("alfworld", "ALFWorld (OpenRouter)", [("frozen-none", "openviking-runs-openrouter", "OpenViking, given the runs"),
                                           ("frozen-none", "mem0-runs-openrouter", "Mem0, given the runs"),
                                           ("frozen-none", "frozen-ampup", "AmpUp Memory")]),
    ("alfworld", "ALFWorld (Claude Code)", [("claudep-none", "claudep-openviking-learned", "OpenViking, own learning"),
                                            ("claudep-none", "claudep-mem0-runs", "Mem0, given the runs"),
                                            ("claudep-none", "claudep-ampup", "AmpUp Memory")]),
]
rows = []
for bkey, label, pairs in GENERIC:
    first = True
    for base, arm, name in pairs:
        c = comp(bkey, base, arm)
        P = cname(bkey, c)
        same = r"yes" if c["comparable"] else r"no: " + M(P + "Why")
        rows.append(" & ".join([label if first else "", name, M(P + "Base"), M(P + "Val"),
                                (M(P + "Diff") + "{} " + M(P + "CI")) if c["comparable"] else
                                r"\textcolor{muted}{" + M(P + "Diff") + "{} " + M(P + "CI") + "}",
                                r"\parbox[t]{3.0cm}{\raggedright\footnotesize " + same + r"\strut}"]) + r" \\")
        first = False
    rows.append(r"\addlinespace[2pt]")
open(os.path.join(TAB, "generic.tex"), "w").write("\n".join(rows[:-1]) + "\n")

# Figure-5 data (comparable arms only), consumed by gen_figures.py
fig5 = []
for bkey, label, pairs in GENERIC:
    items = []
    for base, arm, name in pairs:
        c = comp(bkey, base, arm)
        if not c["comparable"]:
            continue
        items.append({"name": name.replace(r"$^{\S}$", ""), "base": c["baseline"], "value": c["value"],
                      "diff": c["diff"], "ci": c["ci95"], "base_arm": base, "arm": arm,
                      "macro": cname(bkey, c)})
    if any(not i["name"].startswith("AmpUp") for i in items):
        fig5.append({"bench": bkey, "label": label.replace(r"\tautwo{}", "\u03c4\u00b2-bench"), "items": items})
json.dump(fig5, open(os.path.join(HERE, "figures", "fig5_data.json"), "w"), indent=1)

# Appendix: every comparison of every task benchmark.
ALL_LABEL = {"orca-bench": "ORCA-bench", "dolphinbench": "DolphinBench", "crmarena-pro": "CRMArena-Pro",
             "swe-context-bench": "SWE-ContextBench", "tau2-banking": r"\tautwo{} banking",
             "longmemeval-s": "LongMemEval-S", "alfworld": "ALFWorld"}
rows = []
for bkey in BENCH:
    b = J["benchmarks"][bkey]
    rows.append(r"\multicolumn{6}{l}{\textbf{" + ALL_LABEL[bkey] + r"}} \\")
    for c in b["comparisons"]:
        P = cname(bkey, c)
        lab = c["label"]
        lab = re.sub(r"\s*\((paper|homepage|benchmarks README|README)[^)]*\)", "", lab)
        lab = re.sub(r"\s*\(published headline[^)]*\)", "", lab)
        lab = re.sub(r"\s*\(paper Table 3 labels it 'advice'\)", "", lab)
        lab = re.sub(r"\s*\(homepage[^)]*\)", "", lab)
        lab = lab.replace("(round 4)", "").replace("  ", " ")
        LABEL_FIX = {  # reader-facing wording for labels that carry internal run names
            "Round 4 vs files as first published (files from climb-test-check)":
                "Held-out AmpUp Memory vs Haiku reading the files, files run in another session",
            "Search fixes vs round 4 (same notes)": "Search fixes vs held-out run (same advice)",
            "Sonnet + AmpUp vs Sonnet files as the paper pairs them (81.4 -> 87.3)":
                "Sonnet + AmpUp vs Sonnet reading the files, files run in another session",
        }
        lab = LABEL_FIX.get(c["label"], lab)
        lab = re.sub(r"\s*\(first published[^)]*\)", "", lab)
        lab = re.sub(r"^Medium \d+: ", "Medium tasks: ", lab)
        lab = lab.replace(", claude -p session", " through Claude Code").replace(", claude -p", " through Claude Code")
        lab = lab.replace(" (unpublished)", "").strip()
        lab = re.sub(r"\bnotes\b", "advice", re.sub(r"\bNotes\b", "Advice", lab))  # the paper's term
        lab = re.sub(r"\(all \d+(?: scored)?\)", "(all scored targets)", lab)   # counts live in the n column
        lab = re.sub(r"\(\d+\)$", "(pre-registered)", lab)
        lab = lab.replace("advice after 135 runs", "advice after the first day").replace("advice after 284 runs", "advice after the second day")
        lab = lab.replace("learning curve: 284 vs 135 runs", "learning curve: second day vs first day")
        assert not re.search(r"(?<![A-Za-z0-9])\d", lab), lab
        same = "yes" if c["comparable"] else M(P + "Why")
        rows.append(" & ".join([r"\parbox[t]{5.0cm}{\raggedright " + tex_escape(lab) + r"\strut}", M(P + "N"),
                                M(P + "Base") + r" $\rightarrow$ " + M(P + "Val"),
                                M(P + "Diff") + "{} " + M(P + "CI"), M(P + "Wins") + "/" + M(P + "Losses"),
                                r"\parbox[t]{3.6cm}{\raggedright\footnotesize " + same + r"\strut}"]) + r" \\")
    rows.append(r"\addlinespace[3pt]")
open(os.path.join(TAB, "all.tex"), "w").write("\n".join(rows) + "\n")


# Datasets and licenses (appendix), from dataset_url / license strings.
DATA_LABEL = {"orca-bench": "ORCA-bench", "dolphinbench": "DolphinBench", "crmarena-pro": "CRMArena-Pro",
              "swe-context-bench": "SWE-ContextBench", "tau2-banking": r"\tautwo{} banking",
              "longmemeval-s": "LongMemEval-S", "alfworld": "ALFWorld", "locomo": "LoCoMo",
              "longmemeval-s-120": "LongMemEval-S sample"}
rows = []
for key, label in DATA_LABEL.items():
    b = J["benchmarks"].get(key) or J["memory_recall"][key]
    pre = (BENCH.get(key) or RECALL[key])
    put(pre + "License", tex_escape(b["license"]))
    parts = re.split(r"(https?://\S+)", b["dataset_url"])
    cell = "".join(r"\url{" + x.rstrip(";,") + "}" + (x[len(x.rstrip(";,")):]) if x.startswith("http") else tex_escape(x)
                   for x in parts)
    rows.append(label + r" & \parbox[t]{8.2cm}{\raggedright\footnotesize " + cell + r"\strut} & " + M(pre + "License") + r" \\")
open(os.path.join(TAB, "data.tex"), "w").write("\n".join(rows) + "\n")

# Labels in the appendix table must not leak digits that are not macros.
for line in open(os.path.join(TAB, "all.tex")):
    stripped = re.sub(r"\\[A-Za-z]+|\[[0-9.]+(cm|pt)\]|\{[0-9.]+cm\}|\[\d+pt\]", "", line)
    for tok in re.findall(r"\d+(?:\.\d+)?", stripped):
        # allow numbers that are in the label text only when they match a macro body
        assert any(re.search(r"(?<![\d.])" + re.escape(tok) + r"(?![\d.])", v) for v in MACROS.values()), \
            f"appendix label number {tok} not backed by a macro: {line.strip()}"

# ----------------------------------------------------------------------------
# write numbers.tex
# ----------------------------------------------------------------------------

out = [
    "% Generated by gen_numbers.py from numbers.json. Do not edit by hand.",
    "% One \\newcommand per printed number. Values are printed as stored (one decimal, half-up from raw).",
]
for k in sorted(MACROS):
    note = f"  % {NOTES[k]}" if k in NOTES else ""
    out.append(f"\\newcommand{{\\{k}}}{{{MACROS[k]}}}{note}")
open(os.path.join(HERE, "numbers.tex"), "w").write("\n".join(out) + "\n")
print(f"numbers.tex: {len(MACROS)} macros; tables: larger, adds, generic, all; figures/fig5_data.json")
