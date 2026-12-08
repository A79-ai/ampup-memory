"""`python -m evals run <benchmark> --hill-climb`: climb one goal on a training split, confirm on validation, test once.

A climb is one session. The climb arm (an arm whose build is `{kind: climb, goal: <id>, builder: ...}`) runs as one arm
per goal version, `<arm>@v<n>`, so rows, manifests, resuming and `evals compare` work as for any session. The state
(the split, every version, its scores and the decision on it) is `climb.json` in the session folder, and `CLIMB.md`
beside it says the same for people.

1. **Start** (`--hill-climb`): split the benchmark's tasks by its unit (the ORCA incident, the τ² task) into train,
   validation and test with a fixed seed; copy `evals/goals/<goal>.json` in as v0, build it, and run v0 and the
   baseline on train and on validation (v0's validation score is what the first candidate has to beat). Then print
   v0's training failures and stop.
2. **Each next version** (`--hill-climb --next-goal FILE --why TEXT`): the runner never writes an edit. It stops, and
   the next version comes from someone who read the training failures (`FILE`, a goal file, with `TEXT` saying what
   changed and why). It is built, run on train and compared with the best version's training score. One that gains
   at least `min_gain` is a candidate and runs on validation; it becomes the best only if it beats the best's
   validation score too. Validation is only ever scored, never shown, so it can't shape an edit.
3. **Stop** after `patience` candidates in a row with no validation gain, or at `max_versions`; then the best version
   and the baseline run once on test.
4. **Promote** (`--hill-climb --promote`): write the best version into `evals/goals/<goal>.json`, with
   `refs.climb` naming the session, the version and its scores, so every later build reads the climbed goal.

The settings come from the benchmark spec's `climb:` block, else DEFAULTS. Building a version is the climb arm's
`builder`: a shell command with `{version}`, `{goal_file}`, `{goal}`, `{session_dir}` and `{benchmark}` filled in,
run before the version's first task (none for an adapter that reads the goal file itself, as the fake one does).
"""
import difflib
import hashlib
import json
import os
import random
import shutil
import subprocess

from evals import results as R
from evals import runner
from evals import session as SS
from evals import specs

DEFAULTS = {"split": [0.1, 0.1, 0.8], "seed": 20261016, "min_gain": None, "patience": 2, "max_versions": 8,
            "stratify": None}
SPLITS = ("train", "val", "test")


def settings(bench):
    return {**DEFAULTS, **(bench.get("climb") or {})}


def split_by_unit(bench, tasks, fractions, seed, stratify=None):
    """train/val/test task lists. A unit's tasks stay together; units are shuffled with `seed` (within each value of
    the task attribute `stratify`, taken from the benchmark's task meta, the strata then interleaved) and cut by
    count."""
    units = {}
    for t in tasks:
        units.setdefault(runner._unit(bench, t), []).append(t)
    meta = {}
    if stratify and (bench["tasks"] or {}).get("meta"):
        with open(os.path.join(R.ROOT, bench["tasks"]["meta"])) as f:
            meta = json.load(f)
    strata = {}
    for u, ts in units.items():
        strata.setdefault(str((meta.get(ts[0]) or {}).get(stratify)) if stratify else "", []).append(u)
    rng = random.Random(seed)
    groups = []
    for k in sorted(strata):
        g = sorted(strata[k])
        rng.shuffle(g)
        groups.append(g)
    order = []
    while any(groups):
        for g in groups:
            if g:
                order.append(g.pop(0))
    n = len(order)
    a = round(n * fractions[0])
    b = a + round(n * fractions[1])
    cut = {"train": order[:a], "val": order[a:b], "test": order[b:]}
    return {s: sorted(t for u in us for t in units[u]) for s, us in cut.items()}


def _sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def _state_path(benchmark, session):
    return os.path.join(SS.session_dir(benchmark, session), "climb.json")


def _save(benchmark, session, st):
    d = SS.session_dir(benchmark, session)
    os.makedirs(d, exist_ok=True)
    with open(_state_path(benchmark, session), "w") as f:
        json.dump(st, f, indent=1)
        f.write("\n")
    with open(os.path.join(d, "CLIMB.md"), "w") as f:
        f.write(_markdown(st))


def _load(benchmark, session):
    p = _state_path(benchmark, session)
    if not os.path.exists(p):
        raise SystemExit(f"no climb in session {session}: start one with --hill-climb (no --next-goal)")
    with open(p) as f:
        return json.load(f)


def _climb_arm(bench, arm_names):
    climbing = [n for n in arm_names if n != bench["baseline"]]
    if len(climbing) != 1:
        raise SystemExit("--hill-climb takes the baseline arm and exactly one climb arm in --arms")
    arm = specs.arm(bench, climbing[0])
    if (arm.get("build") or {}).get("kind") != "climb":
        raise SystemExit(f"arm {arm['name']} isn't a climb arm: its build must be {{kind: climb, goal: <id>}}")
    return arm


def _version_arm(arm, v):
    return {**arm, "name": f"{arm['name']}@v{v['n']}", "climb_version": v}


