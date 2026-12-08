#!/usr/bin/env python3
"""Fold 1's read-only gateway from trial containers to the mem0 store (arm mem0-runs-f1): the openviking-runs arm's
gateway (orca-bench/runs/openviking-runs/kb/kb_proxy_f1.py) with the Mem0 Platform in OpenViking's place, and its
routes, port, request log and output layout unchanged. It searches two collections: the corpus (orca-otel-corpus, the
files of the `openviking` build's archive) and one fold's graded practice runs (orca-runs-<fold>, each run the episode
Opus 5.5 wrote from its record; evals/builds/mem0_ingest.py). mem0 holds each collection's memories under several
user ids (bench-mem0-<collection>-s<NN>), and the build's docs.jsonl.gz names each document's, so a search ORs every
user id of the two collections. A task is served only the runs of the fold that does not hold its day, as memstore's
advice was: kb_proxy_f1.py serves the tasks in orca-bench/runs/ampup-goal-1/split/fold1_score.txt with fold 1's runs,
kb_proxy_f2.py the others with fold 2's. Both collections are fixed in code; paths name their collection.
  GET /search?q=<query>  mem0's 30 best memories over both, as the 10 documents they came from, best first: path,
                         score, and the document's memories as its one-line summary
  GET /read?path=<path>  a document's full text from docs.jsonl.gz, or a folder's contents, within the two collections
Every request is appended to the JSONL log.

It runs on the bench VM (evals/adapters/orca.py starts it) with the standard library alone, and does only what this
file says, so the gateway's sha256 in a run's manifest pins it: the search call and the grouping of memories into
documents are evals/mem0_platform.py's, copied (evals/tests/test_orca_mem0.py checks they agree), and each line is laid
out as OpenViking's gateway lays it out, `(file, score ...)` included: every mem0 hit is a document. The mem0 key is
read from --key-file (shipped to the VM over ssh, root's only: evals/remote.py other_secrets), never from the command
line or the environment.
"""
import argparse
import gzip
import json
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

API = "https://api.mem0.ai"
CORPUS = "orca-otel-corpus"
RUNS = "orca-runs-{fold}"
FOLD = 1   # this gateway serves fold 1's scored tasks with fold 1's runs
POOL = 30          # memories asked for per search (evals/mem0_platform.py POOL): enough for TOP_K distinct documents
THRESHOLD = 0.0    # no score cutoff (evals/mem0_platform.py THRESHOLD): the best TOP_K, as OpenViking's find
TOP_K = 10
SUMMARY_CHARS = 300   # as OpenViking's gateway cuts its abstracts
# One mem0 call: kb_search gives up on a request after 120 s and asks again (curl -m 120 --retry 4), so the gateway
# answers within that or says it failed, which curl retries.
TIMEOUT_S = 30
TRIES = 3
LOCK = threading.Lock()
KEY = None
DOCS = {}    # doc -> text, the two collections' documents only
UIDS = []    # the mem0 user ids that hold the two collections' memories


def collections():
    return [CORPUS, RUNS.format(fold=FOLD)]


def load(path):
    """The two collections' documents from the build's docs.jsonl.gz, and the user ids holding their memories."""
    want = set(collections())
    docs, uids, seen = {}, set(), set()
    with gzip.open(path, "rt") as f:
        for line in f:
            if not line.strip():
                continue
            r = json.loads(line)
            if r["collection"] in want:
                docs[r["doc"]] = r["text"]
                uids.add(r["uid"])
                seen.add(r["collection"])
    if seen != want:
        raise SystemExit(f"{path} holds no documents of {sorted(want - seen)}")
    return docs, sorted(uids)


def configure(docs, key, api=API):
    """The gateway's state: the documents (a docs.jsonl.gz path), the mem0 key and the API's address."""
    global DOCS, UIDS, KEY, API
    DOCS, UIDS = load(docs)
    KEY, API = key, api


