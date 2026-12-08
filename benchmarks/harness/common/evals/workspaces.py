"""Memory builds (EV2): a benchmark's memstore memory made in a workspace of its own, pinned by snapshot.

    python -m evals build tau2-banking                       # one build
    python -m evals build tau2-banking alerts --workers 2    # several, side by side
    python -m evals build tau2-banking --replicas 6 --workers 6
    python -m evals build tau2-banking --dry-run             # the steps, run nothing
    python -m evals build tau2-banking --model haiku         # one call at a time instead of the Batch API

A build reads its benchmark's entry in evals/memory.yaml and runs the memstore CLI (MEMSTORE_BIN,
evals/memstore.lock) against the catalog the MEMSTORE_* environment names:
1. make the corpus (`corpus`), into a work dir of its own;
2. `workspace create <ws> --schema <schema>`, then `load <corpus> --workspace <ws> --fresh` and `index`;
3. for each branch: `workspace branch`, then `schema set --branch` with the branch's schema and `extract --branch`
   (what its `extract` section reads, on its branch) when it has one, and `compile --sources --branch` (its skills
   and AIP graphs) when it names sources to compile. The memstore binary must be one with the schema's `extract`
   section (an engine with schema extract sections; one with goals is refused);
4. `workspace snapshot` of main (the goal-blind memory) and of each branch;
5. `workspace show`, and optionally `index verify`, into the manifest:
   evals/builds/<benchmark>/<build id>.json.

A build's model is one of MODELS (`--model`, else the entry's `model`). Experiments default to Claude Haiku 5.5
through OpenRouter's Batch API (`haiku-batch`): memstore's own default model at half the price, every request of
a step sent together, its answers in minutes rather than seconds.

The build id hashes the corpus, the memory.yaml entry, the model, the schema files, and the memstore binary, so a
build is reused until one of them changes (`--rebuild` makes it again).

Every build here calls its model (a branch's extraction and compiling), so none is paid for twice unasked. Its
`lineage` is what determines the memory but the engine: the benchmark, scope, schema, branches, corpus, models (not
how they're called: haiku and haiku-batch are one model) and whether it compiles and extracts goal-blind. A branch
that names the goal it `was` keeps that goal's place in the lineage, so the builds made with goals are this memory
too. A new memstore binary (the lock moved) is a new id; before making one,
`run` looks for a recorded build of the same lineage under any id, and if one called models it refuses unless
`--rebuild --spend`, saying what that build cost and where it is. Each manifest records its `cost`: the steps that
called the model and the models (memstore's summaries give no tokens or dollars, so those are null unless known).

Builds share
nothing but the catalog: each has its own workspace (`<benchmark>_<id>`, plus `_r<k>` for replicas),
its own work dir and its own logs, so any number run side by side (`--workers`). Every build also
writes a marker fact naming its workspace, which `python -m evals build --probe` reads back through
`serve --workspaces` to check that each workspace sees only its own memory.
"""
import glob
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor

import yaml

from evals import keys
from evals import results as R
from evals import session as SS

MEMORY = os.path.join(R.ROOT, "evals", "memory.yaml")
BUILDS = os.path.join(R.ROOT, "evals", "builds")
WORK = os.path.join(BUILDS, ".work")
MARKER = ("build", "marker")  # entity, predicate of the marker fact

# The model memstore extracts and compiles with in a build: the backend and model, set for both, whatever the
# machine's environment says. Each needs OPENROUTER_API_KEY.
MODELS = {
    # Claude Haiku 5.5 on OpenRouter's Batch API: half the price, answered within a day (usually minutes).
    "haiku-batch": {"backend": "openrouter-batch", "model": "anthropic/claude-haiku-5.5"},
    # The same model, one call at a time: memstore's own default outside experiments.
    "haiku": {"backend": "openrouter", "model": "anthropic/claude-haiku-5.5"},
    # GPT-5.6 Luna, one call at a time: LongMemEval's answerer, and the model its recorded facts were extracted with.
    "luna": {"backend": "openrouter", "model": "openai/gpt-5.6-luna"},
}
DEFAULT_MODEL = "haiku-batch"
# The most episodes a branch's extraction reads in one build: all of any benchmark's corpus.
EXTRACT_LIMIT = 1_000_000
# The steps that call the build's model: a branch's (or goal-blind) extraction and a branch's compiling.
PAID_STEPS = ("extract", "compile")
COMPILE_OFF = "compile is off for this benchmark"


def model_env(name, compile_model=None, compile_backend=None):
    """The memstore environment for a build's model. `compile_model` and `compile_backend` (memory.yaml) give
    AIP compile its own model and backend: its rounds run one after another, so a Batch API backend would make
    each round wait for its batch."""
    if name not in MODELS:
        raise SystemExit(f"no model {name!r}: one of {', '.join(MODELS)}")
    m = MODELS[name]
    return {"MEMSTORE_EXTRACT": m["backend"], "MEMSTORE_EXTRACT_MODEL": m["model"],
            "MEMSTORE_COMPILE": compile_backend or m["backend"], "MEMSTORE_COMPILE_MODEL": compile_model or m["model"]}


def step_env():
    """The environment a build's memstore steps run in: no key but OPENROUTER_API_KEY (and the catalog store's, evals/keys.py),
    so memstore can't pick a provider from a key the shell holds, however the build was started."""
    return keys.scrub(os.environ, keep=(keys.ONLY, *keys.store_creds(os.environ)))


