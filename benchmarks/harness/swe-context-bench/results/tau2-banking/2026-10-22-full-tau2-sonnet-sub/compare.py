#!/usr/bin/env python3
"""Sonnet 5.5 alone through `claude -p` (the subscription), at full size, against Haiku 5.5 alone, Haiku 5.5 with
AmpUp's notes, and OpenRouter's Sonnet on each mini's tasks (exp/full-sonnet-sub).

    python3 results/tau2-banking/2026-10-22-full-tau2-sonnet-sub/compare.py tau2|orca|swe

writes compare.json into that row's Sonnet session. Every pair is evals.stats.paired: Sonnet minus the other side per
task (a task's runs averaged first), a 95% bootstrap over the row's unit (the task; on ORCA the qid, and beside it a
bootstrap over incidents, the qid's first two parts, as orca-bench/runs/full-orca-1/analyze.py gives it), the tasks
won and lost and an exact sign test. Only tasks both sides scored count; infrastructure failures are counted apart,
never as wrong. Every pair crosses sessions: Haiku's arms ran in the full arms sessions on OpenRouter, the minis'
OpenRouter Sonnet in their own sessions.

ORCA: accuracy covers the Medium and Hard tasks (a control has none); the 40 healthy controls are compared on false
alarm (lower is better). Its rows carry no cost (litellm can't price `claude-sonnet-5-5`), so cost per task is the
shim's log over the tasks. τ²: each row's setup.cost_parts splits the agent's API-equivalent cost (the shim's
usage.cost) from the GPT-5.2 customer's OpenRouter charge. SWE: the rows' cost is the shim's usage.cost, as or_proxy
logged it.
"""
import glob
import json
import os
import random
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import stats  # noqa: E402

RES = os.path.join(ROOT, "results")


def swe_sets():
    """SWE Full's target sets, as swe-context-bench/scripts/report_full_arms.py names them: the arms session headlines
    the 220 targets with no same-PR historical task (a memory arm can be served what was learned from the very fix)."""
    sys.path.insert(0, os.path.join(ROOT, "evals", "advice", "swe-context-bench", "full"))
    import own_fix
    split = own_fix.sets()
    lite = {x.strip() for x in open(os.path.join(ROOT, "swe-context-bench", "data", "full", "lite_ids.txt")) if x.strip()}
    return {"no same-PR task (220)": set(split["without_same_pr"]), "Lite (99)": lite,
            "outside Lite (258)": set(split["all"]) - lite}

ROWS = {
    "tau2": {
        "bench": "tau2-banking", "metric": "pass",
        "sonnet": "2026-10-22-full-tau2-sonnet-sub/files.jsonl",
        "haiku": {"Haiku alone (files)": "2026-10-22-full-tau2-arms/files.jsonl",
                  "Haiku + AmpUp notes, goal": "2026-10-22-full-tau2-arms/ampup-goal-notes.jsonl",
                  "Haiku + AmpUp notes, no goal": "2026-10-22-full-tau2-arms/ampup-nogoal-notes.jsonl"},
        "mini": {"OpenRouter Sonnet, mini (2026-10-22-mini-tau2-sonnet)": "2026-10-22-mini-tau2-sonnet/files.jsonl"},
    },
    "orca": {
        "bench": "orca-bench", "metric": "accuracy", "control_metric": "false_alarm",
        "sonnet": "2026-10-22-full-orca-sonnet-sub/none.jsonl",
        "haiku": {"Haiku alone (none)": "2026-10-22-full-orca-arms/none.jsonl",
                  "Haiku + AmpUp notes, goal": "2026-10-22-full-orca-arms/ampup-goal-notes.jsonl",
                  "Haiku + AmpUp notes, no goal": "2026-10-22-full-orca-arms/ampup-nogoal-notes.jsonl"},
        "mini": {"OpenRouter Sonnet, mini, re-judged (40.2%)":
                 "2026-10-21-mini-orca-sonnet/openrouter-rejudge/rows.jsonl",
                 "claude -p Sonnet, mini (22.0%)": "2026-10-21-mini-orca-sonnet/none.jsonl"},
        "shim_logs": "2026-10-22-full-orca-sonnet-sub/shim/*.jsonl",
    },
    "swe": {
        "bench": "swe-context-bench-full", "metric": "resolved", "mini_bench": "swe-context-bench",
        "sonnet": "2026-10-22-full-swe-sonnet-sub/none.jsonl",
        "haiku": {"Haiku alone (none)": "2026-10-22-full-swe-arms/none.jsonl",
                  "Haiku + AmpUp notes, goal": "2026-10-22-full-swe-arms/ampup-goal-notes.jsonl",
                  "Haiku + AmpUp notes, no goal": "2026-10-22-full-swe-arms/ampup-nogoal-notes.jsonl"},
        "mini": {"OpenRouter Sonnet, Lite (2026-10-22-mini-swe-sonnet)": "2026-10-22-mini-swe-sonnet/none.jsonl"},
    },
}


