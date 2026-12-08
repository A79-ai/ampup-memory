"""AmpUp Memory builds, through its CLI only (`MEMSTORE_BIN`, else `ampup-memory` on PATH, else `memstore`).

AmpUp Memory was called memstore when these runs were made, and this harness keeps that name for it: `memstore` in
this code is the `ampup-memory` binary, and its MEMSTORE_* settings are read by `ampup-memory` as AMPUP_MEMORY_*.

The catalog and index location are the caller's, from the environment memstore reads (`MEMSTORE_PLATFORM`,
`MEMSTORE_INDEX_URI` and the rest; the AmpUp Memory README). The spec's `memstore.env` is applied on top, and
every other embedding setting is cleared, so a build embeds exactly as its spec says whatever keys the machine
holds (memstore embeds with OpenAI whenever a key is there unless told otherwise). The key itself is kept: it
picks no model when the spec names one, and a spec that embeds with OpenAI needs it. Extraction, compiling,
advice learning and judging are off unless the spec turns one on (MODELS_OFF), so a build calls a model only when
its spec says so.

A build is a workspace named `<workspace>_<id>`:
1. `workspace create`, then `load --workspace` each prepared corpus (memstore maps a corpus's `org` onto the
   workspace's own scope and `team:<t>` onto its team `t`; loads are idempotent).
2. `index` every scope, and `index status` must say it covers the head.
3. `workspace snapshot --label <id>`: the snapshot arms pin their reads to.
4. `index verify` every scope against a rebuild from the tables, and `workspace show` for the counts.

A spec with `store: local` is instead a `serve --local` store: one folder holding its tables, catalog and index,
made with no cloud and no catalog server, and served the same way. It is made at STORES/<id> (by default
$AMPUP_BENCH_HOME/stores/<id>), because its catalog holds absolute file paths: a copy is served only at the path
it was made at, which is where every VM unpacks its copy (evals/remote.py).
1. `load <corpus> --local <store>` each prepared corpus (memstore extracts nothing: MEMSTORE_EXTRACT=off). Each
   corpus's episodes.jsonl is kept in the store too, under corpus/<prepare>/, for the gateways that map an
   episode back to its file.
2. A spec with `extract:` then has memstore extract facts in each scope (`extract <scope> --local <store>`), with
   the spec's MEMSTORE_EXTRACT settings, through the meter (`METER`, a pass-through to openrouter.ai that logs each
   reply's charge: the manifest's `cost`) and memstore's model-call cache (`MEMSTORE_MODEL_CACHE`, by default
   MODEL_CACHE, outside the store), so the same calls are never paid for twice. Scopes go one at a time
   (one process owns a store); the build stops once the meter's total passes `extract.max_usd`, and `--resume`
   carries on from the progress file beside the store (<store>.build.json).
3. `serve <scope> --local <store>` each scope until its passage index (and fact index, if it has facts) covers
   it: what a query's cursor says it read. The server is stopped, and the store is archived as
   STORES/<id>.tar.gz, whose sha256 the manifest pins.

A spec's `stores:` names another root than STORES for its store (LongMemEval's are under $AMPUP_BENCH_HOME/lme), and
`keep_corpus: false` leaves the prepared corpora out of the store.
"""
import base64
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import threading
import time
import urllib.request

from evals.builds import sources

EMBED_VARS = ("MEMSTORE_EMBED", "MEMSTORE_EMBED_MODEL", "MEMSTORE_EMBED_DIMS", "MEMSTORE_EMBED_URL")
# Where `store: local` builds are made, and where each VM unpacks its copy: the same absolute path everywhere.
STORES = os.environ.get("EVALS_MEMSTORE_STORES") or os.path.join(os.environ["AMPUP_BENCH_HOME"], "stores")
# On a VM: the Linux binary and its embedding model, shipped from evals/memstore.lock's [linux] bundle.
VM_BUNDLE = "/opt/evals/memstore"
# What serving a build for a run needs, whatever the machine's environment says (evals/memstore.lock): local
# embeddings, and nothing that calls a model or caps a benchmark's calls.
SERVE_ENV = {"MEMSTORE_EMBED": "local", "MEMSTORE_EXTRACT": "off", "MEMSTORE_COMPILE": "off",
             "MEMSTORE_ADVICE_LEARN": "off", "MEMSTORE_JUDGE": "off", "MEMSTORE_ADVICE_EVIDENCE": "0",
             "MEMSTORE_RUNS_PER_DAY": "1000000", "MEMSTORE_LOG_PER_DAY": "1000000"}