def check_env(bench, env):
    """Refuse a build whose memstore steps would call a model or embed other than through OpenRouter, the build's model
    settings (`env`) over the environment its steps get: say the shell's MEMSTORE_EMBED=openai, or an embeddings key file
    (an earlier evals/memstore-experiments.sh copied the shared namespace's OpenAI key into one)."""
    calls = keys.memstore_calls({**step_env(), **env})
    if calls:
        raise SystemExit(f"{bench}: a build calls models and embeds through OpenRouter only (evals/MINI.md, The one key), "
                         f"and memstore would call {'; '.join(calls)} here: unset it, or embed with MEMSTORE_EMBED=local "
                         "or openrouter")


def _path(p):
    p = os.path.expandvars(os.path.expanduser(p))
    return p if os.path.isabs(p) else os.path.join(R.ROOT, p)


def _sha_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _sha_dir(d):
    h = hashlib.sha256()
    for root, _, files in sorted(os.walk(d)):
        for name in sorted(files):
            p = os.path.join(root, name)
            h.update(os.path.relpath(p, d).encode() + b"\0" + _sha_file(p).encode())
    return h.hexdigest()


def memory():
    with open(MEMORY) as f:
        return yaml.safe_load(os.path.expandvars(f.read())) or {}


def binary():
    b = os.environ.get("MEMSTORE_BIN") or shutil.which("memstore")
    if not b:
        raise SystemExit("no memstore binary: set MEMSTORE_BIN (evals/memstore.lock names the commit to build)")
    return b


def has(b, *cmd):
    return subprocess.run([b, *cmd, "--help"], capture_output=True).returncode == 0


def workspace_scope(scope, ws):
    """The workspace's own scope for a memory.yaml scope: org -> org:<ws>, team:<t> -> team:<ws>/<t>."""
    if scope == "org":
        return f"org:{ws}"
    if scope.startswith("team:") and "/" not in scope:
        return f"team:{ws}/{scope[5:]}"
    raise SystemExit(f"scope {scope!r} can't be put in a workspace")


def workspace_scopes(scope, ws, corpus):
    """Every scope a build makes. `team:*` is each team the corpus's episodes name (LongMemEval: one per
    question), in the order they first appear; anything else is the one scope workspace_scope gives."""
    if scope != "team:*":
        return [workspace_scope(scope, ws)]
    seen = {}
    with open(os.path.join(corpus, "episodes.jsonl")) as f:
        for line in f:
            seen.setdefault(json.loads(line)["scope"], None)
    if not seen:
        raise SystemExit(f"{corpus}: no episodes")
    return [workspace_scope(t, ws) for t in seen]


def _lineage(bench, replica, scope, env, schema, goals, corpus, compile_, goal_blind):
    # The models, not how they are called: haiku and haiku-batch are one model, one memory.
    models = {"extract": env.get("MEMSTORE_EXTRACT_MODEL"), "compile": env.get("MEMSTORE_COMPILE_MODEL")}
    blob = json.dumps({"benchmark": bench, "replica": replica, "scope": scope, "models": models, "schema": schema,
                       "goals": goals, "corpus": corpus, "compile": compile_, "goal_blind": goal_blind}, sort_keys=True)
    return hashlib.sha256(blob.encode()).hexdigest()[:16]


def _entry_scope(m):
    """The memory.yaml scope a manifest's workspace scope came from (workspace_scope, backwards)."""
    sc = m.get("scope") or ""
    if m.get("scopes"):
        return "team:*"
    if sc.startswith("team:") and "/" in sc:
        return "team:" + sc.split("/", 1)[1]
    return "org" if sc.startswith("org:") else sc


def lineage_of(m):
    """A manifest's lineage (Build.lineage): recorded since it was, else read from what the manifest records (the
    goal builds made before it was, whose goals are the branches' `was`)."""
    if m.get("lineage"):
        return m["lineage"]
    schema = (m.get("schema") or {}).get("sha256") or (m.get("schema") or {}).get("name")
    goals = m.get("goals") or []
    return _lineage(m.get("benchmark"), m.get("replica"), _entry_scope(m), m.get("model") or {}, schema,
                    [[g["id"], g["sha256"]] for g in goals], (m.get("corpus") or {}).get("sha256"),
                    any((g.get("compile") or {}).get("skipped") != COMPILE_OFF for g in goals), "goal_blind" in m)


def cost_of(m):
    """What making a build cost in model calls, None if it called none: the manifest's `cost`, else what its steps
    say (every extract or compile step that ran, finished or not, called the model)."""
    if m.get("cost") is not None:
        return m["cost"] if m["cost"].get("calls_models") else None
    steps = [st["step"] for st in m.get("steps") or [] if st["step"].split("-")[0] in PAID_STEPS]
    if not steps:
        return None
    model = m.get("model") or {}
    return {"calls_models": True, "model": model.get("name"),
            "models": sorted({v for k, v in model.items() if k.endswith("_MODEL")}), "steps": steps,
            "usd": None, "tokens": None,
            "basis": "not metered: memstore's extract and compile summaries give no tokens or charge"}


def record_cost(m):
    """Set a manifest's `cost` from its steps, keeping dollars, tokens and their basis if they were recorded."""
    kept = {k: v for k, v in (m.get("cost") or {}).items() if k in ("usd", "tokens", "usd_basis", "basis") and v is not None}
    got = cost_of({k: v for k, v in m.items() if k != "cost"})
    m["cost"] = {**got, **kept} if got else {"calls_models": False, "usd": 0}
    return m["cost"]


