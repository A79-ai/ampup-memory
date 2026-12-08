"""REFERENCE ONLY (not imported by this harness): the LongMemEval adapter exactly as test-1 ran it
(results/longmemeval/test-1), from the archive ref the folder's manifest names. It reads a `build: {kind: memory}`
arm, a build kind of that harness and not of this one, and judges in the run. To rerun test-1 use the
longmemeval-test1 benchmark (evals/benchmarks/longmemeval-test1.yaml) and gpt4o_judge.py; this file shows what ran.

LongMemEval-S: one question, one arm. The answerer reads what the arm's memory gives it, and LongMemEval's
own judge grades the answer.

Everything the benchmark needs is in this repo:
- **The dataset** is LongMemEval's public `longmemeval_s_cleaned.json`, kept in data/longmemeval/ and checked by
  the sha256 the benchmark spec pins (`python3 -m evals.adapters.longmemeval fetch` downloads it).
- **The split** is the earlier internal harness lme.py's: 101 dev and 399 sealed test questions, stratified by type with
  seed 7, and a 30-question pilot from dev. `split` makes it again from the dataset; the ids are committed in
  data/longmemeval/{pilot,dev,test}.txt.
- **The answerer and prompt** are lme.py's: the arm's memory, dated, then the question; temperature 0, at most
  600 tokens out.
- **The judge** is LongMemEval's (judge.py, copied from its evaluate_qa.py) with gpt-4o-2024-08-06.

How each arm's memory reaches the answerer (the arm's `kind`):
- `none`: every session of the question's history, in date order (lme.py `full`).
- `retrieval`: memstore's passage search over the question's sessions, no facts. The top sessions, each as the
  window centred on where the search matched it (`/query` find passages; the hit's snippet located in the session).
- `goal_blind`, `goal_specific`: memstore's fact search over the question's scope, at the arm's snapshot. The top
  facts in date order, then the best-matching window of the sessions behind the best-ranked facts, up to three
  (`/search` with `snippet_chars`). The goal-blind arm reads main, the goal arm its goal's branch.

Memory arms read a memory build (`python -m evals build longmemeval`): one workspace, one team scope per question,
so retrieval only ever sees that question's sessions. The adapter serves it with `memstore serve --workspaces`
(MEMSTORE_BIN, and the catalog the MEMSTORE_* environment names), or reads MEMSTORE_URL when that is set.
The answerer and judge run on OpenRouter: LLM_API_KEY, else OPENROUTER_API_KEY, else the file OPENROUTER_KEY_FILE names.
"""
import atexit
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
import urllib.request
from datetime import datetime, timezone

from evals import results as R
from evals import specs
from evals.adapters import Adapter, InfraError
from evals.adapters.longmemeval.judge import get_anscheck_prompt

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
    os.makedirs(out, exist_ok=True)
    ids = [i for s in split_names for i in read_ids(s)]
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


def read_ids(name):
    with open(os.path.join(DATA, f"{name}.txt")) as f:
        return [line.strip() for line in f if line.strip()]


# --- models ----------------------------------------------------------------------------------------------


def _key():
    k = os.environ.get("LLM_API_KEY") or os.environ.get("OPENROUTER_API_KEY")
    if k:
        return k.strip()
    p = os.path.expanduser(os.environ.get("OPENROUTER_KEY_FILE", "~/.config/openrouter/key"))
    if os.path.exists(p):
        with open(p) as f:
            return f.read().strip()
    raise SystemExit("no OpenRouter key: set LLM_API_KEY or OPENROUTER_API_KEY")


