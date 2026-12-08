#!/usr/bin/env python3
"""Figures generated from ../numbers.json (and figures/fig5_data.json, which
gen_numbers.py selects from numbers.json by the `comparable` flag).

Every number drawn is formatted by numfmt.py exactly as numbers.tex prints it.
No axis carries numeric tick labels: values are printed on the marks, so every
number in a figure is a numbers.json value.

Run: uv run --no-project --with matplotlib python gen_figures.py
"""
from __future__ import annotations

import json
import os
import sys

import matplotlib

matplotlib.use("pdf")
import matplotlib.pyplot as plt  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from numfmt import MINUS_TXT, ci, fmt1, signed  # noqa: E402

J = json.load(open(os.path.join(HERE, "..", "numbers.json")))
FIG = os.path.join(HERE, "figures")

plt.rcParams.update({
    "pdf.fonttype": 42,
    "font.family": "serif",
    "font.serif": ["STIXGeneral", "DejaVu Serif"],
    "mathtext.fontset": "stix",
    "font.size": 8,
    "axes.spines.top": False,
    "axes.spines.right": False,
    "axes.spines.left": False,
})

LIGHT = "#8db4e2"   # without memory
DARK = "#1f4e96"    # with AmpUp Memory
HELD = "#5b86c4"
GREY1, GREY2, GREY3 = "#c9c9c9", "#a3a3a3", "#6f6f6f"
INK = "#222222"


def S(v):
    return signed(v, MINUS_TXT)


def C(lo, hi):
    return ci(lo, hi, MINUS_TXT)


def arm(bkey, key):
    for a in J["benchmarks"][bkey]["arms"]:
        if a["key"] == key:
            return a
    raise KeyError(key)


def comp(bkey, base, arm_):
    for c in J["benchmarks"][bkey]["comparisons"]:
        if c["baseline_arm"] == base and c["arm"] == arm_:
            return c
    raise KeyError((bkey, base, arm_))


# ---------------------------------------------------------------------------
# Figure 1: without / with AmpUp Memory, every task benchmark (headline pairs)
# ---------------------------------------------------------------------------

HEAD = [
    ("orca-bench", "ORCA-bench", "root causes found", "vs Haiku alone"),
    ("dolphinbench", "DolphinBench", "requests passed", "vs Haiku reading files"),
    ("crmarena-pro", "CRMArena-Pro", "questions answered", "vs SQL only"),
    ("alfworld", "ALFWorld", "games solved", "vs Haiku alone"),
    ("swe-context-bench", "SWE-ContextBench", "issues resolved", "vs Haiku alone"),
    ("tau2-banking", "τ²-bench banking", "conversations passed", "vs reading every policy"),
    ("longmemeval-s", "LongMemEval-S", "questions right", "vs the whole history"),
]


def fig1():
    fig, ax = plt.subplots(figsize=(6.9, 2.75))
    w = 0.36
    top = 0
    for i, (bkey, name, metric, vs) in enumerate(HEAD):
        h = J["benchmarks"][bkey]["headline"]
        b, v = h["baseline"], h["value"]
        ax.bar(i - w / 2, b, w, color=LIGHT, edgecolor="none")
        ax.bar(i + w / 2, v, w, color=DARK, edgecolor="none")
        ax.text(i - w / 2, b + 1.2, fmt1(b), ha="center", va="bottom", fontsize=7, color=INK)
        ax.text(i + w / 2, v + 1.2, fmt1(v), ha="center", va="bottom", fontsize=7, color=INK, fontweight="bold")
        y = max(b, v) + 8.0
        ax.text(i, y + 4.6, S(h["diff"]), ha="center", va="bottom", fontsize=8, fontweight="bold", color=DARK)
        ax.text(i, y, C(*h["ci95"]), ha="center", va="bottom", fontsize=6.2, color=INK)
        top = max(top, y + 11)
        lab = f"{name}\n{metric}\n{vs}"
        if bkey == "dolphinbench":
            c = comp(bkey, "haiku-files-r4session", "haiku-procedures-notes-round4")
            lab += f"\nheld out: {S(c['diff'])}"
        ax.text(i, -4, lab, ha="center", va="top", fontsize=6.6, color=INK, linespacing=1.15)
    ax.set_xlim(-0.6, len(HEAD) - 0.4)
    ax.set_ylim(0, top)
    ax.set_xticks([])
    ax.set_yticks([])
    ax.axhline(0, color=INK, lw=0.6)
    from matplotlib.patches import Patch
    ax.legend(handles=[Patch(color=LIGHT, label="without AmpUp Memory"), Patch(color=DARK, label="with AmpUp Memory")],
              loc="upper left", frameon=False, ncol=2, fontsize=7, bbox_to_anchor=(0.0, 1.06))
    ax.set_ylabel("share of tasks (%)", fontsize=7)
    fig.subplots_adjust(left=0.04, right=0.995, top=0.95, bottom=0.25)
    fig.savefig(os.path.join(FIG, "fig1_headline.pdf"))
    plt.close(fig)


# ---------------------------------------------------------------------------
# Figure 5: gain over the same-session baseline, comparable pairs only
# ---------------------------------------------------------------------------