def paid_before(bench, lineage, skip=None):
    """(manifest, path) of the latest recorded build of this lineage, at any id but `skip`'s, whose making called a
    model; None if there is none."""
    found = []
    for p in sorted(glob.glob(os.path.join(BUILDS, bench, "*.json"))):
        if skip and os.path.abspath(p) == os.path.abspath(skip):
            continue
        with open(p) as f:
            m = json.load(f)
        if lineage_of(m) == lineage and cost_of(m):
            found.append((m, p))
    return max(found, key=lambda x: x[0].get("started_at") or "") if found else None


def where(m):
    """Where a workspace build is kept, in words."""
    snaps = ", ".join(f"{k} {v['snapshot']}" for k, v in (m.get("snapshots") or {}).items())
    return (f"workspace {m.get('workspace')} ({snaps or 'no snapshots'}) in catalog "
            f"{(m.get('memstore') or {}).get('catalog') or 'unrecorded'}")


# An extraction run's last line: "<extractor>: read N episodes, F facts, ended E, K failed (retried next run)".
EXTRACT_COUNTS = re.compile(r"read (\d+) episodes, (\d+) facts, ended (\d+), (\d+) failed")


# What an extraction run prints when the model's account has no credit left.
OUT_OF_CREDIT = ("402 Payment Required", "Insufficient credits")


def _failed(r):
    c = EXTRACT_COUNTS.search(r.stdout or "")
    return int(c.group(4)) if c else 0