# memstore's model-call cache for every paid build on this machine: one place shared by every store and agent,
# outside any store, so a store made again pays for none of the calls it asked before.
MODEL_CACHE = os.path.join(os.environ["AMPUP_BENCH_HOME"], "model-cache")
# A durable copy of each local store's archive (`evals build` uploads it; another machine restores from it).
# Unset: archives stay on this machine (EVALS_DURABLE_URL=gs://<your bucket>/benchmarks to keep copies there).
DURABLE = os.environ.get("EVALS_DURABLE_URL", "")
# Keys that would let memstore configure a model: never in a server's or a local load's environment.
MODEL_KEYS = ("OPENROUTER_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY")
# What would make memstore call a model while it builds or serves: each is off unless the spec's `memstore.env`
# turns it on, whatever the machine's environment says, so whether a build calls a model is the spec's to say
# (evals.builds.calls_models).
MODELS_OFF = {"MEMSTORE_EXTRACT": "off", "MEMSTORE_COMPILE": "off", "MEMSTORE_ADVICE_LEARN": "off",
              "MEMSTORE_JUDGE": "off"}


ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
LOCK = os.path.join(ROOT, "evals", "memstore.lock")


def lock_path(s=None):
    """The lock that names a spec's memstore: its own (`memstore.lock` in the spec, a file like evals/memstore.lock),
    else evals/memstore.lock."""
    p = ((s or {}).get("memstore") or {}).get("lock")
    return os.path.join(ROOT, p) if p else LOCK


def lock(s=None):
    import tomllib
    with open(lock_path(s), "rb") as f:
        return tomllib.load(f)


_shas = {}


def _sha_cached(path):
    st = os.stat(path)
    k = (path, st.st_size, st.st_mtime)
    if k not in _shas:
        _shas[k] = _sha(path)
    return _shas[k]


def binary(s=None):
    """The memstore binary for a spec: on a VM, the Linux bundle shipped with its store; here MEMSTORE_BIN, else the
    macOS build its own lock names (`[darwin] path`), else `memstore` on the PATH. A spec with its own lock is made and
    served only by the binary that lock pins (`[darwin] sha256`)."""
    b = os.environ.get("MEMSTORE_BIN")
    on_vm = os.environ.get("EVALS_ON_VM") == "1" and os.path.exists(os.path.join(VM_BUNDLE, "memstore"))
    if not b and on_vm:
        b = os.path.join(VM_BUNDLE, "memstore")
    own = ((s or {}).get("memstore") or {}).get("lock")
    if own and not on_vm:
        dw = lock(s).get("darwin") or {}
        b = b or (os.path.expanduser(dw["path"]) if dw.get("path") else None)
        if b and dw.get("sha256") and os.path.exists(b) and _sha_cached(b) != dw["sha256"]:
            raise SystemExit(f"{b} isn't the memstore {own} pins for {s.get('ref', 'this build')} "
                             f"(commit {lock(s)['commit'][:12]}): unset MEMSTORE_BIN, or point it at {dw.get('path')}")
    b = b or shutil.which("ampup-memory") or shutil.which("memstore")
    if not b or not os.path.exists(b):
        raise SystemExit("no AmpUp Memory binary: install ampup-memory (https://github.com/A79-ai/ampup-memory) and put it "
                         "on the PATH, or set MEMSTORE_BIN to it")
    return b


def local(s):
    """Whether a spec's build is a `serve --local` store (`store: local`)."""
    return s.get("store") == "local"


def stores(s=None):
    """Where a spec's local store is made and served: its `stores:`, else STORES."""
    return (s or {}).get("stores") or STORES


def store_dir(bid, s=None):
    return os.path.join(stores(s), bid)


def store_tar(bid, s=None):
    return os.path.join(stores(s), f"{bid}.tar.gz")


def serve_env(s):
    """A server's environment: the spec's, SERVE_ENV on top, no model key, and the VM's model folder there."""
    e = {k: v for k, v in env(s).items() if k not in MODEL_KEYS}
    e.update(SERVE_ENV)
    if os.environ.get("EVALS_ON_VM") == "1" and not e.get("MEMSTORE_MODEL_DIR"):
        e["MEMSTORE_MODEL_DIR"] = os.path.join(VM_BUNDLE, "models")
    return e


def env(s):
    e = {k: v for k, v in os.environ.items() if k not in EMBED_VARS}
    e.update(MODELS_OFF)
    e.update({k: str(v) for k, v in ((s.get("memstore") or {}).get("env") or {}).items()})
    return e


def cli(s, *args, check=True):
    r = subprocess.run([binary(s), *args], env=env(s), capture_output=True, text=True)
    if check and r.returncode != 0:
        raise SystemExit(f"memstore {' '.join(args)} failed:\n{r.stderr[-3000:]}")
    return r


