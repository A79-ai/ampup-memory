#!/usr/bin/env python3
"""Fold 2's read-only gateway (generated from kb_proxy.py, which ships nowhere): the gateway from trial containers to OpenViking: the corpus collection of the `openviking` arm
(orca-bench/runs/openviking-or/kb/kb_proxy.py, its output and routes unchanged) together with one fold's graded practice
runs, viking://resources/orca-runs-<fold>, each run one document summarised by Opus 5.5
(evals/builds/openviking_runs_ingest.py). A task is served only the runs of the fold that does not hold its day, as
memstore's advice was: kb_proxy_f1.py serves the tasks in orca-bench/runs/ampup-goal-1/split/fold1_score.txt with
fold 1's runs, kb_proxy_f2.py the others with fold 2's. Both collections are fixed in code; hits are merged by score
and paths name their collection.
  GET /search?q=<query>  OpenViking find over both, top 10 hits: path, file/folder, score, one-line abstract
  GET /read?path=<path>  a file's full text or a folder's overview and contents, within the two collections
Every request is appended to the JSONL log.
"""
import argparse
import json
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

COLLECTION = "viking://resources/orca-otel-corpus"
ROOT = "viking://resources"
RUNS = "viking://resources/orca-runs-{fold}"
FOLD = 2   # this gateway serves fold 2's scored tasks with fold 2's runs
TOP_K = 10
ABSTRACT_CHARS = 300
LOCK = threading.Lock()


def ov(method, route, args=None, body=None):
    url = A.ov + route + ("?" + urllib.parse.urlencode(args) if args else "")
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=120) as r:
        return json.load(r)


def collections():
    return [COLLECTION, RUNS.format(fold=FOLD)]


def rel(uri):
    """Paths are given from viking://resources, so they name their collection (the corpus or the fold's runs)."""
    return uri[len(ROOT) + 1:] if uri.startswith(ROOT + "/") else uri


def search(q):
    hits = []
    for c in collections():   # the corpus and the fold's graded practice runs, merged by OpenViking's score
        res = ov("POST", "/api/v1/search/find", body={"query": q, "target_uri": c, "limit": TOP_K * 2})
        hits += (res.get("result") or {}).get("resources") or []
    hits.sort(key=lambda h: -float(h.get("score") or 0))
    lines, seen = [], set()
    for h in hits:
        path, kind = rel(h.get("uri", "")), "file" if str(h.get("level")) == "2" else "folder"
        for leaf in ("/.abstract.md", "/.overview.md"):  # folder-level hits point at OpenViking's summary files
            if path.endswith(leaf):
                path, kind = path[: -len(leaf)], "folder"
        if path in seen:
            continue
        seen.add(path)
        abstract = " ".join(str(h.get("abstract") or "").split())
        if len(abstract) > ABSTRACT_CHARS:
            abstract = abstract[:ABSTRACT_CHARS].rstrip() + " ..."
        lines.append(f"{len(lines) + 1}. {path}  ({kind}, score {float(h.get('score') or 0):.2f})\n   {abstract}")
        if len(lines) == TOP_K:
            break
    text = "\n".join(lines) if lines else "No results."
    return text + "\n\nRead one with: kb_read <path>\n", len(hits)


def read(path):
    path = path.strip()
    if path.startswith(ROOT + "/"):  # folder overviews link to full URIs
        path = rel(path)
    path = path.strip("/")
    if not path or ".." in path.split("/") or "://" in path:
        return "Give a path exactly as kb_search printed it.\n", 0
    uri = f"{ROOT}/{path}"
    if not any(uri == c or uri.startswith(c + "/") for c in collections()):
        return f"No such path: {path}\n", 0
    try:
        stat = ov("GET", "/api/v1/fs/stat", {"uri": uri}).get("result") or {}
    except urllib.error.HTTPError:
        return f"No such path: {path}\n", 0
    if stat.get("isDir") or stat.get("is_dir") or stat.get("type") == "dir":
        overview = ov("GET", "/api/v1/content/overview", {"uri": uri}).get("result") or ""
        items = ov("GET", "/api/v1/fs/ls", {"uri": uri}).get("result") or []
        kids = [f"  {rel(x.get('uri', ''))}{'/' if x.get('isDir') or x.get('is_dir') else ''}" for x in items
                if isinstance(x, dict)]
        return f"Folder {path}\n\n{overview}\n\nContents:\n" + "\n".join(kids) + "\n", 1
    content = ov("GET", "/api/v1/content/read", {"uri": uri}).get("result") or ""
    return (content if content.endswith("\n") else content + "\n"), 1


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
    ap.add_argument("--ov", default="http://127.0.0.1:1933")
    ap.add_argument("--log", required=True)
    A = ap.parse_args()
    Server((A.host, A.port), Handler).serve_forever()