def _score(benchmark, session, arm_name, tasks, primary):
    """Mean primary metric over the split's scored tasks, and how many were scored."""
    vals = [r["metrics"][primary] for r in R.load(benchmark, session, arm_name)
            if r["task"] in tasks and r["metrics"].get(primary) is not None]
    return {"mean": sum(vals) / len(vals) if vals else None, "n": len(vals)}


def _build(arm, v, benchmark, session, out):
    cmd = (arm.get("build") or {}).get("builder")
    if not cmd:
        return None
    filled = cmd.format(version=f"v{v['n']}", goal_file=v["goal_file"], goal=arm["build"]["goal"],
                        session_dir=SS.session_dir(benchmark, session), benchmark=benchmark)
    out(f"  building v{v['n']}: {filled}")
    r = subprocess.run(filled, shell=True, cwd=R.ROOT, capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"building v{v['n']} failed ({r.returncode}): {r.stderr.strip()[-500:]}")
    last = [l for l in r.stdout.splitlines() if l.strip()]
    return last[-1] if last else "built"


def _run_split(ctx, v, split):
    """Run a version (and the baseline, already scored tasks skipped) on one split; return the version's score."""
    st, bench = ctx["state"], ctx["bench"]
    varm = _version_arm(ctx["arm"], v)
    runner.run(ctx["benchmark"], [bench["baseline"], varm["name"]], ctx["model"], split=f"climb-{split}",
               session=ctx["session"], customer_name=ctx["customer"], workers=ctx["workers"],
               allow_unpinned=ctx["allow_unpinned"], out=ctx["out"], task_ids=st["split"][split], arm_specs=[varm])
    return _score(ctx["benchmark"], ctx["session"], varm["name"], set(st["split"][split]), bench["metrics"]["primary"])


def _failures(benchmark, session, arm_name, tasks, primary):
    return sorted(r["task"] for r in R.load(benchmark, session, arm_name)
                  if r["task"] in tasks and r["metrics"].get(primary) is not None and r["metrics"][primary] < 1)


def _add_version(ctx, src, why, parent):
    st = ctx["state"]
    n = len(st["versions"])
    d = os.path.join(SS.session_dir(ctx["benchmark"], ctx["session"]), "goals")
    os.makedirs(d, exist_ok=True)
    dst = os.path.join(d, f"v{n}.json")
    shutil.copyfile(src, dst)
    v = {"n": n, "goal_file": R.rel(dst), "sha256": _sha(dst), "why": why, "parent": parent, "built": None,
         "train": None, "val": None, "decision": None, "added_at": SS.now()}
    if parent is not None:
        with open(os.path.join(R.ROOT, st["versions"][parent]["goal_file"])) as f:
            old = f.read().splitlines(keepends=True)
        with open(dst) as f:
            new = f.read().splitlines(keepends=True)
        diff = "".join(difflib.unified_diff(old, new, f"v{parent}.json", f"v{n}.json"))
        with open(os.path.join(d, f"v{n}.diff"), "w") as f:
            f.write(diff)
        v["diff"] = R.rel(os.path.join(d, f"v{n}.diff"))
    st["versions"].append(v)
    v["built"] = _build(ctx["arm"], v, ctx["benchmark"], ctx["session"], ctx["out"])
    _save(ctx["benchmark"], ctx["session"], st)
    return v


def _finish(ctx, reason):
    st = ctx["state"]
    best = st["versions"][st["best"]]
    ctx["out"](f"climb stops: {reason}. Testing the best version, v{best['n']}, and the baseline on test")
    best["test"] = _run_split(ctx, best, "test")
    st["stopped"] = {"reason": reason, "at": SS.now()}
    _save(ctx["benchmark"], ctx["session"], st)
    ctx["out"](f"test: v{best['n']} {best['test']['mean']} on {best['test']['n']} tasks; "
               f"`--hill-climb --promote` writes it to evals/goals/{st['goal']}.json")


