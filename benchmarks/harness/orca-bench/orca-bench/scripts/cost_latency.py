#!/usr/bin/env python3
"""Per-trial cost, tokens, steps and agent time for the baseline and memory arms on the same tasks.

Rows come from compare_to_paper.trial_rows (latest scored trial per task and arm), as in paired_compare.py.
The baseline ran without a step cap, so it is also replayed with the arms' cap ("base_capped"):
cost, tokens and time summed over its first --cap agent steps. Differences against the baseline and
the capped baseline get a 95% CI from a bootstrap over incidents (qid).

    python cost_latency.py <job dirs...> --tasks-dir tasks/orca-bench [--ids subset.txt] [--cap 150]
"""
import argparse
import collections
import datetime as dt
import json
import os
import random
import statistics as st
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from compare_to_paper import trial_rows  # noqa: E402


def ts(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))


def measure(r, cap=None):
    res = json.load(open(os.path.join(r["trial"], "result.json")))
    tr = json.load(open(os.path.join(r["trial"], "agent", "trajectory.json")))
    ae = res["agent_execution"]
    t0 = ts(ae["started_at"])
    ag = [s for s in tr["steps"] if s.get("source") == "agent"]
    api = (res.get("agent_result") or {}).get("metadata", {}).get("api_request_times_msec") or []
    capped = cap is not None and len(ag) > cap
    use = ag[:cap] if capped else ag
    m = [s.get("metrics") or {} for s in use]
    if capped:  # the next step's timestamp is when the cap would have ended the trial
        wall = (ts(ag[cap]["timestamp"]) - t0).total_seconds()
        api = api[:cap]
    else:
        wall = (ts(ae["finished_at"]) - t0).total_seconds()
    waits = sum(float((tc.get("arguments") or {}).get("duration") or 0)
                for s in use for tc in (s.get("tool_calls") or []))
    return dict(cost=sum(x.get("cost_usd") or 0 for x in m), inp=sum(x.get("prompt_tokens") or 0 for x in m),
                cached=sum(x.get("cached_tokens") or 0 for x in m), out=sum(x.get("completion_tokens") or 0 for x in m),
                steps=len(use) + 1,  # + the task prompt, matching paired_compare's step count
                wall=wall, llm=sum(api) / 1000, calls=len(api), waits=waits, qid=r["qid"],
                solved=not r["control"] and (r["accuracy"] or 0) >= 1)


def boot(a, b, key, iters=4000, seed=7):
    common = sorted(set(a) & set(b))
    byq = collections.defaultdict(list)
    for t in common:
        byq[a[t]["qid"]].append(b[t][key] - a[t][key])
    qs = sorted(byq)
    rnd = random.Random(seed)
    obs = sum(sum(byq[q]) for q in qs) / len(common)
    out = []
    for _ in range(iters):
        s = [rnd.choice(qs) for _ in qs]
        out.append(sum(sum(byq[q]) for q in s) / sum(len(byq[q]) for q in s))
    out.sort()
    return obs, out[int(.025 * iters)], out[int(.975 * iters)]


