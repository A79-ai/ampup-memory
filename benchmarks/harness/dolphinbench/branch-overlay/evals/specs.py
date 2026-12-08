"""Benchmark, arm and model specs: evals/benchmarks/<name>.yaml, evals/arms/<benchmark>/<arm>.yaml, evals/models.yaml.

A benchmark spec says where its tasks are, its resampling unit, its metrics, its harness and judge,
its retry rule, and the arm that must run in every session (`baseline`). An arm spec says which of
the paper's columns it belongs to (`kind`), how the harness serves its memory, and the memory build
it reads. A build is pinned when the spec fixes its content: a file or folder with its sha256, or a build
made from its spec in evals/builds/ (a memstore workspace snapshot, an OpenViking archive; EV2).
"""
import glob
import hashlib
import os

import yaml

from evals import results as R

DIR = os.path.join(R.ROOT, "evals")
KINDS = {"none", "retrieval", "goal_blind", "goal_specific", "oracle"}


class SpecError(Exception):
    pass


def _yaml(path):
    if not os.path.exists(path):
        raise SpecError(f"no spec at {R.rel(path)}")
    with open(path) as f:
        # ${VAR} references (paths to your own checkouts and stores) are filled from the environment
        return yaml.safe_load(os.path.expandvars(f.read())) or {}


def benchmark(name):
    b = _yaml(os.path.join(DIR, "benchmarks", f"{name}.yaml"))
    for k in ("name", "adapter", "tasks", "unit", "metrics", "baseline"):
        if k not in b:
            raise SpecError(f"benchmark {name}: missing {k}")
    return b


SIZES = ("mini", "full")


def size(bench, name):
    """What `evals run --size <name>` runs: {name, split, runs, baseline, note}. A benchmark's `sizes` block names
    the split, the repeats and, if it differs, the baseline of its mini and full runs (evals/MINI.md). A size
    written as a sentence instead says why the benchmark has no run of that size."""
    if name not in SIZES:
        raise SpecError(f"size must be one of {', '.join(SIZES)}, not {name!r}")
    s = (bench.get("sizes") or {}).get(name)
    if s is None:
        raise SpecError(f"{bench['name']}: its spec has no {name} size (sizes: in evals/benchmarks/{bench['name']}.yaml)")
    if isinstance(s, str):
        raise SpecError(f"{bench['name']} has no {name} run: {s}")
    return {"name": name, "split": s.get("split", "all"), "runs": int(s.get("runs", 1)),
            "baseline": s.get("baseline", bench["baseline"]), "note": s.get("note")}


def sizes(bench):
    """The sizes a benchmark runs, in SIZES order; the others say why not."""
    return [n for n in SIZES if isinstance((bench.get("sizes") or {}).get(n), dict)]


def arm(bench, name):
    """An arm of a benchmark: evals/arms/<benchmark>/<name>.yaml, or another benchmark's arms when its spec names them
    (`arms: code-review`: code-review-v2 runs code review's arms on its own pairs)."""
    a = _yaml(os.path.join(DIR, "arms", bench.get("arms", bench["name"]), f"{name}.yaml"))
    if a.get("kind") not in KINDS:
        raise SpecError(f"arm {bench['name']}/{name}: kind must be one of {sorted(KINDS)}")
    if a["kind"] in ("goal_blind", "goal_specific") and "build" not in a:
        raise SpecError(f"arm {bench['name']}/{name}: a memory arm must name its build")
    return {**a, "name": name}


def model(name):
    models = _yaml(os.path.join(DIR, "models.yaml"))
    if name not in models:
        raise SpecError(f"no model {name!r} in evals/models.yaml (have: {', '.join(sorted(models))})")
    return {**models[name], "name": name}


# The harnesses a `via: claude-shim` agent runs in. PRBench runs on the laptop only and starts the shim in its own
# process (evals/adapters/prbench), so its specs need no tunnel.
SHIM_ADAPTERS = ("orca", "tau2", "swe-context")


def via_openrouter(llm, provider=""):
    return llm.startswith("openrouter/") or (provider or "").startswith("OpenRouter")