def fig5():
    data = json.load(open(os.path.join(FIG, "fig5_data.json")))
    n = sum(len(g["items"]) + 1 for g in data)
    height = 0.19 * n + 0.35
    fig, ax = plt.subplots(figsize=(6.9, height))
    lo_all = min(min(it["ci"][0] for g in data for it in g["items"]), 0)
    hi_all = max(it["ci"][1] for g in data for it in g["items"])
    yt, yl = [], []
    y = 0
    for g in data:
        ax.text(-0.005, y, g["label"], transform=ax.get_yaxis_transform(), ha="right", va="center",
                fontsize=7.2, fontweight="bold", color=INK)
        y += 1
        for it in g["items"]:
            nm = it["name"]
            amp = nm.startswith("AmpUp")
            if nm.startswith("AmpUp Memory, held"):
                col = HELD
            elif amp:
                col = DARK
            elif nm.startswith("Mem0"):
                col = GREY3
            elif "search" in nm:
                col = GREY1
            else:
                col = GREY2
            d = it["diff"]
            ax.barh(y, d, height=0.64, color=col, edgecolor="none")
            ax.plot(it["ci"], [y, y], color=INK, lw=0.7)
            for e in it["ci"]:
                ax.plot([e, e], [y - 0.17, y + 0.17], color=INK, lw=0.7)
            ax.text(hi_all + 1.0, y, f"{S(d)} {C(*it['ci'])}", ha="left", va="center", fontsize=6.8,
                    color=DARK if amp else INK, fontweight="bold" if amp else "normal")
            yt.append(y)
            yl.append(nm)
            y += 1
    ax.set_yticks(yt)
    ax.set_yticklabels(yl, fontsize=6.8)
    ax.tick_params(axis="y", length=0, pad=3)
    ax.set_ylim(y - 0.4, -0.6)
    ax.axvline(0, color=INK, lw=0.6)
    ax.set_xticks([])
    ax.spines["bottom"].set_visible(False)
    ax.set_xlim(lo_all - 0.5, hi_all + 13)
    fig.subplots_adjust(left=0.215, right=0.995, top=0.995, bottom=0.01)
    fig.savefig(os.path.join(FIG, "fig5_memory_systems.pdf"))
    plt.close(fig)


# ---------------------------------------------------------------------------
# Figure 7: ORCA-bench practice curve
# ---------------------------------------------------------------------------


def fig7():
    ef = J["benchmarks"]["orca-bench"]["extra_facts"]
    none = arm("orca-bench", "haiku-none")["accuracy"]
    pts = [
        ("procedure only\n(no runs)", arm("orca-bench", "haiku-ampup-procedure-only")["accuracy"], "same"),
        (f"first day\n{ef['practice_runs_day1']} runs", arm("orca-bench", "haiku-ampup-notes-day1")["accuracy"], "curve"),
        (f"second day\n{ef['practice_runs_day2']} runs", arm("orca-bench", "haiku-ampup-notes-day2")["accuracy"], "curve"),
        (f"advice from all\n{ef['practice_runs']} runs", arm("orca-bench", "haiku-ampup-notes")["accuracy"], "same"),
    ]
    fig, ax = plt.subplots(figsize=(3.3, 2.2))
    xs = list(range(len(pts)))
    ys = [p[1] for p in pts]
    ax.plot(xs, ys, color=DARK, lw=1.2, zorder=1)
    for x, (lab, yv, kind) in zip(xs, pts):
        if kind == "curve":
            ax.scatter([x], [yv], s=30, facecolor="white", edgecolor=DARK, lw=1.3, zorder=2)
        else:
            ax.scatter([x], [yv], s=30, color=DARK, zorder=2)
        ax.text(x, yv + 1.6, fmt1(yv), ha="center", va="bottom", fontsize=7.5, color=INK)
    ax.axhline(none, color=INK, lw=0.8, ls="--")
    ax.text(len(pts) - 0.6, none + 0.8, f"Haiku alone {fmt1(none)}", ha="right", va="bottom", fontsize=7)
    ax.set_xticks(xs)
    ax.set_xticklabels([p[0] for p in pts], fontsize=6.8)
    ax.set_yticks([])
    ax.set_ylim(0, max(ys) + 8)
    ax.set_xlim(-0.4, len(pts) - 0.5)
    ax.set_ylabel("root causes found (%)", fontsize=7)
    ax.scatter([], [], s=24, color=DARK, label="main run (Haiku alone in the same session)")
    ax.scatter([], [], s=24, facecolor="white", edgecolor=DARK, label="separate session")
    ax.legend(loc="upper left", frameon=False, fontsize=6.5, handletextpad=0.2)
    fig.subplots_adjust(left=0.08, right=0.99, top=0.98, bottom=0.2)
    fig.savefig(os.path.join(FIG, "fig7_orca_practice.pdf"))
    plt.close(fig)


if __name__ == "__main__":
    fig1()
    fig5()
    fig7()
    print("figures: fig1_headline.pdf fig5_memory_systems.pdf fig7_orca_practice.pdf")