def q(v, p):
    v = sorted(v)
    return v[min(len(v) - 1, int(p * len(v)))]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("job_dirs", nargs="+")
    ap.add_argument("--tasks-dir", required=True)
    ap.add_argument("--ids")
    ap.add_argument("--cap", type=int, default=150)
    a = ap.parse_args()
    rows, _ = trial_rows(a.job_dirs, a.tasks_dir)
    ids = {l.strip() for l in open(a.ids) if l.strip()} if a.ids else None
    latest = {}
    for r in rows:
        if ids is None or r["task"] in ids:
            k = (r["task"], r["arm"] or "base")
            if k not in latest or r["finished_at"] > latest[k]["finished_at"]:
                latest[k] = r
    arms = collections.defaultdict(dict)
    for (task, arm), r in latest.items():
        arms[arm][task] = measure(r)
        if arm == "base":
            arms["base_capped"][task] = measure(r, a.cap)
    names = [n for n in ("base", "base_capped") if n in arms] + sorted(k for k in arms if not k.startswith("base"))

    def V(d, k):
        return [x[k] for x in d.values()]

    table = [
        ("Trials", lambda d: str(len(d))),
        ("Total agent cost ($)", lambda d: f"{sum(V(d, 'cost')):.2f}"),
        ("Cost per trial, median ($)", lambda d: f"{st.median(V(d, 'cost')):.4f}"),
        ("Cost per trial, mean ($)", lambda d: f"{st.mean(V(d, 'cost')):.4f}"),
        ("Cost per trial, p90 ($)", lambda d: f"{q(V(d, 'cost'), .9):.4f}"),
        ("Cost per solved Medium + Hard task ($)", lambda d: f"{sum(V(d, 'cost')) / max(1, sum(V(d, 'solved'))):.2f}"),
        ("Input tokens per trial (thousands)", lambda d: f"{st.mean(V(d, 'inp')) / 1e3:,.0f}"),
        ("Share of input tokens cached", lambda d: f"{sum(V(d, 'cached')) / max(1, sum(V(d, 'inp'))):.0%}"),
        ("Output tokens per trial (thousands)", lambda d: f"{st.mean(V(d, 'out')) / 1e3:.1f}"),
        ("Steps per trial, mean", lambda d: f"{st.mean(V(d, 'steps')):.1f}"),
        (f"Trials reaching {a.cap} agent steps", lambda d: str(sum(1 for x in d.values() if x["steps"] > a.cap))),
        ("Agent time per trial, median (min)", lambda d: f"{st.median(V(d, 'wall')) / 60:.1f}"),
        ("Agent time per trial, mean (min)", lambda d: f"{st.mean(V(d, 'wall')) / 60:.1f}"),
        ("Agent time per trial, p90 (min)", lambda d: f"{q(V(d, 'wall'), .9) / 60:.1f}"),
        ("Seconds per model call", lambda d: f"{sum(V(d, 'llm')) / max(1, sum(V(d, 'calls'))):.1f}"),
        ("Requested wait per step (s)", lambda d: f"{sum(V(d, 'waits')) / max(1, sum(V(d, 'steps')) - len(d)):.1f}"),
    ]
    print(f"Per trial; base_capped = the baseline's trials cut at agent step {a.cap}.\n")
    print("| Metric | " + " | ".join(names) + " |\n|---|" + "---|" * len(names))
    for label, f in table:
        print(f"| {label} | " + " | ".join(f(arms[n]) for n in names) + " |")
    print("\nDifferences per trial (arm minus reference) [95% CI, incident bootstrap]:\n")
    print("| Arm | Reference | Cost ($) | Agent time (min) | Steps | Input tokens (k) | Median cost ratio | Median time ratio |")
    print("|---|---|---|---|---|---|---|---|")
    for ref in ("base", "base_capped"):
        for n in names[2:]:
            cells = []
            for key, sc, fmt in (("cost", 1, "{:+.3f}"), ("wall", 1 / 60, "{:+.1f}"), ("steps", 1, "{:+.1f}"),
                                 ("inp", 1e-3, "{:+,.0f}")):
                o, lo, hi = boot(arms[ref], arms[n], key)
                cells.append(f"{fmt.format(o * sc)} [{fmt.format(lo * sc)}, {fmt.format(hi * sc)}]")
            common = [t for t in arms[n] if t in arms[ref]]
            cr = st.median(arms[n][t]["cost"] / arms[ref][t]["cost"] for t in common if arms[ref][t]["cost"] > 0)
            wr = st.median(arms[n][t]["wall"] / arms[ref][t]["wall"] for t in common if arms[ref][t]["wall"] > 0)
            print(f"| {n} | {ref} | " + " | ".join(cells) + f" | {cr:.2f} | {wr:.2f} |")


if __name__ == "__main__":
    main()