def load(cfg, rel, bench=None):
    p = os.path.join(RES, bench or cfg["bench"], rel)
    return [json.loads(x) for x in open(p) if x.strip()] if os.path.exists(p) else None


def incident(unit):
    return "-".join(unit.split("-")[:2])


def by_incident(base, arm, metric, iters=20000, seed=3):
    a, b = stats.pooled(base, metric), stats.pooled(arm, metric)
    cl = {}
    for t in sorted(a.keys() & b.keys()):
        cl.setdefault(incident(a[t]["unit"]), []).append(b[t]["value"] - a[t]["value"])
    if not cl:
        return None
    keys, rng, boots = list(cl), random.Random(seed), []
    for _ in range(iters):
        pick = [rng.choice(keys) for _ in keys]
        boots.append(sum(sum(cl[k]) for k in pick) / sum(len(cl[k]) for k in pick))
    boots.sort()
    return {"incidents": len(keys), "lo": boots[int(0.025 * iters)], "hi": boots[int(0.975 * iters) - 1]}


def side(rows, metric):
    got = [r for r in rows if stats.value(r, metric) is not None]
    p = stats.pooled(got, metric)
    return {"rows": len(rows), "scored": len(got), "tasks": len(p),
            "accuracy": sum(v["value"] for v in p.values()) / len(p) if p else None,
            "failed": sum(1 for r in rows if r.get("error") and not any(v is not None for v in r["metrics"].values()))}


def pair(base, arm, metric, orca):
    p = stats.paired(base, arm, metric)
    if not p:
        return None
    out = {k: p[k] for k in ("n", "units", "base", "arm", "diff", "lo", "hi", "wins", "losses", "p", "same_session")}
    if orca:
        out["by_incident"] = by_incident(base, arm, metric)
    return out


def costs(cfg, rows):
    if cfg["bench"] == "tau2-banking":
        parts = [(r.get("setup") or {}).get("cost_parts") for r in rows]
        parts = [p for p in parts if p]   # a failed row has no conversation, so no cost parts
        agent = sum(p.get("agent_api_equivalent") or 0 for p in parts)
        cust = sum(p.get("customer_openrouter") or 0 for p in parts)
        return {"conversations": len(parts), "agent_api_equivalent_total": agent, "customer_openrouter_total": cust,
                "agent_api_equivalent_per_conversation": agent / len(parts) if parts else None,
                "customer_openrouter_per_conversation": cust / len(parts) if parts else None,
                "note": "over the conversations scored; the shims' logs hold every call, failed attempts' included"}
    scored = [r for r in rows if any(v is not None for v in (r.get("metrics") or {}).values())
              and not (r.get("error") and all(v is None for v in r["metrics"].values()))]
    if cfg.get("shim_logs"):
        # ORCA's rows carry tokens but no cost: each scored trial is priced at the shim's own blended rates (input
        # tokens at what the shim's calls paid per input token, cache reads and writes included; output at $10/M)
        calls = [json.loads(x) for f in sorted(glob.glob(os.path.join(RES, cfg["bench"], cfg["shim_logs"])))
                 for x in open(f) if x.strip()]
        calls = [c for c in calls if "in" in c]
        usd = sum(c.get("usd") or 0 for c in calls)
        out_usd = sum(c.get("out") or 0 for c in calls) * 10 / 1e6
        rate_in = (usd - out_usd) / max(1, sum(c.get("in") or 0 for c in calls))
        est = [(r.get("tokens_in") or 0) * rate_in + (r.get("tokens_out") or 0) * 10 / 1e6 for r in scored]
        return {"scored_trials": len(scored), "shim_calls": len(calls), "shim_api_equivalent_total": usd,
                "api_equivalent_per_scored_trial_estimated": sum(est) / len(est) if est else None,
                "api_equivalent_scored_trials_estimated_total": sum(est),
                "blended_input_usd_per_mtok": rate_in * 1e6, "openrouter": 0.0,
                "note": "the shim's log holds every call, failed attempts' included; a scored trial's cost is "
                        "estimated from its row's tokens at the shim's blended rates"}
    usd = sum(r.get("cost_usd") or 0 for r in scored)
    return {"scored_runs": len(scored), "api_equivalent_scored_total": usd,
            "api_equivalent_per_scored_run": usd / len(scored) if scored else None,
            "api_equivalent_all_attempts_total": sum(r.get("cost_usd") or 0 for r in rows), "openrouter": 0.0,
            "note": "rows' cost_usd: the shim's API-equivalent cost as or_proxy logged it"}