class Build:
    """One build of one benchmark's memory (or one replica of it)."""

    def __init__(self, bench, entry, bin_, replica=None, out=print, model=None):
        self.bench, self.entry, self.bin, self.out = bench, entry, bin_, out
        self.replica = replica
        self.prev = {}  # on --resume, the failed build's steps by name
        self.model = model or entry.get("model") or DEFAULT_MODEL
        self.env = {**model_env(self.model, entry.get("compile_model"), entry.get("compile_backend")),
                    **{k: str(v) for k, v in (entry.get("env") or {}).items()}}
        self.corpus_spec = entry.get("corpus") or {}
        if "needs" in self.corpus_spec:
            raise SystemExit(f"{bench}: its corpus can't be made here yet: it needs {self.corpus_spec['needs']}")
        self.schema = entry["schema"]
        self.branches = entry.get("branches") or {}
        for name, b in self.branches.items():
            if not (b or {}).get("schema") and not (b or {}).get("compile"):
                raise SystemExit(f"{bench}: branch {name} has no schema and compiles nothing (evals/memory.yaml)")

    # --- identity

    def calls_models(self):
        """Whether this build calls its model: each branch's extraction or compiling, or goal-blind extraction."""
        return bool(self.branches) or bool(self.entry.get("goal_blind"))

    def lineage(self, corpus_sha):
        """What determines this memory but memstore's engine (the module's docstring). With every branch's `was`,
        the branches are the goals they were, as the goal builds' lineage has them: the same memory, made with an
        engine that has no goals."""
        schema = _sha_file(_path(self.schema)) if self.schema.endswith(".json") else self.schema
        bs = self.branches.values()
        if bs and all(b.get("was") for b in bs):
            parts = [[b["was"], _sha_file(os.path.join(R.ROOT, "evals", "goals", f"{b['was']}.json"))] for b in bs]
        else:
            parts = [[name, _sha_file(_path(b["schema"])) if b.get("schema") else None, b.get("compile")]
                     for name, b in self.branches.items()]
        return _lineage(self.bench, self.replica, self.entry["scope"], self.env, schema, parts, corpus_sha,
                        any(b.get("compile") for b in bs), bool(self.entry.get("goal_blind")))

    def refuse_paid(self, build_id, lineage, manifest):
        """SystemExit if a recorded build of this lineage, at another id, called models: making this one would pay
        again. The lock moved (MEMSTORE_BIN is another binary), or the same models are called another way."""
        got = paid_before(self.bench, lineage, skip=manifest)
        if not got:
            return
        from evals.builds import cost_line
        old, p = got
        was = (old.get("memstore") or {}).get("binary_sha256") or "unrecorded"
        now = _sha_file(shutil.which(self.bin) or self.bin)
        how = (old.get("model") or {}).get("name")
        differs = ([f"memstore binary {was[:12]}, not this MEMSTORE_BIN's {now[:12]} (the lock moved, or another "
                    "build of it)"] if was != now else []) + \
                  ([f"model setting {how}, not {self.model} (the same models)"] if how != self.model else [])
        names = ", ".join(b.get("name") or b["id"] for b in old.get("branches") or old.get("goals") or []) or "-"
        raise SystemExit(
            f"{self.bench}: build {old['build'][:16]} ({R.rel(p)}) is this memory, the same corpus, scope, schema, "
            f"branches and models, made with {' and '.join(differs) or 'other settings'}; making it called models "
            f"({cost_line(cost_of(old))}). Making build {build_id[:16]} would pay for that again.\n"
            f"  It is kept as: {where(old)}.\n"
            f"  Arms read it by its id: build: {{kind: goal, benchmark: {self.bench}, id: {old['build'][:16]}, "
            f"goal: <{names}>}}; keep them pinned to it.\n"
            f"  To pay for a new build with this memstore: python -m evals build {self.bench} --rebuild --spend")

    def inputs(self, corpus_dir):
        schema = self.schema
        h = hashlib.sha256()
        for part in [json.dumps(self.entry, sort_keys=True), json.dumps(self.env, sort_keys=True),
                     _sha_file(_path(schema)) if schema.endswith(".json") else schema,
                     *[_sha_file(_path(b["schema"])) for b in self.branches.values() if b.get("schema")],
                     _sha_dir(corpus_dir), _sha_file(shutil.which(self.bin) or self.bin)]:
            h.update(part.encode() + b"\n")
        return h.hexdigest()

    def names(self, build_id):
        base = re.sub(r"[^a-z0-9]+", "_", self.bench.lower()).strip("_")
        ws = f"{base}_{build_id[:10]}" + (f"_r{self.replica}" if self.replica is not None else "")
        return ws, os.path.join(BUILDS, self.bench, f"{build_id[:16]}" + (f"-r{self.replica}" if self.replica is not None else "") + ".json")

    # --- steps

    def sh(self, name, cmd, logs, steps, check=True, shell=False, env=None):
        t0 = time.time()
        r = subprocess.run(cmd, capture_output=True, text=True, shell=shell, env={**step_env(), **(env or {})})
        with open(os.path.join(logs, f"{len(steps):02d}-{name}.log"), "w") as f:
            f.write(f"$ {cmd if shell else ' '.join(shlex.quote(c) for c in cmd)}\n{r.stdout}\n{r.stderr}")
        steps.append({"step": name, "seconds": round(time.time() - t0, 1), "ok": r.returncode == 0})
        if check and r.returncode:
            raise RuntimeError(f"{name} failed: {(r.stderr or r.stdout).strip()[-400:]}")
        return r

    def done(self, name, steps):
        """On --resume, whether the failed build already ran this one-shot step; it is then carried over."""
        s = self.prev.get(name)
        if s and s["ok"]:
            steps.append({**s, "resumed": True})
            return True
        return False

    def each(self, name, scopes, cmd, logs, steps, check=True, env=None, resumable=True, retries=2, first_alone=True):
        """Run `cmd(scope)` for every scope, scope_workers at a time (memory.yaml, default 8): one step in the
        manifest for all of them, each scope's output in logs/<step>/. With one scope, it is that scope's step.
        The first scope runs alone (`first_alone`), so a model or cache the command fetches on first use is fetched
        once; a step whose scopes each take hours (compile) starts them all at once instead. A scope that fails
        runs again, up to `retries` more times. On --resume, a resumable step that succeeded is carried over and one
        that failed partway runs only the scopes that failed."""
        if len(scopes) == 1:
            if resumable and self.done(name, steps):
                return {}
            r = self.sh(name, cmd(scopes[0]), logs, steps, check=check, env=env)
            return {scopes[0]: r}
        prev = self.prev.get(name) if resumable else None
        if prev and prev["ok"]:
            steps.append({**prev, "resumed": True})
            return {}
        if prev and len(prev.get("failed") or []) == prev.get("n_failed"):
            scopes = [sc for sc in scopes if sc in set(prev["failed"])]
        d = os.path.join(logs, f"{len(steps):02d}-{name}")
        os.makedirs(d, exist_ok=True)
        t0 = time.time()

        def one(sc):
            c = cmd(sc)
            r = subprocess.run(c, capture_output=True, text=True, env={**step_env(), **(env or {})})
            with open(os.path.join(d, re.sub(r"[^A-Za-z0-9_.-]+", "_", sc) + ".log"), "a") as f:
                f.write(f"$ {' '.join(shlex.quote(x) for x in c)}\n{r.stdout}\n{r.stderr}")
            return sc, r

        out = dict([one(scopes[0])]) if first_alone else {}
        todo = scopes[1:] if first_alone else list(scopes)
        with ThreadPoolExecutor(max_workers=max(1, int(self.entry.get("scope_workers", 8)))) as pool:
            for attempt in range(retries + 1):
                out.update(pool.map(one, todo))
                todo = [sc for sc, r in out.items() if r.returncode]
                if not todo:
                    break
        failed = [sc for sc, r in out.items() if r.returncode]
        steps.append({"step": name, "seconds": round(time.time() - t0, 1), "ok": not failed, "scopes": len(scopes),
                      **({"resumed": True} if prev else {}),
                      **({"failed": failed, "n_failed": len(failed)} if failed else {})})
        if check and failed:
            r = out[failed[0]]
            raise RuntimeError(f"{name} failed in {len(failed)} of {len(scopes)} scopes, e.g. {failed[0]}: "
                               f"{(r.stderr or r.stdout).strip()[-400:]}")
        return out

    def extract(self, name, scopes, cmd, logs, steps, env):
        """An extraction step over every scope. With extract_passes: N (memory.yaml, default 1), a scope whose run
        failed or left episodes failed (a reply that didn't parse) runs again, up to N runs in all: a run reads
        only the episodes not read yet. Returns what the manifest records."""
        first = self.each(name, scopes, cmd, logs, steps, check=False, env=env, resumable=False, retries=0)
        last, todo = dict(first), list(scopes)
        totals = {"episodes": 0, "facts": 0, "ended": 0}
        for n in range(1, int(self.entry.get("extract_passes", 1)) + 1):
            rs = first if n == 1 else self.each(f"{name}-pass{n}", todo, cmd, logs, steps, check=False, env=env,
                                                resumable=False, retries=0)
            last.update(rs)
            # Out of model credit (OpenRouter's 402): stop before the next run spends the episodes' remaining tries
            # on it (memstore counts a 4xx as a try); --resume carries on once there is credit.
            broke = [sc for sc, r in rs.items() if any(t in (r.stdout or "") + (r.stderr or "") for t in OUT_OF_CREDIT)]
            if broke:
                raise RuntimeError(f"{name}: the model's account is out of credit ({len(broke)} scopes saw it, e.g. "
                                   f"{broke[0]}); add credit, then --resume")
            for r in rs.values():
                c = EXTRACT_COUNTS.search(r.stdout or "")
                for k, v in zip(("episodes", "facts", "ended"), c.groups()[:3] if c else ()):
                    totals[k] += int(v)
            todo = [sc for sc, r in rs.items() if r.returncode or _failed(r) > 0]
            if not todo:
                break
        lines = lambda r: (r.stdout if r.returncode == 0 else (r.stderr or r.stdout)).strip().splitlines()
        f0 = lines(first[scopes[0]])
        failed = [sc for sc, r in last.items() if r.returncode]
        # A run that exits 0 can still have given every episode up (an API that was down the whole run): that
        # isn't an extraction, so the step isn't ok and the manifest says how many episodes were left.
        given_up = sum(_failed(r) for r in last.values())
        rec = {"ok": not failed and given_up == 0, "summary": f0[-1] if f0 else "", "model": self.model,
               **({"episodes_failed": given_up} if given_up else {})}
        if len(scopes) > 1:
            rec.update(scopes=len(scopes), failed=len(failed), runs=n, **totals,
                       episodes_given_up=sum(_failed(r) for r in last.values()))
        return rec

    def make_corpus(self, work):
        if "dir" in self.corpus_spec:
            d = _path(self.corpus_spec["dir"])
            if not os.path.exists(os.path.join(d, "episodes.jsonl")):
                raise SystemExit(f"{self.bench}: no corpus at {d}")
            return d, None
        out = os.path.join(work, "corpus")
        cmd = self.corpus_spec["make"].format(out=shlex.quote(out))
        r = subprocess.run(cmd, shell=True, cwd=R.ROOT, capture_output=True, text=True)
        if r.returncode:
            raise SystemExit(f"{self.bench}: making the corpus failed: {r.stderr.strip()[-400:]}")
        return out, cmd

    def run(self, rebuild=False, verify=False, dry_run=False, resume=False, spend=False):
        """Make the build, or reuse it. A build that would call models again for a memory already paid for is
        refused unless `rebuild` and `spend`: its own id made already (with --rebuild, or with its workspace gone
        from this catalog), or its lineage made at another id (another memstore)."""
        check_env(self.bench, self.env)
        tmp = os.path.join(WORK, f"{self.bench}-{os.getpid()}-{self.replica or 0}-{time.time_ns()}")
        os.makedirs(tmp, exist_ok=True)
        corpus, made_by = self.make_corpus(tmp)
        build_id = self.inputs(corpus)
        ws, manifest = self.names(build_id)
        work = os.path.join(WORK, os.path.basename(manifest)[:-5])
        if os.path.exists(work):
            shutil.rmtree(work)
        shutil.move(tmp, work)
        if made_by:
            corpus = os.path.join(work, "corpus")
        scopes = workspace_scopes(self.entry["scope"], ws, corpus)
        scope = scopes[0]  # the marker fact's, and the only one for a one-scope benchmark
        logs = os.path.join(work, "logs")
        os.makedirs(logs, exist_ok=True)
        self.prev = {}
        lineage = self.lineage(_sha_dir(corpus))
        paying = rebuild and spend
        if os.path.exists(manifest) and not resume:
            # A build whose extraction or compiling called models is never made again unasked: not with --rebuild,
            # and not because its workspace is gone from this catalog.
            with open(manifest) as f:
                m0 = json.load(f)
            paid = cost_of(m0)
            here = subprocess.run([self.bin, "workspace", "show", ws], capture_output=True).returncode == 0
            if paid and (rebuild or not here) and not paying:
                from evals.builds import cost_line
                raise SystemExit(f"{self.bench}: build {build_id[:10]} called models ({cost_line(paid)}); "
                                 + ("--rebuild" if rebuild else f"its workspace {ws} isn't in this catalog, so building")
                                 + " would pay for that again: add --rebuild --spend to do it")
        elif not resume and self.calls_models() and not paying:
            # A new id (the lock moved, another binary) for a memory already paid for: refused, never paid for again.
            self.refuse_paid(build_id, lineage, manifest)
        if os.path.exists(manifest) and not rebuild:
            with open(manifest) as f:
                m = json.load(f)
            if subprocess.run([self.bin, "workspace", "show", ws], capture_output=True).returncode == 0:
                if m.get("ok") or not resume:
                    self.out(f"{self.bench}: build {build_id[:10]} exists ({ws}); "
                             + ("reused" if m.get("ok") else "it failed: --resume carries on from where it stopped"))
                    return m
                # --resume: carry on in the same workspace; the steps it finished are carried over
                self.prev = {s["step"]: s for s in m.get("steps") or []}
                self.out(f"{self.bench}: resuming build {build_id[:10]} in {ws} after: {m.get('error', '')[:200]}")
        schema_arg = _path(self.schema) if self.schema.endswith(".json") else self.schema
        # A branch's extraction reads its schema's `extract` section (the engine's schema extract sections), and its compiling the
        # sources named here (#248). A memstore with goals reads neither: its builds were made with goals.
        if self.branches and not has(self.bin, "backfill"):
            raise SystemExit(f"{self.bench}: {self.bin} is a memstore with goals, which reads no schema's `extract` "
                             "section: install a current ampup-memory and set MEMSTORE_BIN to it")
        # goal_blind: true also extracts main with memstore's goal-blind prompt (MEMSTORE_EXTRACT_GOAL_BLIND=1),
        # after every branch is made, so main holds goal-blind facts and the branches only what their schemas extract.
        # With branches_after_goal_blind: true it runs first instead, so each branch is main's memory (its facts and
        # index) plus the branch's own layer: an arm reading the branch differs from main only by that layer.
        goal_blind = bool(self.entry.get("goal_blind"))
        blind_first = goal_blind and bool(self.entry.get("branches_after_goal_blind"))
        plan = [["workspace", "create", ws, "--schema", schema_arg],
                ["load", corpus, "--workspace", ws, "--fresh"],
                ["put", scope, "*", MARKER[0], MARKER[1], ws],
                ["index", scope]]
        for name, b in self.branches.items():
            br = re.sub(r"[^a-z0-9]+", "_", name)
            plan.append(["workspace", "branch", ws, br])
            if b.get("schema"):
                plan.append(["schema", "set", scope, _path(b["schema"]), "--branch", br])
        if dry_run:
            self.out(f"{self.bench} -> workspace {ws} ({f'{len(scopes)} scopes, the first ' if len(scopes) > 1 else 'scope '}{scope}), build {build_id[:10]}:")
            for c in plan:
                self.out(f"  memstore {' '.join(shlex.quote(x) for x in c)}")
            for name, b in self.branches.items():
                self.out(f"  {name}: extract --branch ("
                         + (f"yes, with {self.model}" if b.get("schema") else "skipped: the branch has no schema of its own")
                         + "), compile --sources ("
                         + (f"{b['compile']}, with {self.env['MEMSTORE_COMPILE_MODEL']} ({self.env['MEMSTORE_COMPILE']})"
                            if b.get("compile") else "skipped: it compiles nothing") + ")")
            self.out((f"  goal-blind extract on main (with {self.model}) and index, first; " if blind_first
                      else f"  goal-blind extract on main (with {self.model}), last; " if goal_blind else "  ")
                     + "a snapshot of main and of each branch"
                     + (f"; index, schema set, extract and compile run in each of the {len(scopes)} scopes" if len(scopes) > 1 else ""))
            return None
        steps, started = [], SS.now()
        m = {"benchmark": self.bench, "build": build_id, "replica": self.replica, "workspace": ws, "scope": scope,
             **({"scopes": len(scopes)} if len(scopes) > 1 else {}),
             "memstore": {"binary_sha256": _sha_file(shutil.which(self.bin) or self.bin),
                          "version": subprocess.run([self.bin, "--version"], capture_output=True, text=True).stdout.strip(),
                          "catalog": os.environ.get("MEMSTORE_REST_URI") or os.environ.get("MEMSTORE_PLATFORM"),
                          "embed": {k: os.environ.get(k) for k in ("MEMSTORE_EMBED", "MEMSTORE_EMBED_MODEL") if os.environ.get(k)}},
             "model": {"name": self.model, **self.env},
             "schema": {"name": self.schema, "sha256": _sha_file(schema_arg) if self.schema.endswith(".json") else None},
             "corpus": {"made_by": made_by or self.corpus_spec.get("dir"), "sha256": _sha_dir(corpus)},
             "lineage": lineage, "started_at": started, **({"resumed": True} if self.prev else {})}
        try:
            for c in plan[:3]:
                # A strict schema refuses the marker's undeclared predicate; the build goes on without it.
                name = c[0] if c[0] != "workspace" else "workspace-create"
                if not self.done(name, steps):
                    self.sh(name, [self.bin, *c], logs, steps, check=c[0] != "put")
            self.each("index", scopes, lambda sc: [self.bin, "index", sc], logs, steps)
            if blind_first:
                m["goal_blind"] = self.extract("extract-goal-blind", scopes, lambda sc: [
                    self.bin, "extract", sc, "--limit", str(EXTRACT_LIMIT)], logs, steps,
                    {**self.env, "MEMSTORE_EXTRACT_GOAL_BLIND": "1"})
                self.each("index-goal-blind", scopes, lambda sc: [self.bin, "index", sc], logs, steps)
            m["branches"] = []
            for name, b in self.branches.items():
                br = re.sub(r"[^a-z0-9]+", "_", name)
                if not self.done(f"branch-{br}", steps):
                    self.sh(f"branch-{br}", [self.bin, "workspace", "branch", ws, br], logs, steps)
                rec = {"name": name, "branch": br, **({"was": b["was"]} if b.get("was") else {})}
                if b.get("schema"):
                    sf = _path(b["schema"])
                    self.each(f"schema-set-{br}", scopes, lambda sc: [self.bin, "schema", "set", sc, sf,
                                                                      "--branch", br], logs, steps)
                    rec["schema"] = {"path": b["schema"], "sha256": _sha_file(sf)}
                    # What the schema's `extract` section reads, extracted on the branch, in one run.
                    rec["extract"] = self.extract(f"extract-{br}", scopes, lambda sc: [
                        self.bin, "extract", sc, "--branch", br, "--limit", str(EXTRACT_LIMIT)], logs, steps, self.env)
                else:
                    rec["extract"] = {"skipped": "the branch has no schema of its own: skills and advice only"}
                if b.get("compile"):
                    # memstore's AIP (which subsumes corpus-to-skill): skills and step graphs from the sources named,
                    # written as documents on the branch, so its snapshot holds them, with the build's model.
                    # Each scope has its own library (one per persona, question or team), compiled side by side.
                    rec["compile_sources"] = b["compile"]
                    rs = self.each(f"compile-{br}", scopes, lambda sc: [self.bin, "compile", sc, "--sources",
                                                                        b["compile"], "--branch", br],
                                   logs, steps, check=False, env=self.env, resumable=False, retries=0,
                                   first_alone=False)
                    lines = {sc: (r.stdout if r.returncode == 0 else (r.stderr or r.stdout)).strip().splitlines()
                             for sc, r in rs.items()}
                    rec["compile"] = {"ok": all(r.returncode == 0 for r in rs.values()),
                                      "summary": (lines[scope] or [""])[-1] if scope in lines else "",
                                      "model": self.env["MEMSTORE_COMPILE_MODEL"],
                                      **({"scopes": {sc: (ls or [""])[-1] for sc, ls in lines.items()}}
                                         if len(scopes) > 1 else {})}
                else:
                    rec["compile"] = {"skipped": COMPILE_OFF}
                m["branches"].append(rec)
            if goal_blind and not blind_first:
                m["goal_blind"] = self.extract("extract-goal-blind", scopes, lambda sc: [
                    self.bin, "extract", sc, "--limit", str(EXTRACT_LIMIT)], logs, steps,
                    {**self.env, "MEMSTORE_EXTRACT_GOAL_BLIND": "1"})
                self.each("index-goal-blind", scopes, lambda sc: [self.bin, "index", sc], logs, steps)
            snap = lambda label, branch: re.search(r"snap_[0-9a-f]+", self.sh(
                f"snapshot-{label}", [self.bin, "workspace", "snapshot", ws, "--label", label, "--branch", branch],
                logs, steps).stdout).group(0)
            m["snapshots"] = {"goal-blind": {"branch": "main", "snapshot": snap("goal_blind", "main")}}
            for rec in m["branches"]:
                m["snapshots"][rec["name"]] = {"branch": rec["branch"], "snapshot": snap(rec["branch"], rec["branch"])}
            show = self.sh("show", [self.bin, "workspace", "show", ws], logs, steps)
            try:
                m["show"] = json.loads(show.stdout)
            except json.JSONDecodeError:
                m["show"] = show.stdout.strip()[-2000:]
            if verify:
                m["index_verify"] = self.sh("index-verify", [self.bin, "index", "verify", scope], logs, steps,
                                            check=False).returncode == 0
            m["ok"] = True
        except RuntimeError as e:
            m["ok"], m["error"] = False, str(e)
        m.update(steps=steps, ended_at=SS.now(), logs=R.rel(logs))
        record_cost(m)
        os.makedirs(os.path.dirname(manifest), exist_ok=True)
        with open(manifest, "w") as f:
            json.dump(m, f, indent=1)
            f.write("\n")
        total = sum(s["seconds"] for s in steps)
        self.out(f"{self.bench}{'' if self.replica is None else f' r{self.replica}'}: "
                 f"{'built' if m['ok'] else 'FAILED'} {ws} in {total:.0f} s"
                 + (f" ({m['error']})" if not m["ok"] else f", snapshots {', '.join(v['snapshot'] for v in m['snapshots'].values())}"))
        return m


