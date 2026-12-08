#!/usr/bin/env python3
"""One-line progress summary of an ORCA-bench Harbor job on the VM."""
import collections, glob, json, os, sys
job = sys.argv[1] if len(sys.argv) > 1 else "/opt/orca/jobs/full755-haiku55-medium"
def load(p):
    try:
        with open(p) as f: return json.load(f)
    except Exception: return None
trials = [d for d in glob.glob(os.path.join(job, "*__*")) if os.path.isdir(d)]
done = errs = judge_err = 0; modes = collections.Counter(); cost = 0.0; acc = []; excs = collections.Counter()
for t in trials:
    r = load(os.path.join(t, "result.json"))
    if not r or not r.get("finished_at"): continue
    done += 1
    e = r.get("exception_info")
    if e: excs[e.get("exception_type", "?")] += 1
    d = load(os.path.join(t, "verifier", "reward-details.json")) or {}
    if d.get("error"): judge_err += 1
    if d.get("mode"): modes[d["mode"]] += 1
    rw = ((r.get("verifier_result") or {}).get("rewards")) or {}
    if "rca_accuracy" in rw and d.get("mode") != "no_incident_llm_judge": acc.append(rw["rca_accuracy"])
    tr = load(os.path.join(t, "agent", "trajectory.json")) or {}
    cost += ((tr.get("final_metrics") or {}).get("total_cost_usd") or 0)
load1 = os.getloadavg()[0]
mem = dict(l.split(":") for l in open("/proc/meminfo").read().splitlines()[:3])
avail = int(mem["MemAvailable"].split()[0]) // 1048576
print(f"started {len(trials)} done {done}/755 | exceptions {dict(excs)} | judge errors {judge_err} | modes {dict(modes)} | "
      f"incident acc so far {sum(acc)}/{len(acc)} | agent ${cost:.2f} | load {load1:.0f} mem avail {avail}G | "
      f"{'RUN_DONE' if os.path.exists(os.path.join(job, 'RUN_DONE')) else 'running'}")