def workspace(s, bid):
    return f"{s['workspace']}_{bid}"


def scope_of(ws, corpus_scope):
    """The workspace scope a corpus scope loads into (memstore `load --workspace`'s mapping)."""
    if corpus_scope == "org":
        return f"org:{ws}"
    if corpus_scope.startswith("team:"):
        return f"team:{ws}/{corpus_scope[5:]}"
    raise SystemExit(f"corpus scope {corpus_scope} has no place in a workspace")


def corpus_scopes(corpus_dir):
    with open(os.path.join(corpus_dir, "episodes.jsonl")) as f:
        return sorted({json.loads(line)["scope"] for line in f})


def _free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _pins(cursor):
    """The index versions a query read, from its cursor (`<v>.<hash>.<base64 JSON>`): {"f": {...}, "p": {...}}."""
    try:
        body = cursor.split(".", 2)[2]
        return json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))["i"]
    except (AttributeError, IndexError, KeyError, ValueError):
        return {}


def _groups(s):
    """The groups a spec's memory is read as (its replays'): a query must see the episodes to report its pins."""
    return ",".join(sorted({r.get("groups", "local") for r in s.get("replay") or []})) or "local"


def _size(path):
    return sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(path) for f in fs)


def _tables(d):
    """{namespace.table: its metadata file} of a local store's catalog."""
    with open(os.path.join(d, "catalog.json")) as f:
        c = json.load(f)
    return {".".join(t["namespace"]) + "." + t["name"]: t["metadata_location"] for t in c.get("tables") or []}


def _check_any_scope(s, d, scopes, timeout=600):
    """Every scope read as a run reads it: through ONE server of the store that reads any scope a request names
    (ANY_SCOPE, `?scope=`), each answering a passage search from its own index (and fact index, if it has facts).
    {scopes, slowest_s, mean_s}; SystemExit naming the scopes that don't."""
    import urllib.parse
    srv = LocalServer(s, d, "org", _free_port(), _groups(s), timeout=timeout, extra_env=ANY_SCOPE)
    bad, took = [], []
    try:
        for sc, (facts, passages) in sorted(scopes.items()):
            if not passages:
                continue
            t0 = time.time()
            q = srv.post("/query?scope=" + urllib.parse.quote(sc, safe=""),
                         [[0, {"find": "passages", "text": "index check", "limit": 1}]])[0][1]
            took.append(time.time() - t0)
            pins = _pins(q.get("cursor"))
            if not (pins.get("p") and (pins.get("f") or not facts)):
                bad.append(f"{sc} {pins}")
    finally:
        srv.close()
    if bad:
        raise SystemExit(f"{d}: read through one any-scope server, these scopes aren't searched from their indexes: "
                         + "; ".join(bad[:5]))
    return {"scopes": len(took), "slowest_s": round(max(took), 2), "mean_s": round(sum(took) / len(took), 3)}


def _index_settled(ns, facts, passages):
    """Whether a scope's index folder holds what it must (a passage index, and a fact index when it has facts):
    the folder's size, or None while it lacks one."""
    if not os.path.isdir(ns):
        return None
    subs = os.listdir(ns)
    if passages and not any(x.startswith("passages") for x in subs):
        return None
    if facts and not any(x.startswith("v") and x[1:].isdigit() for x in subs):
        return None
    return _size(ns)


def _index_local(s, d, scope, facts, passages=True, timeout=3600, settle=20, port=None):
    """Serve one scope of a local store until its indexes cover it; returns how long that took. A scope with
    passages: until a passage search's cursor says it read the passage index (and the fact index, if the scope has
    facts). The search is asked only once the index folder holds both and has stopped growing for a few seconds:
    asked earlier, it ranks the whole unindexed tail, which takes minutes on a busy machine. A scope whose episodes
    are kept out of passage search (`index_text: false`, GOFE's) answers no passage search, so it reports no pins:
    until its fact index exists and hasn't changed for `settle` seconds."""
    t0 = time.time()
    srv = LocalServer(s, d, scope, port or _free_port(), _groups(s))
    ns = os.path.join(d, "index", "memory_" + scope.replace(":", "_").replace("/", "_"))
    last, since = None, time.time()
    try:
        while True:
            if passages:
                size = _index_settled(ns, facts, passages)
                if size != last:
                    last, since = size, time.time()
                pins = {}
                if size is not None and time.time() - since >= 4:
                    q = srv.post("/query", [[0, {"find": "passages", "text": "index check", "limit": 1}]])[0][1]
                    pins = _pins(q.get("cursor"))
                    if pins.get("p") and (pins.get("f") or not facts):
                        break
                    since = time.time()   # not yet: wait for the folder to change again
            else:
                pins = size = _size(ns) if os.path.isdir(ns) else 0
                if size != last:
                    last, since = size, time.time()
                elif size and time.time() - since >= settle:
                    break
            if time.time() - t0 > timeout:
                raise SystemExit(f"{scope}: the index didn't cover the store within {timeout} s: {pins}")
            time.sleep(1)
    finally:
        srv.close()
    return round(time.time() - t0, 1)