def open_files(want=65536):
    """Raise this process's soft limit on open files toward `want` (its children inherit it). memstore keeps a Lance
    dataset's files and its HTTP connections open, and at a few hundred scopes 8 runs at once passed Linux's default
    1,024: extraction calls failed to connect and index runs stopped with `Too many open files`."""
    import resource
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    target = want if hard == resource.RLIM_INFINITY else min(want, hard)
    if soft != resource.RLIM_INFINITY and soft < target:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
    return resource.getrlimit(resource.RLIMIT_NOFILE)[0]


def resume(benchmarks, model=None, attempts=3, out=print):
    """Finish builds whose model steps didn't: for each branch whose `extract --branch` read some episodes but not
    all (an API that was down: those wait for the next run) or whose `compile` stopped, run the step again,
    up to `attempts` times, then snapshot the branch again. memstore reads only what it hasn't, so a step
    run again picks up where it stopped. The manifest records every attempt."""
    mem, b = memory(), binary()
    open_files()
    done = []
    for name in benchmarks:
        bld = Build(name, mem[name], b, None, out, model)
        check_env(name, bld.env)
        tmp = os.path.join(WORK, f"{name}-resume-{os.getpid()}")
        os.makedirs(tmp, exist_ok=True)
        corpus, _ = bld.make_corpus(tmp)
        ws, manifest = bld.names(bld.inputs(corpus))
        shutil.rmtree(tmp, ignore_errors=True)
        if not os.path.exists(manifest):
            raise SystemExit(f"{name}: no build {os.path.basename(manifest)[:-5]} to resume (python -m evals build {name})")
        with open(manifest) as f:
            m = json.load(f)
        if not m.get("ok"):
            # A build that stopped partway: carry on in its workspace from the steps it finished (Build.run).
            done.append(bld.run(resume=True))
            continue
        if m.get("scopes"):
            raise SystemExit(f"{name}: build {m['build'][:16]} spans {m['scopes']} scopes and finished; resuming its "
                             "extraction one scope at a time isn't supported (python -m evals build --rebuild)")
        if m.get("goals"):
            raise SystemExit(f"{name}: build {m['build'][:16]} was made with goals, by a memstore that had them; its "
                             "steps can't be run again by one that hasn't")
        logs = os.path.join(R.ROOT, m["logs"])
        steps = m["steps"]
        for rec in m.get("branches") or []:
            br = rec["branch"]
            for step, cmd, unfinished in (
                    ("extract", [bld.bin, "extract", m["scope"], "--branch", br, "--limit", str(EXTRACT_LIMIT)],
                     lambda r: r.returncode != 0 or " 0 failed" not in r.stdout),
                    ("compile", [bld.bin, "compile", m["scope"], "--sources", rec.get("compile_sources") or "*",
                                 "--branch", br],
                     lambda r: r.returncode != 0)):
                was = rec.get(step) or {}
                if "skipped" in was or (was.get("ok") and " 0 failed" in was.get("summary", "0 failed")):
                    continue
                for k in range(attempts):
                    r = bld.sh(f"{step}-{br}-resume{k + 1}", cmd, logs, steps, check=False, env=bld.env)
                    lines = (r.stdout if r.returncode == 0 else (r.stderr or r.stdout)).strip().splitlines()
                    rec[step] = {"ok": r.returncode == 0, "summary": lines[-1] if lines else "", "model": bld.model,
                                 "attempts": was.get("attempts", 1) + k + 1}
                    out(f"{name} {br}: {step} again: {rec[step]['summary']}")
                    if not unfinished(r):
                        break
            snap = re.search(r"snap_[0-9a-f]+", bld.sh(
                f"snapshot-{br}-resume", [bld.bin, "workspace", "snapshot", ws, "--label", f"{br}_resumed", "--branch", br],
                logs, steps).stdout).group(0)
            m["snapshots"][rec["name"]] = {"branch": br, "snapshot": snap}
        show = bld.sh("show-resume", [bld.bin, "workspace", "show", ws], logs, steps)
        try:
            m["show"] = json.loads(show.stdout)
        except json.JSONDecodeError:
            pass
        m.update(steps=steps, resumed_at=SS.now())
        record_cost(m)
        with open(manifest, "w") as f:
            json.dump(m, f, indent=1)
            f.write("\n")
        out(f"{name}: resumed {ws}, snapshots {', '.join(v['snapshot'] for v in m['snapshots'].values())}")
        done.append(m)
    return done


