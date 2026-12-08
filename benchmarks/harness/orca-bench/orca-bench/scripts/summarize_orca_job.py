#!/usr/bin/env python3
"""Summarize a Harbor job directory from an ORCA-bench run.

For each trial it reads the task's task.toml metadata, the judge output
(rejudge/ if a post-hoc re-judge was run, else verifier/), the agent's
trajectory for steps and cost, and prints one row per trial plus the paper's
rollups: RCA accuracy, RCA depth (mean per-rubric score as % of 3),
hallucination rate, incident-time accuracy, and control false positives.

    python summarize_orca_job.py <job dir> --tasks-dir <dir with <hash>/task.toml> [--json out.json]
"""
import argparse
import glob
import json
import os
import sys
import tomllib


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


def judge_summary(details, rewards):
    """Flatten check_prediction.py's reward-details.json into the paper's metrics."""
    out = dict(mode=None, rca_accuracy=None, rca_depth=None, hallucinate=None,
               incident_time_ok=None, mechanism_ok=None, control_false_positive=None,
               flags_named=[], judge_error=None)
    if not details:
        return out
    out["mode"] = details.get("mode")
    if details.get("error"):
        out["judge_error"] = str(details["error"])[:160]
        return out
    rubrics = (details.get("nested") or {}).get("rubrics") or details.get("per_rubric") or []
    if out["mode"] == "no_incident_llm_judge":
        # control task: reward 1 means no incident was claimed in the quiet window
        out["control_false_positive"] = (rewards or {}).get("reward") == 0.0
        return out
    if out["mode"] == "empty_report":
        out["rca_accuracy"] = False
        out["rca_depth"] = 0.0
        out["hallucinate"] = False
        out["incident_time_ok"] = False
        out["mechanism_ok"] = False
        return out
    if rubrics:
        matches = [bool(r.get("feature_flag_match")) for r in rubrics]
        out["rca_accuracy"] = all(matches)
        out["rca_depth"] = sum(int(r.get("score", 0)) for r in rubrics) / len(rubrics)
        out["hallucinate"] = not any(matches)
        out["incident_time_ok"] = any(bool(r.get("incident_time_within_10min")) for r in rubrics)
        out["mechanism_ok"] = any(bool(r.get("mechanism_match")) for r in rubrics)
        out["flags_named"] = [r.get("feature_flag") for r in rubrics if r.get("feature_flag_match")]
    if rewards and "hallucinate_any" in rewards:
        out["hallucinate"] = bool(rewards["hallucinate_any"])
    return out


def trial_rows(job_dir, tasks_dir):
    rows = []
    for trial in sorted(glob.glob(os.path.join(job_dir, "*__*"))):
        if not os.path.isdir(trial):
            continue
        task = os.path.basename(trial).split("__")[0]
        meta = {}
        toml_path = os.path.join(tasks_dir, task, "task.toml") if tasks_dir else None
        if toml_path and os.path.exists(toml_path):
            with open(toml_path, "rb") as f:
                meta = tomllib.load(f).get("metadata", {})
        details = load(os.path.join(trial, "rejudge", "reward-details.json"))
        rewards = load(os.path.join(trial, "rejudge", "reward.json"))
        source = "rejudge"
        if details is None:
            details = load(os.path.join(trial, "verifier", "reward-details.json"))
            source = "verifier"
        res = load(os.path.join(trial, "result.json")) or {}
        if rewards is None:
            rewards = ((res.get("verifier_result") or {}).get("rewards")) or {}
        js = judge_summary(details, rewards)
        traj = load(os.path.join(trial, "agent", "trajectory.json")) or {}
        steps = traj.get("steps") or []
        cost = sum(((s.get("metrics") or {}).get("cost_usd") or 0) for s in steps)
        ar = res.get("agent_result") or {}
        report = os.path.join(trial, "verifier", "report.md")
        rows.append(dict(
            task=task,
            qid=meta.get("qid"),
            difficulty=meta.get("difficulty"),
            control=meta.get("section") == "control" or js["mode"] == "no_incident_llm_judge",
            ttd=meta.get("ttd_minutes"),
            n_causes=len(meta.get("events") or []),
            reward=(rewards or {}).get("reward"),
            judge=source,
            **js,
            report_bytes=os.path.getsize(report) if os.path.exists(report) else None,
            exception=os.path.exists(os.path.join(trial, "exception.txt")),
            agent_steps=len(steps),
            tokens_in=ar.get("n_input_tokens"),
            tokens_out=ar.get("n_output_tokens"),
            agent_cost_usd=round(cost, 4),
        ))
    return rows


def pct(vals):
    vals = [v for v in vals if v is not None]
    return (100.0 * sum(1 for v in vals if v) / len(vals)) if vals else None


def fmt(v, suffix=""):
    if v is None:
        return "—"
    if isinstance(v, bool):
        return "✅" if v else "❌"
    if isinstance(v, float):
        return f"{v:.2f}{suffix}"
    if isinstance(v, list):
        return ",".join(map(str, v)) or "—"
    return f"{v}{suffix}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("job_dir")
    ap.add_argument("--tasks-dir", default=None, help="directory holding <task hash>/task.toml")
    ap.add_argument("--json")
    a = ap.parse_args()
    rows = trial_rows(a.job_dir, a.tasks_dir)
    if not rows:
        sys.exit(f"no trials under {a.job_dir}")
    cols = ["task", "qid", "difficulty", "ttd", "n_causes", "mode", "reward", "rca_accuracy", "rca_depth",
            "flags_named", "hallucinate", "incident_time_ok", "mechanism_ok", "control_false_positive",
            "agent_steps", "tokens_in", "agent_cost_usd"]
    print("| " + " | ".join(cols) + " |")
    print("|" + "---|" * len(cols))
    for r in rows:
        print("| " + " | ".join(fmt(r[c]) for c in cols) + " |")
    inc = [r for r in rows if not r["control"] and not r["exception"] and not r["judge_error"]]
    ctl = [r for r in rows if r["control"] and not r["exception"] and not r["judge_error"]]
    print()
    print(f"incident trials scored: {len(inc)}, control trials scored: {len(ctl)}, "
          f"exceptions: {sum(r['exception'] for r in rows)}, judge errors: {sum(bool(r['judge_error']) for r in rows)}")
    if inc:
        depth = [r["rca_depth"] for r in inc if r["rca_depth"] is not None]
        print(f"RCA accuracy: {fmt(pct([r['rca_accuracy'] for r in inc]), '%')}")
        print(f"RCA depth:    {fmt(100 * sum(depth) / (3 * len(depth)) if depth else None, '%')}")
        print(f"Hallucination: {fmt(pct([r['hallucinate'] for r in inc]), '%')}")
        print(f"Incident time within 10 min: {fmt(pct([r['incident_time_ok'] for r in inc]), '%')}")
        print(f"Empty reports on incident tasks: {sum(1 for r in inc if r['mode'] == 'empty_report')}/{len(inc)}")
    if ctl:
        print(f"Control false positives: {fmt(pct([r['control_false_positive'] for r in ctl]), '%')}")
    print(f"Agent cost (OpenRouter): ${sum(r['agent_cost_usd'] for r in rows):.3f}")
    if a.json:
        with open(a.json, "w") as f:
            json.dump(rows, f, indent=1)
        print(f"wrote {a.json}")


if __name__ == "__main__":
    main()
