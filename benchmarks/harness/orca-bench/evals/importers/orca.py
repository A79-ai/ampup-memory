"""ORCA-bench: rows from the Harbor trial folders under orca-bench/runs/<run>/<job>/<trial>/.

One row per task and arm per run folder: the latest trial with a verdict, as
orca-bench/scripts/compare_to_paper.trial_rows picks it (rejudge/ over verifier/; unfinished and
unjudged trials don't count). A task with no judged trial gets a row with null metrics and the
reason in `error`. Trials under superseded/ are left out, as the run's own scripts leave them out.

Task metadata (incident, tier, control) comes from orca-bench/task_meta.json, which
`python -m evals import orca --tasks-dir <orca-bench tasks>` writes from the benchmark's task.toml
files; it holds no answers.
"""
import collections
import datetime
import glob
import json
import os
import tomllib

from evals import results as R

ORCA = os.path.join(R.ROOT, "orca-bench")
RUNS = os.path.join(ORCA, "runs")
META = os.path.join(ORCA, "task_meta.json")
SUBSET = os.path.join(RUNS, "memory-arms-1", "subset_ids.txt")


def _load(p):
    try:
        with open(p) as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


def write_meta(tasks_dir):
    meta = {}
    for p in sorted(glob.glob(os.path.join(tasks_dir, "*", "task.toml"))):
        with open(p, "rb") as f:
            m = tomllib.load(f).get("metadata", {})
        meta[os.path.basename(os.path.dirname(p))] = {
            "qid": m.get("qid"), "tier": m.get("difficulty"), "control": m.get("section") == "control"}
    with open(META, "w") as f:
        json.dump(meta, f, indent=0, sort_keys=True)
        f.write("\n")
    return len(meta)


def _seconds(span):
    try:
        a, b = (datetime.datetime.fromisoformat(span[k].replace("Z", "+00:00")) for k in ("started_at", "finished_at"))
        return (b - a).total_seconds()
    except (KeyError, TypeError, AttributeError, ValueError):
        return None


def _trial(path):
    """What one trial folder says: identity, verdict (or why there is none), cost and time."""
    task, _, arm = os.path.basename(path).split("__")[0].partition("-")
    src = "rejudge" if os.path.exists(os.path.join(path, "rejudge", "reward.json")) else "verifier"
    rew = _load(os.path.join(path, src, "reward.json"))
    det = _load(os.path.join(path, src, "reward-details.json")) or {}
    strict = _load(os.path.join(path, "rejudge", "strict.json")) if src == "rejudge" else None
    res = _load(os.path.join(path, "result.json")) or {}
    cfg = _load(os.path.join(path, "config.json")) or {}
    why = None
    if not res.get("finished_at"):
        why = "unfinished"
    elif not rew or det.get("error") or "reward" not in rew:
        why = "no verdict"
    traj = _load(os.path.join(path, "agent", "trajectory.json")) or {}
    fm = traj.get("final_metrics") or {}
    agent = cfg.get("agent") or {}
    return dict(task=task, arm=arm or "base", path=path, src=src, rew=rew, det=det, strict=strict, res=res, why=why,
                exception=(res.get("exception_info") or {}).get("exception_type"),
                model=agent.get("model_name") or "unknown",
                setup={"agent": agent.get("name"), **{k: v for k, v in (agent.get("kwargs") or {}).items()
                                                      if k in ("temperature", "reasoning_effort", "max_turns")}},
                steps=len(traj.get("steps") or []) or None,
                tokens_in=fm.get("total_prompt_tokens"), tokens_out=fm.get("total_completion_tokens"),
                cost=fm.get("total_cost_usd"), latency=_seconds(res.get("agent_execution")))


def _row(t, run, meta, subset, retries):
    m = meta.get(t["task"], {})
    control = bool(m.get("control"))
    metrics = {k: None for k in ("depth", "accuracy", "hallucinate", "empty", "false_alarm", "flags_named", "causes")}
    grader = None
    if not t["why"]:
        rew, det = t["rew"], t["det"]
        rubrics = (det.get("nested") or {}).get("rubrics") or []
        depth = float(rew["reward"])
        metrics.update(depth=depth, empty=float(det.get("mode") == "empty_report"))
        if control:
            metrics["false_alarm"] = float(depth < 1.0)  # a control scored below 1 named a cause that isn't there
        else:
            metrics.update(accuracy=float(rew.get("rca_accuracy", 0)), hallucinate=float(rew.get("hallucinate_any", 0)),
                           flags_named=float(sum(1 for x in rubrics if x.get("feature_flag_match"))),
                           causes=float(len(rubrics)))
        st = t.get("strict")   # orca-bench/scripts/strict_judge.py: right times, and no cause that isn't one
        if st:
            if control:
                metrics["strict_false_alarm"] = float(st["strict_false_alarm"])
            else:
                metrics.update({k: (None if st.get(k) is None else float(st[k]))
                                for k in ("strict_accuracy", "precision", "recall", "f1", "time_ok")},
                               extras=float(len(st.get("extras") or [])))
        grader = {"judge": det.get("model"), "effort": det.get("reasoning_effort"), "mode": det.get("mode"),
                  "rejudged": t["src"] == "rejudge", "strict": bool(t.get("strict")), "ref": R.rel(os.path.join(t["path"], t["src"], "reward-details.json"))}
    trace = os.path.join(t["path"], "agent", "trajectory.json")
    return R.row(benchmark="orca-bench", split="test", task=t["task"], unit=m.get("qid") or t["task"],
                 attrs={"qid": m.get("qid"), "tier": m.get("tier"), "control": control, "subset293": t["task"] in subset},
                 arm=t["arm"], model=t["model"], run=0, session=run, metrics=metrics, grader=grader,
                 cost_usd=t["cost"], tokens_in=t["tokens_in"], tokens_out=t["tokens_out"], steps=t["steps"],
                 latency_s=t["latency"], error=t["why"] or t["exception"], retries=retries,
                 trace=R.rel(trace) if os.path.exists(trace) else None, setup=t["setup"],
                 source={"importer": "orca", "path": R.rel(t["path"])})


def run(tasks_dir=None):
    if tasks_dir:
        print(f"task_meta.json: {write_meta(tasks_dir)} tasks")
    meta = _load(META) or {}
    with open(SUBSET) as f:
        subset = {line.strip() for line in f if line.strip()}
    written = []
    for run_dir in sorted(glob.glob(os.path.join(RUNS, "*"))):
        name = os.path.basename(run_dir)
        jobs = [j for j in sorted(glob.glob(os.path.join(run_dir, "*"))) if os.path.basename(j) != "superseded"
                and any(os.path.exists(os.path.join(t, "config.json")) for t in glob.glob(os.path.join(j, "*__*")))]
        by = collections.defaultdict(list)
        for job in jobs:
            for p in sorted(glob.glob(os.path.join(job, "*__*"))):
                if os.path.isdir(p):
                    t = _trial(p)
                    by[(t["task"], t["arm"])].append(t)
        arms = collections.defaultdict(list)
        for (task, arm), ts in by.items():
            judged = [t for t in ts if not t["why"]]
            pick = max(judged or ts, key=lambda t: t["res"].get("finished_at") or "")
            arms[arm].append(_row(pick, name, meta, subset, len(ts) - 1))
        for arm, rows in sorted(arms.items()):
            written.append((R.write(rows, "orca-bench", name, arm), len(rows)))
    return written