def goal_build(bench, build_id):
    """A benchmark build's manifest (evals/builds/<benchmark>/<id>.json), by the start of its id; None if it isn't here."""
    import glob
    hits = [p for p in glob.glob(os.path.join(BUILDS, bench, f"{build_id}*.json")) if "-r" not in os.path.basename(p)]
    if len(hits) != 1:
        return None
    with open(hits[0]) as f:
        return json.load(f)


def build(benchmarks, replicas=None, workers=1, rebuild=False, verify=False, dry_run=False, out=print,
          model=None, spend=False):
    mem, b = memory(), binary()
    open_files()
    jobs = []
    for name in benchmarks:
        if name not in mem:
            raise SystemExit(f"{name} isn't in evals/memory.yaml")
        for k in (range(replicas) if replicas else [None]):
            jobs.append(Build(name, mem[name], b, k, out, model))
    if dry_run:
        for j in jobs:
            j.run(dry_run=True)
        return []
    with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        return list(pool.map(lambda j: j.run(rebuild=rebuild, verify=verify, spend=spend), jobs))


def probe(manifests, url, workers=16, rounds=3, out=print):
    """Read each build's marker back through `serve --workspaces` at its snapshot, all at once: each workspace
    must see its own marker and no other. Returns the failures."""
    import urllib.request
    builds = []
    for p in manifests:
        with open(p) as f:
            m = json.load(f)
        if m.get("ok"):
            builds.append(m)

    def ask(m, snap):
        ws = m["workspace"]
        q = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
             "params": {"name": "search_memory", "arguments": {"query": f"{MARKER[0]} {MARKER[1]}", "k": 50}}}
        team = m["scope"].split("/", 1)[1] if m["scope"].startswith("team:") else None
        sel = f"org={ws}" + (f"&team={team}" if team else "")
        req = urllib.request.Request(f"{url}/mcp?{sel}&at={snap}", json.dumps(q).encode(),
                                     {"content-type": "application/json", "accept": "application/json, text/event-stream"})
        t0 = time.time()
        with urllib.request.urlopen(req, timeout=60) as r:
            text = json.loads(r.read())["result"]["content"][0]["text"]
        try:
            hits = json.loads(text)
        except json.JSONDecodeError:
            hits = []
        seen = {h.get("value") for h in hits if isinstance(h, dict)
                and h.get("entity") == MARKER[0] and h.get("predicate") == MARKER[1]}
        return ws, snap, time.time() - t0, seen

    tasks = [(m, s["snapshot"]) for m in builds for s in m["snapshots"].values()] * rounds
    failures, lat = [], []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        for ws, snap, dt, seen in pool.map(lambda t: ask(*t), tasks):
            lat.append(dt)
            if seen != {ws}:
                failures.append(f"{ws}@{snap} saw {sorted(seen) or 'nothing'}")
    lat.sort()
    out(f"{len(tasks)} reads of {len(builds)} workspaces, {workers} at a time: {len(failures)} saw another's memory "
        f"or none; latency p50 {lat[len(lat) // 2]:.2f} s, p95 {lat[int(len(lat) * 0.95) - 1]:.2f} s, max {lat[-1]:.2f} s")
    for f in failures[:10]:
        out(f"  {f}")
    return failures
