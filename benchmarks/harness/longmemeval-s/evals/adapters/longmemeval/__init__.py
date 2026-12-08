"""LongMemEval-S: one question, one arm. The answerer reads what the arm's memory gives it, and LongMemEval's
own judge grades the answer after the run, on the laptop, through Codex.

Everything the benchmark needs is in this repo:
- **The dataset** is LongMemEval's public `longmemeval_s_cleaned.json`, kept in data/longmemeval/ and checked by
  the sha256 the benchmark spec pins (`python3 -m evals.adapters.longmemeval fetch` downloads it).
- **The split** is the earlier internal harness lme.py's: 101 dev and 399 sealed test questions, stratified by type with
  seed 7, and a 30-question pilot from dev. `split` makes it again from the dataset; the ids are committed in
  data/longmemeval/{pilot,dev,test}.txt.
- **The answerer and prompt** are lme.py's: the arm's memory, dated, then the question. The model and its arguments
  are the model spec's (evals/models.yaml): lme.py's GPT-5.6 Luna at temperature 0 and at most 600 tokens out
  (`gpt56-luna-openrouter`), or Claude Haiku 5.5 as every other benchmark runs it (`haiku55-medium`).
- **The judge** is LongMemEval's prompt (judge.py, copied from its evaluate_qa.py), run after the run: in the run a
  row is pending and no judge model is called; `python -m evals judge longmemeval --session S` judges it through
  `codex exec` (codex_judge.py). The official judge model, gpt-4o-2024-08-06, is replaced by the spec's Codex model.

How each arm's memory reaches the answerer (the arm's `kind`):
- `none`: every session of the question's history, in date order (lme.py `full`).
- `retrieval`: memstore's passage search over the question's sessions, no facts. The top sessions, each as the
  window centred on where the search matched it (`/query` find passages; the hit's snippet located in the session),
  best first until the arm's `chars` budget is spent when it sets one (the AmpUp arms: the OpenViking arm's 11,400).
- `goal_blind`, `goal_specific`: memstore's fact search over the question's scope, at the arm's snapshot. The top
  facts in date order, then the best-matching window of the sessions behind the best-ranked facts, up to three
  (`/search` with `snippet_chars`). The goal-blind arm reads main, the goal arm its goal's branch.
- an OpenViking arm (`build: {kind: openviking}`, the generic memory): OpenViking's `find` over the question's own
  collection, the top passages whole until the arm's budget is spent, in date order (openviking.py). Its build is
  served by `openviking-server` (evals/builds/openviking.py), or read at OPENVIKING_URL when that is set.

Memory arms read a memory build, one team scope per question (`team:q_<id>`), so retrieval only ever sees that
question's sessions:
- a `serve --local` store (`build: {kind: workspace, spec: longmemeval/<name>}` naming a `store: local` spec, made by
  `python -m evals build longmemeval/<name>`): ONE `memstore serve org --local <store>` per store, started here, with
  MEMSTORE_SERVE_ANY_SCOPE=1, and each request names its question's scope (`?scope=team:q_<id>`). This is what a VM
  serves from its own copy (README, "Serving the memstore arms");
- a benchmark build in a catalog (`build: {kind: goal}`, `python -m evals build longmemeval`): its workspace, served
  with `memstore serve --workspaces` (MEMSTORE_BIN, and the catalog the MEMSTORE_* environment names), or read at
  MEMSTORE_URL when that is set; the workspace, team, snapshot and branch go in headers.
The answerer runs on OpenRouter: OPENROUTER_API_KEY, else LLM_API_KEY, else the file OPENROUTER_KEY_FILE names. An arm
with `advice` (a pinned folder of `<question id>.md`, evals.specs.build) also shows the answerer its question's note.

The advice ablation (ablation.py) adds two things an arm can set:
- `serve: {memory: file}` with `build: {kind: file}`: the memory section is fixed in a file, one row per question (the
  passages the AmpUp arms were shown in a recorded session, or the question's evidence sessions), so no search runs;
- `serve: {prompt: bare}`: the answer prompt without its sentence on dated memory that later items update (PROMPTS).
"""
import atexit
import functools
import hashlib
import http.client
import json
import os
import random
import re
import shutil
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone

from evals import results as R
from evals import specs
from evals.adapters import Adapter, InfraError