def chat(model, prompt, max_tokens, temperature=0):
    """One chat call on OpenRouter, as lme.py makes it: retried with backoff, an empty reply counts as a failure.
    Returns the text and its usage (tokens and OpenRouter's billed cost)."""
    body = json.dumps({"model": model, "max_tokens": max_tokens, "temperature": temperature,
                       "messages": [{"role": "user", "content": prompt}], "usage": {"include": True}}).encode()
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
    """A `memstore serve --workspaces` this adapter started (or MEMSTORE_URL), read as the build's workspace."""

    def __init__(self):
        self.url = os.environ.get("MEMSTORE_URL")
        self.proc = None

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

    def post(self, path, row, headers):
        req = urllib.request.Request(f"{self.url}{path}", json.dumps({"data": [[0, *row]]}).encode(),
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


# --- the adapter -----------------------------------------------------------------------------------------


class LongMemEval(Adapter):
    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        self.ms = Memstore()
        self.judge_model = bench["judge"]["model"]

    def memory_arm(self, arm):
        return arm["kind"] != "none"

    def preflight(self, arms, model, customer):
        fetch(self.bench)
        pins = {"dataset": {"path": dataset(self.bench)["path"], "sha256": dataset(self.bench)["sha256"]},
                "answerer": model["llm"], "judge": self.judge_model}
        if any(self.memory_arm(a) for a in arms):
            os.makedirs(self_dir(), exist_ok=True)
            pins["memstore"] = {"url": self.ms.start(), "via": "MEMSTORE_URL" if os.environ.get("MEMSTORE_URL") else
                                "memstore serve --workspaces", "binary": os.environ.get("MEMSTORE_BIN")}
        return pins

    def read(self, arm):
        """Where a memory arm reads: its build's workspace and the snapshot its spec names."""
        b = specs.build(arm)
        if not b.get("pinned") or not isinstance(b.get("detail"), dict):
            raise SystemExit(f"arm {arm['name']}: {b.get('detail')}")
        return b["detail"]

    def context(self, q, arm):
        """What the answerer is shown, and how it was made."""
        serve = arm.get("serve") or {}
        dates = {episode_id(session_body(s)): d for d, s in zip(q["haystack_dates"], q["haystack_sessions"])}
        if arm["kind"] == "none":
            dated = sorted(zip(q["haystack_dates"], q["haystack_sessions"]), key=lambda x: x[0])
            return WHAT["none"], "\n\n".join(f"### Session {d}\n{session_body(s)}" for d, s in dated), {}
        rd = self.read(arm)
        h = {"x-memstore-org": rd["workspace"], "x-memstore-team": team(q["question_id"]),
             "x-memstore-at": rd["snapshot"], "x-memstore-branch": rd["branch"]}
        if arm["kind"] == "retrieval":
            n, chars = serve.get("passages", 12), serve.get("window_chars", 1500)
            r = self.ms.post("/query", [{"find": "passages", "text": q["question"], "limit": n,
                                         "recency": False, "diverse": False}], h)
            if isinstance(r, dict) and r.get("error"):
                raise InfraError(f"passage search: {r['error']}")
            bodies = {episode_id(session_body(x)): session_body(x) for x in q["haystack_sessions"]}
            full = {e[:16]: e for e in dates}
            picked = {}
            for hit in (r or {}).get("results") or []:
                eid = full.get(str(hit.get("id", ""))[:16])
                if eid and eid not in picked:
                    picked[eid] = window_at(bodies[eid], hit.get("snippet") or "", chars)
            ctx = "\n\n".join(f"[{dates[e]}]\n{w}" for e, w in sorted(picked.items(), key=lambda x: dates[x[0]]))
            return WHAT["retrieval"], ctx, {"sessions": len(picked)}
        k, chars, most = serve.get("facts", 40), serve.get("snippet_chars", 1500), serve.get("excerpts", 3)
        hits = self.ms.post("/search", [q["question"], k, None, chars], h)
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
        what = {"none": "the full history", "retrieval": "memstore passages",
                "goal_blind": "memstore facts, no goal", "goal_specific": "memstore facts, with the goal"}[arm["kind"]]
        return f"{task} · {arm['name']}: {what}; answer {model['llm']}, judge {self.judge_model}"

    def run_task(self, task, arm, model, customer, run):
        q = questions()[task]
        t0 = time.time()
        what, ctx, shown = self.context(q, arm)
        retrieve_s = time.time() - t0
        args = model.get("llm_args") or {}
        answer, au = chat(model["llm"], ANSWER_PROMPT.format(today=q["question_date"], what=what, context=ctx,
                                                            question=q["question"]),
                          args.get("max_tokens", 600), args.get("temperature", 0))
        abstention = task.endswith("_abs")
        verdict, ju = chat(self.judge_model, get_anscheck_prompt(q["question_type"], q["question"], q["answer"],
                                                                 answer, abstention=abstention), 10)
        correct = "yes" in verdict.lower()
        trace_dir = os.path.join(self.session_dir, "traces", arm["name"], f"run{run}")
        os.makedirs(trace_dir, exist_ok=True)
        trace = os.path.join(trace_dir, f"{task}.json")
        with open(trace, "w") as f:
            # The full history is the dataset's own text: the trace keeps its size and digest, not a copy.
            json.dump({"question_id": task, "type": q["question_type"], "question": q["question"],
                       "question_date": q["question_date"], "gold": q["answer"], "arm": arm["name"], "shown": shown,
                       "context_chars": len(ctx), "context_sha256": hashlib.sha256(ctx.encode()).hexdigest(),
                       "context": None if arm["kind"] == "none" else ctx, "answer": answer, "verdict": verdict,
                       "correct": correct}, f, indent=1, ensure_ascii=False)
        return {"attrs": {"type": q["question_type"], "abstention": abstention},
                "metrics": {"correct": float(correct), "context_tokens": au["in"]},
                "grader": {"judge": self.judge_model, "prompt": "LongMemEval get_anscheck_prompt", "verdict": verdict.strip()},
                "cost_usd": round(au["cost"] + ju["cost"], 6), "tokens_in": au["in"], "tokens_out": au["out"],
                "steps": 1, "latency_s": round(retrieve_s + au["secs"], 2), "trace": R.rel(trace),
                "setup": {"answerer": model["llm"], "judge": self.judge_model, "serve": arm.get("serve"),
                          "retrieve_s": round(retrieve_s, 3)}}