def judged_after(bench):
    """A benchmark's model judge runs after the run, on the laptop, through the Codex CLI (`judge: {via: codex}`)."""
    return (bench.get("judge") or {}).get("via") == "codex"


def check_recorded(model):
    """A model spec marked `recorded: true` (an agent on a ChatGPT sign-in, or OpenAI's API directly) only describes
    recorded runs: a new run is refused, naming the OpenRouter route to use instead."""
    if model.get("recorded"):
        use = model.get("openrouter")
        raise SystemExit(f"model {model['name']} ({model['llm']}, {model.get('provider') or 'not OpenRouter'}) only "
                         "describes recorded runs; a new run calls its agent through OpenRouter"
                         + (f": use --model {use}" if use else "") + " (evals/models.yaml)")


# Adapters that only grade recorded attempts (no agent runs and no model is called): their rows name the recorded model.
GRADERS = ("swe-context-history",)


def check_openrouter(bench, model, customer=None, arms=()):
    """A run needs only an OpenRouter key: the agent's and a simulated customer's model calls go through OpenRouter,
    which reports what they cost, and every model judge runs after the run, on the laptop, through the Codex CLI
    (`judge: {model, via: codex}`: ORCA-bench's rubric judge, τ²-bench's NL assertions, LongMemEval's answer check,
    code review's and alerts' judges). A run that would call a provider directly (a Codex sign-in, OpenAI's API), or a
    model judge during the run, is refused, and so is a recorded run's model (`check_recorded`) and an arm that only its
    recorded runs could run (`recorded_only`: a hosted memory with a key of its own, or a store no build here holds).
    The benchmarks whose agent is the Codex CLI (SWE-ContextBench, code review, alerts) run a `harness: codex` model,
    which Codex calls through OpenRouter (evals/codex.py), and only those run one. The fake adapter makes no calls, but
    refuses a recorded run's model too."""
    from evals import codex
    if bench.get("adapter") in GRADERS:
        if not model.get("recorded"):
            raise SystemExit(f"{bench['name']} grades recorded attempts and runs no agent: name the recorded attempts' "
                             f"model (a `recorded: true` spec in evals/models.yaml), not {model['name']}")
        if any(a.get("memory") or a.get("build") for a in arms or ()):
            raise SystemExit(f"{bench['name']} grades recorded attempts: no arm with memory")
        return
    check_recorded(model)
    if bench.get("adapter") == "fake":
        return
    gone = [a for a in arms or () if a.get("recorded_only")]
    if gone:
        raise SystemExit(f"{bench['name']}: " + "; ".join(
            f"arm {a['name']} is recorded only: {' '.join(str(a['recorded_only']).split())}" for a in gone))
    bad = []
    if model.get("via") == "claude-shim":
        # Claude Code's subscription through evals/claude_shim.py on the laptop (sonnet55-sub*, evals/models.yaml): opted
        # into by name, for the benchmarks whose VMs reach the shim through evals/remote.py's tunnels and whose agent
        # the shim can serve: ORCA-bench (terminus-2), τ² (tools in the prompt), SWE-ContextBench (Codex, Responses API),
        # PRBench (one plain call per task, the shim in the adapter's process) and World of Workflows (the same, behind a
        # local endpoint WoW's own code calls)
        if bench.get("adapter") not in SHIM_ADAPTERS:
            bad.append(f"model {model['name']} (Claude Code's subscription, through the laptop's shim) outside "
                       f"{', '.join(SHIM_ADAPTERS)}")
    elif model.get("via") == "claude-code":
        # Claude Code itself as the agent, on a subscription's OAuth token (sonnet55-cc-orca: Harbor's claude-code agent
        # in ORCA-bench's task containers, orca-bench/runs/memory-vs-1); opted into by name, ORCA-bench only
        if bench.get("adapter") != "orca":
            bad.append(f"model {model['name']} (Claude Code as the agent) outside orca")
    elif model.get("harness") == "claude" and model.get("subscription"):
        # Claude Code itself as the agent, signed in to its subscription (DolphinBench's adapter, claude.py): opted into
        # by name (haiku55-claude-code-sub), for the benchmark whose agent is Claude Code, as its recorded sessions ran
        if bench.get("adapter") != "dolphinbench":
            bad.append(f"model {model['name']} (Claude Code on its subscription) outside DolphinBench")
    elif not via_openrouter(model["llm"], model.get("provider")):
        bad.append(f"model {model['name']} ({model['llm']})")
    bot = False   # (a reviewer-bot model kind of the private harness, not part of this one)
    if bench.get("adapter") in codex.ADAPTERS and not codex.is_agent(model) and not bot:
        bad.append(f"model {model['name']} in the {bench['adapter']} harness, whose agent is the Codex CLI: name a "
                   "`harness: codex` model, which Codex calls through OpenRouter (evals/models.yaml)")
    if bench.get("adapter") not in codex.ADAPTERS and model.get("harness") == "codex":
        bad.append(f"model {model['name']}, a Codex CLI agent, in the {bench.get('adapter')} harness")
    if customer and not via_openrouter(customer["llm"], customer.get("provider")):
        bad.append(f"customer {customer['name']} ({customer['llm']})")
    j = bench.get("judge") or {}
    in_run = [j[k] for k in ("nl_assertions_llm", "llm", "model") if j.get(k)]
    if in_run and not judged_after(bench):
        bad.append(f"judge {in_run[0]} during the run (a model judge runs after it, through Codex: "
                   "`judge: {model, via: codex}`)")
    if j.get("endpoint") and j["endpoint"] != "openrouter" and not judged_after(bench):
        bad.append(f"judge endpoint {j['endpoint']}")
    if bad:
        raise SystemExit(f"{bench['name']}: a run calls models through OpenRouter only, and judges after it; "
                         f"not: {'; '.join(bad)}")


