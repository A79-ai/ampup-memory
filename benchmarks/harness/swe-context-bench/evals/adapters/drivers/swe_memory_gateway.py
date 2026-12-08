#!/usr/bin/env python3
"""SWE-ContextBench's memory arms for the Codex agent: one read-only MCP gateway per machine, serving every memory arm
of a session, each at its own route with its own bearer token, as the recorded arms' gateways did
(swe-context-bench/scripts/memory_server_v4.py).

    python3 evals/adapters/drivers/swe_memory_gateway.py --bench swe-context-bench --arms memstore,ampup-goal,openviking \
        [--port 9500] [--host 0.0.0.0] [--log <dir>]

It starts each arm's memory itself, on 127.0.0.1, with nothing that calls a model but OpenViking's query embedding:
- a memstore build (`build: {kind: workspace}` of a `store: local` spec): `memstore serve org --local <store>` with
  the serving environment (evals/builds/memstore.py SERVE_ENV: local embeddings, models off), one server per store,
  shared by the arms that read it (memstore and ampup-goal);
- an OpenViking build (`build: {kind: openviking}`): `openviking-server` over the build's workspace, which embeds each
  query through OpenRouter with OPENROUTER_API_KEY (evals/builds/openviking.py).

Routes, per arm (`serve.url` and `serve.preflight_url` in its spec):
  POST /<arm>/mcp    MCP (JSON-RPC over HTTP): initialize, tools/list, tools/call, ping. Bearer `serve.token_file`.
  GET  /<arm>/build  what the adapter's preflight checks: {"build": evals.specs.build(arm)["id"], "read_only": true}
Tools (each call needs the task's id in the X-SCB-Task header, which the adapter sets; the task picks the repository):
  search_memory {query, limit}  the task repository's historical cases best matching the query (5 by default, at
                                most 10): id, title and the matching passage. memstore: passage search kept to the
                                cases `about` the repository; OpenViking: `find` under the repository's folder.
  read_memory {id}              one case of the task's repository in full, by the id search_memory printed.
  get_advice {}                 (an arm with `advice`) the advice routed to this task before the run: the file
                                <advice.path>/<task>.md, as memstore's get_advice printed it.
Nothing writes: no tool records a run, a fact or an answer, and the stores are frozen. Every call is appended to
<log>/gateway-<arm>.jsonl (task, tool, arguments, the case ids returned, bytes, ms).
"""
import argparse
import atexit
import hashlib
import json
import os
import re
import secrets
import signal
import sys
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)

from evals import builds, specs, workspaces  # noqa: E402
from evals.builds import memstore, openviking, sources  # noqa: E402

LIMIT, MAX_LIMIT = 5, 10
SNIPPET = 400
NO_ADVICE = "No advice for this kind of question."
INSTRUCTIONS = ("Read-only memory of past coding tasks in this repository. search_memory finds historical cases; "
                "read_memory reads one in full. Historical summaries are unverified: check them against this checkout.")
TOOLS = {
    "search_memory": {
        "description": ("Search this repository's historical coding cases (past issues, each with the final summary "
                        "of an earlier agent's attempt, unverified). Returns case ids, titles and the matching passage. "
                        "Read a case in full with read_memory."),
        "inputSchema": {"type": "object", "additionalProperties": False, "required": ["query"],
                        "properties": {"query": {"type": "string", "description": "symptom, symbols, error text"},
                                       "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT,
                                                 "description": f"cases to return (default {LIMIT})"}}}},
    "read_memory": {
        "description": "Read one historical case of this repository in full, by the id search_memory printed.",
        "inputSchema": {"type": "object", "additionalProperties": False, "required": ["id"],
                        "properties": {"id": {"type": "string", "description": "a case id, e.g. django__django-11099"}}}},
    "get_advice": {
        "description": ("This organization's advice for this kind of task: the note its memory learned from scored "
                        "past attempts, with the procedures it links. Call it once, before you start."),
        "inputSchema": {"type": "object", "additionalProperties": False, "properties": {}}},
}