# A pass-through to openrouter.ai that logs each reply's tokens and charge (the AmpUp goal builds' meter).
METER = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
                     "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")


class Meter:
    """meter.py on 127.0.0.1:<port>, logging to `log` (appended to, so a resumed build counts what it paid before)."""

    def __init__(self, log, port=None):
        self.port = port or _free_port()
        self.log = log
        self.url = f"http://127.0.0.1:{self.port}/api/v1"
        self.proc = subprocess.Popen([sys.executable, METER, str(self.port), log], stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, start_new_session=True)
        t0 = time.time()
        while True:
            with socket.socket() as sock:
                if sock.connect_ex(("127.0.0.1", self.port)) == 0:
                    return
            if self.proc.poll() is not None or time.time() - t0 > 30:
                raise SystemExit(f"the meter didn't start on port {self.port}")
            time.sleep(0.2)

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            self.proc.wait(timeout=10)


def metered(log):
    """What a meter log says was paid: {calls, tokens_in, tokens_out, usd, models, refused}."""
    out = {"calls": 0, "tokens_in": 0, "tokens_out": 0, "usd": 0.0, "models": set(), "refused": 0}
    if os.path.exists(log):
        with open(log) as f:
            for line in f:
                r = json.loads(line)
                if r.get("status") != 200:
                    out["refused"] += 1
                    continue
                out["calls"] += 1
                out["tokens_in"] += r.get("in") or 0
                out["tokens_out"] += r.get("out") or 0
                out["usd"] += r.get("cost") or 0
                if r.get("model"):
                    out["models"].add(r["model"])
    return {**out, "usd": round(out["usd"], 4), "models": sorted(out["models"])}


EXTRACT_LINE = re.compile(r"read (\d+) episodes, (\d+) facts, ended (\d+), (\d+) failed")


def extract_env(s, meter_url):
    """The environment `extract --local` runs in: the spec's memstore settings (extraction on, nothing else that calls
    a model), the one OpenRouter key as extraction's own, its calls through the meter, and the model-call cache
    outside the store."""
    key = (os.environ.get("OPENROUTER_API_KEY") or "").strip()
    if not key:
        raise SystemExit("extraction calls OpenRouter: set OPENROUTER_API_KEY")
    e = {k: v for k, v in env(s).items() if k not in MODEL_KEYS and not k.startswith("MEMSTORE_EXTRACT_KEY")}
    x = s.get("extract") or {}
    e.update(MEMSTORE_EXTRACT_KEY=key, MEMSTORE_EXTRACT_URL=meter_url,
             MEMSTORE_EXTRACT_PARALLEL=str(x.get("parallel", 8)),
             MEMSTORE_MODEL_CACHE=os.environ.get("MEMSTORE_MODEL_CACHE") or MODEL_CACHE)
    return e


