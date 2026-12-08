#!/usr/bin/env python3
"""Score a Harbor job on ORCA-bench the way the paper and leaderboard do, next to their numbers.

Per trial it reads the verifier's reward.json (rejudge/ if present, else verifier/),
which carries `reward` (the normalized rubric score, the paper's RCA depth),
`rca_accuracy` (every plausible root cause named) and, on incident tasks,
`hallucinate_any`. Trials with no verdict are excluded, as the leaderboard does.

Reports, per tier, mean ± one standard error: task-level SE (what the paper and
leaderboard print) and an incident-clustered SE (tasks grouped by qid, since
~8 tasks share each incident). Reference rows come from the leaderboard's public
submissions, which are the paper's own runs restricted to the 755 public tasks.

Several job dirs (a main job and its retry jobs) can be passed; per task the
scored trial is kept, and the latest one if more than one is scored.

    python compare_to_paper.py <job dir> [<retry job dir> ...] --tasks-dir tasks/orca-bench \
        --submissions ORCA-bench/leaderboard/submissions [--json out.json]
"""
import argparse
import collections
import glob
import json
import math
import os
import tomllib


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


def mean_se(rows, key):
    xs = [r[key] for r in rows if r.get(key) is not None]
    n = len(xs)
    if not n:
        return None
    m = sum(xs) / n
    se = math.sqrt(sum((x - m) ** 2 for x in xs) / (n - 1) / n) if n > 1 else 0.0
    groups = collections.defaultdict(float)
    for r in rows:
        if r.get(key) is not None:
            groups[r["qid"]] += r[key] - m
    g = len(groups)
    cse = math.sqrt(g / (g - 1) * sum(v * v for v in groups.values())) / n if g > 1 else 0.0
    return dict(mean=100 * m, se=100 * se, cluster_se=100 * cse, n=n, clusters=g)


def fmt(s, cluster=True):
    if not s:
        return "—"
    out = f"{s['mean']:.1f} ± {s['se']:.1f}"
    if cluster:
        out += f" (±{s['cluster_se']:.1f})"
    return out


def trial_rows(job_dirs, tasks_dir):
    rows, skipped = [], collections.Counter()
    trials = [t for d in job_dirs for t in sorted(glob.glob(os.path.join(d, "*__*")))]
    for trial in trials:
        if not os.path.isdir(trial):
            continue
        # Arm variants are named <hash>-<arm> (scripts/make_arm_tasks.py); metadata comes from <hash>.
        task, _, arm = os.path.basename(trial).split("__")[0].partition("-")
        with open(os.path.join(tasks_dir, task, "task.toml"), "rb") as f:
            meta = tomllib.load(f).get("metadata", {})
        src = "rejudge" if os.path.exists(os.path.join(trial, "rejudge", "reward.json")) else "verifier"
        rew = load(os.path.join(trial, src, "reward.json"))
        det = load(os.path.join(trial, src, "reward-details.json")) or {}
        res = load(os.path.join(trial, "result.json")) or {}
        if not res.get("finished_at"):
            skipped["unfinished"] += 1
            continue
        if not rew or det.get("error") or "reward" not in rew:
            skipped["no verdict"] += 1
            continue
        control = meta.get("section") == "control"
        traj = load(os.path.join(trial, "agent", "trajectory.json")) or {}
        fm = traj.get("final_metrics") or {}
        exc = (res.get("exception_info") or {}).get("exception_type")
        rubrics = (det.get("nested") or {}).get("rubrics") or []
        rows.append(dict(
            task=task, arm=arm or None, qid=meta.get("qid"), tier=meta.get("difficulty"), control=control,
            mode=det.get("mode"), depth=float(rew["reward"]),
            accuracy=None if control else float(rew.get("rca_accuracy", 0)),
            hallucinate=None if control else float(rew.get("hallucinate_any", 0)),
            empty=det.get("mode") == "empty_report", exception=exc,
            steps=len(traj.get("steps") or []),
            prompt_tokens=fm.get("total_prompt_tokens") or 0,
            completion_tokens=fm.get("total_completion_tokens") or 0,
            cost=fm.get("total_cost_usd") or 0.0,
            finished_at=res.get("finished_at"),
            causes=None if control else len(rubrics),
            flags_named=None if control else sum(1 for x in rubrics if x.get("feature_flag_match")),
            trial=trial,
        ))
    # Keep one scored trial per task and arm (the latest), so retries replace failures.
    latest = {}
    for r in rows:
        k = (r["task"], r["arm"])
        if k not in latest or r["finished_at"] > latest[k]["finished_at"]:
            latest[k] = r
    skipped["superseded by a later scored trial"] = len(rows) - len(latest)
    return list(latest.values()), skipped


