"""python -m evals <command>: run benchmark arms, judge and import results, validate them, compare arms.

Public harness: runs stay on this machine unless they say --on vm (evals/vms.yaml, your own cloud project).

    python -m evals run <benchmark> --arms none,a,b --model <name> [--size mini|full] [--tasks <split>] [--runs N]
                        [--session S] [--customer C] [--workers W] [--limit K] [--allow-unpinned] [--dry-run]
    python -m evals run <benchmark> ... --session S --on local --carry-on WHY   # carry S on at a later commit
    python -m evals run <benchmark> ... --session S --on local --reuse-from T   # take T's rows that ask the same
    python -m evals report <benchmark> --session S [--model M] [--arms a,b]   # accuracy and cost per task
    python -m evals sizes [<benchmark>...]            # what a mini and a full run of each benchmark run
    python -m evals judge orca-bench|tau2-banking|longmemeval --session S [--workers N] [--model M] [--redo]
                                                      # judge a session here, after the run, with the Codex judge
    python -m evals judge longmemeval --session S --calibrate [--tasks mini]   # recorded answers judged again
                                                      # beside their verdicts (rows unchanged): agreement, kappa
    python -m evals judge orca-bench --session S --reread   # rows from the graded trials again, calling no judge
    python -m evals remote watch|status|down <benchmark> --session S   # a run split across spot VMs (evals/remote.py)
    python -m evals remote retry <benchmark> --session S   # its failed rows again, on fresh VMs, into the session
    python -m evals remote list                       # every VM a run made that's still there
    python -m evals remote image tau2                 # bake a pool's image, so a run's setup takes seconds
    python -m evals import orca|tau2|crmarena|all [--tasks-dir D]
    python -m evals validate
    python -m evals build <benchmark>... [--replicas K] [--workers N] [--rebuild [--spend]] [--verify] [--dry-run]
    python -m evals build --probe <serve URL> [manifest.json ...]   # each workspace sees only its own memory
    python -m evals build <benchmark>/<spec> [--rebuild [--spend]] [--work DIR]   # a recorded run's memory (evals/builds/)
    python -m evals builds                            # every recorded-run build spec, its id, made or not
    python -m evals compare <benchmark> --session S --arms a,b [--metric M]
    python -m evals compare <benchmark> <base group/arm> <arm group/arm> --metric M
                            [--model M] [--where key=value[,value]]...
"""
import argparse
import collections
import os
import sys

from evals import results as R
from evals import stats as S


def _import(a):
    import importlib
    # Each importer ships with its benchmark's folder (harness/<benchmark>/evals/importers/): only those present run.
    jobs = {}
    for n, mod in (("orca", "orca"), ("tau2", "tau2"), ("crmarena", "crmarena")):
        try:
            m = importlib.import_module(f"evals.importers.{mod}")
        except ModuleNotFoundError:
            continue
        jobs[n] = (lambda m=m: m.run(a.tasks_dir)) if n == "orca" else m.run
    names = list(jobs) if a.source == "all" else [a.source]
    for n in names:
        if n not in jobs:
            raise SystemExit(f"no {n} importer in this tree: assemble the benchmark's folder with harness/common")
        for p, k in jobs[n]():
            print(f"{R.rel(p)}: {k} rows")


def _validate(a):
    bad = collections.Counter()
    rows = R.load()
    for r in rows:
        for problem in R.validate({k: v for k, v in r.items() if k != "_group"}):
            bad[problem] += 1
        # EV5: a row the runner wrote counts only with its session's manifest.
        m = (r.get("source") or {}).get("manifest")
        if (r.get("source") or {}).get("runner") and not (
                m and os.path.exists(os.path.join(R.RESULTS, r["benchmark"], r["_group"], m))):
            bad["runner row without its manifest"] += 1
    print(f"{len(rows)} rows; " + ("all valid" if not bad else f"{sum(bad.values())} problems: {dict(bad)}"))
    return 1 if bad else 0


