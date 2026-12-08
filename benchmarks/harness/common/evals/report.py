"""What a run reports: each arm's accuracy and cost per task, and its difference from the baseline.

Accuracy is the benchmark's primary metric, averaged over the tasks it covers (runs of a task averaged
first, as evals.stats pools them). Cost per task is the mean of the rows' `cost_usd`: one row is one task
run, and the cost is what the adapter recorded for it (the agent's model calls, and on τ²-bench the
simulated customer's). A row without a cost isn't counted as free: the report says how many rows had one.
A row that used tokens but records $0 (a run on a Codex sign-in, which bills nothing per call) has no cost
either. A row whose `setup.cost_basis` is `api-equivalent` (PRBench's answers on the Claude Code subscription) records
what its calls would cost through the API, billed $0, and the report says so.

Code review adds a second, judge-free metric when the benchmark's fix diffs are here (its spec's `fixes`):
localization, a concern within 20 lines of a hunk the later fix changed (evals/localization.py), on the task runs
every arm has it for, with its paired difference from the baseline. It registers on about three times as many reviews
as caught, so it is for steering the dev loop; caught stays the result.

Each arm's task runs are counted three ways (evals/infra.py):
- scored: it has a result;
- failed: it failed for infrastructure after its retries (null metrics), or waits for a judge that grades after the
  run (pending, counted apart);
- missing: the session's manifests planned it and no row says how it went.
Accuracy and the paired difference from the baseline use only the task runs every arm in the report scored
(stats.common_cells), so a failed or missing run is left out of every arm, never counted as a wrong answer. Each
arm's accuracy over all it scored is in the summary too (`accuracy_own`).
"""
import statistics

from evals import infra
from evals import results as R
from evals import session as SS
from evals import specs
from evals import stats as S


def has_cost(r):
    """A row's cost_usd is a recorded cost: not null, and not 0 for tokens that cost something, unless the row ran on a
    flat-rate sign-in (`setup.transport` codex: evals run --transport codex), where 0 is the cost."""
    if r.get("cost_usd") is None:
        return False
    return not (r["cost_usd"] == 0 and (r.get("tokens_in") or 0) > 0) or (r.get("setup") or {}).get("transport") == "codex"


def planned(benchmark, session, model_llm=None):
    """{arm: {(task, run)}} the session's manifests planned, as the runner made its plan (a shard's tasks, `runs`
    repeats); {} for a session without manifests (imported rows), or an arm whose plan can't be made again."""
    from evals import runner
    bench = specs.benchmark(benchmark)
    out = {}
    for _, m in SS.manifests(benchmark, session):
        if model_llm and (m.get("model") or {}).get("llm") != model_llm:
            continue
        try:
            tasks = specs.tasks(bench, m["split"])
        except Exception:
            continue
        sh = m.get("shard")
        tasks = tasks[:sh["of"]] if sh else tasks[:m.get("tasks") or len(tasks)]
        if sh:
            tasks = runner.shard_of(bench, tasks, (sh["i"], sh["k"]))
        if m.get("tasks_sha256") and specs.split_hash(tasks) != m["tasks_sha256"]:
            continue   # tasks a caller named itself (a hill climb's split): not made again here
        for arm in m.get("arms") or []:
            out.setdefault(arm, set()).update((t, k) for t in tasks for k in range(m.get("runs") or 1))
    return out