def reference(sub_dir):
    refs = []
    for f in sorted(glob.glob(os.path.join(sub_dir, "*.json"))):
        if f.endswith("-private.json"):
            continue
        d = load(f)
        m = d["metrics"]
        refs.append((d["metadata"]["model_display"],
                     f"{m['rca_accuracy_incident_medium']:.1f} ± {m['rca_accuracy_incident_medium_stderr']:.1f}",
                     f"{m['rca_accuracy_incident_hard']:.1f} ± {m['rca_accuracy_incident_hard_stderr']:.1f}",
                     f"{m['hallucinate_any_incident']:.1f} ± {m['hallucinate_any_incident_stderr']:.1f}"))
    return refs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("job_dirs", nargs="+")
    ap.add_argument("--tasks-dir", required=True)
    ap.add_argument("--submissions", required=True, help="ORCA-bench/leaderboard/submissions")
    ap.add_argument("--label", default="this run")
    ap.add_argument("--json")
    a = ap.parse_args()
    rows, skipped = trial_rows(a.job_dirs, a.tasks_dir)
    inc = [r for r in rows if not r["control"]]
    ctl = [r for r in rows if r["control"]]
    tier = lambda t: [r for r in inc if r["tier"] == t]
    print(f"scored trials: {len(rows)} ({len(inc)} incident, {len(ctl)} control); excluded: {dict(skipped)}")
    print(f"agent exceptions among scored: {dict(collections.Counter(r['exception'] for r in rows if r['exception']))}\n")

    print("## Leaderboard metrics (public incident tasks, mean ± task SE (incident-clustered SE))\n")
    print("| Model | RCA accuracy, Medium | RCA accuracy, Hard | Hallucination |")
    print("|---|---|---|---|")
    mh = tier("medium") + tier("hard")
    print(f"| **{a.label}** | **{fmt(mean_se(tier('medium'), 'accuracy'))}** | **{fmt(mean_se(tier('hard'), 'accuracy'))}** "
          f"| **{fmt(mean_se(inc, 'hallucinate'))}** |")
    for name, med, hard, hal in reference(a.submissions):
        print(f"| {name} | {med} | {hard} | {hal} |")

    print("\n## Per tier (paper Table J.1 layout: depth / accuracy / hallucination)\n")
    print("| Tier | n | RCA depth | RCA accuracy | Hallucination | Empty reports | Accuracy, non-empty reports |")
    print("|---|---|---|---|---|---|---|")
    for name, rs in [("Easy", tier("easy")), ("Medium", tier("medium")), ("Hard", tier("hard")),
                     ("Medium + Hard", mh), ("All incident", inc)]:
        ne = [r for r in rs if not r["empty"]]
        print(f"| {name} | {len(rs)} | {fmt(mean_se(rs, 'depth'), False)} | {fmt(mean_se(rs, 'accuracy'), False)} "
              f"| {fmt(mean_se(rs, 'hallucinate'), False)} | {sum(r['empty'] for r in rs)} "
              f"| {fmt(mean_se(ne, 'accuracy'), False)} |")
    if ctl:
        fp = sum(1 for r in ctl if r["depth"] < 1.0)
        print(f"\nControl tasks: n={len(ctl)}, depth {fmt(mean_se(ctl, 'depth'), False)}, "
              f"false positives {fp}/{len(ctl)} ({100 * fp / len(ctl):.1f}%)")
    n = len(rows) or 1
    print(f"\nAgent: {sum(r['cost'] for r in rows):.2f} USD, mean {sum(r['steps'] for r in rows) / n:.1f} steps, "
          f"{sum(r['prompt_tokens'] + r['completion_tokens'] for r in rows) / n / 1e6:.2f}M tokens per trial")
    if a.json:
        with open(a.json, "w") as f:
            json.dump(rows, f, indent=1)
        print(f"wrote {a.json}")


if __name__ == "__main__":
    main()
