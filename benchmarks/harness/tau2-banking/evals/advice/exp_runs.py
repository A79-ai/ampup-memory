#!/usr/bin/env python3
"""Goal experiments on the AmpUp advice pipeline (evals/advice/GOAL-EXPERIMENTS.md): one folder per experiment arm,
run by `ampup_fold.sh` like any arm folder, built on a pinned arm's own `advice_runs.py` with three knobs changed.

An experiment folder holds:
- `exp.json`: the base arm folder (whose practice runs, folds, questions and payloads it reuses unchanged) and the knobs;
- `advice_runs.py`: a shim that loads the base arm's module, points its outputs (runs/, served/, notes/, routes) at
  this folder, applies the knobs and runs its command line;
- `tools/meter.py`: the metering pass-through, as every arm folder has.

The knobs (`init` writes them; each one's default is the pinned pipeline, which the base folder still runs unchanged):
- `rewards`: what the learner is told about each practice run.
  - `grader` (default): the benchmark grader's +1/-1 and its reason, as recorded today;
  - `noreason`: the grader's +1/-1 with no reason (a thumbs up or down: the expected outcome is never named);
  - `judge`: neither. Runs are recorded unrewarded, and `ampup_fold.sh` has memstore's own judge
    (`MEMSTORE_ADVICE_JUDGE=on`, crate::advice_loop) reward them before learning: a model that sees the run and the
    scope's active goals' statements, not the grader. The goal is then what tells the learner what success means.
- `sample`: learn from a subsample of the fold's practice *tasks* (all runs of each task kept): a fraction in (0, 1) or
  a count. Tasks are ordered by sha256("<seed>:<task id>") and the first n kept, so a smaller sample is inside a larger
  one and the goal and neutral arms get the same tasks. Unset: every task (the pinned pipeline).
- `router_repair` (on unless `init --no-router-repair`): memstore d449757 drops a routed task whose key the router
  shortened (`investigate-checkout-...` for `checkout/investigate-checkout-...`, a bare skill slug for
  `skill:<goal>/<slug>`); this serves what memstore would have served for the one key it meant
  (evals/advice/route_repair.py, no model call), so neither arm loses advice to a parsing slip.
- `goal_file`: a version of the goal (its id, active) set on the store after the reset, with the compiled library
  kept: the learner and the judge read a goal's statement only (crate::advice goals_text), so this is how a goal's
  guidance, or a sharper statement, reaches them without compiling again.
- `cold`: k = 0. Nothing is recorded or learned: `ampup_fold.sh` routes the fold's tasks on the compiled store as it
  is, where memstore's router picks from every AIP skill (`skill:<goal>/<slug>`), the cold start a scope with skills
  and no runs gets (crate::advice::get).

    python3 evals/advice/exp_runs.py init <exp dir> --base <arm folder> [--rewards judge] [--sample 0.1] [--cold]
    MEMSTORE_BIN=... OPENROUTER_KEY_FILE=... evals/advice/ampup_fold.sh <exp dir> <fold> <relocated store>
    python3 evals/advice/exp_runs.py arm <exp dir> <base arm yaml> <new arm name>    # once routed and leak-scanned
"""
import argparse
import datetime
import hashlib
import importlib.util
import json
import os
import re
import shutil
import sys
import urllib.error

ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
METER = os.path.join(ROOT, "evals", "advice", "swe-context-bench", "tools", "meter.py")
REWARDS = ("grader", "noreason", "judge")
SEED = 20261021
JUDGE_MODEL = "anthropic/claude-haiku-5.5"   # memstore's default judge (the small tier), named so it is recorded

SHIM = '''#!/usr/bin/env python3
"""Goal experiment {name}: {summary}.
The base arm's advice_runs.py ({base}) with this folder's runs/, served/, notes/ and routes, and the knobs in
exp.json (evals/advice/exp_runs.py, evals/advice/GOAL-EXPERIMENTS.md)."""
import os
import sys
import urllib.error

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, {up!r}))
import exp_runs  # noqa: E402

if __name__ == "__main__":
    exp_runs.main(HERE)
'''


def _rel(path):
    return os.path.relpath(os.path.abspath(path), ROOT)


def config(here):
    with open(os.path.join(here, "exp.json")) as f:
        c = json.load(f)
    c.setdefault("rewards", "grader")
    c.setdefault("sample", None)
    c.setdefault("seed", SEED)
    c.setdefault("cold", False)
    c.setdefault("router_repair", False)
    if c["rewards"] not in REWARDS:
        raise SystemExit(f"exp.json: rewards is one of {', '.join(REWARDS)}, not {c['rewards']!r}")
    return c