def fmt(p):
    if not p:
        return "-"
    s = (f"{100 * p['diff']:+.1f} [{100 * p['lo']:+.1f}, {100 * p['hi']:+.1f}]")
    if p.get("by_incident"):
        s += f" / incidents [{100 * p['by_incident']['lo']:+.1f}, {100 * p['by_incident']['hi']:+.1f}]"
    return (s + f"  W/L {p['wins']}/{p['losses']}  p={p['p']:.2g}  n={p['n']}  "
            f"({100 * p['base']:.1f} -> {100 * p['arm']:.1f})")


def main():
    which = sys.argv[1] if len(sys.argv) > 1 else "tau2"
    cfg = ROWS[which]
    orca = which == "orca"
    sonnet = load(cfg, cfg["sonnet"])
    if sonnet is None:
        sys.exit(f"no rows yet: {cfg['sonnet']}")
    metrics = [cfg["metric"]] + ([cfg["control_metric"]] if orca else [])
    out = {"benchmark": cfg["bench"], "sonnet": cfg["sonnet"], "metrics": metrics, "sides": {}, "pairs": {},
           "cost": costs(cfg, sonnet)}
    subsets = swe_sets() if which == "swe" else {}
    if which in ("tau2", "orca"):   # the mini's tasks, and the rest of the full benchmark (all the Haiku arms ran)
        mini = {r["task"] for r in load(cfg, next(iter(cfg["mini"].values())))}
        every = {r["task"] for r in load(cfg, next(iter(cfg["haiku"].values())))}
        subsets = {f"the mini's {len(mini)} tasks": mini, f"the other {len(every - mini)} tasks": every - mini}
    out["subsets"] = {}
    for m in metrics:
        out["sides"][m] = {"Sonnet via claude -p (full)": side(sonnet, m)}
        out["pairs"][m] = {}
        for group in ("haiku", "mini"):
            for label, rel in cfg[group].items():
                other = load(cfg, rel, cfg.get("mini_bench") if group == "mini" else None)
                if other is None:
                    out["sides"][m][label] = f"not found: {rel}"
                    continue
                out["sides"][m][label] = side(other, m)
                out["pairs"][m][f"Sonnet via claude -p - {label}"] = pair(other, sonnet, m, orca)
                if group != "haiku":
                    continue
                for name, keep in subsets.items():
                    sub = out["subsets"].setdefault(m, {}).setdefault(name, {})
                    sub.setdefault("Sonnet via claude -p (full)", side([r for r in sonnet if r["task"] in keep], m))
                    sub[f"Sonnet via claude -p - {label}"] = pair([r for r in other if r["task"] in keep],
                                                                  [r for r in sonnet if r["task"] in keep], m, orca)
    path = os.path.join(RES, cfg["bench"], os.path.dirname(cfg["sonnet"]), "compare.json")
    json.dump(out, open(path, "w"), indent=1)
    for m in metrics:
        print(f"== {cfg['bench']} {m}")
        for k, v in out["sides"][m].items():
            print(f"  {k:58s} " + (v if isinstance(v, str) else
                  f"{v['scored']}/{v['rows']} scored, {100 * (v['accuracy'] or 0):.1f}% over {v['tasks']} tasks"))
        for k, v in out["pairs"][m].items():
            print(f"  {k:78s} {fmt(v)}")
    for (m, name), sub in [((m, n), v) for m, d in out["subsets"].items() for n, v in d.items()]:
        print(f"== {m} on {name}")
        for k, v in sub.items():
            print(f"  {k:78s} " + (f"{100 * (v['accuracy'] or 0):.1f}% over {v['tasks']} tasks"
                                    if v and "accuracy" in v else fmt(v)))
    print("== cost", json.dumps(out["cost"]))
    print("wrote", os.path.relpath(path, ROOT))


if __name__ == "__main__":
    main()