def _extract_local(s, d, scopes, state, save, want=None):
    """`memstore extract <scope> --local <store>` in every scope, metered, with up to `passes` runs for a scope whose
    replies didn't all parse; stops once the meter's total passes `max_usd`. What each scope's runs said is kept in
    `state["extract"]` (saved after each scope), so a resumed build carries on where this one stopped. A scope is run
    again while its last run left episodes failed, or its runs read fewer than its `want` episodes (an API that was
    down leaves them unread)."""
    x, want = s["extract"], want or {}
    log = d + ".meter.jsonl"
    done = state.setdefault("extract", {})
    meter, idle = Meter(log), 0
    try:
        e = extract_env(s, meter.url)
        for i, sc in enumerate(scopes):
            if done.get(sc, {}).get("done"):
                continue
            spent = metered(log)["usd"]
            if spent > x["max_usd"]:
                save(state)
                raise SystemExit(f"stopped before {sc} ({i} of {len(scopes)} scopes extracted): the meter says ${spent:.2f}"
                                 f", over extract.max_usd ${x['max_usd']}; `--resume` carries on")
            runs = done.get(sc, {}).get("runs") or []
            while len(runs) < x.get("passes", 1) and (not runs or runs[-1].get("failed")
                                                       or sum(r.get("episodes", 0) for r in runs) < want.get(sc, 0)):
                r = subprocess.run([binary(s), "extract", sc, "--local", d, "--limit", "1000000"], env=e,
                                   capture_output=True, text=True)
                if r.returncode:
                    save(state)
                    raise SystemExit(f"memstore extract {sc} --local {d} failed:\n{r.stderr[-3000:]}")
                line = r.stdout.strip().splitlines()[-1] if r.stdout.strip() else ""
                m = EXTRACT_LINE.search(line)
                runs.append({"line": line, **({k: int(v) for k, v in zip(("episodes", "facts", "ended", "failed"),
                                                                           m.groups())} if m else {})})
                if not m:
                    break
            if want.get(sc) and not sum(r.get("episodes", 0) for r in runs):
                # nothing read at all: the API is down or refused the key or credit (memstore waits for it, and
                # counts no try). Not done, so `--resume` reads it; two such scopes in a row stop the build.
                done[sc] = {"runs": [], "done": False}
                save(state)
                idle += 1
                if idle >= 2:
                    raise SystemExit(f"{sc}: two scopes in a row read no episode ({runs[-1]['line'] if runs else ''}): "
                                     "OpenRouter is down or refusing the key or credit; `--resume` carries on")
                continue
            idle = 0
            done[sc] = {"runs": runs, "done": True}
            save(state)
            print(f"extract {i + 1}/{len(scopes)} {sc}: {runs[-1]['line']} (meter ${metered(log)['usd']:.2f})",
                  flush=True)
        missed = [sc for sc in scopes if not done.get(sc, {}).get("done")]
        if missed:
            raise SystemExit(f"{len(missed)} scopes read no episode ({', '.join(missed[:5])}...); `--resume` carries on")
    finally:
        meter.close()
    total = {k: sum(r.get(k, 0) for v in done.values() for r in v["runs"]) for k in ("episodes", "facts", "ended")}
    total["failed"] = sum(v["runs"][-1].get("failed", 0) for v in done.values())
    return {"scopes": len(done), **total, "meter_log": log, "settings": {k: v for k, v in e.items()
            if k.startswith("MEMSTORE_EXTRACT") and k not in ("MEMSTORE_EXTRACT_KEY", "MEMSTORE_EXTRACT_URL")}}