DATA = os.path.join(R.ROOT, "data", "longmemeval")
OPENROUTER = "https://openrouter.ai/api/v1/chat/completions"

# lme.py's answer prompt, word for word.
ANSWER_PROMPT = """You are answering a question from a user using memory of your past chat sessions with them.
Current date: {today}. Each item is dated with the session it came from; later items can update earlier ones.
{what}
{context}

Question: {question}
Answer concisely. If the memory doesn't contain the answer, say you don't know."""

WHAT = {
    "none": "Memory: the full transcripts of every past session.",
    "retrieval": "Memory: the most relevant exchanges from past sessions.",
    "facts": "Memory: facts extracted from past sessions, plus excerpts from their sources.",
}

# The answer prompt an arm uses (`serve: {prompt: ...}`; full by default). `bare` leaves out the prompt's own know-how
# about dated memory, the sentence below, and keeps the current date, which temporal questions need (the advice
# ablation, ablation.py).
KNOW_HOW = " Each item is dated with the session it came from; later items can update earlier ones."
PROMPTS = {"full": ANSWER_PROMPT, "bare": ANSWER_PROMPT.replace(KNOW_HOW, "")}
assert PROMPTS["bare"] != ANSWER_PROMPT

# What goes ahead of an arm's advice, which goes ahead of its memory in the answer prompt.
ADVICE_HEAD = "Advice for this kind of question (learned from practice questions):\n"

_questions, _lock = None, threading.Lock()


# --- the dataset and split -------------------------------------------------------------------------------


def dataset(bench=None):
    return (bench or specs.benchmark("longmemeval"))["dataset"]


def dataset_path(bench=None):
    return specs.path(dataset(bench)["path"])


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def fetch(bench=None):
    """Download the dataset if it isn't here, and check it against the spec's sha256."""
    d, p = dataset(bench), dataset_path(bench)
    if not os.path.exists(p):
        os.makedirs(os.path.dirname(p), exist_ok=True)
        tmp = p + ".part"
        urllib.request.urlretrieve(d["url"], tmp)
        os.replace(tmp, p)
    got = sha256(p)
    if got != d["sha256"]:
        raise SystemExit(f"{R.rel(p)} has sha256 {got}, not the {d['sha256']} the benchmark spec pins")
    return p


def questions():
    """The dataset's questions by id, read once."""
    global _questions
    with _lock:
        if _questions is None:
            with open(dataset_path()) as f:
                _questions = {q["question_id"]: q for q in json.load(f)}
    return _questions


def split(qs):
    """lme.py's split, step for step: 20% of each type to dev (seed 7), the rest to test; a 30-question pilot
    taken round-robin across types from dev."""
    rng, by_type = random.Random(7), {}
    for q in qs:
        by_type.setdefault(q["question_type"], []).append(q["question_id"])
    dev = []
    for ids in by_type.values():
        rng.shuffle(ids)
        dev += ids[: round(len(ids) * 0.2)]
    rng.shuffle(dev)
    rr = {t: [i for i in dev if i in set(ids)] for t, ids in by_type.items()}
    pilot = []
    while len(pilot) < 30:
        for ids in rr.values():
            if ids and len(pilot) < 30:
                pilot.append(ids.pop(0))
    test = [q["question_id"] for q in qs if q["question_id"] not in set(dev)]
    return {"pilot": pilot, "dev": dev, "test": test}


def session_body(sess):
    return "\n".join(f"{t['role']}: {t['content']}" for t in sess)


def episode_id(body):
    return hashlib.sha256(body.encode()).hexdigest()


def when(d):
    """A session date ("2023/05/20 (Sat) 02:21") as a UTC datetime, as lme.py reads it."""
    return datetime.strptime(d[:10] + d[-5:], "%Y/%m/%d%H:%M").replace(tzinfo=timezone.utc)


def team(qid):
    """The team scope a question's sessions are loaded into."""
    return "q_" + re.sub(r"[^a-z0-9]+", "_", qid.lower()).strip("_")


def corpus(out, split_names):
    """A memstore corpus: each question's sessions as episodes in its own team scope, shared with every reader.
    An episode's id is the sha256 of its text, so a session two questions share is stored once."""
    return corpus_of(out, [i for s in split_names for i in read_ids(s)])