def _where(items):
    out = {}
    for item in items or []:
        k, _, v = item.partition("=")
        vals = [{"true": True, "false": False}.get(x, x) for x in v.split(",")]
        out[k] = vals if len(vals) > 1 else vals[0]
    return out


def _describe_size(bench, name):
    from evals import specs
    if name not in specs.sizes(bench):
        return f"{name}: none. {bench['sizes'][name]}"
    s = specs.size(bench, name)
    try:
        n = len(specs.tasks(bench, s["split"]))
    except specs.SpecError:
        n = "?"
    return (f"{name}: {n} tasks ({s['split']}) × {s['runs']} run{'s' * (s['runs'] != 1)}, baseline {s['baseline']}"
            + (f". {s['note']}" if s.get("note") else ""))


def _ask_size(benchmark, ask=input, tty=None):
    """Ask whether this is a mini run or a full run; mini when nobody answers. Without a terminal there is no
    one to ask, so the run is a mini run and says so. A benchmark with only a full run is never run full
    unasked: the answer must be yes, and without a terminal it is refused."""
    from evals import specs
    bench = specs.benchmark(benchmark)
    tty = sys.stdin.isatty() if tty is None else tty
    have = specs.sizes(bench)
    lines = [_describe_size(bench, n) for n in specs.SIZES]
    if have == ["mini"]:
        print(f"{benchmark}: a mini run, its only size\n  " + "\n  ".join(lines))
        return "mini"
    if have == ["full"]:
        if not tty:
            raise SystemExit(f"{benchmark} has no mini run; pass --size full to run it in full\n  " + "\n  ".join(lines))
        print(f"{benchmark} has no mini run.\n  " + "\n  ".join(lines))
        if (ask("run it in full? [y/N] ") or "n").strip().lower() not in ("y", "yes"):
            raise SystemExit("not run")
        return "full"
    if not tty:
        print(f"{benchmark}: a mini run (the default; pass --size full for the full benchmark)\n  " + lines[0])
        return "mini"
    print(f"Is this a mini run or a full run of {benchmark}?\n  " + "\n  ".join(lines))
    while True:
        got = (ask("mini or full? [mini] ") or "mini").strip().lower()
        if got in specs.SIZES:
            return got
        print("  answer mini or full")


def _run(a):
    if a.hill_climb:
        from evals import climb
        if a.dry_run or a.limit or a.runs is not None or a.tasks is not None or a.size or a.reuse_from or \
                a.transport != "openrouter":
            raise SystemExit("--hill-climb makes its own split and runs each task once: drop --size, --tasks, "
                             "--limit, --runs, --reuse-from, --transport and --dry-run")
        climb.climb(a.benchmark, a.arms.split(","), a.model, session=a.session, customer_name=a.customer,
                    workers=a.workers, allow_unpinned=a.allow_unpinned, next_goal=a.next_goal, why=a.why,
                    promote=a.promote)
        return
    if a.next_goal or a.why or a.promote:
        raise SystemExit("--next-goal, --why and --promote go with --hill-climb")
    if a.carry_on is not None and not a.carry_on.strip():
        raise SystemExit("--carry-on says why the session's answers are the same at this commit")
    from evals import remote, runner, specs
    # A run names its size, or a split of its own (a smoke test is neither mini nor full); otherwise it is asked.
    size = a.size or (None if a.tasks or a.shard else _ask_size(a.benchmark))
    bench = specs.benchmark(a.benchmark)
    label = runner.resolve_size(bench, size, a.tasks, a.runs)[0]
    if a.shard:
        if a.on == "vm":
            raise SystemExit("--shard is how a VM runs its part of a remote run; it runs --on local")
        i, _, k = a.shard.partition("/")
        shard = (int(i), int(k))
    else:
        shard = None
    if not shard and remote.where(bench, label, a.on) == "vm":
        if a.carry_on or a.reuse_from or a.transport != "openrouter":
            raise SystemExit("--carry-on, --reuse-from and --transport go with a run here (--on local)")
        remote.launch(a.benchmark, a.arms.split(","), a.model, size=size, split=a.tasks, runs=a.runs,
                      session=a.session, customer_name=a.customer, workers=a.workers,
                      allow_unpinned=a.allow_unpinned, limit=a.limit, detach=a.detach, dry_run=a.dry_run, vms=a.vms,
                      baseline=a.baseline)
        return
    if a.vms:
        raise SystemExit("--vms goes with a run on VMs")
    runner.run(a.benchmark, a.arms.split(","), a.model, split=a.tasks, runs=a.runs, session=a.session,
               customer_name=a.customer, workers=a.workers or 1, dry_run=a.dry_run, allow_unpinned=a.allow_unpinned,
               limit=a.limit, size=size, shard=shard, baseline=a.baseline, carry_on=a.carry_on,
               reuse_from=a.reuse_from, transport=a.transport)