def make_local(s, bid, work, replace=False, resume=False):
    """A `serve --local` store at <stores>/<id>, archived beside it (the module's docstring). `resume` carries on a
    build that stopped (its progress file beside the store) instead of starting again."""
    d, tar = store_dir(bid, s), store_tar(bid, s)
    progress = d + ".build.json"

    def save(state):
        with open(progress + ".part", "w") as f:
            json.dump(state, f, indent=1)
        os.replace(progress + ".part", progress)

    state = None
    if resume:
        if not os.path.exists(progress):
            raise SystemExit(f"nothing to resume: no {progress}")
        with open(progress) as f:
            state = json.load(f)
    else:
        if os.path.exists(d):
            if not replace:
                raise SystemExit(f"{d} exists already: it is this build; pass --rebuild to make it again, or --resume "
                                 "to finish it")
            shutil.rmtree(d)
        for p in (progress, d + ".meter.jsonl"):
            if os.path.exists(p):
                os.unlink(p)
        state = {"id": bid}
    if os.path.exists(tar):
        os.unlink(tar)
    corpora = [(load["prepare"], sources.prepare(load, s, work)) for load in s["loads"]]
    t0 = time.time()
    if not state.get("loaded"):
        e = {k: v for k, v in env(s).items() if k not in MODEL_KEYS} | {"MEMSTORE_EXTRACT": "off"}
        loaded = []
        for name, c in corpora:
            r = subprocess.run([binary(s), "load", c, "--local", d], env=e, capture_output=True, text=True)
            if r.returncode:
                raise SystemExit(f"memstore load {c} --local {d} failed:\n{r.stderr[-3000:]}")
            loaded.append(r.stdout.strip())
            if s.get("keep_corpus", True):
                os.makedirs(os.path.join(d, "corpus", name), exist_ok=True)
                shutil.copyfile(os.path.join(c, "episodes.jsonl"), os.path.join(d, "corpus", name, "episodes.jsonl"))
        state.update(loaded=loaded, load_s=round(time.time() - t0, 1))
        save(state)
    scopes = {}   # scope -> (has facts, has passages)
    for _, c in corpora:
        fp = os.path.join(c, "facts.jsonl")
        has_facts = (os.path.exists(fp) and os.path.getsize(fp) > 0) or bool(s.get("extract"))
        with open(os.path.join(c, "episodes.jsonl")) as f:
            eps = [json.loads(line) for line in f]
        for sc in corpus_scopes(c):
            texts = any(e.get("index_text", True) for e in eps if e["scope"] == sc)
            f0, p0 = scopes.get(sc, (False, False))
            scopes[sc] = (f0 or has_facts, p0 or texts)
    t1 = time.time()
    want = {}   # the distinct episodes of each scope: what its extraction must read
    for _, c in corpora:
        with open(os.path.join(c, "episodes.jsonl")) as f:
            for e in map(json.loads, f):
                want.setdefault(e["scope"], set()).add(e["episode_id"])
    extracted = (_extract_local(s, d, sorted(scopes), state, save, {k: len(v) for k, v in want.items()})
                 if s.get("extract") else None)
    t_extract = time.time() - t1
    if extracted:   # a scope where no fact was found has no fact index to wait for
        for sc, v in state["extract"].items():
            if not any(r.get("facts") for r in v["runs"]):
                scopes[sc] = (False, scopes[sc][1])
    indexed = state.setdefault("indexed", {})
    todo = [(sc, f, p) for sc, (f, p) in sorted(scopes.items()) if sc not in indexed]
    workers = int(s.get("index_workers", 1))
    before = _tables(d)
    if workers > 1:
        # Servers of different scopes side by side: each writes only its scope's index folder. None may commit to
        # the catalog meanwhile (they would overwrite each other's catalog.json), which is checked after.
        from concurrent.futures import ThreadPoolExecutor
        mu = threading.Lock()

        def one(job):
            sc, facts, passages = job
            took = _index_local(s, d, sc, facts, passages)
            with mu:
                indexed[sc] = took
                save(state)
                print(f"index {len(indexed)}/{len(scopes)} {sc}: {took} s", flush=True)

        with ThreadPoolExecutor(workers) as pool:
            list(pool.map(one, todo))
    else:
        for sc, facts, passages in todo:
            indexed[sc] = _index_local(s, d, sc, facts, passages)
            save(state)
            if len(scopes) > 10:
                print(f"index {len(indexed)}/{len(scopes)} {sc}: {indexed[sc]} s", flush=True)
    # The servers commit only memstore's own bookkeeping (memory_system: its ledger at start, its audit log), which
    # side by side can overwrite one another's; a scope's memory must be untouched.
    moved = {t: v for t, v in _tables(d).items() if before.get(t) != v and not t.startswith("memory_system.")}
    if moved or set(before) - set(_tables(d)):
        raise SystemExit(f"{d}: indexing changed the catalog's tables ({sorted(moved) or 'some dropped'}): it must only "
                         "add index folders")
    served = _check_any_scope(s, d, scopes) if s.get("serve_any_scope") else None
    with tarfile.open(tar, "w:gz") as t:
        t.add(d, arcname=".")
    sha = _sha(tar)
    if extracted:
        paid = metered(extracted["meter_log"])
        cost = {"calls_models": True, "usd": paid["usd"], "usd_basis": "OpenRouter's charge per reply, from the meter",
                "models": paid["models"] or [s["memstore"]["env"].get("MEMSTORE_EXTRACT_MODEL")],
                "model_calls": [{"step": "extract", "model": m, "via": "openrouter"} for m in paid["models"]],
                "calls": paid["calls"], "refused": paid["refused"], "tokens_in": paid["tokens_in"],
                "tokens_out": paid["tokens_out"]}
    else:   # loads with extraction off, and bge-small on this machine's CPU for the index: no model call
        cost = {"model_calls": None, "usd": 0}
    cost["embedding"] = "local (bge-small-en-v1.5)"
    out = {
        "store": {"kind": "local", "path": d, "archive": tar, "sha256": sha,
                  "bytes": os.path.getsize(tar), "scopes": sorted(scopes),
                  "corpus": {name: f"corpus/{name}/episodes.jsonl" for name, _ in corpora}
                  if s.get("keep_corpus", True) else None,
                  "url": f"{DURABLE}/{s['benchmark']}/memstore-local/{bid}-{sha[:8]}.tar.gz" if DURABLE else None},
        "cost": cost,
        "memstore_bin": {"sha256": _sha(binary(s)), "version": cli(s, "--version").stdout.strip(),
                         "lock": os.path.relpath(lock_path(s), ROOT), "commit": lock(s)["commit"]},
        "loaded": state["loaded"],
        "indexed_s": indexed,
        "stages_s": {"load": state.get("load_s"), "index": round(sum(indexed.values()), 1)},
    }
    if served:
        out["any_scope_check"] = served
    if extracted:
        out["extract"] = extracted
        out["stages_s"]["extract"] = round(t_extract, 1)
        if resume:
            out["resumed"] = True
    os.unlink(progress)
    return out