def summary(c):
    parts = [f"rewards {c['rewards']}"]
    if c.get("router_repair"):
        parts.append("router keys repaired")
    if c.get("judge_only"):
        parts.append("stopped once judged")
    if c.get("goal_file"):
        parts.append(f"goal set from {c['goal_file']}")
    if c.get("delivery") == "checklist":
        parts.append(f"served as memstore's checklist (from {c.get('from_experiment')})")
    if c.get("cold"):
        parts = ["cold start (k = 0: no runs, routed over every compiled procedure)"] + parts[1:]
    elif c.get("sample") is not None:
        parts.append(f"a sample of {c['sample']} of each fold's practice tasks (seed {c['seed']})")
    return "; ".join(parts)


def module_of(base):
    """(the module with the pipeline's code, style): a folder's own advice_runs.py whose `main()` reads its globals
    (τ², ORCA, LongMemEval), or the shared module a folder's shim runs with `main(here)` (SWE)."""
    own = os.path.join(base, "advice_runs.py")
    if not os.path.exists(own):
        raise SystemExit(f"{base}: no advice_runs.py")
    text = open(own).read()
    if re.search(r"^def main\(here", text, re.M):
        return own, "here"
    if "advice_runs.main(HERE)" in text:
        return os.path.join(os.path.dirname(os.path.abspath(base)), "advice_runs.py"), "here"
    if re.search(r"^def main\(\)", text, re.M):
        return own, "globals"
    raise SystemExit(f"{own}: neither a module with main() nor a shim of one")