def corpus_of(out, ids):
    """corpus() over these question ids, in this order (a question named twice is written once)."""
    os.makedirs(out, exist_ok=True)
    qs = questions()
    n = 0
    with open(os.path.join(out, "episodes.jsonl"), "w") as f:
        for qid in dict.fromkeys(ids):
            q = qs[qid]
            for d, sess, sid in zip(q["haystack_dates"], q["haystack_sessions"], q["haystack_session_ids"]):
                body = session_body(sess)
                f.write(json.dumps({"episode_id": episode_id(body), "source": f"lme:{sid}|{d}",
                                    "occurred_at": int(when(d).timestamp() * 1_000_000), "scope": f"team:{team(qid)}",
                                    "acl": ["*"], "body": body}) + "\n")
                n += 1
    return len(dict.fromkeys(ids)), n


def window_at(body, snippet, chars):
    """The `chars` of a session centred on where memstore's passage search matched it: its hit's snippet (about
    400 bytes from the best chunk, whitespace collapsed) found again in the session's text. The start of the
    session when the snippet can't be found."""
    keep, at = [], []
    for i, ch in enumerate(body):
        if ch.isspace():
            if keep and keep[-1] == " ":
                continue
            ch = " "
        keep.append(ch)
        at.append(i)
    flat = "".join(keep)
    core = " ".join(snippet.replace("\u2026", " ").split())
    probe = core[len(core) // 2 - 40: len(core) // 2 + 40] if len(core) > 80 else core
    k = flat.find(probe) if probe else -1
    if k < 0:
        return body[:chars]
    centre = at[k + len(probe) // 2]
    start = max(0, min(centre - chars // 2, len(body) - chars))
    return body[start:start + chars]


def pick_windows(hits, full, bodies, most, chars, budget=None):
    """({episode id: window}, characters) from a passage search's hits, best first: one window per session (its
    best hit's), at most `most` sessions, each `chars` long, and with a `budget` only until it is spent, the last
    window centred on its match and cut to fit. `full` maps an id's first 16 characters to the episode id; hits
    outside the question's sessions are skipped."""
    picked, used = {}, 0
    for hit in hits:
        eid = full.get(str(hit.get("id", ""))[:16])
        if not eid or eid in picked:
            continue
        if len(picked) >= most:
            break
        size = chars if budget is None else min(chars, budget - used)
        if size <= 0:
            break
        picked[eid] = window_at(bodies[eid], hit.get("snippet") or "", size)
        used += len(picked[eid])
    return picked, used


def read_ids(name):
    """A split's question ids: data/longmemeval/<name>.txt in its own order (lme.py's split), else the benchmark
    spec's split (the mini, evals/splits/longmemeval/mini.txt), sorted."""
    p = os.path.join(DATA, f"{name}.txt")
    if not os.path.exists(p) and name in (specs.benchmark("longmemeval")["tasks"].get("splits") or {}):
        return specs.tasks(specs.benchmark("longmemeval"), name)
    with open(p) as f:
        return [line.strip() for line in f if line.strip()]


# --- models ----------------------------------------------------------------------------------------------


@functools.lru_cache(maxsize=1)
def pool_key():
    """OPENROUTER_API_KEY from the benchmark pool's secret file (evals/vms.yaml), read as a .env without sourcing it:
    the file evals.remote ships over ssh into each VM's copy of the repo, and the same file here. None if it isn't
    there."""
    from evals import keys, remote
    bench = specs.benchmark("longmemeval")
    pool = remote.config()["pools"].get((bench.get("remote") or {}).get("pool")) or {}
    for s in pool.get("secrets") or []:
        p = os.path.join(R.ROOT, s)
        if os.path.isfile(p):
            with open(p, "rb") as f:
                data = f.read()
            keys.check({s: data})   # it holds OPENROUTER_API_KEY alone
            v = keys.value(data)
            if v:
                return v
    return None


def _key():
    """The run's one key: OPENROUTER_API_KEY (LLM_API_KEY), else the pool's secret file (on a VM, where the shard
    starts with no key in its environment), else the file OPENROUTER_KEY_FILE names."""
    k = os.environ.get("OPENROUTER_API_KEY") or os.environ.get("LLM_API_KEY") or pool_key()
    if k:
        return k.strip()
    p = os.path.expanduser(os.environ.get("OPENROUTER_KEY_FILE", "~/.config/openrouter/key"))
    if os.path.exists(p):
        with open(p) as f:
            return f.read().strip()
    raise SystemExit("no OpenRouter key: set OPENROUTER_API_KEY, or put it alone in the pool's secret file "
                     "(evals/vms.yaml, pool lme)")


def openrouter_id(llm):
    """OpenRouter's id for a model spec's `llm`: litellm's `openrouter/` prefix (haiku55-medium's
    openrouter/anthropic/claude-haiku-5.5) dropped."""
    return llm[len("openrouter/"):] if llm.startswith("openrouter/") else llm


# The answerer's arguments a model spec can give (llm_args), and their defaults: lme.py's.
ANSWER_ARGS = {"max_tokens": 600, "temperature": 0, "reasoning_effort": None}


# litellm-only directives in a model's llm_args: the answerer calls OpenRouter directly, so they have nothing to apply
# (`allowed_openai_params` keeps litellm from dropping reasoning_effort, which the answerer sends itself).
LITELLM_ONLY = ("allowed_openai_params",)


def answer_args(model):
    """(arguments the answerer is called with, llm_args it doesn't apply)."""
    given = model.get("llm_args") or {}
    return ({k: given.get(k, d) for k, d in ANSWER_ARGS.items()},
            {k: v for k, v in given.items() if k not in ANSWER_ARGS and k not in LITELLM_ONLY})


def chat(model, prompt, max_tokens, temperature=0, reasoning_effort=None):
    """One chat call on OpenRouter, as lme.py makes it: retried with backoff, an empty reply counts as a failure.
    Returns the text and its usage (tokens and OpenRouter's billed cost). `reasoning_effort` (a reasoning model's,
    Haiku 5.5's `medium`) goes as OpenRouter's `reasoning: {effort}`; the reasoning itself isn't kept."""
    req_body = {"model": openrouter_id(model), "max_tokens": max_tokens, "temperature": temperature,
                "messages": [{"role": "user", "content": prompt}], "usage": {"include": True}}
    if reasoning_effort:
        req_body["reasoning"] = {"effort": reasoning_effort, "exclude": True}
    body = json.dumps(req_body).encode()
    err = None
    for attempt in range(6):
        req = urllib.request.Request(OPENROUTER, body, {"authorization": f"Bearer {_key()}",
                                                        "content-type": "application/json",
                                                        "x-title": "ampup-memory benchmarks longmemeval"})
        try:
            t0 = time.time()
            with urllib.request.urlopen(req, timeout=300) as r:
                out = json.loads(r.read())
            text = ((out.get("choices") or [{}])[0].get("message") or {}).get("content") or ""
            if not text.strip():
                raise RuntimeError(f"empty reply ({(out.get('choices') or [{}])[0].get('finish_reason')})")
            u = out.get("usage") or {}
            return text, {"in": u.get("prompt_tokens") or 0, "out": u.get("completion_tokens") or 0,
                          "cost": float(u.get("cost") or 0), "secs": round(time.time() - t0, 2)}
        # OSError covers the network's failures (a reset, a TLS record that doesn't check out, a timeout), and
        # HTTPException a reply cut off mid-way; URLError is an OSError too.
        except (OSError, http.client.HTTPException, RuntimeError, json.JSONDecodeError) as e:
            err = e
            time.sleep(2 ** attempt)
    raise InfraError(f"{model}: {err}")


# --- memstore --------------------------------------------------------------------------------------------


class Memstore:
    """The memstore servers the memory arms read: one `serve --local` per local store, reading any scope a request
    names (`local`), and a `memstore serve --workspaces` this adapter started (or MEMSTORE_URL) for catalog builds."""

    def __init__(self):
        self.url = os.environ.get("MEMSTORE_URL")
        self.proc = None
        self.stores, self._lock = {}, threading.Lock()

    def local(self, spec, store):
        """The URL of the server for a local store: started once, shared by every arm that reads the store."""
        from evals.builds import memstore
        with self._lock:
            if store not in self.stores:
                if not os.path.isdir(store):
                    raise SystemExit(f"no memstore store at {store}: `python -m evals build {spec['ref']}` restores it")
                os.makedirs(self_dir(), exist_ok=True)
                with socket.socket() as s:
                    s.bind(("127.0.0.1", 0))
                    port = s.getsockname()[1]
                srv = memstore.LocalServer(spec, store, "org", port, "local", extra_env=memstore.ANY_SCOPE,
                                           log=os.path.join(self_dir(), f"memstore-local-{port}.log"))
                atexit.register(srv.close)
                self.stores[store] = srv
            return self.stores[store].url

    def start(self):
        if self.url:
            return self.url
        b = os.environ.get("MEMSTORE_BIN") or shutil.which("memstore")
        if not b:
            raise SystemExit("memory arms need memstore: set MEMSTORE_BIN (evals/memstore.lock) or MEMSTORE_URL")
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        log = open(os.path.join(os.path.dirname(self_dir()), f"memstore-serve-{port}.log"), "w")
        self.proc = subprocess.Popen([b, "serve", "org", str(port), "bench", "--workspaces"], stdout=log, stderr=log,
                                     env={**os.environ, "MEMSTORE_EXTRACT": "off"})
        atexit.register(self.stop)
        self.url = f"http://127.0.0.1:{port}"
        for _ in range(240):
            if self.proc.poll() is not None:
                raise SystemExit(f"memstore serve exited {self.proc.returncode}; see {log.name}")
            try:
                urllib.request.urlopen(f"{self.url}/health", timeout=2)
                return self.url
            except urllib.error.HTTPError:
                return self.url  # it answers
            except (urllib.error.URLError, ConnectionError, TimeoutError):
                time.sleep(0.5)
        raise SystemExit(f"memstore serve didn't answer on {self.url}; see {log.name}")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
        for srv in self.stores.values():
            srv.close()

    def post(self, path, row, headers, url=None):
        req = urllib.request.Request(f"{url or self.url}{path}", json.dumps({"data": [[0, *row]]}).encode(),
                                     {"content-type": "application/json", **headers})
        for attempt in range(4):
            try:
                with urllib.request.urlopen(req, timeout=120) as r:
                    return json.loads(r.read())["data"][0][1]
            except urllib.error.HTTPError as e:
                if e.code < 500:
                    raise InfraError(f"memstore {path} {e.code}: {e.read()[:300]!r}")
                err = e
            except (OSError, http.client.HTTPException, json.JSONDecodeError) as e:
                err = e
            time.sleep(2 ** attempt)
        raise InfraError(f"memstore {path}: {err}")


def self_dir():
    return os.path.join(R.ROOT, "evals", "builds", ".work", "longmemeval")


def advice_note(folder, task):
    """A served advice folder's note for a question, `<folder>/<question id>.md` stripped, or None."""
    p = os.path.join(specs.path(folder), f"{task}.md")
    if not os.path.exists(p):
        return None
    with open(p) as f:
        return f.read().strip() or None


@functools.lru_cache(maxsize=None)
def memory_file(path):
    """A memory fixed in a file (`build: {kind: file}`, `serve: {memory: file}`): {question id: row}, each row the
    question's memory section as the answerer is shown it (`context`) and what it holds (`shown`)."""
    out = {}
    with open(specs.path(path)) as f:
        for line in f:
            if line.strip():
                r = json.loads(line)
                out[r["question_id"]] = r
    return out


# --- the adapter -----------------------------------------------------------------------------------------


class LongMemEval(Adapter):
    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        self.ms = Memstore()
        self.ov = self.ov_server = None   # an OpenViking arm's server (openviking.Client), once preflight serves it
        from evals.adapters.longmemeval import codex_judge
        model, effort = codex_judge.settings(bench)   # its judge runs after the run, through Codex; never in it
        self.judge = f"codex:{model}"
        self.judge_effort = effort

    def memory_arm(self, arm):
        return arm["kind"] != "none"

    def openviking_arm(self, arm):
        return (arm.get("build") or {}).get("kind") == "openviking"

    def file_arm(self, arm):
        """An arm whose memory is fixed in a file, one row per question (memory_file): no search runs."""
        return (arm.get("serve") or {}).get("memory") == "file"

    def prompt(self, arm):
        """(name, template) of the arm's answer prompt: PROMPTS[serve.prompt], full by default."""
        which = (arm.get("serve") or {}).get("prompt", "full")
        if which not in PROMPTS:
            raise SystemExit(f"arm {arm['name']}: serve.prompt must be one of {', '.join(PROMPTS)}, not {which!r}")
        return which, PROMPTS[which]

    def serve_openviking(self, arms):
        """The OpenViking arms' build, served for the session: OPENVIKING_URL when it is set (a server over the
        build's workspace, started by whoever set it), else `openviking-server` over the build's workspace here or on
        this VM, its query embeddings through OpenRouter. What the manifest pins about it."""
        from evals import builds
        from evals.adapters.longmemeval import openviking as OV
        refs = sorted({a["build"]["spec"] for a in arms})
        if len(refs) != 1:
            raise SystemExit(f"OpenViking arms read one build per session, not {', '.join(refs)}")
        s = builds.spec(refs[0])
        m = builds.built(s)
        if not m:
            raise SystemExit(f"{s['ref']}: build {builds.build_id(s)} isn't made here (python -m evals build {s['ref']})")
        url = os.environ.get("OPENVIKING_URL")
        if not url:
            from evals import workspaces
            from evals.builds import openviking
            with socket.socket() as sk:
                sk.bind(("127.0.0.1", 0))
                port = sk.getsockname()[1]
            ws = openviking.workspace(m, os.path.join(workspaces.WORK, "recorded"))
            self.ov_server = openviking.Server(s, ws, port, _key())
            atexit.register(self.ov_server.close)
            url = self.ov_server.url
        self.ov = OV.Client(url)
        return {"url": url, "via": "OPENVIKING_URL" if os.environ.get("OPENVIKING_URL") else "openviking-server",
                "build": f"{s['ref']}@{m['id']}", "archive_sha256": m["archive"]["sha256"],
                "version": s["openviking"]["version"], "collections": f"{OV.ROOT}/<question id>"}

    def preflight(self, arms, model, customer):
        fetch(self.bench)
        args, ignored = answer_args(model)
        pins = {"dataset": {"path": dataset(self.bench)["path"], "sha256": dataset(self.bench)["sha256"]},
                "answerer": {"llm": model["llm"], "openrouter": openrouter_id(model["llm"]), "args": args,
                             **({"not_applied": ignored} if ignored else {})},
                "judge": f"after the run: {self.judge} ({self.judge_effort}), LongMemEval's prompt "
                         "(python -m evals judge longmemeval)"}
        for a in arms:
            self.prompt(a)   # a prompt the adapter doesn't have is refused before any question
            if self.file_arm(a) and (a.get("build") or {}).get("kind") != "file":
                raise SystemExit(f"arm {a['name']}: `serve: {{memory: file}}` reads a `build: {{kind: file}}`")
        if any(self.openviking_arm(a) for a in arms):
            pins["openviking"] = self.serve_openviking([a for a in arms if self.openviking_arm(a)])
        memory = [a for a in arms if self.memory_arm(a) and not self.openviking_arm(a)
                  and not self.file_arm(a)]   # memstore's
        if memory:
            os.makedirs(self_dir(), exist_ok=True)
            local = {}
            for a in memory:
                rd = self.read(a)
                if rd.get("store"):   # a local store: its one any-scope server, started before any question
                    from evals import builds
                    from evals.builds import memstore
                    spec = builds.spec(a["build"]["spec"])
                    url = self.ms.local(spec, rd["store"])
                    local[a["name"]] = {"store": rd["store"], "archive_sha256": rd["archive_sha256"], "url": url,
                                        "serve": "memstore serve org --local, MEMSTORE_SERVE_ANY_SCOPE=1, "
                                                 "?scope=team:q_<id>", "commit": memstore.lock(spec)["commit"],
                                        "binary_sha256": memstore._sha_cached(memstore.binary(spec))}
            pins["memstore"] = local
            if len(local) < len(memory):
                pins["memstore"]["workspaces"] = {"url": self.ms.start(), "binary": os.environ.get("MEMSTORE_BIN"),
                                                  "via": "MEMSTORE_URL" if os.environ.get("MEMSTORE_URL")
                                                  else "memstore serve --workspaces"}
        return pins

    def read(self, arm):
        """Where a memory arm reads: its build's workspace and the snapshot its spec names, or its local store."""
        b = specs.build(arm)
        if not b.get("pinned") or not isinstance(b.get("detail"), dict):
            raise SystemExit(f"arm {arm['name']}: {b.get('detail')}")
        d = b["detail"]
        return d["build"] if arm.get("advice") else d   # an arm with advice: its build, beside the advice

    def where(self, q, arm):
        """(server URL, route suffix, headers) a memory arm's request for question `q` goes to: a local store's
        any-scope server with the question's scope in the query, or the workspaces server with its headers."""
        rd = self.read(arm)
        if rd.get("store"):
            from evals import builds
            url = self.ms.local(builds.spec(arm["build"]["spec"]), rd["store"])
            return url, "?scope=" + urllib.parse.quote(f"team:{team(q['question_id'])}", safe=""), {}
        return self.ms.url, "", {"x-memstore-org": rd["workspace"], "x-memstore-team": team(q["question_id"]),
                                 "x-memstore-at": rd["snapshot"], "x-memstore-branch": rd["branch"]}

    def advice(self, task, arm):
        """An arm's advice for a question: its pinned folder's `<question id>.md` (evals.specs.build checks the
        folder's sha256), or None when the arm has none or the question got no note."""
        adv = arm.get("advice")
        return advice_note(adv["path"], task) if adv else None

    def context(self, q, arm):
        """What the answerer is shown, and how it was made."""
        serve = arm.get("serve") or {}
        if self.file_arm(arm):
            row = memory_file(arm["build"]["path"]).get(q["question_id"])
            if row is None:
                raise SystemExit(f"arm {arm['name']}: {arm['build']['path']} has no memory for {q['question_id']}")
            return WHAT["retrieval"], row["context"], dict(row.get("shown") or {})
        dates = {episode_id(session_body(s)): d for d, s in zip(q["haystack_dates"], q["haystack_sessions"])}
        if arm["kind"] == "none":
            dated = sorted(zip(q["haystack_dates"], q["haystack_sessions"]), key=lambda x: x[0])
            return WHAT["none"], "\n\n".join(f"### Session {d}\n{session_body(s)}" for d, s in dated), {}
        if self.openviking_arm(arm):
            from evals.adapters.longmemeval import openviking as OV
            OV.check(self.ov, q)   # its collection holds exactly its own sessions, or the row is an infra failure
            ctx, shown = OV.context(self.ov, q, serve)
            return WHAT["retrieval"], ctx, shown
        url, at, h = self.where(q, arm)
        if arm["kind"] == "retrieval":
            # `passages`: at most this many sessions, each its best-matching `window_chars` window. `chars`, when
            # set, is the arm's total budget: the best sessions' windows first until it is spent, the last one
            # centred on its match and cut to fit (as the OpenViking arm fills its budget). `hits` is how many
            # passages the search returns (several can come from one session), by default `passages`.
            n, chars = serve.get("passages", 12), serve.get("window_chars", 1500)
            budget = serve.get("chars")
            r = self.ms.post("/query" + at, [{"find": "passages", "text": q["question"],
                                              "limit": serve.get("hits", n), "recency": False, "diverse": False}],
                             h, url)
            if isinstance(r, dict) and r.get("error"):
                raise InfraError(f"passage search: {r['error']}")
            bodies = {episode_id(session_body(x)): session_body(x) for x in q["haystack_sessions"]}
            hits = (r or {}).get("results") or []
            picked, used = pick_windows(hits, {e[:16]: e for e in dates}, bodies, n, chars, budget)
            ctx = "\n\n".join(f"[{dates[e]}]\n{w}" for e, w in sorted(picked.items(), key=lambda x: dates[x[0]]))
            return WHAT["retrieval"], ctx, {"sessions": len(picked), "chars": used, "hits": len(hits)}
        k, chars, most = serve.get("facts", 40), serve.get("snippet_chars", 1500), serve.get("excerpts", 3)
        hits = self.ms.post("/search" + at, [q["question"], k, None, chars], h, url)
        if isinstance(hits, dict):
            hits = hits.get("hits") or []
        lines, excerpts = [], {}
        for f in hits:
            src = f.get("source_episodes") or [f.get("source")]
            d = next((dates[e] for e in src if e in dates), "")
            lines.append((d, f"{f.get('entity', '')} {f.get('predicate', '')}: {f.get('value', '')}".strip()))
            # the best window of the sessions behind the best-ranked facts, up to `excerpts` sessions
            if f.get("source_snippet") and src and src[0] in dates and src[0] not in excerpts and len(excerpts) < most:
                excerpts[src[0]] = f["source_snippet"]
        ctx = "\n".join(f"[{d}] {v}" for d, v in sorted(lines))
        if excerpts:
            ctx += "\n\nSource excerpts:\n" + "\n\n".join(
                f"[{dates[e]}] (from the session the facts above came from)\n{t}" for e, t in excerpts.items())
        return WHAT["facts"], ctx, {"facts": len(hits), "excerpts": len(excerpts)}

    def describe(self, task, arm, model, customer, run):
        what = {"none": "the full history", "retrieval": "memstore passages", "oracle": "the evidence sessions",
                "goal_blind": "memstore facts, no goal", "goal_specific": "memstore facts, with the goal"}[arm["kind"]]
        if self.openviking_arm(arm):
            what = "OpenViking passages from the question's own collection"
        if self.file_arm(arm):
            what = f"{what}, fixed in {arm['build']['path']}"
        which = self.prompt(arm)[0]
        what += "" if which == "full" else f", the {which} prompt"
        what += ", and its advice" if arm.get("advice") else ""
        return f"{task} · {arm['name']}: {what}; answer {model['llm']}, judged after the run by {self.judge}"

    def run_task(self, task, arm, model, customer, run):
        q = questions()[task]
        t0 = time.time()
        what, ctx, shown = self.context(q, arm)
        note = self.advice(task, arm)
        if note:
            # memstore's advice for the question, learned from practice questions, ahead of its memory
            ctx = f"{ADVICE_HEAD}{note}\n\n{ctx}"
            shown = {**shown, "advice_chars": len(note)}
        retrieve_s = time.time() - t0
        args, ignored = answer_args(model)
        which, template = self.prompt(arm)
        answer, au = chat(model["llm"], template.format(today=q["question_date"], what=what, context=ctx,
                                                        question=q["question"]), **args)
        abstention = task.endswith("_abs")
        trace_dir = os.path.join(self.session_dir, "traces", arm["name"], f"run{run}")
        os.makedirs(trace_dir, exist_ok=True)
        trace = os.path.join(trace_dir, f"{task}.json")
        with open(trace, "w") as f:
            # The full history is the dataset's own text, and a file arm's context is its memory file's row and its
            # advice file: the trace keeps the context's size and digest and where it came from, not a copy. The
            # verdict is the judge's, after the run (codex_judge.judge_session writes it here).
            fixed = self.file_arm(arm)
            json.dump({"question_id": task, "type": q["question_type"], "question": q["question"],
                       "question_date": q["question_date"], "gold": q["answer"], "arm": arm["name"], "shown": shown,
                       "context_chars": len(ctx), "context_sha256": hashlib.sha256(ctx.encode()).hexdigest(),
                       "context": None if arm["kind"] == "none" or fixed else ctx,
                       **({"context_from": {"memory": arm["build"]["path"],
                                            "advice": arm["advice"]["path"] if note else None}} if fixed else {}),
                       **({"prompt": which} if which != "full" else {}),
                       "answer": answer, "verdict": None,
                       "correct": None, "judge": f"pending: {self.judge}"}, f, indent=1, ensure_ascii=False)
        # Pending: `correct` waits for the judge after the run; context_tokens is the answerer's, so a resumed run
        # doesn't answer again (runner.scored) and the report counts the row as pending, not failed.
        return {"attrs": {"type": q["question_type"], "abstention": abstention},
                "metrics": {"correct": None, "context_tokens": au["in"]},
                "grader": {"pending": self.judge, "effort": self.judge_effort, "prompt": "LongMemEval get_anscheck_prompt"},
                "cost_usd": round(au["cost"], 6), "tokens_in": au["in"], "tokens_out": au["out"],
                "steps": 1, "latency_s": round(retrieve_s + au["secs"], 2), "trace": R.rel(trace),
                "setup": {"answerer": model["llm"], "answer_args": args, **({"not_applied": ignored} if ignored else {}),
                          "judge": f"after the run: {self.judge}", "serve": arm.get("serve"),
                          **({"prompt": which} if which != "full" else {}),
                          **({"advice": arm["advice"]["path"]} if arm.get("advice") else {}),
                          "retrieve_s": round(retrieve_s, 3)}}