def upload(m):
    """The store's archive to its durable copy (`store.url`), unless it is there already."""
    st = m["store"]
    if not st.get("url"):
        return
    if subprocess.run(["gcloud", "storage", "ls", st["url"]], capture_output=True).returncode:
        subprocess.run(["gcloud", "storage", "cp", st["archive"], st["url"]], check=True, capture_output=True)


def restore_local(m):
    """A local store back at its path from its archive (here, else its durable copy), sha-checked. The served
    folder changes as it serves (its audit log), so it is checked by its archive, and only unpacked if missing."""
    st = m["store"]
    if not (os.path.exists(st["archive"]) and _sha(st["archive"]) == st["sha256"]):
        if not st.get("url"):
            raise SystemExit(f"no {st['archive']} with sha256 {st['sha256']}, and no durable copy")
        os.makedirs(os.path.dirname(st["archive"]), exist_ok=True)
        subprocess.run(["gcloud", "storage", "cp", st["url"], st["archive"]], check=True, capture_output=True)
        if _sha(st["archive"]) != st["sha256"]:
            raise SystemExit(f"{st['url']} isn't the archive the manifest pins")
    if os.path.isdir(st["path"]):
        return f"its store is at {st['path']} (archive {st['sha256'][:12]} checked)"
    os.makedirs(st["path"])
    with tarfile.open(st["archive"]) as t:
        t.extractall(st["path"], filter="data")
    return f"restored {st['path']} from {st['archive']}"


def unpack_as(archive, old, new):
    """A local store's archive unpacked at another path, `new`, as if it had been made there: a copy, never a move
    (`old` and its archive are only read). A `serve --local` store names its own files by absolute path (catalog.json,
    each table's metadata JSON and its uncompressed Avro manifest lists and manifests), and would go on reading and
    writing `old`'s; so every file naming `old` has it replaced by `new`, which must be as long (a store's path is
    `<stores>/<16-hex id>`), so each Avro string keeps its length prefix and each manifest its recorded length. Refused
    if anything still names `old` after. Returns how many files named it."""
    old, new = os.path.abspath(old), os.path.abspath(new)
    if len(old.encode()) != len(new.encode()):
        raise SystemExit(f"a store moves only to a path as long as its own: {new} isn't as long as {old}")
    if os.path.exists(new):
        raise SystemExit(f"{new} exists already: a store is unpacked only where there is none")
    part = new + ".part"
    shutil.rmtree(part, ignore_errors=True)
    os.makedirs(part)
    with tarfile.open(archive) as t:
        t.extractall(part, filter="data")
    a, b, named = old.encode(), new.encode(), 0
    for root, _, files in os.walk(part):
        for name in files:
            p = os.path.join(root, name)
            with open(p, "rb") as f:
                data = f.read()
            if a in data:
                with open(p, "wb") as f:
                    f.write(data.replace(a, b))
                named += 1
    left = [os.path.join(r, n) for r, _, fs in os.walk(part) for n in fs
            if os.path.basename(old).encode() in open(os.path.join(r, n), "rb").read()]
    if left:
        shutil.rmtree(part)
        raise SystemExit(f"{len(left)} files of {archive} still name {os.path.basename(old)} after the move, e.g. {left[0]}")
    os.replace(part, new)
    return named


