"""`python -m evals run`: a benchmark × arms × a model, in one session (EV1, EV5).

1. Resolve the specs. The benchmark's baseline arm must be among the arms, so every session
   reruns it.
2. Check every memory build: an unpinned one needs --allow-unpinned, and is recorded as such.
3. Write the manifest before the first task.
4. Run the tasks interleaved: for each repeat, task by task, every arm in an order that rotates
   from task to task, so no arm always runs first or last.
5. Write each result row as it lands, so a stopped run resumes where it stopped. A task already
   scored in this session is skipped.
6. A failure that says nothing about the arm (InfraError) is retried up to the benchmark's
   max_attempts, after a wait (evals/infra.py): what OpenRouter's Retry-After or X-RateLimit-Reset said, else an
   exponential backoff (`retry: {backoff_s, max_backoff_s}`, default 30 s doubling to 10 minutes). A 402 or 429 is
   the key's, so it also holds every worker of the run that long. A run that still fails is written as a failed row
   (null metrics, `grader.verdict: infra failure`): reported as failed, never as a wrong answer. A graded outcome is
   never rerun.
7. Report each arm's accuracy and cost per task, and its difference from the baseline (evals.report).

A run is a mini run unless it says otherwise: its size (evals/MINI.md) picks the split, the repeats and the
baseline from the benchmark's `sizes`. Naming a split (`split=`) makes it a custom run. A custom run may name its
own baseline among its arms (`baseline=`, `--baseline`): an ablation compares its conditions with one of its own. A
mini or full run always runs the benchmark's.

A run split across VMs (evals.remote) runs one shard on each: `shard=(i, k)` keeps the units (tasks, or ORCA-bench's
incidents) whose place in the sorted list is i mod k, every arm of a task on the same VM, and tags the shard's
manifest so the shards' manifests don't collide when their rows are brought together.

A run may carry its session on at a later commit of this repo only when told why (`carry_on`, `--carry-on WHY`;
evals/session.py): the manifest records it, and the rows the run wrote once it ends (`rows`: task, arm, run).

A run may take a row from another session in place of running it (`reuse_from`, `--reuse-from S`; `reusable`): a
row judged there for the same task, arm, run and model, run with the same setup but the memory build, and asked the
same (the adapter's `reuse_key`). It is written as it was (its answer, judgement and cost), with this session and
build, its trace copied beside this session's, and `source.reused_from` saying where it came from; the manifest lists
the rows reused (`reused`). The user allowed it for the PR-advice replay restarted with another learning model: a
pair's review is the same request whenever the advice text the bot reads is, so it isn't paid for twice.
"""
import json
import os
import shlex
import shutil
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

from evals import adapters
from evals import infra
from evals import keys
from evals import report
from evals import results as R
from evals import session as SS
from evals import specs

SLEEP, CLOCK = time.sleep, time.time   # the runner's waits between attempts, and its clock (tests replace them)


def plan(tasks, arms, runs):
    """(run, task, arm) in the order they start: task-major, arms rotated per task and repeat."""
    out = []
    for run in range(runs):
        for i, task in enumerate(tasks):
            k = (i + run) % len(arms)
            out += [(run, task, a) for a in arms[k:] + arms[:k]]
    return out


def scored(benchmark, session, model, primary):
    """(task, arm, run) already scored in the session for this model. A row counts if any metric has a value:
    a task the primary metric doesn't cover (an ORCA-bench control has no accuracy, only false_alarm) is still
    scored. A failed row holds the primary metric alone, as null. A pending row (`grader.pending`) ran and waits
    for the judge that grades after the run, so it counts too: a resumed session doesn't run its agent again."""
    done = set()
    for r in R.load(benchmark, session):
        if r["model"] == model and (any(v is not None for v in r["metrics"].values()) or infra.pending(r)):
            done.add((r["task"], r["arm"], r["run"]))
    return done