def customer(bench, name=None):
    cs = bench.get("customers") or {}
    name = name or bench.get("default_customer")
    if not cs:
        return None
    if name not in cs:
        raise SpecError(f"{bench['name']}: no customer {name!r} (have: {', '.join(sorted(cs))})")
    return {**cs[name], "name": name}


def path(p):
    """A spec's path: ~ and $VARS expanded, relative paths from the repo root."""
    p = os.path.expandvars(os.path.expanduser(p))
    if "$" in p:
        raise SpecError(f"set {p[p.index('$') + 1:].split('/')[0].strip('{}')}: a spec's path names it")
    return p if os.path.isabs(p) else os.path.join(R.ROOT, p)


def _ids_file(path):
    with open(os.path.join(R.ROOT, path)) as f:
        return sorted(line.strip() for line in f if line.strip())


def _jsonl_ids(t, split=None):
    """Task ids from a JSONL file: `id` formats each row, `split_field` names the row's split. First row wins."""
    import json
    ids = {}
    with open(path(t["jsonl"])) as f:
        for line in f:
            r = json.loads(line)
            ids.setdefault(t["id"].format(**r), r.get(t.get("split_field", "split")))
    return sorted(i for i, s in ids.items() if split in (None, s))


def tasks(bench, split="all"):
    """The task ids of a split, sorted. `all` is the whole benchmark, checked against its sealed hash."""
    t = bench["tasks"]
    if split == "all":
        if "dir" in t:
            ids = sorted(os.path.basename(p).rsplit(".", 1)[0] for p in glob.glob(os.path.join(R.ROOT, t["dir"], t["glob"])))
        elif "ids" in t:
            ids = _ids_file(t["ids"])
        elif "jsonl" in t:
            ids = _jsonl_ids(t)
        else:
            raise SpecError(f"{bench['name']}: its task list lives in its harness; the adapter lists it")
        sealed = t.get("sealed") or {}
        if sealed.get("sha256") and split_hash(ids) != sealed["sha256"]:
            raise SpecError(f"{bench['name']}: the task list doesn't match its sealed hash")
        return ids
    s = (t.get("splits") or {}).get(split)
    if s is None and "jsonl" in t:
        ids = _jsonl_ids(t, split)
        if ids:
            return ids
    if s is None:
        raise SpecError(f"{bench['name']}: no split {split!r}")
    if isinstance(s, str):
        return _ids_file(s)
    if isinstance(s, list):
        return sorted(s)
    if isinstance(s, dict) and s.get("build"):
        got = _build_tasks(bench, split, s["build"])
        if s.get("split"):   # the frozen pairs of another split only (`{build: ..., split: dev}`)
            within = set(tasks(bench, s["split"]))
            got = [t for t in got if t in within]
        return got
    raise SpecError(f"{bench['name']}: split {split!r} is a count, not a list; the adapter lists it")


