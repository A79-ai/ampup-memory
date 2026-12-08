#!/usr/bin/env python3
"""Paired comparison of memory arms against the baseline on the same ORCA-bench tasks.

Rows come from compare_to_paper.trial_rows (latest scored trial per task and arm).
Baseline trials are the ones without an arm suffix; arm trials are <hash>-<arm>.
For each arm vs the baseline (and arm vs arm), on tasks both scored:
mean difference with a 95% CI from a bootstrap over incidents (qid), since
about 8 tasks share each incident.

    python paired_compare.py <job dirs...> --tasks-dir tasks/orca-bench [--ids subset.txt] [--json out.json]
"""
import argparse
import collections
import json
import os
import random
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from compare_to_paper import trial_rows  # noqa: E402

METRICS = [  # (label, key, rows it applies to)
    ("RCA accuracy, Medium", "accuracy", lambda r: r["tier"] == "medium" and not r["control"]),
    ("RCA accuracy, Hard", "accuracy", lambda r: r["tier"] == "hard" and not r["control"]),
    ("RCA accuracy, Medium + Hard", "accuracy", lambda r: r["tier"] in ("medium", "hard") and not r["control"]),
    ("RCA depth, Medium + Hard", "depth", lambda r: r["tier"] in ("medium", "hard") and not r["control"]),
    ("Flags named per task, M + H", "flags_named", lambda r: r["tier"] in ("medium", "hard") and not r["control"]),
    ("Hallucination, M + H", "hallucinate", lambda r: r["tier"] in ("medium", "hard") and not r["control"]),
    ("Empty report, M + H", "empty", lambda r: r["tier"] in ("medium", "hard") and not r["control"]),
    ("Control false positive", "fp", lambda r: r["control"]),
]
PCT = {"accuracy", "depth", "hallucinate", "empty", "fp"}


def value(r, key):
    if key == "fp":
        return float(r["depth"] < 1.0)  # same rule as compare_to_paper: control scored below 1 = false positive
    v = r.get(key)
    return None if v is None else float(v)


def paired(a_rows, b_rows, key, keep, iters=4000, seed=7):
    a = {r["task"]: r for r in a_rows if keep(r)}
    b = {r["task"]: r for r in b_rows if keep(r)}
    pairs = [(a[t]["qid"], value(a[t], key), value(b[t], key)) for t in sorted(a.keys() & b.keys())
             if value(a[t], key) is not None and value(b[t], key) is not None]
    if not pairs:
        return None
    by = collections.defaultdict(list)
    for q, x, y in pairs:
        by[q].append(y - x)
    qs = list(by)
    diff = sum(d for q in qs for d in by[q]) / len(pairs)
    rng = random.Random(seed)
    boots = []
    for _ in range(iters):
        sample = [rng.choice(qs) for _ in qs]
        n = sum(len(by[q]) for q in sample)
        boots.append(sum(d for q in sample for d in by[q]) / n)
    boots.sort()
    lo, hi = boots[int(0.025 * iters)], boots[int(0.975 * iters) - 1]
    base = sum(x for _, x, _ in pairs) / len(pairs)
    arm = sum(y for _, _, y in pairs) / len(pairs)
    return dict(n=len(pairs), incidents=len(qs), base=base, arm=arm, diff=diff, lo=lo, hi=hi)


def fmt(s, key):
    if not s:
        return "—"
    k = 100 if key in PCT else 1
    d = 1 if key in PCT else 2
    sig = "" if s["lo"] <= 0 <= s["hi"] else " *"
    return (f"{s['base'] * k:.{d}f} → {s['arm'] * k:.{d}f} | {s['diff'] * k:+.{d}f} "
            f"[{s['lo'] * k:+.{d}f}, {s['hi'] * k:+.{d}f}]{sig} (n={s['n']})")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("job_dirs", nargs="+")
    ap.add_argument("--tasks-dir", required=True)
    ap.add_argument("--ids")
    ap.add_argument("--json")
    a = ap.parse_args()
    rows, skipped = trial_rows(a.job_dirs, a.tasks_dir)
    if a.ids:
        ids = {l.strip() for l in open(a.ids) if l.strip()}
        rows = [r for r in rows if r["task"] in ids]
    arms = collections.defaultdict(list)
    for r in rows:
        arms[r["arm"] or "base"].append(r)
    print(f"scored per arm: { {k: len(v) for k, v in arms.items()} }; excluded: {dict(skipped)}")
    out = {}
    names = ["base"] + sorted(k for k in arms if k != "base")
    comps = [("base", k) for k in names[1:]] + [(x, y) for i, x in enumerate(names[1:]) for y in names[i + 2:]]
    for x, y in comps:
        print(f"\n## {y} vs {x}  ({x} → {y} | difference [95% CI, incident bootstrap]; * = CI excludes 0)\n")
        print("| Metric | Result |\n|---|---|")
        for label, key, keep in METRICS:
            s = paired(arms[x], arms[y], key, keep)
            out[f"{y}_vs_{x}:{label}"] = s
            print(f"| {label} | {fmt(s, key)} |")
    print("\n## Per arm: cost and memory use\n")
    print("| Arm | Trials | Agent $ | Mean steps | Hit turn cap | Read /app/memory |\n|---|---|---|---|---|---|")
    for k in names:
        rs = arms[k]
        read = 0
        for r in rs:
            try:
                tr = json.load(open(os.path.join(r["trial"], "agent", "trajectory.json")))
                ks = " ".join(str((tc.get("arguments") or {}).get("keystrokes", ""))
                              for s in tr.get("steps", []) for tc in (s.get("tool_calls") or []))
                read += "/app/memory" in ks
            except (OSError, json.JSONDecodeError):
                pass
        cap = sum(1 for r in rs if r["steps"] >= 150)
        print(f"| {k} | {len(rs)} | {sum(r['cost'] for r in rs):.2f} | "
              f"{sum(r['steps'] for r in rs) / max(len(rs), 1):.1f} | {cap} | {read} |")
    if a.json:
        json.dump(out, open(a.json, "w"), indent=1)


if __name__ == "__main__":
    main()
