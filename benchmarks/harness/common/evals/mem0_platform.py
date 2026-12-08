"""The mem0 baseline's store: the Mem0 Platform (api.mem0.ai, hosted), reached with the standard library alone, so a
benchmark's gateway can use it wherever it runs (a bench VM included).

The generic-memory arms (OpenViking's `openviking-runs`) index the benchmark's sources and its graded practice runs,
and the agent searches them and reads what a hit points at. The mem0 arms do the same with mem0 in OpenViking's
place: every document goes into mem0 with `infer=True`, so mem0's own extraction turns it into memories, each
carrying the document it came from (`metadata.doc`); a search asks mem0 for its best memories and names the
documents they came from, best first, with the memories as each hit's summary; reading a hit gives the document's
own text, as OpenViking's read does. The practice runs go in as episodes Claude Opus 5.5 wrote from each run's record
(evals/builds/mem0_ingest.py), as OpenViking's index of them was summarised by Opus.

Each collection is spread over several mem0 user ids, `<MEM0_USER_PREFIX><collection>-s<k>`, each holding about SHARD
consecutive inputs (documents, or parts of a long one, in path order): the Platform processes one user id's adds one
at a time (each 15-130 s; measured 2026-11-06), so one user id per collection would take a day to fill. mem0 compares
a new document's memories only with those already in its user id, so it merges within a shard, as the τ² mem0 arm's
16 shards did. A task is searched over every shard of the collections its arm may see (a fold's runs, a persona's
history), as OpenViking's collections were; each document row in the build's docs.jsonl.gz names its user id.
"""
import gzip
import json
import os
import time
import urllib.error
import urllib.request

API = "https://api.mem0.ai"
# The Platform key: MEM0_API_KEY, else the file MEM0_KEY_FILE names (default ~/.config/mem0/key)
KEY_FILE = os.path.expanduser(os.environ.get("MEM0_KEY_FILE", "~/.config/mem0/key"))
# Every user id this harness makes starts with this, so a run's memories are easy to find and delete in your account
PREFIX = os.environ.get("MEM0_USER_PREFIX", "bench-mem0-")
POOL = 30          # memories asked for per search (the τ² mem0 arm's): enough for TOP_K distinct documents
THRESHOLD = 0.0    # no score cutoff (the Platform's default drops weak hits): the best TOP_K, as OpenViking's find
TOP_K = 10         # documents a search names, as OpenViking's gateways
SUMMARY_CHARS = 300


SHARD = 20         # inputs per user id


def user_id(collection, shard):
    return f"{PREFIX}{collection}-s{shard:02d}"


class Mem0:
    def __init__(self, key=None, key_file=KEY_FILE, timeout=120):
        self.key = key or os.environ.get("MEM0_API_KEY") or open(key_file).read().strip()
        self.timeout = timeout

    def call(self, method, path, body=None, tries=12):
        data = json.dumps(body).encode() if body is not None else None
        for i in range(tries):
            req = urllib.request.Request(API + path, data=data, method=method,
                                         headers={"Authorization": "Token " + self.key,
                                                  "Content-Type": "application/json"})
            try:
                with urllib.request.urlopen(req, timeout=self.timeout) as r:
                    raw = r.read()
                    return json.loads(raw) if raw else None
            except urllib.error.HTTPError as e:
                msg = e.read().decode(errors="replace")[:500]
                if e.code in (429, 500, 502, 503, 504) and i + 1 < tries:   # the Platform rate-limits bursts
                    time.sleep(float(e.headers.get("Retry-After") or 0) or min(120, 5 * 2 ** i))
                    continue
                raise RuntimeError(f"mem0 {method} {path}: HTTP {e.code}: {msg}") from None
            except (urllib.error.URLError, TimeoutError, ConnectionError):
                if i + 1 < tries:
                    time.sleep(2 ** i)
                    continue
                raise

    def add(self, text, uid, metadata):
        """Queue one document (or part) for mem0's extraction; its event id."""
        r = self.call("POST", "/v1/memories/", {"messages": [{"role": "user", "content": text}], "user_id": uid,
                                                "metadata": metadata, "infer": True, "version": "v2"})
        ev = (r or [{}])[0].get("event_id")
        if not ev:
            raise RuntimeError(f"mem0 add queued no event: {json.dumps(r)[:300]}")
        return ev

    def event(self, ev):
        return self.call("GET", f"/v1/event/{ev}/")

    def search(self, query, uids, top_k=POOL):
        f = {"user_id": uids[0]} if len(uids) == 1 else {"OR": [{"user_id": u} for u in uids]}
        r = self.call("POST", "/v2/memories/search/", {"query": query, "filters": f if "OR" in f else {"AND": [f]},
                                                       "top_k": top_k, "threshold": THRESHOLD})
        return r.get("results", r) if isinstance(r, dict) else (r or [])

    def memories(self, uid, page_size=100):
        """Every memory of one user id."""
        out, page = [], 1
        while True:
            r = self.call("POST", f"/v2/memories/?page={page}&page_size={page_size}",
                          {"filters": {"AND": [{"user_id": uid}]}})
            rows = r.get("results", []) if isinstance(r, dict) else (r or [])
            out += rows
            if not rows or (isinstance(r, dict) and not r.get("next")) or (isinstance(r, list) and len(rows) < page_size):
                return out
            page += 1

    def delete_user(self, uid):
        return self.call("DELETE", f"/v1/memories/?user_id={uid}")


def hits(memories, top_k=TOP_K, chars=SUMMARY_CHARS):
    """mem0's memories, best first, as documents: [(doc, best score, the doc's memories joined)], top_k of them."""
    docs, order = {}, []
    for m in memories:
        doc = (m.get("metadata") or {}).get("doc")
        if not doc:
            continue
        if doc not in docs:
            docs[doc] = {"score": float(m.get("score") or 0), "text": []}
            order.append(doc)
        docs[doc]["text"].append(" ".join(str(m.get("memory") or "").split()))
    out = []
    for doc in sorted(order, key=lambda d: -docs[d]["score"])[:top_k]:
        t = " / ".join(docs[doc]["text"])
        out.append((doc, docs[doc]["score"], t if len(t) <= chars else t[:chars].rstrip() + " ..."))
    return out


def render(found, read_hint="Read one with: kb_read <path>"):
    """A search's text, laid out as OpenViking's gateways lay theirs out (path, score, a one-line summary)."""
    lines = [f"{i}. {doc}  (score {score:.2f})\n   {text}" for i, (doc, score, text) in enumerate(found, 1)]
    return ("\n".join(lines) if lines else "No results.") + (f"\n\n{read_hint}\n" if read_hint else "\n")


class Docs:
    """The documents the store was built from ({doc: text}), for reading a hit: docs.jsonl.gz from the build."""

    def __init__(self, path):
        op = gzip.open if path.endswith(".gz") else open
        with op(path, "rt") as f:
            rows = [json.loads(l) for l in f if l.strip()]
        self.text = {r["doc"]: r["text"] for r in rows}
        self.collection = {r["doc"]: r["collection"] for r in rows}
        self.uid = {r["doc"]: r["uid"] for r in rows}

    def uids(self, collections):
        """The mem0 user ids holding these collections' memories: what a search over them filters on."""
        return sorted({u for d, u in self.uid.items() if self.collection[d] in collections})

    def read(self, doc, collections=None):
        doc = doc.strip().strip("/")
        if doc not in self.text or (collections and self.collection[doc] not in collections):
            return None
        return self.text[doc]