def _build_tasks(bench, split, ref):
    """A split that is the tasks a build froze something for (`{build: <benchmark>/<spec>}`): the tasks of the frozen
    file its replay records (`advice`, `evidence`), so a run reviews exactly the pairs an advice stream reached. With
    `split: <name>` too, only those of that split: a stream carried on in steps grows a dev run and a test run apart."""
    import json
    from evals import builds
    m = builds.built(builds.spec(ref))
    frozen = next((r.get("advice") or r.get("evidence") for r in (m or {}).get("replay") or []
                   if r.get("advice") or r.get("evidence")), None)
    if not frozen:
        raise SpecError(f"{bench['name']}: split {split!r} is what {ref} froze, and it isn't made here "
                        f"(python -m evals build {ref})")
    with open(path(frozen["path"])) as f:
        return sorted({json.loads(line)["task"] for line in f if line.strip()})


def split_hash(ids):
    return hashlib.sha256("\n".join(sorted(ids)).encode()).hexdigest()


def content_hash(path):
    """sha256 of a file, or of a folder's files (names and contents, in order)."""
    p = os.path.join(R.ROOT, path)
    if os.path.isfile(p):
        with open(p, "rb") as f:
            return hashlib.sha256(f.read()).hexdigest()
    h = hashlib.sha256()
    for f in sorted(glob.glob(os.path.join(p, "**", "*"), recursive=True)):
        if os.path.isfile(f):
            h.update(os.path.relpath(f, p).encode() + b"\0")
            with open(f, "rb") as fh:
                h.update(hashlib.sha256(fh.read()).digest())
    return h.hexdigest()


def build(a):
    """What an arm's memory build is and whether its content is pinned: {id, pinned, detail}. An arm's `advice`
    (a pinned folder of per-task files beside its build) is part of it."""
    got = _build(a)
    adv = a.get("advice")
    if not adv:
        return got
    if adv.get("kind") != "files":
        raise SpecError(f"arm {a['name']}: its advice is `kind: files`, a folder of <task>.md")
    if not os.path.isdir(path(adv["path"])):
        return {**got, "pinned": False, "id": f"{got['id']}+advice:missing",
                "detail": {"build": got["detail"], "advice": f"{adv['path']} hasn't been made yet"}}
    h = content_hash(adv["path"])
    if adv.get("sha256") and h != adv["sha256"]:
        raise SpecError(f"arm {a['name']}: {adv['path']} has changed since its spec pinned it (sha256 {h})")
    return {**got, "id": f"{got['id']}+advice:sha256:{h}", "pinned": got["pinned"] and bool(adv.get("sha256")),
            "detail": {"build": got["detail"], "advice": {"path": adv["path"], "sha256": h}}}