def load(path, name="exp_base_advice_runs"):
    if ROOT not in sys.path:
        sys.path.insert(0, ROOT)
    spec = importlib.util.spec_from_file_location(name, path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


# --- the knobs

def rewards(mode, rw):
    """What a run's reward becomes: the grader's as is, its +1/-1 alone, or nothing (memstore's judge decides)."""
    if mode == "grader":
        return rw
    if mode == "noreason":
        return {"reward": rw["reward"], "reason": None}
    return {"reward": None, "reason": None}


def _strip(body):
    """A /runs or /runs/reward body without the reward and reason the knob took away (sent as no field, never null)."""
    return {k: v for k, v in body.items() if not (k in ("reward", "reason") and v is None)}


def sample(tasks, n, seed=SEED):
    """The tasks kept: the first n (a count, or a fraction of the distinct tasks) in sha256("<seed>:<task>") order."""
    distinct = sorted(set(tasks))
    if n is None:
        return set(distinct)
    if not (0 < n < 1 or (n >= 1 and n == int(n))):
        raise SystemExit(f"exp.json: sample is a fraction in (0, 1) or a whole count, not {n}")
    k = max(1, round(n * len(distinct))) if n < 1 else int(n)
    order = sorted(distinct, key=lambda t: hashlib.sha256(f"{seed}:{t}".encode()).hexdigest())
    return set(order[:k])


def patch(m, style, here, c):
    """Point the base module at this folder and apply the knobs. Returns the module."""
    if style == "globals":
        for name, value in (("HERE", here), ("SERVED", os.path.join(here, "served")),
                            ("RUNS", os.path.join(here, "runs"))):
            if not hasattr(m, name):
                raise SystemExit(f"{m.__file__}: no {name} to point at {here}")
            setattr(m, name, value)
    mode = c["rewards"]
    if mode != "grader":
        base_payload, base_post = m.payload, m._post

        def payload(*a, **k):
            run, rw = base_payload(*a, **k)
            new = rewards(mode, rw)
            # the grader's verdict, kept beside the runs (never sent), by the digest record() logs for the run
            digest = hashlib.sha256(json.dumps([run, new], sort_keys=True).encode()).hexdigest()
            os.makedirs(os.path.join(here, "runs"), exist_ok=True)
            with open(os.path.join(here, "runs", "grader.jsonl"), "a") as f:
                f.write(json.dumps({"sha256": digest, "reward": rw["reward"]}) + "\n")
            return run, new

        def post(*a, **k):
            path, body = a[-2], a[-1]
            if path == "/runs/reward":
                if body.get("reward") is None:
                    return {"run_id": body.get("run_id"), "unrewarded": True}
                body = _strip(body)
            elif path == "/runs" and isinstance(body.get("runs"), list):
                body = {**body, "runs": [_strip(r) for r in body["runs"]]}
            return base_post(*a[:-1], body, **k)

        m.payload, m._post = payload, post
    if hasattr(m, "_record_batch"):
        base_batch = m._record_batch

        def record_batch(*a, **k):
            """The no-goal arms' fallback, for every experiment: memstore d449757 may refuse a batch over its body
            limit by closing the connection before reading it (nothing recorded), and the runs then go one at a
            time, as an HTTP 400 already sends them (the goal arms' copy raised instead)."""
            try:
                return base_batch(*a, **k)
            except (urllib.error.URLError, ConnectionError) as e:
                if isinstance(e, urllib.error.HTTPError):
                    raise
                print(f"this memstore records one run at a time ({e})", file=sys.stderr)
                return []

        m._record_batch = record_batch
    if c.get("router_repair"):
        import route_repair as RR
        inner = m._post

        def advice(*a, **k):
            path, body = a[-2], a[-1]
            if path != "/advice":
                return inner(*a, **k)
            log = os.environ.get("ADVICE_SERVE_LOG")
            at = os.path.getsize(log) if log and os.path.exists(log) else 0
            got = inner(*a, **k)
            said = None if got.get("advice") else RR.named_since(log, at)
            if said is None:
                return got
            fixed = RR.repair(RR.Memstore(a[0], a[1] if len(a) == 4 else None), said)
            os.makedirs(os.path.join(here, "logs"), exist_ok=True)
            with open(os.path.join(here, "logs", "router-repairs.jsonl"), "a") as f:
                f.write(json.dumps({"question_sha256": hashlib.sha256(body["question"].encode()).hexdigest(),
                                    "named": said, "key": fixed[0] if fixed else None}) + "\n")
            return {"situation": fixed[0], "advice": fixed[1]} if fixed else got

        m._post = advice
    if c.get("sample") is not None:
        n, seed = c["sample"], c["seed"]
        if hasattr(m, "practice") and hasattr(m, "folds"):          # τ², LongMemEval: (task, session, arm, run, path)
            base_record, base_practice = m.record, m.practice

            def record(a, *rest):
                scored = set(m.folds()[a.fold])
                items = [r for r in base_practice() if r[0] not in scored]
                keep = sample([r[0] for r in items], n, seed)
                m.practice = lambda: [r for r in items if r[0] in keep]
                try:
                    return base_record(a, *rest)
                finally:
                    m.practice = base_practice

            m.record = record
        elif hasattr(m, "_ids"):                                     # ORCA: split/fold<k>_learn.txt
            base_ids = m._ids

            def ids(name):
                got = base_ids(name)
                if not name.endswith("_learn.txt"):
                    return got
                keep = sample(got, n, seed)
                return [t for t in got if t in keep]

            m._ids = ids
        elif hasattr(m, "graded"):                                   # SWE: task -> (row, grade)
            base_record, base_graded = m.record, m.graded

            def record(a, *rest):
                def graded(*ga, **gk):
                    got = base_graded(*ga, **gk)
                    keep = sample(list(got), n, seed)
                    return {t: v for t, v in got.items() if t in keep}
                m.graded = graded
                try:
                    return base_record(a, *rest)
                finally:
                    m.graded = base_graded

            m.record = record
        else:
            raise SystemExit(f"{m.__file__}: no practice list this knows how to sample")
    return m


def main(here, argv=None):
    """Run the base arm's command line (record, route, export, ...) as this experiment."""
    here = os.path.abspath(here)
    c = config(here)
    argv = sys.argv[1:] if argv is None else argv
    if c.get("cold") and argv[:1] == ["record"]:
        raise SystemExit("a cold-start experiment records nothing: ampup_fold.sh routes it on the compiled store")
    path, style = module_of(os.path.join(ROOT, c["base"]))
    m = patch(load(path), style, here, c)
    if style == "here":
        return m.main(here, argv)
    sys.argv = [os.path.join(here, "advice_runs.py")] + list(argv)
    return m.main()


def agreement(a):
    """memstore's judge against the benchmark's grader, on an experiment's judged runs: a run's grader verdict (kept
    beside its runs, never sent) and the judge's reward from the store's answer log (logs/qa-log-fold<k>.jsonl)."""
    here = os.path.abspath(a.dir)
    grader = {}
    for line in open(os.path.join(here, "runs", "grader.jsonl")):
        g = json.loads(line)
        grader[g["sha256"]] = g["reward"]
    out = {}
    for log in sorted(f for f in os.listdir(os.path.join(here, "runs")) if re.match(r"fold\d+\.jsonl$", f)):
        k = log[4:-6]
        runs = {json.loads(line)["run_id"]: json.loads(line) for line in open(os.path.join(here, "runs", log))}
        judged = {}
        qa = os.path.join(here, "logs", f"qa-log-fold{k}.jsonl")
        for line in open(qa):
            q = json.loads(line)
            if q.get("answer_id") in runs:
                judged[q["answer_id"]] = q.get("reward")
        t = {"right/right": 0, "right/wrong": 0, "right/unsure": 0, "wrong/right": 0, "wrong/wrong": 0,
             "wrong/unsure": 0}
        name = {1: "right", -1: "wrong", None: "unsure"}
        for rid, r in runs.items():
            g = grader[r["sha256"]]
            j = judged.get(rid)
            t[f"{name[1 if g > 0 else -1]}/{name[None if j is None else (1 if j > 0 else -1)]}"] += 1
        n = sum(t.values())
        lab = n - t["right/unsure"] - t["wrong/unsure"]
        agree = t["right/right"] + t["wrong/wrong"]
        po = agree / lab if lab else None
        pr, pj = ((t["right/right"] + t["right/wrong"]) / lab, (t["right/right"] + t["wrong/right"]) / lab) if lab \
            else (0, 0)
        pe = pr * pj + (1 - pr) * (1 - pj)
        out[f"fold{k}"] = {"runs": n, "grader right": t["right/right"] + t["right/wrong"] + t["right/unsure"],
                           "judged": lab, "coverage": round(lab / n, 3) if n else None,
                           "agreement": round(po, 3) if po is not None else None,
                           "kappa": round((po - pe) / (1 - pe), 3) if po is not None and pe < 1 else None,
                           "grader/judge": t}
    print(json.dumps(out, indent=1))
    return out


# --- setting one up

def goal_file(path):
    """A goal file to set on the store after its reset: the compiled goal's id, active (so its library is served)."""
    g = json.load(open(path))
    if not g.get("id") or g.get("status") != "active":
        raise SystemExit(f"{path}: a goal set on a compiled store keeps its id and is active")
    p = os.path.abspath(path)
    return _rel(p) if p.startswith(ROOT + os.sep) else p


def init(a):
    here = os.path.abspath(a.dir)
    base = os.path.abspath(a.base)
    if os.path.exists(os.path.join(here, "exp.json")):
        raise SystemExit(f"{here}/exp.json exists: an experiment's settings are never rewritten")
    if here == base:
        raise SystemExit("the experiment folder is the base arm's own")
    module_of(base)
    c = {"name": os.path.basename(here), "base": _rel(base), "rewards": a.rewards, "sample": a.sample,
         "seed": a.seed, "cold": a.cold, "router_repair": a.router_repair,
         "judge_model": a.judge_model if a.rewards == "judge" else None, "judge_only": a.judge_only,
         "goal_file": goal_file(a.goal_file) if a.goal_file else None,
         "created": datetime.date.today().isoformat(), "note": a.note or ""}
    if a.judge_only and a.rewards != "judge":
        raise SystemExit("--judge-only goes with --rewards judge")
    if a.cold and (a.rewards != "grader" or a.sample is not None):
        raise SystemExit("cold start records no runs: rewards and sample don't apply")
    if a.sample is not None and not (0 < a.sample < 1 or (a.sample >= 1 and a.sample == int(a.sample))):
        raise SystemExit(f"--sample is a fraction in (0, 1) or a whole count, not {a.sample}")
    os.makedirs(os.path.join(here, "tools"), exist_ok=True)
    with open(os.path.join(here, "exp.json"), "w") as f:
        json.dump(c, f, indent=1)
        f.write("\n")
    with open(os.path.join(here, "advice_runs.py"), "w") as f:
        f.write(SHIM.format(name=c["name"], summary=summary(c), base=c["base"],
                            up=os.path.relpath(os.path.dirname(os.path.abspath(__file__)), here)))
    os.chmod(os.path.join(here, "advice_runs.py"), 0o755)
    meter = os.path.join(base, "tools", "meter.py")
    shutil.copy(meter if os.path.exists(meter) else METER, os.path.join(here, "tools", "meter.py"))
    print(json.dumps(c))


def arm(a):
    """An arm for the experiment's served advice: the base arm's YAML with its name, advice folder and pin changed."""
    from evals import specs
    here = os.path.abspath(a.dir)
    c = config(here)
    served = _rel(os.path.join(here, "served"))
    if not os.path.isdir(os.path.join(ROOT, served)):
        raise SystemExit(f"{served}: nothing routed yet")
    text = open(a.base_arm).read()
    if not re.search(r"^advice:\n(  .*\n)*?  path: ", text, re.M):
        raise SystemExit(f"{a.base_arm}: no advice folder to replace")
    h = specs.content_hash(served)
    n = len([f for f in os.listdir(os.path.join(ROOT, served)) if f.endswith(".md")])
    text = re.sub(r"^name: .*$", f"name: {a.name}", text, count=1, flags=re.M)
    text = re.sub(r"^(description: >\n)", rf"\1  Goal experiment {c['name']} ({_rel(here)}/exp.json: "
                  rf"{summary(c)}); otherwise the arm {os.path.basename(a.base_arm)[:-5]}:\n", text, count=1,
                  flags=re.M)
    text = re.sub(r"^(advice:\n(?:  .*\n)*?  path: ).*$", rf"\g<1>{served}", text, count=1, flags=re.M)
    text = re.sub(r"^(advice:\n(?:  .*\n)*?  sha256: )\S+.*$", rf"\g<1>{h}   # {n} files", text, count=1, flags=re.M)
    out = os.path.join(os.path.dirname(a.base_arm), f"{a.name}.yaml")
    if os.path.exists(out):
        raise SystemExit(f"{out} exists")
    with open(out, "w") as f:
        f.write(text)
    print(json.dumps({"arm": _rel(out), "advice": served, "sha256": h, "files": n}))


def checklist_arm(a):
    """An experiment folder whose served advice is another one's, in memstore's checklist format (delivery only)."""
    import checklist as CL
    src, here = os.path.abspath(a.src), os.path.abspath(a.dir)
    c = config(src)
    if os.path.exists(here):
        raise SystemExit(f"{here} exists")
    os.makedirs(here)
    c.update(name=os.path.basename(here), delivery="checklist", from_experiment=_rel(src),
             created=datetime.date.today().isoformat())
    with open(os.path.join(here, "exp.json"), "w") as f:
        json.dump(c, f, indent=1)
        f.write("\n")
    CL.main([os.path.join(src, "served"), os.path.join(here, "served")])


def cli(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    i = sub.add_parser("init", help="set up an experiment folder")
    i.add_argument("dir")
    i.add_argument("--base", required=True, help="the pinned arm folder it builds on (its advice_runs.py)")
    i.add_argument("--rewards", choices=REWARDS, default="grader")
    i.add_argument("--sample", type=float, help="a fraction in (0, 1) or a count of each fold's practice tasks")
    i.add_argument("--seed", type=int, default=SEED)
    i.add_argument("--cold", action="store_true", help="k = 0: route on the compiled store, nothing recorded")
    i.add_argument("--no-router-repair", dest="router_repair", action="store_false",
                   help="serve exactly what memstore d449757 answers, shortened keys dropped")
    i.add_argument("--judge-model", default=JUDGE_MODEL, help="with --rewards judge: MEMSTORE_JUDGE_MODEL")
    i.add_argument("--judge-only", action="store_true",
                   help="with --rewards judge: stop once the runs are judged (the judge against the grader, "
                        "`agreement`), before any learning")
    i.add_argument("--goal-file", help="set this version of the goal (same id, active) on the store after its "
                                       "reset, the library left as compiled: what the learner, judge and router read")
    i.add_argument("--note", help="one line on what the arm is for")
    g = sub.add_parser("agreement", help="memstore's judge against the grader on an experiment's runs")
    g.add_argument("dir")
    k = sub.add_parser("checklist", help="a folder serving another experiment's advice as memstore's checklist")
    k.add_argument("src")
    k.add_argument("dir")
    r = sub.add_parser("arm", help="write the experiment's arm YAML next to the base arm's")
    r.add_argument("dir")
    r.add_argument("base_arm", help="the base arm's YAML, e.g. evals/arms/tau2-banking/ampup-goal.yaml")
    r.add_argument("name")
    a = ap.parse_args(argv)
    if a.cmd == "init" and a.sample is not None and a.sample >= 1:
        a.sample = int(a.sample) if a.sample == int(a.sample) else a.sample
    {"init": init, "arm": arm, "agreement": agreement, "checklist": checklist_arm}[a.cmd](a)


if __name__ == "__main__":
    cli()