def _remote(a):
    from evals import remote
    if a.what == "image":
        if not a.benchmark:
            raise SystemExit("remote image needs a pool name from evals/vms.yaml (tau2)")
        remote.bake(a.benchmark)
        return 0
    if a.what == "list":
        for v in remote.listing():
            print(f"{v['name']}  {v['zone']}  {v['status']}  {v['benchmark']}  {v['session']}  {v['created'][:16]}")
        return 0
    if not (a.benchmark and a.session):
        raise SystemExit(f"remote {a.what} needs a benchmark and --session")
    if a.what == "watch":
        remote.watch(a.benchmark, a.session, keep=a.keep_vms)
    elif a.what == "retry":
        remote.retry(a.benchmark, a.session, detach=a.detach, dry_run=a.dry_run, workers=a.workers)
    elif a.what == "status":
        remote.status(a.benchmark, a.session)
    else:
        remote.down(a.benchmark, a.session)
    return 0


def _judge(a):
    from evals import report, specs
    from evals.adapters import judge_session
    bench = specs.benchmark(a.benchmark)
    if (bench.get("judge") or {}).get("via") != "codex":
        raise SystemExit(f"{a.benchmark} is graded in the run; `judge` grades a codex-judged benchmark's trials after it")
    if a.calibrate:
        if bench["adapter"] != "longmemeval":
            raise SystemExit("--calibrate judges LongMemEval's judged answers again beside their verdicts")
        from evals.adapters.longmemeval import codex_judge
        codex_judge.calibrate(bench, a.session, a.tasks or "mini", a.workers or 16, model=a.model)
        return 0
    if a.tasks:
        raise SystemExit("--tasks goes with --calibrate")
    if a.reread:
        if bench["adapter"] != "orca":
            raise SystemExit("--reread rewrites ORCA-bench rows from its graded trials")
        from evals.adapters import orca
        orca.reread(bench, a.session)
    else:
        judge_session(bench, a.session, a.workers, model=a.model, redo=a.redo)
    report.show(a.benchmark, a.session)
    return 0


def _report(a):
    from evals import report
    s = report.show(a.benchmark, a.session, a.model, a.arms.split(",") if a.arms else None)
    return 0 if s else 1


def _sizes(a):
    import glob
    from evals import specs
    names = a.benchmarks or sorted(os.path.basename(p)[:-5] for p in glob.glob(os.path.join(specs.DIR, "benchmarks", "*.yaml")))
    for name in names:
        bench = specs.benchmark(name)
        print(name + "\n  " + "\n  ".join(_describe_size(bench, n) for n in specs.SIZES))