def _sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def _one_line(s, n):
    s = " ".join(str(s or "").split())
    return s if len(s) <= n else s[: n - 1].rstrip() + "…"


def title(text):
    """A case's title: the first line of its issue (after the `problem_statement:` the history wrote)."""
    m = re.search(r"problem_statement:\s*(.+)", text)
    return _one_line(m.group(1) if m else text.split("\n", 1)[0], 160)


class Cases:
    """The historical cases a build was made from: id -> (repository entity, text), from the build's own input."""

    def __init__(self, s):
        # a memstore spec's swe-cases load names its `documents`; an OpenViking spec's `sources.cases` its `manifest`
        load = next(l for l in s["loads"] if l["prepare"] == "swe-cases") if s.get("loads") else s["sources"]["cases"]
        rows = sources.swe_cases_rows(load.get("documents") or load["manifest"])
        self.repo = {r["id"]: sources.swe_repo(r["repo"]) for r in rows}
        self.text = {r["id"]: sources.swe_case_text(r) for r in rows}
        self.eid = {i: hashlib.sha256(t.encode()).hexdigest() for i, t in self.text.items()}


class MemstoreBackend:
    """One `serve --local` store; search_memory is passage search kept to the repository's cases."""

    def __init__(self, s, m, ranking, pool, log_dir):
        self.cases = Cases(s)
        store = m["store"]["path"]
        if not os.path.isdir(store):
            raise SystemExit(f"no store at {store}: unpack {m['store']['archive']} there (sha256 {m['store']['sha256']})")
        self.srv = memstore.LocalServer(s, store, "org", memstore._free_port(), "local",
                                        log=os.path.join(log_dir, f"memstore-{m['id']}.log"))
        atexit.register(self.srv.close)
        self.ranking, self.pool = ranking, pool
        self.by_eid = {e: i for i, e in self.cases.eid.items()}

    def search(self, repo, query, limit):
        ask = {"find": "passages", "text": query, "about": [repo], "limit": self.pool, **self.ranking}
        got = self.srv.post("/query", [[0, ask]])[0][1]
        if isinstance(got, dict) and got.get("error"):
            raise RuntimeError(got["error"])
        out, seen = [], set()
        for h in got.get("results") or []:
            cid = str(h.get("source", "")).removeprefix("swe-context:")
            if cid in seen or self.cases.repo.get(cid) != repo:
                continue
            seen.add(cid)
            out.append((cid, h.get("snippet") or ""))
            if len(out) == limit:
                break
        return out

    def read(self, cid):
        body = self.srv.post("/episode", [[0, self.cases.eid[cid], None, 2_000_000]])[0][1]
        return body if isinstance(body, str) else json.dumps(body)


class OpenVikingBackend:
    """One OpenViking workspace; search_memory is `find` under the repository's folder of the collection."""

    def __init__(self, s, m, pool, log_dir):
        self.cases = Cases(s)
        ws = openviking.workspace(m, os.path.join(workspaces.WORK, "recorded"))
        self.srv = openviking.Server(s, ws, memstore._free_port())
        atexit.register(self.srv.close)
        self.coll = s["openviking"]["collection"].rstrip("/")
        self.pool = pool

    def folder(self, repo):
        return f"{self.coll}/{sources.swe_slug(repo)}"

    def search(self, repo, query, limit):
        req = urllib.request.Request(self.srv.url + "/api/v1/search/find", method="POST",
                                     data=json.dumps({"query": query, "target_uri": self.folder(repo),
                                                      "limit": self.pool}).encode(),
                                     headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=120) as r:
            hits = (json.load(r).get("result") or {}).get("resources") or []
        out, seen = [], set()
        prefix = self.folder(repo) + "/"
        for h in hits:
            uri = str(h.get("uri", ""))
            if not uri.startswith(prefix):
                continue
            cid = sources.swe_case_of(uri[len(prefix):].split("/", 1)[0])
            if not cid or cid in seen or self.cases.repo.get(cid) != repo:
                continue
            seen.add(cid)
            out.append((cid, h.get("abstract") or ""))
            if len(out) == limit:
                break
        return out

    def read(self, cid):
        return self.cases.text[cid]   # the text OpenViking ingested, as tau2's OpenViking arm reads documents


