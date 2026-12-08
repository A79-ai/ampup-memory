#!/usr/bin/env python3
"""Paired bootstrap for the AmpUp Memory benchmark ledger. One method for every benchmark.

Usage: paired_bootstrap.py BASELINE.csv ARM.csv [--group-col group] [--metric-col correct] [--seed 0] [--n 10000]
Each CSV has a header with at least task_id and the metric column (0/1 or a score). Optional `group` column:
when given, resampling is over groups (tasks sharing a question), as the benchmarks page describes.
Prints JSON: n, baseline mean, arm mean, diff (points, x100 for 0/1 metrics), 95% CI, wins, losses.
Only tasks present in both files are paired; the count of unpaired tasks is reported, never silently dropped.
"""
import csv, json, random, sys, argparse

def load(p, mcol):
    with open(p) as f:
        return {r["task_id"]: r for r in csv.DictReader(f)}

ap = argparse.ArgumentParser()
ap.add_argument("base"); ap.add_argument("arm")
ap.add_argument("--metric-col", default="correct"); ap.add_argument("--group-col", default=None)
ap.add_argument("--seed", type=int, default=0); ap.add_argument("--n", type=int, default=10000)
ap.add_argument("--scale", type=float, default=100.0)
a = ap.parse_args()
B, A = load(a.base, a.metric_col), load(a.arm, a.metric_col)
ids = sorted(set(B) & set(A))
unpaired = {"only_baseline": len(set(B) - set(A)), "only_arm": len(set(A) - set(B))}
d = {t: float(A[t][a.metric_col]) - float(B[t][a.metric_col]) for t in ids}
if a.group_col:
    groups = {}
    for t in ids:
        groups.setdefault(A[t].get(a.group_col) or B[t].get(a.group_col) or t, []).append(d[t])
    units = list(groups.values())
else:
    units = [[d[t]] for t in ids]
rng = random.Random(a.seed)
def mean_of(us):
    s = sum(sum(u) for u in us); n = sum(len(u) for u in us); return s / n
stats = sorted(mean_of([units[rng.randrange(len(units))] for _ in units]) for _ in range(a.n))
lo, hi = stats[int(0.025 * a.n)], stats[int(0.975 * a.n) - 1]
bm = sum(float(B[t][a.metric_col]) for t in ids) / len(ids)
am = sum(float(A[t][a.metric_col]) for t in ids) / len(ids)
print(json.dumps({"n": len(ids), "unpaired": unpaired, "baseline": round(bm * a.scale, 2), "arm": round(am * a.scale, 2),
  "diff": round((am - bm) * a.scale, 2), "ci95": [round(lo * a.scale, 2), round(hi * a.scale, 2)],
  "wins": sum(1 for v in d.values() if v > 0), "losses": sum(1 for v in d.values() if v < 0),
  "seed": a.seed, "resamples": a.n, "unit": "group" if a.group_col else "task"}))