def _compare(a):
    if a.session:
        from evals import specs
        x, y = a.arms.split(",")
        a.base, a.arm = f"{a.session}/{x}", f"{a.session}/{y}"
        a.metric = a.metric or specs.benchmark(a.benchmark)["metrics"]["primary"]
    if not (a.base and a.arm and a.metric):
        raise SystemExit("give --session and --arms, or two <group>/<arm> refs and --metric")

    def rows(ref):
        g, arm = ref.split("/")
        return [r for r in R.load(a.benchmark, g, arm) if a.model is None or r["model"] == a.model]
    base, arm = rows(a.base), rows(a.arm)
    if a.base.split("/")[0] == a.arm.split("/")[0]:   # one session: only the task runs both arms scored
        cells = S.common_cells([base, arm], a.metric, _where(a.where))
        base, arm = S.on_cells(base, cells), S.on_cells(arm, cells)
    c = S.paired(base, arm, a.metric, _where(a.where))
    if not c:
        print("no shared tasks")
        return 1
    print(f"{a.arm} vs {a.base}, {a.metric}: {c['base']:.4f} -> {c['arm']:.4f}, difference {c['diff']:+.4f} "
          f"[{c['lo']:+.4f}, {c['hi']:+.4f}], {c['n']} tasks in {c['units']} units, better/worse {c['wins']}/{c['losses']}, "
          f"sign test p={c['p']:.4f}; " + ("same session" if c["same_session"] else
                                            f"sessions {c['base_sessions']} vs {c['arm_sessions']}"))
    from evals import session as SS
    for s in sorted(set(c["base_sessions"]) | set(c["arm_sessions"])):
        p = SS.provenance(a.benchmark, s)
        if p:
            print(f"  {p}")
    return 0


def _build(a):
    import glob
    from evals import workspaces
    if a.probe:
        files = a.benchmarks or sorted(glob.glob(os.path.join(workspaces.BUILDS, "*", "*.json")))
        return 1 if workspaces.probe(files, a.probe.rstrip("/"), a.workers) else 0
    if not a.benchmarks:
        raise SystemExit("name a benchmark from evals/memory.yaml (or --probe a server)")
    specs_ = [b for b in a.benchmarks if "/" in b]
    if specs_:  # recorded-run builds, from their specs in evals/builds/<benchmark>/<spec>.yaml
        if len(specs_) != len(a.benchmarks):
            raise SystemExit("name benchmarks or build specs (<benchmark>/<spec>), not both")
        if a.dry_run:   # a spec's build has no plan-only mode: it would load, compile and pay
            raise SystemExit("--dry-run plans benchmark builds only; a build spec (<benchmark>/<spec>) would run, "
                             "an advice stream paying for its compile: leave --dry-run out to build it")
        from evals import builds
        for ref in specs_:
            m = builds.make(ref, a.work or os.path.join(workspaces.WORK, "recorded"), replace=a.rebuild, spend=a.spend,
                            resume=a.resume)
            if (m.get("store") or {}).get("url"):
                from evals.builds import memstore
                memstore.upload(m)
        return 0
    if a.resume:
        workspaces.resume(a.benchmarks, model=a.model)
        return 0
    ms = workspaces.build(a.benchmarks, a.replicas, a.workers, a.rebuild, a.verify, a.dry_run, model=a.model,
                          spend=a.spend)
    return 0 if all(m is None or m.get("ok") for m in ms) else 1


def _builds(a):
    from evals import builds
    for ref, bid, m in builds.listing():
        state = "not made here" if not m else (
            f"{m.get('workspace') or m.get('workspace_dir')} @ {m.get('snapshot', 'archive')}"
            + ("" if "replay" not in m else "; replay " + ", ".join(
                f"{r['arm']} {r['identical']}/{r['queries']}" for r in m["replay"])))
        print(f"{ref}  {bid}  {state}")