def make(s, bid, work, replace=False, check_index=True, resume=False):
    if local(s):
        return make_local(s, bid, work, replace=replace, resume=resume)
    ws = workspace(s, bid)
    corpora = [sources.prepare(load, s, work) for load in s["loads"]]
    if cli(s, "workspace", "show", ws, check=False).returncode == 0:
        if not replace:
            raise SystemExit(f"workspace {ws} exists already: it is this build; pass --rebuild to make it again")
        cli(s, "workspace", "delete", ws, "--confirm", ws)
    t0 = time.time()
    cli(s, "workspace", "create", ws)
    # The first load into a new workspace must find it empty (`--fresh`); the rest add to it.
    loaded = [cli(s, "load", c, "--workspace", ws, *(["--fresh"] if i == 0 else [])).stdout.strip()
              for i, c in enumerate(corpora)]
    scopes = sorted({scope_of(ws, sc) for c in corpora for sc in corpus_scopes(c)})
    t_load = time.time() - t0
    indexed = {sc: cli(s, "index", sc).stdout.strip() for sc in scopes}
    for sc in scopes:
        st = json.loads(cli(s, "index", "status", sc).stdout)
        if not st["up_to_date"]:
            raise SystemExit(f"{sc}: the index doesn't cover the head after `memstore index`: {st}")
    t_index = time.time() - t0 - t_load
    snap = cli(s, "workspace", "snapshot", ws, "--label", bid)
    if snap.stderr.strip():
        raise SystemExit(f"the snapshot covers more than its indexes: {snap.stderr.strip()}")
    checks = {sc: cli(s, "index", "verify", sc).stdout.strip() for sc in scopes} if check_index else {}
    shown = json.loads(cli(s, "workspace", "show", ws).stdout)
    with open(binary(s), "rb") as f:   # the spec's own: a spec with its own lock is made by the binary it pins
        bin_sha = hashlib.sha256(f.read()).hexdigest()
    return {
        "workspace": ws,
        "snapshot": snap.stdout.strip(),
        "catalog": {k: os.environ.get(k) for k in ("MEMSTORE_PLATFORM", "MEMSTORE_REST_URI", "MEMSTORE_WAREHOUSE",
                                                   "MEMSTORE_INDEX_URI") if os.environ.get(k)},
        "memstore_bin": {"sha256": bin_sha, "version": cli(s, "--version").stdout.strip()},
        "loaded": loaded,
        "indexed": indexed,
        "scopes": {sc: {k: v for k, v in shown["scopes"][sc].items() if k in ("episodes", "facts", "branches")}
                   for sc in scopes},
        "index_bytes": shown["index_bytes"],
        "index_verify": checks,
        "stages_s": {"load": round(t_load, 1), "index": round(t_index, 1)},
    }


class Server:
    """`memstore serve --workspaces` on 127.0.0.1:<port>, as the build's spec embeds, for replays."""

    def __init__(self, s, port, groups):
        self.url = f"http://127.0.0.1:{port}"
        self.proc = subprocess.Popen([binary(), "serve", "org", str(port), groups, "--workspaces"], env=env(s),
                                     stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        t0 = time.time()
        while True:
            try:
                urllib.request.urlopen(self.url + "/", timeout=2)
                return
            except OSError:
                if self.proc.poll() is not None or time.time() - t0 > 120:
                    raise SystemExit(f"memstore serve didn't come up: {self.proc.stderr.read()[-2000:]}")
                time.sleep(0.5)

    def post(self, route, rows, headers):
        req = urllib.request.Request(self.url + route, data=json.dumps({"data": rows}).encode(), method="POST",
                                     headers={"Content-Type": "application/json", **headers})
        with urllib.request.urlopen(req, timeout=120) as r:
            return json.load(r)["data"]

    def close(self):
        self.proc.terminate()
        self.proc.wait(timeout=30)


# A server that reads any scope of its store a request names (`?scope=`), not just the one it serves: memstore allows
# it only to a server that identifies no one and listens on 127.0.0.1, as every LocalServer does.
ANY_SCOPE = {"MEMSTORE_SERVE_ANY_SCOPE": "1"}


class LocalServer:
    """`memstore serve <scope> <port> <groups> --local <store>` on 127.0.0.1:<port>: one scope of a local store, read
    as one caller in `groups`, with the serving environment (SERVE_ENV). Requests name no workspace. With
    `extra_env=ANY_SCOPE` it also reads any other scope of the store that a request names with `?scope=`; a scope
    read so is searched through the index the build made for it (memstore indexes only the scope it serves)."""

    def __init__(self, s, store, scope, port, groups, timeout=180, log=None, extra_env=None, poll=0.5):
        import tempfile
        self.url = f"http://127.0.0.1:{port}"
        if not log:   # never a pipe: a long-lived server would block once it filled one
            fd, log = tempfile.mkstemp(prefix="evals-memstore-", suffix=".log")
            os.close(fd)
        self.log_path = log
        self.log = open(log, "a")
        self.proc = subprocess.Popen([binary(s), "serve", scope, str(port), groups, "--local", store],
                                     env={**serve_env(s), **(extra_env or {})}, stdout=self.log, stderr=self.log,
                                     start_new_session=True)
        t0 = time.time()
        while True:
            try:
                urllib.request.urlopen(self.url + "/", timeout=2)
                return
            except OSError:
                if self.proc.poll() is not None or time.time() - t0 > timeout:
                    self.close()
                    tail = open(log, errors="replace").read()[-2000:]
                    raise SystemExit(f"memstore serve --local {store} didn't come up:\n{tail}")
                time.sleep(poll)   # how often it is asked whether it is up: when it is, never what it serves

    def post(self, route, rows, headers=None):
        req = urllib.request.Request(self.url + route, data=json.dumps({"data": rows}).encode(), method="POST",
                                     headers={"Content-Type": "application/json", **(headers or {})})
        with urllib.request.urlopen(req, timeout=120) as r:
            return json.load(r)["data"]

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        self.log.close()