def summarize(benchmark, session, model_llm=None, arms=None, baseline=None):
    """One dict per arm of the session, in the order given (else sorted): its task runs scored, failed and missing,
    and its accuracy, cost and difference from the baseline on the task runs every arm scored."""
    bench = specs.benchmark(benchmark)
    primary = bench["metrics"]["primary"]
    names = arms or sorted({r["arm"] for r in R.load(benchmark, session)})

    def rows(arm):
        return [r for r in R.load(benchmark, session, arm) if model_llm is None or r["model"] == model_llm]

    by = {a: rows(a) for a in names}
    by = {a: rs for a, rs in by.items() if rs}
    cells = S.common_cells(by.values(), primary)
    plan = planned(benchmark, session, model_llm)
    seen = set().union(*({(r["task"], r["run"]) for r in rs} for rs in by.values())) if by else set()
    base = S.on_cells(by.get(baseline) or [], cells)
    # The task runs the primary metric covers: not those an arm scored without it (an ORCA-bench control has no accuracy).
    scope = set().union(*(plan.get(a) or seen for a in by), seen) - {
        (r["task"], r["run"]) for rs in by.values() for r in rs if not infra.failed(r) and S.value(r, primary) is None}
    loc = localization(bench, by, baseline)
    out = []
    for arm, rs in by.items():
        on = S.on_cells(rs, cells)
        pooled, own = S.pooled(on, primary), S.pooled(rs, primary)
        costs = [r["cost_usd"] for r in rs if has_cost(r)]
        judged = [r["setup"]["judge_cost_usd"] for r in rs if (r.get("setup") or {}).get("judge_cost_usd") is not None]
        diff = S.paired(base, on, primary) if base and arm != baseline else None
        want = plan.get(arm) or seen
        have = {(r["task"], r["run"]) for r in rs}
        out.append({
            "arm": arm, "metric": primary, "tasks": len(pooled), "rows": len(rs),
            "runs": max((p["runs"] for p in pooled.values()), default=0),
            "planned": len(want | have), "scored": sum(not infra.failed(r) and not infra.pending(r) for r in rs),
            "failed": sum(infra.failed(r) and not infra.pending(r) for r in rs),
            # judged after the run (python -m evals judge): left out until then
            "pending": sum(infra.pending(r) for r in rs),
            "missing": len(want - have),
            "accuracy": statistics.fmean(p["value"] for p in pooled.values()) if pooled else None,
            "accuracy_own": statistics.fmean(p["value"] for p in own.values()) if own else None,
            "tasks_own": len(own),
            "compared": {"tasks": len({t for t, _ in cells}), "task_runs": len(cells),
                         "of_tasks": len({t for t, _ in scope}), "of_task_runs": len(scope)},
            "cost_per_task": statistics.fmean(costs) if costs else None,
            "cost_total": round(sum(costs), 6) if costs else None, "cost_rows": len(costs),
            # a run on a subscription (PRBench's `claude -p`): the cost is what its calls would cost through the API,
            # billed $0 (`setup.cost_basis`, `setup.billed_usd`)
            "cost_basis": sorted({(r.get("setup") or {}).get("cost_basis") for r in rs if has_cost(r)} - {None}),
            "judge_cost_per_task": statistics.fmean(judged) if judged else None,
            "localized": loc.get(arm),
            "vs_baseline": None if not diff else {k: diff[k] for k in ("n", "diff", "lo", "hi", "wins", "losses", "p")}})
    return out


def localization(bench, by, baseline):
    """{arm: {value, tasks, vs_baseline}}: code review's localization (the module's docstring); {} for another benchmark,
    or without the fix diffs."""
    if bench.get("adapter") != "code-review":
        return {}
    from evals import localization as L
    from evals.adapters.code_review import load_fixes
    fixes = load_fixes(bench)
    if not fixes:
        return {}
    tagged = {}
    for arm, rs in by.items():
        tagged[arm] = []
        for r in rs:
            v = L.of_row(r, fixes)
            if v is not None:
                tagged[arm].append({**r, "metrics": {**(r.get("metrics") or {}), "localized": v}})
    if not all(tagged.values()):
        return {}
    cells = S.common_cells(tagged.values(), "localized")
    base = S.on_cells(tagged.get(baseline) or [], cells)
    out = {}
    for arm, rs in tagged.items():
        on = S.on_cells(rs, cells)
        pooled = S.pooled(on, "localized")
        d = S.paired(base, on, "localized") if base and arm != baseline else None
        out[arm] = {"value": statistics.fmean(p["value"] for p in pooled.values()) if pooled else None,
                    "tasks": len(pooled),
                    "vs_baseline": None if not d else {k: d[k] for k in ("n", "diff", "lo", "hi", "wins", "losses", "p")}}
    return out


def _pct(v):
    return "–" if v is None else f"{100 * v:.1f}%"


def _usd(v):
    return "not recorded" if v is None else f"${v:.4f}" if v < 1 else f"${v:,.2f}"