def main(argv=None):
    ap = argparse.ArgumentParser(prog="python -m evals", description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("run")
    p.add_argument("benchmark")
    p.add_argument("--arms", required=True, help="comma-separated; must include the benchmark's baseline arm")
    p.add_argument("--model", required=True, help="a name from evals/models.yaml")
    p.add_argument("--size", choices=["mini", "full"],
                   help="mini (the default) or full: the split, repeats and baseline from the benchmark's `sizes` "
                        "(evals/MINI.md). Asked when neither --size nor --tasks is given")
    p.add_argument("--tasks", help="a split from the benchmark spec, instead of a size's (a custom run)")
    p.add_argument("--runs", type=int, help="repeats of every task (default: the size's)")
    p.add_argument("--session")
    p.add_argument("--customer", help="a customer from the benchmark spec")
    p.add_argument("--workers", type=int, help="tasks at once (on each VM for a VM run; default: the pool's, or 1 here)")
    p.add_argument("--on", choices=["vm", "local"],
                   help="where it runs: here (the default), or vm: split across spot VMs in your own cloud project "
                        "(evals/vms.yaml)")
    p.add_argument("--vms", type=int, help="with a VM run: this many VMs instead of the benchmark's `remote` count "
                                           "(never more than its units)")
    p.add_argument("--detach", action="store_true",
                   help="with a VM run: start it and return; `python -m evals remote watch` follows it")
    p.add_argument("--shard", help=argparse.SUPPRESS)   # i/k: a VM's part of a remote run (evals/remote.py)
    p.add_argument("--limit", type=int, help="only the first K tasks of the split")
    p.add_argument("--baseline", help="with a custom run (--tasks): the arm the others are compared with, one of "
                                      "--arms, in place of the benchmark's (an ablation's own control)")
    p.add_argument("--allow-unpinned", action="store_true", help="run arms whose memory build isn't pinned (recorded)")
    p.add_argument("--carry-on", metavar="WHY",
                   help="carry the session on at this later commit of this repo (a clean checkout descending from its "
                        "runs' commits; everything else the same), saying why its answers are the same at both "
                        "(recorded in the manifest; evals/session.py)")
    p.add_argument("--reuse-from", metavar="SESSION",
                   help="take SESSION's judged rows that ask the same (same task, arm, run and model; the same setup "
                        "but the memory build; the adapter's request the same) in place of running them, each saying "
                        "where it came from (evals/runner.py)")
    p.add_argument("--transport", choices=["openrouter"], default="openrouter",
                   help="where the arms' model calls are answered: openrouter (pinned in the manifest)")
    p.add_argument("--dry-run", action="store_true", help="print the plan and the first commands, run nothing")
    p.add_argument("--hill-climb", action="store_true",
                   help="climb the climb arm's goal: split train/val/test by unit, run v0, then one version per "
                        "--next-goal; validation for candidates, test once at the end (evals/climb.py)")
    p.add_argument("--next-goal", metavar="FILE", help="with --hill-climb: the next goal version to try")
    p.add_argument("--why", help="with --next-goal: what changed, and the training failures behind it")
    p.add_argument("--promote", action="store_true",
                   help="with --hill-climb: write the stopped climb's best version into evals/goals/<goal>.json")
    p.set_defaults(fn=_run)
    p = sub.add_parser("import")
    p.add_argument("source", choices=["orca", "tau2", "crmarena", "all"])
    p.add_argument("--tasks-dir", help="ORCA-bench task folders, to refresh orca-bench/task_meta.json")
    p.set_defaults(fn=_import)
    sub.add_parser("validate").set_defaults(fn=_validate)
    p = sub.add_parser("report", help="each arm's accuracy and cost per task in a session, and its difference "
                                      "from the baseline")
    p.add_argument("benchmark")
    p.add_argument("--session", required=True)
    p.add_argument("--model", help="the model's llm id, as rows record it (default: every model)")
    p.add_argument("--arms")
    p.set_defaults(fn=_report)
    p = sub.add_parser("judge", help="judge a session on this machine, after the run, with the Codex judge: ORCA-bench's "
                                     "trials (each task × arm's first finished one), τ²-bench's pending NL assertions, "
                                     "LongMemEval's pending answers; then its rows and the report")
    p.add_argument("benchmark")
    p.add_argument("--session", required=True)
    p.add_argument("--workers", type=int, default=None, help="judged at once (ORCA 32, τ² 8, LongMemEval 16)")
    p.add_argument("--model", help="the Codex model that judges (default: the spec's judge.model)")
    p.add_argument("--redo", action="store_true", help="judge again what was already judged (τ²: every conversation "
                                                       "whose task has NL assertions, however it was judged)")
    p.add_argument("--reread", action="store_true", help="ORCA: write the rows from the trials as graded, calling no "
                                                         "judge (a trial that ended for infrastructure becomes a failed row)")
    p.add_argument("--calibrate", action="store_true",
                   help="LongMemEval: judge the session's recorded answers again through Codex, beside the verdicts "
                        "they were graded with, which stay the rows' grade; writes <session>/calibration/ and prints "
                        "agreement, Cohen's kappa and each arm's accuracy under both judges")
    p.add_argument("--tasks", help="with --calibrate: the split whose answers are judged (default mini)")
    p.set_defaults(fn=_judge)
    p = sub.add_parser("remote", help="follow, check or end a run split across spot VMs (evals/remote.py)")
    p.add_argument("what", choices=["watch", "status", "down", "list", "image", "retry"])
    p.add_argument("benchmark", nargs="?", help="the benchmark; for `image`, the pool")
    p.add_argument("--session")
    p.add_argument("--keep-vms", action="store_true", help="with watch: leave the VMs after collecting")
    p.add_argument("--detach", action="store_true", help="with retry: start it and return; `remote watch` follows it")
    p.add_argument("--dry-run", action="store_true", help="with retry: say what would run again, and stop")
    p.add_argument("--workers", type=int, help="with retry: trials at a time on each VM, if not the run's")
    p.set_defaults(fn=_remote)
    p = sub.add_parser("sizes", help="what a mini and a full run of each benchmark run (evals/MINI.md)")
    p.add_argument("benchmarks", nargs="*")
    p.set_defaults(fn=_sizes)
    p = sub.add_parser("build", help="build benchmarks' memstore memories in workspaces of their own (EV2)")
    p.add_argument("benchmarks", nargs="*", help="benchmarks from evals/memory.yaml, or recorded-run build specs "
                   "(<benchmark>/<spec>, evals/builds/); with --probe: build manifests")
    p.add_argument("--replicas", type=int, help="this many independent builds of each, each its own workspace")
    p.add_argument("--workers", type=int, default=1, help="builds (or probe reads) at once")
    p.add_argument("--rebuild", action="store_true", help="make a build again instead of restoring it")
    p.add_argument("--spend", action="store_true",
                   help="with --rebuild: pay again for a build whose making called models (its manifest's `cost`), "
                   "made at this id or, before evals/memstore.lock moved, at another")
    p.add_argument("--verify", action="store_true", help="also run memstore index verify")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--probe", metavar="URL", help="a `memstore serve --workspaces` to read every build's marker through")
    p.add_argument("--work", help="where a build spec's sources are prepared (default evals/builds/.work/recorded)")
    p.add_argument("--resume", action="store_true", help="finish a build whose extract or compile stopped short (an API "
                   "that was down): run those steps again on its workspace and snapshot the goal's branch again. A "
                   "build that failed partway carries on in its workspace: the steps it finished are kept, and a step "
                   "that failed in some scopes runs again in those")
    p.add_argument("--model", help="the model memstore extracts and compiles with: haiku-batch (the default: Claude "
                   "Haiku 5.5 on OpenRouter's Batch API) or haiku (one call at a time)")
    p.set_defaults(fn=_build)
    p = sub.add_parser("compare")
    p.add_argument("benchmark")
    p.add_argument("base", nargs="?")
    p.add_argument("arm", nargs="?")
    p.add_argument("--session")
    p.add_argument("--arms")
    p.add_argument("--metric")
    p.add_argument("--model")
    p.add_argument("--where", action="append")
    p.set_defaults(fn=_compare)
    sub.add_parser("builds", help="every recorded-run build spec, its id, and whether it is made here").set_defaults(
        fn=_builds)
    a = ap.parse_args(argv)
    # The only key anything evals starts may hold is OPENROUTER_API_KEY (evals/keys.py): the shell's others go first.
    from evals import keys
    gone = keys.scrub_environ()
    if gone:
        print(f"evals: {', '.join(gone)} left out of this command's environment and all it starts "
              f"(only {keys.ONLY} is used; evals/keys.py)", file=sys.stderr)
    from evals.specs import SpecError
    try:
        return a.fn(a) or 0
    except SpecError as e:
        raise SystemExit(str(e))


if __name__ == "__main__":
    sys.exit(main())