def _build(a):
    b = a.get("build")
    if b is None:
        return {"id": None, "pinned": True, "detail": "no memory build"}
    if b.get("kind") == "climb":
        # A hill climb's goal version (evals.climb): pinned by the goal file's content; the builder made it.
        v = a.get("climb_version")
        if not v:
            raise SpecError(f"arm {a['name']}: a climb build is made by `evals run --hill-climb`, one per goal version")
        return {"id": f"climb:{b['goal']}@v{v['n']}:{v['sha256'][:12]}", "pinned": True,
                "detail": {"goal_file": v["goal_file"], "built": v.get("built")}}
    kind = b.get("kind")
    if kind in ("file", "files"):
        if not os.path.exists(path(b["path"])):
            raise SpecError(f"arm {a['name']}: its build {b['path']} hasn't been made yet"
                            + (f" ({b['made_by']})" if b.get("made_by") else ""))
        got = content_hash(path(b["path"]))
        if b.get("sha256") and got != b["sha256"]:
            raise SpecError(f"arm {a['name']}: {b['path']} has changed since its spec pinned it")
        return {"id": f"sha256:{got}", "pinned": bool(b.get("sha256")), "detail": b["path"]}
    if kind in ("workspace", "openviking", "mem0", "mem0-platform"):
        # A build made from its spec (evals/builds/), pinned once its manifest is here.
        from evals import builds
        s = builds.spec(b["spec"])
        bid, m = builds.build_id(s), builds.built(s)
        detail = {"spec": s["path"], "scope": b.get("scope")}
        stopped = builds.incomplete(m)
        if m:
            detail.update({k: m[k] for k in ("workspace", "snapshot") if k in m})
            if (m.get("store") or {}).get("kind") == "local":   # a `serve --local` store, pinned by its archive
                detail.update(store=m["store"]["path"], archive_sha256=m["store"].get("sha256"))
            if kind == "mem0" and m.get("store"):   # mem0 open source: its store folder, pinned by its archive
                detail.update(store=m["store"]["path"], archive_sha256=m["store"]["sha256"])
            elif kind == "mem0":   # the Mem0 Platform (hosted): pinned by its memory counts and its documents' sha256
                mp = m["mem0_platform"]
                detail.update(api=mp["api"], memories=mp["memories"], memories_sha256=mp["memories_sha256"],
                              docs_sha256=m["docs"]["sha256"])
            if kind == "mem0-platform":   # DolphinBench branch: a hosted store pinned by what its ingest exported
                detail.update({k: m["mem0_platform"][k] for k in ("memories", "docs_sha256", "memories_sha256")})
            if m.get("stream"):   # an advice stream: the advice it froze, and whether it ran to its end
                st = m["stream"]
                detail.update(advice=st["advice"]["path"], advice_sha256=st["advice"]["sha256"],
                              pairs=st["pairs"]["frozen"])
                if st.get("continued_from"):   # the builds of this stream it carries on (evals.session.stream_grew)
                    detail["continues"] = [f"{b['spec']}@{x}" for x in st["continued_from"].get("builds")
                                           or [st["continued_from"]["id"]]]
                if stopped:
                    detail["stopped"] = (f"the stream stopped after {st['pairs']['frozen']} of {st['pairs']['planned']} "
                                         f"pairs ({st['stopped']}): python -m evals build {b['spec']} --resume")
        # A stream that stopped early (a pilot) isn't pinned: its advice grows when it is carried on.
        return {"id": f"{b['spec']}@{bid}", "pinned": m is not None and not stopped,
                "detail": detail if m else builds.missing(s)}
    if kind == "goal":
        # A benchmark's goal build (`python -m evals build <benchmark>`): one goal's branch snapshot of it, with
        # the goal's facts and AIP procedures. Pinned by the build id, once its manifest is here.
        from evals import workspaces
        m = workspaces.goal_build(b["benchmark"], b["id"])
        snap = (m or {}).get("snapshots", {}).get(b["goal"])
        if not m or not m.get("ok") or not snap:
            return {"id": f"goal:{b['benchmark']}@{b['id']}", "pinned": False,
                    "detail": f"{b['benchmark']} build {b['id']} with goal {b['goal']} not made "
                              f"(python -m evals build {b['benchmark']})"}
        return {"id": f"goal:{b['benchmark']}@{m['build'][:16]}/{b['goal']}", "pinned": True,
                "detail": {"workspace": m["workspace"], "scope": m["scope"], "goal": b["goal"], **snap}}
    if kind == "external":
        files = {p: content_hash(p) for p in (b.get("files") or {})}
        changed = [p for p, h in files.items() if h != b["files"][p]]
        if changed:
            raise SpecError(f"arm {a['name']}: {', '.join(changed)} changed since the spec recorded it")
        return {"id": None, "pinned": False, "detail": b.get("what"), "files": files}
    raise SpecError(f"arm {a['name']}: unknown build kind {kind!r}")