class Arm:
    def __init__(self, bench, a, backend, log_dir):
        self.name, self.spec, self.backend = a["name"], a, backend
        self.build = specs.build(a)
        if not self.build["pinned"]:
            raise SystemExit(f"arm {a['name']}: its build isn't pinned: {self.build['detail']}")
        tok = os.path.join(ROOT, a["serve"]["token_file"])
        os.makedirs(os.path.dirname(tok), exist_ok=True)
        if not os.path.exists(tok):
            fd = os.open(tok, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            os.write(fd, secrets.token_urlsafe(32).encode())
            os.close(fd)
        self.token = open(tok).read().strip()
        adv = a.get("advice")
        self.advice = os.path.join(ROOT, adv["path"]) if adv else None
        self.tools = ["search_memory", "read_memory"] + (["get_advice"] if self.advice else [])
        self.log = os.path.join(log_dir, f"gateway-{a['name']}.jsonl")
        self.lock = threading.Lock()

    def state(self):
        return {"build": self.build["id"], "read_only": True, "arm": self.name, "tools": self.tools,
                "backend": type(self.backend).__name__, "cases": len(self.backend.cases.text),
                "gateway_sha256": _sha(os.path.abspath(__file__))}

    def call(self, task, repo, name, args):
        if name == "search_memory":
            q = str(args.get("query") or "").strip()
            if not q:
                return "Give a query: the symptom, symbols or error text.", []
            n = max(1, min(int(args.get("limit") or LIMIT), MAX_LIMIT))
            hits = self.backend.search(repo, q, n)
            if not hits:
                return "No historical case of this repository matches.", []
            lines = [f"{i}. {cid}: {title(self.backend.cases.text[cid])}\n   {_one_line(snip, SNIPPET)}"
                     for i, (cid, snip) in enumerate(hits, 1)]
            return "\n".join(lines) + '\n\nRead one in full with read_memory {"id": "<case id>"}.', [c for c, _ in hits]
        if name == "read_memory":
            cid = str(args.get("id") or "").strip().removeprefix("swe-context:")
            if self.backend.cases.repo.get(cid) != repo:
                return f"No case {cid!r} in this repository's memory: give an id exactly as search_memory printed it.", []
            return self.backend.read(cid), [cid]
        if name == "get_advice":
            p = os.path.join(self.advice, f"{task}.md")
            return (open(p).read() if os.path.exists(p) else NO_ADVICE), []
        raise KeyError(name)


def serve(arms, tasks, host, port):
    class Handler(BaseHTTPRequestHandler):
        def _send(self, value, code=200):
            b = json.dumps(value).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def _arm(self, suffix):
            parts = urllib.parse.urlparse(self.path).path.strip("/").split("/")
            arm = arms.get(parts[0]) if len(parts) == 2 and parts[1] == suffix else None
            if not arm:
                self._send({"error": "not found"}, 404)
                return None
            if self.headers.get("Authorization") != "Bearer " + arm.token:
                self._send({"error": "unauthorized"}, 401)
                return None
            return arm

        def do_GET(self):
            arm = self._arm("build")
            if arm:
                self._send(arm.state())

        def do_POST(self):
            arm = self._arm("mcp")
            if not arm:
                return
            req = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            method, rid = req.get("method"), req.get("id")
            if method and method.startswith("notifications/"):
                self.send_response(202)
                self.end_headers()
                return
            if method == "initialize":
                ver = (req.get("params") or {}).get("protocolVersion") or "2025-06-18"
                return self._send({"jsonrpc": "2.0", "id": rid, "result": {
                    "protocolVersion": ver, "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": "memory", "version": "1"}, "instructions": INSTRUCTIONS}})
            if method == "ping":
                return self._send({"jsonrpc": "2.0", "id": rid, "result": {}})
            if method == "tools/list":
                return self._send({"jsonrpc": "2.0", "id": rid, "result": {
                    "tools": [{"name": t, **TOOLS[t]} for t in arm.tools]}})
            if method != "tools/call":
                return self._send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "read-only memory"}})
            p = req.get("params") or {}
            name, args = p.get("name"), p.get("arguments") or {}
            task = self.headers.get("X-SCB-Task")
            t0, ids, err = time.time(), [], None
            if task not in tasks:
                text, err = "This memory needs the task's id (X-SCB-Task).", "no task"
            elif name not in arm.tools:
                text, err = f"No tool {name!r} in this arm.", "unknown tool"
            else:
                try:
                    text, ids = arm.call(task, tasks[task], name, args)
                except Exception as e:   # reported to the agent, never a crash of the gateway
                    text, err = f"Memory error: {type(e).__name__}", f"{type(e).__name__}: {str(e)[:300]}"
            with arm.lock, open(arm.log, "a") as f:
                f.write(json.dumps({"ts": round(t0, 3), "task": task, "tool": name, "args": args, "ids": ids,
                                    "bytes": len(text.encode()), "error": err,
                                    "ms": int(1000 * (time.time() - t0))}) + "\n")
            self._send({"jsonrpc": "2.0", "id": rid, "result": {
                "content": [{"type": "text", "text": text}], "isError": bool(err)}})

        def log_message(self, *a):
            pass

    class Server(ThreadingHTTPServer):
        request_queue_size = 256
        daemon_threads = True

    Server((host, port), Handler).serve_forever()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bench", required=True, help="swe-context-bench or swe-context-bench-full")
    ap.add_argument("--arms", required=True, help="the memory arms to serve, comma-separated")
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--port", type=int, default=9500)
    ap.add_argument("--log", default=os.path.join(ROOT, "swe-context-bench", ".cache", "gateway-logs"))
    a = ap.parse_args()
    # SIGTERM ends the gateway through sys.exit, so atexit stops the memory servers it started
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    os.makedirs(a.log, exist_ok=True)
    bench = specs.benchmark(a.bench)
    data = os.path.join(ROOT, bench.get("harness", {}).get("data_dir", "swe-context-bench/data"), "tasks.jsonl")
    tasks = {t["instance_id"]: sources.swe_repo(t["repo"]) for t in map(json.loads, open(data))}
    backends, arms = {}, {}
    for name in a.arms.split(","):
        arm = specs.arm(bench, name)
        b = arm.get("build") or {}
        s = builds.spec(b["spec"])
        m = builds.built(s)
        if not m:
            raise SystemExit(f"arm {name}: {s['ref']} build {builds.build_id(s)} isn't made here "
                             f"(python -m evals build {s['ref']})")
        sv = arm.get("serve") or {}
        key = m["id"]
        if key not in backends:
            if b.get("kind") == "openviking":
                backends[key] = OpenVikingBackend(s, m, (sv.get("search") or {}).get("pool", 20), a.log)
            elif b.get("kind") == "workspace" and memstore.local(s):
                backends[key] = MemstoreBackend(s, m, sv.get("ranking") or {}, (sv.get("search") or {}).get("pool", 20),
                                                a.log)
            else:
                raise SystemExit(f"arm {name}: a {b.get('kind')} build isn't served by this gateway")
        arms[name] = Arm(bench, arm, backends[key], a.log)
        print(f"{name}: {arms[name].build['id']} at http://{a.host}:{a.port}/{name}/mcp ({', '.join(arms[name].tools)})",
              flush=True)
    serve(arms, tasks, a.host, a.port)


if __name__ == "__main__":
    main()