def reusable(benchmark, source, session, manifest, todo, adapter, by_name, model):
    """The planned (run, task, arm) a row of session `source` answers already: {(run, task, arm): (row, its
    manifest)}. The row is judged (not pending, not failed) for the same model, its run had the same setup but the
    memory build (`session.same_setup`) at this repo's commit, or at one `source` was carried on to this commit from,
    and the adapter asks the same (`reuse_key` under each run's manifest; an adapter without one reuses nothing)."""
    if source == session:
        raise SystemExit("--reuse-from names another session than the run's")
    ms = {os.path.basename(p): m for p, m in SS.manifests(benchmark, source)}
    if not ms:
        raise SystemExit(f"--reuse-from {source}: no such session of {benchmark}")
    commit = SS._commit(manifest)
    carried = {m["carries_on"]["to"] for m in ms.values() if m.get("carries_on")}
    rows = {}
    for r in R.load(benchmark, source):
        m = ms.get((r.get("source") or {}).get("manifest"))
        if m is None or r["model"] != model["llm"] or r.get("error") or infra.pending(r) or \
                not any(v is not None for v in r["metrics"].values()) or \
                (r.get("trace") and not os.path.exists(os.path.join(R.ROOT, r["trace"]))):
            continue
        rows[(r["run"], r["task"], r["arm"])] = (r, m)
    out = {}
    for p in todo:
        got = rows.get(p)
        if not got or (SS._commit(got[1]) != commit and commit not in carried) or \
                not SS.same_setup(got[1], manifest, p[2]):
            continue
        key = adapter.reuse_key(p[1], by_name[p[2]], model, manifest)
        if key is not None and key == adapter.reuse_key(p[1], by_name[p[2]], model, got[1]):
            out[p] = got
    return out


def _reused_row(row, source, session, split, build, mpath, sdir):
    """A row taken from session `source`, as this session's: its trace copied beside this session's (saying where it
    came from), and its source saying so."""
    r = {**row, "session": session, "split": split, "build": build}
    trace = row.get("trace")
    if trace:
        src = os.path.join(R.ROOT, trace)
        rel = os.path.relpath(src, SS.session_dir(row["benchmark"], source))
        dst = os.path.join(sdir, rel if not rel.startswith("..") else os.path.join("traces", "reused",
                                                                                     os.path.basename(src)))
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        try:
            with open(src) as f:
                t = json.load(f)
            t["reused_from"] = {"session": source, "trace": trace}
            with open(dst, "w") as f:
                json.dump(t, f, indent=1)
        except ValueError:
            shutil.copyfile(src, dst)
        r["trace"] = R.rel(dst)
    r["source"] = {"runner": "python -m evals run", "manifest": os.path.basename(mpath),
                   "reused_from": {"session": source, "manifest": (row.get("source") or {}).get("manifest"),
                                   "build": row.get("build"), "trace": trace}}
    return r


def resolve_size(bench, size=None, split=None, runs=None, task_ids=None):
    """(size label, split, runs, baseline). With no size and no split, a run is a mini run. A size gives the split,
    repeats and baseline; a split or repeat count named explicitly overrides it, and the run is then `custom`."""
    if size is None and split is None and task_ids is None:
        size = "mini"
    sz = specs.size(bench, size) if size else None
    split = split or (sz["split"] if sz else "all")
    runs = runs or (sz["runs"] if sz else 1)
    label = sz["name"] if sz and task_ids is None and (split, runs) == (sz["split"], sz["runs"]) else "custom"
    return label, split, runs, (sz["baseline"] if sz else bench["baseline"])


def shard_of(bench, tasks, shard):
    """The tasks of shard (i, k), 1-based: whole units, dealt round-robin in sorted order."""
    i, k = shard
    if not 1 <= i <= k:
        raise SystemExit(f"shard {i}/{k}: i must be between 1 and k")
    units = sorted({_unit(bench, t) for t in tasks})
    mine = {u for j, u in enumerate(units) if j % k == i - 1}
    return [t for t in tasks if _unit(bench, t) in mine]


