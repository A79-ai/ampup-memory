"""τ²-bench banking: rows from each suite's score files, suites/<suite>/results/<run>.json.

The arm is the run's name as committed (it encodes agent, memory, customer and attempt) and each
run is its own session, since every run was launched on its own. Per task:

* `pass` is the recorded grade (reward 1) and `pass_adjusted` adds the flips that
  suites/tau-banking-10/regrade.py lists in the suite's results/adjusted.json;
* the agent and customer models, duration and tokens come from the run's packed tau2 results
  (results/traces/<run>.results.json) when the suite kept them;
* steps count the agent's turns in the task's trace (traces/<run>/task_NNN.json).

Corpus2skill's recorded rewards are already its relaxed grade; its README describes both.
"""
import glob
import json
import os

from evals import results as R

SUITES = os.path.join(R.ROOT, "suites")


def _load(p):
    try:
        with open(p) as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


def _first(paths):
    return next((p for p in paths if os.path.exists(p)), None)


def _raw(suite_dir, run):
    names = [run, run.removesuffix("_97")]
    p = _first([os.path.join(suite_dir, d, f"{n}.results.json") for n in names for d in ("results/traces", "traces")])
    return p, (_load(p) if p else None)


def _trace(suite_dir, run, task_id, trial):
    names = [run, run.removesuffix("_97")]
    files = [f"{task_id}.json"] if not trial else [f"{task_id}_trial{trial}.json"]
    return _first([os.path.join(suite_dir, "traces", n, f) for n in names for f in files])


def _usage(sim):
    tin = tout = 0
    seen = False
    for m in sim.get("messages") or []:
        u = m.get("usage") if m.get("role") == "assistant" else None
        if u:
            seen = True
            tin += u.get("prompt_tokens") or 0
            tout += u.get("completion_tokens") or 0
    return (tin, tout) if seen else (None, None)


def run():
    written = []
    for suite_dir in sorted(glob.glob(os.path.join(SUITES, "*"))):
        suite = os.path.basename(suite_dir)
        adjusted = _load(os.path.join(suite_dir, "results", "adjusted.json")) or {}
        for p in sorted(glob.glob(os.path.join(suite_dir, "results", "*.json"))):
            run_name = os.path.basename(p)[:-5]
            score = _load(p)
            if run_name == "adjusted" or not isinstance(score, dict) or not isinstance(score.get("tasks"), list):
                continue
            raw_path, raw = _raw(suite_dir, run_name)
            sims = {}
            if raw:
                for s in raw.get("simulations") or []:
                    sims.setdefault(s["task_id"], []).append(s)
            info = (raw or {}).get("info") or {}
            agent, user = info.get("agent_info") or {}, info.get("user_info") or {}
            setup = {"system": score.get("system"),
                     "agent_llm": agent.get("llm") or score.get("agent_llm"), "agent_llm_args": agent.get("llm_args"),
                     "user_llm": user.get("llm") or score.get("user_llm"), "user_llm_args": user.get("llm_args"),
                     "retrieval_config": info.get("retrieval_config") or score.get("retrieval_config"),
                     "tau2_commit": info.get("git_commit"), "raw_results": R.rel(raw_path) if raw_path else None}
            flips = set((adjusted.get(run_name) or {}).get("adjusted_flips") or [])
            n = len(score["tasks"])
            rows = []
            for t in score["tasks"]:
                tid = t["task_id"]
                ss = sims.get(tid) or []
                sim = ss[0] if len(ss) == 1 else None
                trial = (sim or {}).get("trial") or 0
                trace = _trace(suite_dir, run_name, tid, trial)
                tr = _load(trace) if trace else None
                steps = sum(1 for m in (tr or {}).get("messages") or [] if m.get("role") == "assistant") or None
                passed = float((t.get("reward") or 0) >= 1)
                tin, tout = _usage(sim) if sim else (None, None)
                rows.append(R.row(
                    benchmark="tau2-banking", split=f"banking-{n}", task=tid, arm=run_name,
                    model=setup["agent_llm"] or "unknown", run=trial, session=run_name,
                    metrics={"pass": passed, "reward": t.get("reward"),
                             "pass_adjusted": float(passed or tid in flips) if run_name in adjusted else None,
                             "kb_searches": t.get("kb_searches"), "required_doc_recall": t.get("required_doc_recall")},
                    grader={"basis": ((sim or {}).get("reward_info") or {}).get("reward_basis"),
                            "adjusted_by": "regrade.py" if tid in flips else None},
                    cost_usd=t.get("cost_usd"), tokens_in=tin, tokens_out=tout, steps=steps,
                    latency_s=(sim or {}).get("duration"),
                    error=None if t.get("reward") is not None else "no reward",
                    trace=R.rel(trace) if trace else None, setup=setup,
                    source={"importer": "tau2", "path": R.rel(p), "suite": suite}))
            written.append((R.write(rows, "tau2-banking", suite, run_name), len(rows)))
    return written
