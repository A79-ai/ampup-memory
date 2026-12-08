#!/usr/bin/env python3
"""One-line progress summary of a memory-arms Harbor job, per arm."""
import collections, glob, json, os, sys
job = sys.argv[1]
def load(p):
    try:
        with open(p) as f: return json.load(f)
    except Exception: return None
trials = [d for d in glob.glob(os.path.join(job, "*__*")) if os.path.isdir(d)]
st = collections.defaultdict(lambda: collections.Counter()); cost = collections.Counter(); excs = collections.Counter()
for t in trials:
    arm = os.path.basename(t).split("__")[0].partition("-")[2]
    s = st[arm]; s["started"] += 1
    r = load(os.path.join(t, "result.json"))
    tr = load(os.path.join(t, "agent", "trajectory.json")) or {}
    steps = tr.get("steps") or []
    keys = json.dumps(steps)
    if "/app/memory" in keys: s["read_mem"] += 1
    if not r or not r.get("finished_at"): continue
    s["done"] += 1
    e = r.get("exception_info")
    if e: excs[e.get("exception_type", "?")] += 1; s["exc"] += 1
    d = load(os.path.join(t, "verifier", "reward-details.json")) or {}
    if d.get("error"): s["judge_err"] += 1
    if d.get("mode") == "empty_report": s["empty"] += 1
    if len(steps) >= 150: s["cap"] += 1
    rw = ((r.get("verifier_result") or {}).get("rewards")) or {}
    if d.get("mode") == "llm_judge": s["acc"] += rw.get("rca_accuracy", 0); s["judged"] += 1
    cost[arm] += ((tr.get("final_metrics") or {}).get("total_cost_usd") or 0)
parts = [f"{a}: done {s['done']}/{s['started']} readmem {s['read_mem']} empty {s['empty']} acc {s['acc']:.0f}/{s['judged']} cap {s['cap']} exc {s['exc']} jerr {s['judge_err']} ${cost[a]:.2f}" for a, s in sorted(st.items())]
print(" | ".join(parts) + f" | excs {dict(excs)} | load {os.getloadavg()[0]:.0f} | " + ("RUN_DONE" if os.path.exists(os.path.join(job, "RUN_DONE")) else "running"))