def run(benchmark, arm_names, model_name, split=None, runs=None, session=None, customer_name=None,
        workers=1, dry_run=False, allow_unpinned=False, limit=None, out=print, task_ids=None, arm_specs=None,
        size=None, shard=None, baseline=None, carry_on=None, reuse_from=None, transport="openrouter"):
    """`task_ids` and `arm_specs` let a caller (the hill climb, evals.climb) name the tasks of a split it made
    and arms it resolved itself (a goal version is an arm `<arm>@v<n>`); otherwise both come from the specs.
    `size` is mini or full (evals/MINI.md); with neither a size nor a split, the run is a mini run. `baseline`
    names a custom run's baseline among its arms, in place of the benchmark's. `carry_on` (why) carries the session
    on at this later commit of this repo (evals/session.py `write`). `reuse_from` names a session whose rows this
    run takes where they answer the same request (`reusable`). `transport` is where the arms' model calls are answered:
    `openrouter` (the default: as the model spec says), or for code review's bot arms `codex` (`codex exec` on the
    ChatGPT sign-in through evals/cli_transport.py) or `openrouter-flex` (OpenRouter, OpenAI's flex tier first), pinned
    in the manifest so a session never mixes them, but for openrouter and openrouter-flex (evals/session.py)."""
    bench = specs.benchmark(benchmark)
    size_label, split, runs, base = resolve_size(bench, size, split, runs, task_ids)
    if baseline:
        if size_label != "custom":
            raise SystemExit(f"a {size_label} run's baseline is {base}, the benchmark's; only a custom run (a split it "
                             "names) names its own")
        base = baseline
    if base not in arm_names:
        raise SystemExit(f"{benchmark}'s baseline arm {base!r} runs in every {size_label} session; add it to --arms")
    given = {a["name"]: a for a in arm_specs or []}
    arms = [given.get(n) or specs.arm(bench, n) for n in arm_names]
    keys.check_arms(arms)   # no recorded-only arm or build, nothing but OpenRouter (evals/keys.py)
    model = specs.model(model_name)
    customer = specs.customer(bench, customer_name)
    specs.check_openrouter(bench, model, customer, arms)
    from evals import remote   # (remote imports this module)
    remote.check_local_secrets(bench)   # its pool's key file holds OPENROUTER_API_KEY alone (evals.keys)
    tasks = sorted(task_ids) if task_ids is not None else specs.tasks(bench, split)
    tasks = tasks[:limit] if limit else tasks
    every = len(tasks)
    if shard:
        tasks = shard_of(bench, tasks, shard)
    builds = {a["name"]: specs.build(a) for a in arms}
    unpinned = [n for n, b in builds.items() if not b["pinned"]]
    if unpinned and not allow_unpinned:
        # A run never makes a build, which may call models: it reads what is pinned, and says what isn't.
        said = "; ".join(f"{n}: {d if isinstance(d, str) else json.dumps(d)}"
                         for n in unpinned for d in [builds[n]["detail"]])
        raise SystemExit(f"memory builds not pinned for {', '.join(unpinned)} ({said}). A run never makes a build: "
                         "`python -m evals build` restores a recorded one, and never pays for a model again without "
                         "--rebuild --spend. Pass --allow-unpinned to run anyway, recorded in the manifest")
    session = session or f"{SS.now()[:10]}-{size_label}-{'-'.join(arm_names)}"
    sdir = SS.session_dir(benchmark, session)
    for a in arm_names:   # a run stopped mid-write (a preempted VM) resumes from whole rows
        cut = R.repair(os.path.join(sdir, f"{a}.jsonl"))
        if cut:
            out(f"  {a}: dropped a row cut off mid-write ({cut} bytes); its task runs again")
    adapter = adapters.get(bench["adapter"])(bench, sdir)
    can = getattr(adapter, "TRANSPORTS", ("openrouter",))
    if transport not in can:
        raise SystemExit(f"{benchmark}'s model calls go through {' or '.join(can)}, not {transport}")
    adapter.transport, adapter.workers, adapter.dry_run = transport, workers, dry_run
    pins = adapter.preflight(arms, model, customer)
    m = machine = SS.machine()
    manifest = {
        "benchmark": benchmark, "session": session, "size": size_label, "baseline": base, "arms": arm_names,
        "split": split, "tasks": len(tasks), **({"shard": {"i": shard[0], "k": shard[1], "of": every}} if shard else {}),
        "tasks_sha256": specs.split_hash(tasks), "runs": runs, "unit": bench["unit"],
        "model": {k: v for k, v in model.items()}, "customer": customer,
        "judge": bench.get("judge"), "retry": bench.get("retry"), "builds": builds,
        "commits": {SS.HARNESS_KEY: SS.git_pin(R.ROOT),
                    **{k: SS.git_pin(v) for k, v in (bench.get("repos") or {}).items()}},
        "harness": pins, "machine": machine, "machine_kind": f"{m['system']}-{m['machine']}",
        "unpinned_builds_allowed": bool(unpinned), "argv": " ".join(shlex.quote(a) for a in sys.argv),
        "started_at": SS.now(), **({"transport": transport} if transport != "openrouter" else {})}
    todo = [p for p in plan(tasks, arm_names, runs)
            if (p[1], p[2], p[0]) not in scored(benchmark, session, model["llm"], bench["metrics"]["primary"])]
    by_name = {a["name"]: a for a in arms}
    reuse = reusable(benchmark, reuse_from, session, manifest, todo, adapter, by_name, model) if reuse_from else {}
    out(f"{benchmark} · {size_label} run · session {session}" + (f" · shard {shard[0]}/{shard[1]}" if shard else "")
        + f" · {len(arms)} arms × {len(tasks)} tasks × {runs} runs: {len(todo) - len(reuse)} to run"
        + (f", {len(reuse)} reused from {reuse_from}" if reuse_from else ""))
    todo = [p for p in todo if p not in reuse]
    if dry_run:
        for p in todo[:len(arm_names) * 2]:
            out(f"  {adapter.describe(p[1], next(a for a in arms if a['name'] == p[2]), model, customer, p[0])}")
        out(json.dumps({k: manifest[k] for k in ("model", "customer", "builds", "harness")}, indent=1, default=str))
        return {"session": session, "todo": len(todo), "reused": len(reuse), "manifest": None}
    mpath = SS.write(benchmark, session, manifest, tag=f"s{shard[0]}of{shard[1]}" if shard else None,
                     carry_on=carry_on)
    if manifest.get("carries_on"):
        c = manifest["carries_on"]
        out(f"  carries session {session} on at {c['to'][:9]} from {', '.join(x[:9] for x in c['from'])}: {c['why']}")
    lock = threading.Lock()
    retry = bench.get("retry") or {}
    counts = {"scored": 0, "failed": 0, "attempts": 0, **({"reused": len(reuse)} if reuse_from else {})}
    produced = []
    for (run_i, task, arm_name), (r, _) in sorted(reuse.items()):
        row = _reused_row(r, reuse_from, session, split, builds[arm_name]["id"], mpath, sdir)
        os.makedirs(sdir, exist_ok=True)
        with open(os.path.join(sdir, f"{arm_name}.jsonl"), "a") as f:
            f.write(json.dumps({k: row.get(k) for k in R.FIELDS}, ensure_ascii=False) + "\n")
    if reuse:
        out(f"  reused {len(reuse)} rows from {reuse_from}: judged there, asked the same")
    pause = infra.Pause(sleep=SLEEP, clock=CLOCK)

    def one(p):
        run_i, task, arm_name = p
        arm = by_name[arm_name]
        err, fields, attempts, failure = None, None, 0, None
        tries = max(1, retry.get("max_attempts", 1))
        while attempts < tries:
            pause.wait()
            attempts += 1
            try:
                fields = adapter.run_task(task, arm, model, customer, run_i)
                break
            except adapters.InfraError as e:
                kind, wait = infra.classify(str(e))
                kind = e.kind or kind or "harness"
                wait = e.retry_after if e.retry_after is not None else wait
                err, failure = str(e), (kind, wait)
                if attempts < tries:
                    s = infra.backoff(attempts, wait, retry.get("backoff_s", infra.BASE_S),
                                      retry.get("max_backoff_s", infra.CAP_S))
                    if kind in infra.KEY_LEVEL:
                        pause.hold(s)
                    SLEEP(s)
        failed = {"metrics": {bench["metrics"]["primary"]: None}, "error": infra.describe(failure[0], attempts, err),
                  "grader": infra.verdict(failure[0], attempts, failure[1])} if fields is None else None
        row = R.row(benchmark=benchmark, split=split, task=task, unit=_unit(bench, task), arm=arm_name,
                    build=builds[arm_name]["id"], model=model["llm"], run=run_i, session=session,
                    **(failed or fields), retries=attempts - 1,
                    source={"runner": "python -m evals run", "manifest": os.path.basename(mpath)})
        with lock:
            counts["attempts"] += attempts
            counts["scored" if fields is not None else "failed"] += 1
            produced.append([task, arm_name, run_i])
            os.makedirs(sdir, exist_ok=True)
            with open(os.path.join(sdir, f"{arm_name}.jsonl"), "a") as f:
                f.write(json.dumps({k: row.get(k) for k in R.FIELDS}, ensure_ascii=False) + "\n")
        return row

    try:
        with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
            for row in pool.map(one, todo):
                primary = bench["metrics"]["primary"]
                v = row["metrics"].get(primary)
                got = {k: x for k, x in row["metrics"].items() if x is not None}
                # A task the primary metric doesn't cover (an ORCA-bench control) is scored on the others.
                said = (f"{v}" if v is not None else
                        f"no {primary}; " + ", ".join(f"{k} {x:g}" for k, x in got.items()) if got else
                        f"failed ({row['error']})")
                out(f"  {row['task']} · {row['arm']} · run {row['run']}: {said}")
    finally:
        getattr(adapter, "close", lambda: None)()   # the codex transport's local endpoint, if the run started one
    _rewrite(benchmark, session, arm_names)
    out(f"done: {counts['scored']} scored, {counts['failed']} failed after retries; manifest {R.rel(mpath)}")
    summary = report.show(benchmark, session, model["llm"], arm_names, base, size_label, out=out)
    SS.finish(mpath, counts=counts, summary=summary, rows=sorted(produced),
              **({"reused": {"from": reuse_from, "rows": sorted([t, a, k] for k, t, a in reuse)}} if reuse_from else {}))
    return {"session": session, "size": size_label, "todo": len(todo), "manifest": mpath, "summary": summary, **counts}


def _unit(bench, task):
    if bench["unit"] == "task":
        return task
    meta = (bench["tasks"] or {}).get("meta")
    if meta:
        with open(os.path.join(R.ROOT, meta)) as f:
            return (json.load(f).get(task) or {}).get("qid") or task
    return task


def _rewrite(benchmark, session, arm_names):
    """Sort each arm's file; a failed row is dropped once the same task, arm and run has scored, or has run again and
    waits for the judge that grades after the run (a pending row, which `scored` counts as done too)."""
    for a in arm_names:
        rows = R.load(benchmark, session, a)
        best = {}
        for r in rows:
            r.pop("_group", None)
            k = (r["task"], r["run"], r["model"])
            ok = any(v is not None for v in r["metrics"].values()) or infra.pending(r)
            if k not in best or ok:
                best[k] = r
        if best:
            R.write(list(best.values()), benchmark, session, a)