def mem0(route, body):
    """One POST to the Mem0 Platform; a rate limit or a server error is asked again (TRIES)."""
    data = json.dumps(body).encode()
    for i in range(TRIES):
        req = urllib.request.Request(API + route, data=data, method="POST",
                                     headers={"Authorization": "Token " + KEY, "Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=TIMEOUT_S) as r:
                raw = r.read()
                return json.loads(raw) if raw else None
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503, 504) and i + 1 < TRIES:
                time.sleep(min(10.0, float(e.headers.get("Retry-After") or 0) or 2 ** i))
                continue
            raise
        except (urllib.error.URLError, TimeoutError, ConnectionError):
            if i + 1 < TRIES:
                time.sleep(2 ** i)
                continue
            raise


def memories(q):
    """mem0's POOL best memories for the query over the two collections' user ids (evals/mem0_platform.py search)."""
    f = {"OR": [{"user_id": u} for u in UIDS]} if len(UIDS) > 1 else {"AND": [{"user_id": UIDS[0]}]}
    r = mem0("/v2/memories/search/", {"query": q, "filters": f, "top_k": POOL, "threshold": THRESHOLD})
    return r.get("results", r) if isinstance(r, dict) else (r or [])


def hits(mems, top_k=TOP_K, chars=SUMMARY_CHARS):
    """mem0's memories, best first, as documents: [(doc, best score, the doc's memories joined)], top_k of them
    (evals/mem0_platform.py hits)."""
    docs, order = {}, []
    for m in mems:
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


def search(q):
    mems = memories(q)
    # a memory names a document of the two collections (their user ids hold nothing else); one that doesn't, couldn't
    # be read, so it isn't shown
    found = hits([m for m in mems if (m.get("metadata") or {}).get("doc") in DOCS])
    lines = [f"{i}. {doc}  (file, score {score:.2f})\n   {text}" for i, (doc, score, text) in enumerate(found, 1)]
    text = "\n".join(lines) if lines else "No results."
    return text + "\n\nRead one with: kb_read <path>\n", len(mems)


def folder(path):
    """A folder's entries, one level down: the documents and folders under it, by their paths."""
    kids = set()
    for d in DOCS:
        if d.startswith(path + "/"):
            head, _, rest = d[len(path) + 1:].partition("/")
            kids.add(f"{path}/{head}" + ("/" if rest else ""))
    return sorted(kids)


def read(path):
    path = path.strip().strip("/")
    if not path or ".." in path.split("/") or "://" in path:
        return "Give a path exactly as kb_search printed it.\n", 0
    if path in DOCS:
        content = DOCS[path]
        return (content if content.endswith("\n") else content + "\n"), 1
    kids = folder(path)
    if kids:
        return f"Folder {path}\n\nContents:\n" + "\n".join(f"  {k}" for k in kids) + "\n", 1
    return f"No such path: {path}\n", 0


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        qs = urllib.parse.parse_qs(u.query)
        t0 = time.time()
        status, n = 200, 0
        try:
            if u.path == "/search":
                text, n = search((qs.get("q") or [""])[0]) if (qs.get("q") or [""])[0].strip() else ("Empty query.\n", 0)
            elif u.path == "/read":
                text, n = read((qs.get("path") or [""])[0])
            else:
                status, text = 404, "Unknown route.\n"
        except Exception as e:  # report, never crash the gateway
            status, text = 502, f"Knowledge base error: {type(e).__name__}\n"
        body = text.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        rec = {"ts": round(t0, 3), "client": self.client_address[0], "route": u.path,
               "q": (qs.get("q") or qs.get("path") or [""])[0], "status": status, "n": n,
               "bytes": len(body), "ms": int((time.time() - t0) * 1000)}
        with LOCK, open(A.log, "a") as f:
            f.write(json.dumps(rec) + "\n")

    def log_message(self, *args):
        pass


class Server(ThreadingHTTPServer):
    request_queue_size = 256
    daemon_threads = True


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=8766)
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--docs", required=True, help="the build's docs.jsonl.gz")
    ap.add_argument("--key-file", required=True, help="a file holding the mem0 key alone")
    ap.add_argument("--api", default=API)
    ap.add_argument("--log", required=True)
    A = ap.parse_args()
    with open(A.key_file) as kf:
        key = kf.read().strip()
    if not key:
        raise SystemExit(f"no mem0 key in {A.key_file}")
    configure(A.docs, key, A.api)
    Server((A.host, A.port), Handler).serve_forever()