def render(summary, title, baseline=None):
    """The summary as a text table, for the terminal."""
    if not summary:
        return f"{title}\n  no scored rows"
    metric = summary[0]["metric"]
    judged = any(s.get("judge_cost_per_task") is not None for s in summary)
    pending = any(s.get("pending") for s in summary)
    head = ["arm", "scored", "failed", "missing", f"accuracy ({metric})", f"vs {baseline} [95%]" if baseline else "",
            "cost/task", "cost total", "judge cost/task" if judged else ""]
    lines = []
    for s in summary:
        d = s["vs_baseline"]
        planned = s.get("planned", s["rows"])
        lines.append([s["arm"], f"{s.get('scored', s['rows'] - s['failed'])}/{planned}",
                      f"{s['failed']}" + (f" (+{s['pending']} pending)" if s.get("pending") else ""),
                      f"{s.get('missing', 0)}", _pct(s["accuracy"]),
                      "" if not baseline else "–" if not d else
                      f"{100 * d['diff']:+.1f} [{100 * d['lo']:+.1f}, {100 * d['hi']:+.1f}], {d['wins']}/{d['losses']}",
                      _usd(s["cost_per_task"]) + ("" if s["cost_rows"] in (0, s["rows"]) else f" ({s['cost_rows']}/{s['rows']} rows)"),
                      _usd(s["cost_total"]), _usd(s.get("judge_cost_per_task")) if judged else ""])
    width = [max(len(str(r[i])) for r in [head] + lines) for i in range(len(head))]
    def fmt(r):
        return "  " + "  ".join(str(c).ljust(w) for c, w in zip(r, width) if w).rstrip()
    c = summary[0].get("compared")
    whole = not c or (c["task_runs"] == c["of_task_runs"])
    notes = ["  scored/planned task runs; failed: an infrastructure failure after its retries (evals/infra.py), left out "
             "of every arm, never a wrong answer" + ("; pending: waiting for the judge" if pending else "")
             + "; missing: planned, never run"]
    if c and not whole:
        notes.append(f"  accuracy{' and vs ' + baseline if baseline else ''}: on the {c['tasks']} of {c['of_tasks']} tasks "
                     f"({c['task_runs']} of {c['of_task_runs']} task runs) every arm scored; over all each scored: "
                     + ", ".join(f"{s['arm']} {_pct(s.get('accuracy_own'))} ({s.get('tasks_own', s['tasks'])} tasks)"
                                 for s in summary))
    notes.append("  accuracy: the primary metric over the tasks it covers; cost/task: the mean recorded cost of one task run"
                 + ("; judge cost: what grading it cost, apart" if judged else ""))
    if any("api-equivalent" in (s.get("cost_basis") or []) for s in summary):
        notes.append("  cost: API-equivalent, what the calls would cost through the API; they ran on a subscription "
                     "and were billed $0")
    if baseline:
        notes.append(f"  vs {baseline}: paired difference in points, with its 95% interval and the tasks won/lost")
    loc = [(s["arm"], s["localized"]) for s in summary if s.get("localized")]
    if loc:
        notes.append("  localized (judge-free, for the dev loop; evals/localization.py): a concern within 20 lines of a hunk "
                     "the later fix changed, on the task runs every arm has it for")
        for arm, x in loc:
            d = x["vs_baseline"]
            notes.append(f"    {arm}  {_pct(x['value'])}" + (f"  {100 * d['diff']:+.1f} [{100 * d['lo']:+.1f}, "
                                                            f"{100 * d['hi']:+.1f}], {d['wins']}/{d['losses']}" if d else ""))
    return "\n".join([title, fmt(head)] + [fmt(r) for r in lines] + notes)


def show(benchmark, session, model_llm=None, arms=None, baseline=None, size=None, out=print):
    """The session's report; its baseline is the one given, else the one its first manifest recorded (a custom run
    may name its own), else the benchmark's."""
    bench = specs.benchmark(benchmark)
    ms = SS.manifests(benchmark, session)
    baseline = baseline or (ms[0][1].get("baseline") if ms else None) or bench["baseline"]
    names = arms or sorted({r["arm"] for r in R.load(benchmark, session)})
    if baseline not in names:
        baseline = None
    s = summarize(benchmark, session, model_llm, names, baseline)
    seg = SS.provenance(benchmark, session)   # a session carried on at a later commit: its segments
    out(render(s, f"{benchmark} · session {session}" + (f" · {size} run" if size else "")
               + (f" · {model_llm}" if model_llm else ""), baseline) + (f"\n  {seg}" if seg else ""))
    return s
