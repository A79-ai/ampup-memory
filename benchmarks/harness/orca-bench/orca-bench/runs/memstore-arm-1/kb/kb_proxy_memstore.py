#!/usr/bin/env python3
"""Read-only gateway from trial containers to one memstore scope, behind the same kb_search / kb_read commands as the
OpenViking arm (../openviking-arm-1/kb/kb_proxy.py), so only the memory system changes.

Runs on the VM host next to `memstore serve <scope> <port> bench` (the reader group: any name the store's ACLs grant) (bound to 127.0.0.1). Two routes:
  GET /search?q=<query>  memstore fact search (`/search`) and passage search (`/query` find passages), by mode:
                         raw: the top 6 facts and the top 4 passages; gofe: the top 10 facts; passages: passages
                         only, the 10 best files with one passage each, cut to 272 characters, so an answer is as long
                         as the openviking arm's (../../openviking-or/kb/kb_proxy.py: 10 files, each with an abstract
                         of at most 300 characters; PASSAGE_CHARS says how it was matched). Each hit names the file
                         it comes from.
  GET /read?path=<path>  a source file's text (`/episode`), by the path a hit printed
Every request is appended to the JSONL log.

    python3 kb_proxy_memstore.py --mode raw|gofe|passages --episodes episodes.jsonl --memstore http://127.0.0.1:8090 \
        --port 8767 --log requests.jsonl [--ranking '{"recency": false, "diverse": false}']

--ranking (added for the harness evals, which serve this gateway on their VMs) merges settings into the
passage search, so a later memstore ranks passages as memstore 7101531 did for the recorded run.

passages mode (added 2026-10-21 for the AmpUp arms' search half, orca-bench/runs/ampup-split-1)
leaves raw and gofe as they were: their answers are unchanged, byte for byte.
"""
import argparse
import json
import socketserver
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FACTS = {"raw": 6, "gofe": 10, "passages": 0}
PASSAGES = {"raw": 4, "gofe": 0, "passages": 10}
POOL = {"passages": 20}   # passages asked for, so 10 distinct files remain (the openviking gateway asks for 2 x 10)
CHARS = 300
# passages mode's cap per passage: with it a search's answer is as long as the openviking gateway's. On the 184
# kb_search calls the agents made in the two ORCA minis that ran the openviking arm (2026-10-20-mini-orca-apples,
# -goal), its answers averaged 3,330 bytes; replayed here they average 3,326 (300 characters would give 3,582; raw
# mode gives 2,982). orca-bench/runs/ampup-split-1/measure_budget.py and README.md.
PASSAGE_CHARS = 272
LOCK = threading.Lock()


def ms(route, *args):
    body = json.dumps({"data": [[0, *args]]}).encode()
    req = urllib.request.Request(A.memstore + route, data=body, method="POST", headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=120) as r:
        return json.load(r)["data"][0][1]


def short(s, n=CHARS):
    s = " ".join(str(s or "").split())
    return s if len(s) <= n else s[:n].rstrip() + " ..."


def src_path(eids):
    for e in eids or []:
        s = SOURCE.get(e, "")
        if s.startswith("file:"):
            return s[5:]
    return None


def search(q):
    lines = []
    passages = None
    if PASSAGES[A.mode]:  # run the passage search beside the fact search
        box = {}
        ask = {"find": "passages", "text": q, "limit": POOL.get(A.mode, PASSAGES[A.mode]),
               **json.loads(getattr(A, "ranking", None) or "{}")}
        t = threading.Thread(target=lambda: box.update(r=ms("/query", ask)))
        t.start()
    for h in (ms("/search", q, FACTS[A.mode], None, 0) or [])[: FACTS[A.mode]] if FACTS[A.mode] else []:
        path = src_path(h.get("source_episodes"))
        value = str(h.get("value") or "")
        if value.startswith(f"({h.get('predicate')}) "):  # extracted values repeat their kind
            value = value[len(str(h.get("predicate"))) + 3:]
        line = f"{len(lines) + 1}. [fact] {h.get('entity')} · {h.get('predicate')}: {short(value, 400)}"
        if h.get("quote"):
            line += f"\n   quote: {short(h['quote'], 200)}"
        if path:
            line += f"\n   file: {path}"
        lines.append(line)
    if PASSAGES[A.mode] and A.mode == "passages":  # one passage per file, as the openviking gateway lists files
        t.join()
        seen = set()
        for h in (box.get("r") or {}).get("results") or []:
            src = str(h.get("source", ""))
            path = src[5:] if src.startswith("file:") else src
            if path in seen:
                continue
            seen.add(path)
            lines.append(f"{len(lines) + 1}. {path}\n   {short(h.get('snippet') or h.get('text'), PASSAGE_CHARS)}")
            if len(lines) == PASSAGES[A.mode]:
                break
    elif PASSAGES[A.mode]:
        t.join()
        res = box.get("r") or {}
        for h in (res.get("results") or [])[: PASSAGES[A.mode]]:
            src = str(h.get("source", ""))
            path = src[5:] if src.startswith("file:") else src
            lines.append(f"{len(lines) + 1}. [passage] {path}\n   {short(h.get('snippet') or h.get('text'))}")
    text = "\n".join(lines) if lines else "No results."
    return text + "\n\nRead a file with: kb_read <path>\n", len(lines)


def read(path):
    path = path.strip().strip("/")
    eid = PATH.get(path) or (path if path in SOURCE else None)
    if not eid:
        return "No such file in the memory. Give a path exactly as kb_search printed it.\n", 0
    body = ms("/episode", eid, None, 2_000_000) or ""
    return (body if body.endswith("\n") else body + "\n"), 1


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        qs = urllib.parse.parse_qs(u.query)
        t0, status, n = time.time(), 200, 0
        try:
            if u.path == "/search":
                q = (qs.get("q") or [""])[0]
                text, n = search(q) if q.strip() else ("Empty query.\n", 0)
            elif u.path == "/read":
                text, n = read((qs.get("path") or [""])[0])
            else:
                status, text = 404, "Unknown route.\n"
        except Exception as e:  # report, never crash the gateway
            status, text = 502, f"Memory error: {type(e).__name__}\n"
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
    request_queue_size = 256  # the OpenViking arm's gateway used the default of 5
    daemon_threads = True


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("raw", "gofe", "passages"), required=True)
    ap.add_argument("--episodes", required=True)
    ap.add_argument("--memstore", default="http://127.0.0.1:8090")
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--log", required=True)
    ap.add_argument("--ranking", default="{}", help="JSON merged into the passage search (e.g. recency, diverse)")
    A = ap.parse_args()
    SOURCE, PATH = {}, {}
    for line in open(A.episodes):
        e = json.loads(line)
        SOURCE[e["episode_id"]] = e["source"]
        if e["source"].startswith("file:"):
            PATH[e["source"][5:]] = e["episode_id"]
    Server((A.host, A.port), Handler).serve_forever()