def climb(benchmark, arm_names, model_name, session=None, customer_name=None, workers=1, allow_unpinned=False,
          next_goal=None, why=None, promote=False, out=print):
    bench = specs.benchmark(benchmark)
    arm = _climb_arm(bench, arm_names)
    cfg = settings(bench)
    goal = arm["build"]["goal"]
    session = session or f"{SS.now()[:10]}-climb-{goal}"
    ctx = {"benchmark": benchmark, "bench": bench, "arm": arm, "model": model_name, "session": session,
           "customer": customer_name, "workers": workers, "allow_unpinned": allow_unpinned, "out": out}
    primary = bench["metrics"]["primary"]
    if promote:
        return _promote(benchmark, session, out)
    if next_goal is None:
        if os.path.exists(_state_path(benchmark, session)):
            raise SystemExit(f"session {session} already has a climb: give --next-goal FILE --why TEXT, or --promote")
        tasks = specs.tasks(bench, "all")
        split = split_by_unit(bench, tasks, cfg["split"], cfg["seed"], cfg["stratify"])
        st = {"benchmark": benchmark, "goal": goal, "arm": arm["name"], "model": model_name, "settings": cfg,
              "split": split, "split_sha256": {s: specs.split_hash(split[s]) for s in SPLITS},
              "versions": [], "best": 0, "misses": 0, "stopped": None, "started_at": SS.now()}
        ctx["state"] = st
        out(f"climb {goal} on {benchmark} · session {session} · train {len(split['train'])}, "
            f"val {len(split['val'])}, test {len(split['test'])} tasks")
        v = _add_version(ctx, os.path.join(specs.DIR, "goals", f"{goal}.json"), "the goal as written", None)
        v["train"] = _run_split(ctx, v, "train")
        v["val"] = _run_split(ctx, v, "val")
        v["decision"] = "baseline"
        _save(benchmark, session, st)
    else:
        if not why:
            raise SystemExit("--next-goal needs --why: what changed, and the training failures behind it")
        st = _load(benchmark, session)
        ctx["state"] = st
        if st["stopped"]:
            raise SystemExit(f"the climb in {session} has stopped ({st['stopped']['reason']}); --promote it")
        best = st["versions"][st["best"]]
        v = _add_version(ctx, next_goal, why, best["n"])
        v["train"] = _run_split(ctx, v, "train")
        min_gain = cfg["min_gain"] if cfg["min_gain"] is not None else 2 / max(1, v["train"]["n"])
        gain = (v["train"]["mean"] or 0) - (best["train"]["mean"] or 0)
        if gain < min_gain:
            v["decision"] = f"rejected on train ({gain:+.3f}, needs {min_gain:+.3f})"
        else:
            v["val"] = _run_split(ctx, v, "val")
            if (v["val"]["mean"] or 0) > (best["val"]["mean"] or 0):
                v["decision"] = "best: gained on train and on validation"
                st["best"], st["misses"] = v["n"], 0
            else:
                v["decision"] = "rejected on validation: the training gain didn't hold"
                st["misses"] += 1
        _save(benchmark, session, st)
        out(f"v{v['n']}: train {v['train']['mean']} (best v{best['n']} {best['train']['mean']}) → {v['decision']}")
        if st["misses"] >= cfg["patience"]:
            return _finish(ctx, f"{st['misses']} candidates in a row without a validation gain")
        if len(st["versions"]) >= cfg["max_versions"]:
            return _finish(ctx, f"{cfg['max_versions']} versions")
    best = st["versions"][st["best"]]
    fails = _failures(benchmark, session, f"{arm['name']}@v{best['n']}", set(st["split"]["train"]), primary)
    out(f"best so far v{best['n']}: train {best['train']}, val {best['val']}. Training tasks it failed "
        f"({len(fails)}): {' '.join(fails)}")
    out(f"read those trials, write the next goal, then: --hill-climb --session {session} --next-goal FILE --why TEXT")
    return st


def _promote(benchmark, session, out):
    st = _load(benchmark, session)
    if not st["stopped"]:
        raise SystemExit(f"the climb in {session} hasn't stopped yet: there is no tested best version to promote")
    best = st["versions"][st["best"]]
    with open(os.path.join(R.ROOT, best["goal_file"])) as f:
        g = json.load(f)
    g.setdefault("refs", {})["climb"] = {
        "session": f"results/{benchmark}/{session}", "version": best["n"], "train": best["train"],
        "val": best["val"], "test": best.get("test"), "promoted_at": SS.now()}
    dst = os.path.join(specs.DIR, "goals", f"{st['goal']}.json")
    with open(dst, "w") as f:
        json.dump(g, f, indent=2, ensure_ascii=False)
        f.write("\n")
    st["promoted"] = {"to": R.rel(dst), "version": best["n"], "at": SS.now()}
    _save(benchmark, session, st)
    out(f"promoted v{best['n']} of {session} to {R.rel(dst)}")
    return st


def _markdown(st):
    lines = [f"# Hill climb: goal `{st['goal']}` on {st['benchmark']}", "",
             f"Arm `{st['arm']}`, model `{st['model']}`. Split by unit, seed {st['settings']['seed']}: "
             + ", ".join(f"{s} {len(st['split'][s])} tasks" for s in SPLITS) + ".", "",
             "| Version | Parent | Why | Train | Val | Decision |", "|---|---|---|---|---|---|"]
    fmt = lambda s: "—" if not s else (f"{s['mean']:.3f} ({s['n']})" if s["mean"] is not None else f"— ({s['n']})")
    for v in st["versions"]:
        p = "—" if v["parent"] is None else f"v{v['parent']}"
        lines.append(f"| v{v['n']} | {p} | {v['why']} | {fmt(v['train'])} | {fmt(v['val'])} | {v['decision'] or '…'} |")
    best = st["versions"][st["best"]] if st["versions"] else None
    if best:
        lines += ["", f"Best: v{best['n']}" + (f", test {fmt(best.get('test'))}" if best.get("test") else "") + "."]
    if st.get("stopped"):
        lines.append(f"Stopped: {st['stopped']['reason']}.")
    if st.get("promoted"):
        lines.append(f"Promoted to `{st['promoted']['to']}`.")
    return "\n".join(lines) + "\n"
