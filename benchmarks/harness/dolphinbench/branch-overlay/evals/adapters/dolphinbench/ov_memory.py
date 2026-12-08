"""DolphinBench's generic-memory arms (`openviking`, `openviking-learned`): OpenViking 0.4.23 over each persona's history.

An arm with `build: {kind: openviking, spec: dolphinbench/openviking}` reads that build's workspace (restored by
`python -m evals build dolphinbench/openviking`), which holds one collection per persona,
viking://resources/dolphinbench-<persona>: the files arm's month files as OpenViking indexed them. For a session:
- one openviking-server over the workspace, shared by every arm that reads the build (OpenViking locks a workspace's
  data folder against a second server), its query embeddings (text-embedding-3-small, as the index was made) through a
  meter to OpenRouter (orca-bench/runs/ampup-goal-1/tools/meter.py; each call's charge in
  <session>/openviking/embedding-usage.jsonl). The key is read from DOLPHINBENCH_OPENROUTER_KEY_FILE
  (~/.config/openrouter/key), else OPENROUTER_API_KEY, and goes only into the server's mode-600 config. `find` calls
  no other model;
- one read-only MCP gateway (JSON-RPC over HTTP) on 127.0.0.1, which the agent reaches at
  /mcp?persona=<persona>&task=<task>&arm=<arm>. The persona fixes the collection, so a run searches its own persona's
  history only; no tool writes. The tools are ORCA's kb_proxy's (orca-bench/runs/openviking-or/kb/kb_proxy.py):
    search_memory {query}  OpenViking `find` in the persona's collection: the top 10 hits, each its path, file or
                           folder, score and a one-line abstract (300 characters)
    read_memory {path}     a found passage's full text, or a folder's overview and contents
  Every call is appended to <session>/openviking/gateway.jsonl (arm, task, tool, arguments, the paths returned).
Ports: the first free ones in DOLPHINBENCH_OV_PORTS (9770-9779 by default) for the server and the meter; the gateway's
is any free port. None is pinned, so a session with these arms can be carried on.

The mem0 baseline (`mem0-runs`, `build: {kind: mem0-platform}`) is served by the same gateway with mem0 behind it
(Mem0Collection): the same documents in the Mem0 Platform (evals/builds/mem0_platform.py), searched with the persona's
mem0 user ids and read from the build's docs.jsonl.gz. Its MCP server keeps the name `openviking`, its tools their
names, descriptions and layout, and its arm openviking-runs' instructions, so the agent gets the same prompt and tool
list in both arms and only the memory behind the tools differs. The key is ~/.config/mem0/key (evals/mem0_platform.py),
read by the gateway in the runner's process; the agent never sees it.
"""
import json
import os
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from evals import results as R

COLLECTION = "viking://resources/dolphinbench-{persona}"
# An arm with `serve.runs` (openviking-runs) also searches the persona's graded practice runs, one document each
# (evals/builds/openviking_runs_ingest.py), together with the history; its paths then name their collection.
RUNS = "viking://resources/dolphinbench-runs-{persona}"
ROOT = "viking://resources"
# The mem0 build's collections: its documents are named by their path under ROOT, so a hit names what OpenViking's did
HISTORY = "dolphinbench-{persona}"
RUNS_NAME = "dolphinbench-runs-{persona}"
MEM0_KIND = "mem0-platform"
TOP_K = 10            # kb_proxy's
ABSTRACT_CHARS = 300  # kb_proxy's
METER = os.path.join(R.ROOT, "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")
TOOLS = {
    "search_memory": {
        "description": ("Search your earlier conversations with {name}: their messages, one markdown file per month, "
                        "each message under its date and id. Returns the best-matching passages and folders, each "
                        "with its path, score and a one-line summary. Read one in full with read_memory."),
        "inputSchema": {"type": "object", "properties": {"query": {"type": "string", "description": "What to look for"}},
                        "required": ["query"]},
    },
    "read_memory": {
        "description": ("Read one passage of your earlier conversations with {name} in full (or a folder's overview "
                        "and contents), by the path search_memory printed."),
        "inputSchema": {"type": "object", "properties": {"path": {"type": "string",
                                                                  "description": "A path exactly as search_memory printed it"}},
                        "required": ["path"]},
    },
}


def openviking_arm(arm):
    return (arm.get("build") or {}).get("kind") == "openviking"


def mem0_arm(arm):
    return (arm.get("build") or {}).get("kind") == MEM0_KIND


def gateway_arm(arm):
    """An arm whose memory is this gateway's: OpenViking's, or mem0's behind the same tools."""
    return openviking_arm(arm) or mem0_arm(arm)


def _ports():
    lo, _, hi = os.environ.get("DOLPHINBENCH_OV_PORTS", "9770-9779").partition("-")
    return range(int(lo), int(hi or lo) + 1)


def _free(taken):
    for p in _ports():
        if p in taken:
            continue
        with socket.socket() as s:
            try:
                s.bind(("127.0.0.1", p))
            except OSError:
                continue
        return p
    raise SystemExit(f"no free port in DOLPHINBENCH_OV_PORTS ({os.environ.get('DOLPHINBENCH_OV_PORTS', '9770-9779')})")


def _key():
    f = os.path.expanduser(os.environ.get("DOLPHINBENCH_OPENROUTER_KEY_FILE", "~/.config/openrouter/key"))
    k = open(f).read().strip() if os.path.exists(f) else os.environ.get("OPENROUTER_API_KEY")
    if not k:
        raise SystemExit("the OpenViking arms embed their queries through OpenRouter: put the key in "
                         f"{f} (DOLPHINBENCH_OPENROUTER_KEY_FILE) or OPENROUTER_API_KEY")
    return k


class Collection:
    """One persona's collection on a running openviking-server: kb_proxy's search and read."""

    def __init__(self, url, persona, runs=False):
        self.url, self.coll = url, COLLECTION.format(persona=persona)
        self.colls = [self.coll] + ([RUNS.format(persona=persona)] if runs else [])
        self.base = ROOT if runs else self.coll

    def _ov(self, method, route, args=None, body=None):
        u = self.url + route + ("?" + urllib.parse.urlencode(args) if args else "")
        req = urllib.request.Request(u, data=json.dumps(body).encode() if body is not None else None, method=method,
                                     headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=120) as r:
            return json.load(r)

    def rel(self, uri):
        if not any(uri.startswith(c + "/") for c in self.colls):
            return None
        return uri[len(self.base) + 1:]

    def search(self, q):
        hits = []
        for c in self.colls:   # the history, and with `runs` the practice runs: merged by OpenViking's score
            res = self._ov("POST", "/api/v1/search/find", body={"query": q, "target_uri": c, "limit": TOP_K * 2})
            hits += (res.get("result") or {}).get("resources") or []
        hits.sort(key=lambda h: -float(h.get("score") or 0))
        lines, paths, outside = [], [], 0
        for h in hits:
            path = self.rel(str(h.get("uri", "")))
            if path is None:   # never expected: find is kept to the collection
                outside += 1
                continue
            kind = "file" if str(h.get("level")) == "2" else "folder"
            for leaf in ("/.abstract.md", "/.overview.md"):   # folder-level hits point at OpenViking's summary files
                if path.endswith(leaf):
                    path, kind = path[: -len(leaf)], "folder"
            if path in paths:
                continue
            paths.append(path)
            abstract = " ".join(str(h.get("abstract") or "").split())
            if len(abstract) > ABSTRACT_CHARS:
                abstract = abstract[:ABSTRACT_CHARS].rstrip() + " ..."
            lines.append(f"{len(lines) + 1}. {path}  ({kind}, score {float(h.get('score') or 0):.2f})\n   {abstract}")
            if len(lines) == TOP_K:
                break
        text = "\n".join(lines) if lines else "No results."
        return text + "\n\nRead one with read_memory and its path.\n", paths, outside

    def read(self, path):
        path = str(path or "").strip()
        if path.startswith(self.base + "/"):   # folder overviews link to full URIs
            path = self.rel(path) or ""
        path = path.strip("/")
        if not path or ".." in path.split("/") or "://" in path:
            return "Give a path exactly as search_memory printed it.\n", []
        uri = f"{self.base}/{path}"
        if self.rel(uri) is None:
            return f"No such path: {path}\n", []
        try:
            stat = self._ov("GET", "/api/v1/fs/stat", {"uri": uri}).get("result") or {}
        except urllib.error.HTTPError:
            return f"No such path: {path}\n", []
        if stat.get("isDir") or stat.get("is_dir") or stat.get("type") == "dir":
            overview = self._ov("GET", "/api/v1/content/overview", {"uri": uri}).get("result") or ""
            items = self._ov("GET", "/api/v1/fs/ls", {"uri": uri}).get("result") or []
            kids = [f"  {self.rel(x.get('uri', '')) or x.get('uri', '')}{'/' if x.get('isDir') or x.get('is_dir') else ''}"
                    for x in items if isinstance(x, dict)]
            return f"Folder {path}\n\n{overview}\n\nContents:\n" + "\n".join(kids) + "\n", [path]
        content = self._ov("GET", "/api/v1/content/read", {"uri": uri}).get("result") or ""
        return (content if content.endswith("\n") else content + "\n"), [path]


class Mem0Collection:
    """One persona's collections in the Mem0 Platform, with Collection's search and read: the same paths, the same
    layout, so the agent's tools answer alike whichever memory is behind them. A search asks mem0 for its POOL best
    memories over every user id of the persona's history (and, with `runs`, its practice runs) and names the TOP_K
    documents they came from, best first by their best memory's score, with the memories as the one-line summary;
    every hit is a document, so a file. A read prints the document's text, which is the piece OpenViking's read gave
    for the history and the run's whole record for a run. `client` is evals.mem0_platform.Mem0 (or a test's fake),
    `docs` the build's evals.mem0_platform.Docs."""

    def __init__(self, client, docs, persona, runs=False):
        self.client, self.docs, self.runs = client, docs, runs
        self.coll = HISTORY.format(persona=persona)
        self.colls = [self.coll] + ([RUNS_NAME.format(persona=persona)] if runs else [])
        self.uids = docs.uids(self.colls)
        # as Collection: with `runs` a path names its collection (relative to ROOT), else it is the history's own
        self.base = "" if runs else self.coll + "/"

    def rel(self, doc):
        return doc[len(self.base):]

    def search(self, q):
        from evals import mem0_platform as M
        inside, outside = [], 0
        for m in self.client.search(q, self.uids, top_k=M.POOL):
            doc = (m.get("metadata") or {}).get("doc")
            if self.docs.collection.get(doc) in self.colls:
                inside.append(m)
            else:   # never expected: the search is kept to the persona's user ids
                outside += 1
        found = M.hits(inside, TOP_K, ABSTRACT_CHARS)
        lines = [f"{i}. {self.rel(doc)}  (file, score {score:.2f})\n   {text}"
                 for i, (doc, score, text) in enumerate(found, 1)]
        text = "\n".join(lines) if lines else "No results."
        return text + "\n\nRead one with read_memory and its path.\n", [self.rel(d) for d, _, _ in found], outside

    def read(self, path):
        path = str(path or "").strip()
        if path.startswith(f"{ROOT}/{self.base}"):   # OpenViking's full URIs, which its folder listings printed
            path = path[len(ROOT) + 1 + len(self.base):]
        path = path.strip("/")
        if not path or ".." in path.split("/") or "://" in path:
            return "Give a path exactly as search_memory printed it.\n", []
        doc = self.base + path
        text = self.docs.read(doc, self.colls)
        if text is not None:
            return (text if text.endswith("\n") else text + "\n"), [path]
        # a folder of the paths search printed (a month, say), as OpenViking listed one; mem0 writes no overview
        pre = doc + "/"
        kids = sorted({d[len(pre):].split("/", 1)[0] + ("/" if "/" in d[len(pre):] else "")
                       for d, c in self.docs.collection.items() if c in self.colls and d.startswith(pre)})
        if not kids:
            return f"No such path: {path}\n", []
        return f"Folder {path}\n\nContents:\n" + "\n".join(f"  {self.rel(pre + k)}" for k in kids) + "\n", [path]


class Memory:
    """The session's generic memory: one OpenViking server (and meter) per OpenViking build, a mem0 build's documents
    and Platform client, and one gateway for every arm."""

    def __init__(self, log_dir, personas):
        self.log_dir, self.personas = log_dir, personas
        self.builds, self.arms, self.lock, self.gateway, self.taken = {}, {}, threading.Lock(), None, set()

    def serve(self, arm):
        """Start (or share) the arm's build's server; returns what the session pins for it (no port)."""
        from evals import builds, workspaces
        from evals.builds import openviking
        ref = arm["build"]["spec"]
        if ref not in self.builds and mem0_arm(arm):
            self.builds[ref] = self._mem0(ref)
        if ref not in self.builds:
            s = builds.spec(ref)
            m = builds.built(s)
            if not m:
                raise SystemExit(f"arm {arm['name']}: {ref} isn't restored here (python -m evals build {ref})")
            ws = openviking.workspace(m, os.path.join(workspaces.WORK, "recorded"))
            os.makedirs(self.log_dir, exist_ok=True)
            mp = _free(self.taken)
            self.taken.add(mp)
            meter = subprocess.Popen([sys.executable, METER, str(mp), os.path.join(self.log_dir, "embedding-usage.jsonl")],
                                     stdout=subprocess.DEVNULL, stderr=open(os.path.join(self.log_dir, "meter.log"), "a"),
                                     start_new_session=True)
            sp = _free(self.taken)
            self.taken.add(sp)
            srv = openviking.Server(s, ws, sp, api_key=_key(), embed_via=f"http://127.0.0.1:{mp}/api/v1")
            import atexit
            atexit.register(lambda: (srv.close(), meter.poll() is None and meter.terminate()))
            want = (s["openviking"].get("collections") or {})
            got = {p: srv.count(COLLECTION.format(persona=p)) for p in self.personas}
            bad = {p: (got[p], want.get(p)) for p in self.personas if want and got[p] != want.get(p)}
            if bad or not all(got.values()):
                srv.close()
                raise SystemExit(f"arm {arm['name']}: {ref}'s collections don't hold what the build says "
                                 f"(entries, expected): {bad or got}")
            self.builds[ref] = {"server": srv, "meter": meter,
                                "pin": {"spec": ref, "build": m["id"], "archive_sha256": s["workspace_archive"]["sha256"],
                                        "openviking": openviking.version(), "collections": got,
                                        "embedding": f"{s['openviking']['embedding']['model']} through OpenRouter, metered"}}
        self.arms[arm["name"]] = ref
        self.runs = getattr(self, "runs", {})
        self.runs[arm["name"]] = bool((arm.get("serve") or {}).get("runs"))
        self._gateway()
        return {**self.builds[ref]["pin"], "tools": list(TOOLS), "top_k": TOP_K, "abstract_chars": ABSTRACT_CHARS}

    def url(self, arm, persona, task):
        if persona not in self.personas:
            raise SystemExit(f"no persona {persona}")
        q = urllib.parse.urlencode({"persona": persona, "task": task, "arm": arm["name"]})
        return f"{self.gateway[1]}/mcp?{q}"

    def collection(self, arm_name, persona):
        b, runs = self.builds[self.arms[arm_name]], getattr(self, "runs", {}).get(arm_name, False)
        if "mem0" in b:
            return Mem0Collection(b["mem0"], b["docs"], persona, runs=runs)
        return Collection(b["server"].url, persona, runs=runs)

    def _mem0(self, ref):
        """A mem0 build: its documents, and the Platform's collections checked against what its ingest exported
        (evals/builds/mem0_platform.py check); what the session pins for it. Its manifest, once recorded, names the
        build; a run without one is unpinned, which the runner allows only when asked."""
        from evals import builds
        from evals import mem0_platform as M
        from evals.builds import mem0_platform as MP
        s = builds.spec(ref)
        m = builds.built(s)
        docs = M.Docs(os.path.join(MP.folder(s), MP.DOCS))
        client = M.Mem0()
        got = MP.check(s, client, docs)
        return {"mem0": client, "docs": docs,
                "pin": {"spec": ref, "build": m["id"] if m else None, "api": M.API, "memories": got["memories"],
                        "memories_by_user_id": got["by_user_id"], "expected": got["expected"],
                        "docs_sha256": got["docs_sha256"], "memories_sha256": got["memories_sha256"],
                        "search": {"memories": M.POOL, "threshold": M.THRESHOLD, "documents": TOP_K}}}

    def _gateway(self):
        if self.gateway:
            return
        os.makedirs(self.log_dir, exist_ok=True)   # a mem0 arm starts no server, which made it before
        mem, log = self, os.path.join(self.log_dir, "gateway.jsonl")
        from evals.adapters.dolphinbench import PERSONAS

        class Handler(BaseHTTPRequestHandler):
            def _send(self, value, code=200):
                b = json.dumps(value).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(b)))
                self.end_headers()
                self.wfile.write(b)

            def do_GET(self):   # no server-to-client stream: the client falls back to POST responses
                self.send_response(405)
                self.end_headers()

            def do_DELETE(self):
                self.send_response(204)
                self.end_headers()

            def do_POST(self):
                u = urllib.parse.urlparse(self.path)
                qs = {k: v[0] for k, v in urllib.parse.parse_qs(u.query).items()}
                persona, arm, task = qs.get("persona"), qs.get("arm"), qs.get("task")
                if u.path != "/mcp" or persona not in mem.personas or arm not in mem.arms:
                    return self._send({"error": "not found"}, 404)
                req = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
                method, rid = req.get("method"), req.get("id")
                if method and method.startswith("notifications/"):
                    self.send_response(202)
                    self.end_headers()
                    return
                if method == "initialize":   # the mem0 arm's too: its agent's client is told the same as OpenViking's
                    ver = (req.get("params") or {}).get("protocolVersion") or "2025-06-18"
                    return self._send({"jsonrpc": "2.0", "id": rid, "result": {
                        "protocolVersion": ver, "capabilities": {"tools": {"listChanged": False}},
                        "serverInfo": {"name": "openviking", "version": "0.4.23"}}})
                if method == "ping":
                    return self._send({"jsonrpc": "2.0", "id": rid, "result": {}})
                name_ = PERSONAS[persona]
                if method == "tools/list":
                    return self._send({"jsonrpc": "2.0", "id": rid, "result": {"tools": [
                        {"name": t, "description": d["description"].format(name=name_), "inputSchema": d["inputSchema"]}
                        for t, d in TOOLS.items()]}})
                if method != "tools/call":
                    return self._send({"jsonrpc": "2.0", "id": rid,
                                       "error": {"code": -32601, "message": "read-only memory"}})
                p = req.get("params") or {}
                tool, args = p.get("name"), p.get("arguments") or {}
                t0, paths, outside, err = time.time(), [], 0, None
                c = mem.collection(arm, persona)
                try:
                    if tool == "search_memory":
                        q = str(args.get("query") or "").strip()
                        text, paths, outside = c.search(q) if q else ("Empty query.\n", [], 0)
                    elif tool == "read_memory":
                        text, paths = c.read(args.get("path"))
                    else:
                        text, err = f"No tool {tool!r}.", "unknown tool"
                except Exception as e:   # reported to the agent, never a crash of the gateway
                    text, err = f"Memory error: {type(e).__name__}", f"{type(e).__name__}: {str(e)[:300]}"
                with mem.lock, open(log, "a") as f:
                    f.write(json.dumps({"ts": round(t0, 3), "arm": arm, "task": task, "persona": persona,
                                        "collection": c.coll, "tool": tool, "args": args, "paths": paths,
                                        "outside_collection": outside, "bytes": len(text.encode()), "error": err,
                                        "ms": int(1000 * (time.time() - t0))}) + "\n")
                self._send({"jsonrpc": "2.0", "id": rid, "result": {
                    "content": [{"type": "text", "text": text}], "isError": bool(err)}})

            def log_message(self, *a):
                pass

        class Server(ThreadingHTTPServer):
            request_queue_size = 256
            daemon_threads = True

        srv = Server(("127.0.0.1", 0), Handler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.gateway = (srv, f"http://127.0.0.1:{srv.server_address[1]}")


def advice(arm, task):
    """The arm's pinned advice for `task` (`advice.path`/<task>.md), or None when it serves none."""
    from evals import specs
    from evals.builds.openviking_learned import NO_ADVICE
    p = os.path.join(specs.path(arm["advice"]["path"]), f"{task}.md")
    if not os.path.exists(p):
        raise SystemExit(f"arm {arm['name']}: no served advice for {task} in {arm['advice']['path']}")
    text = open(p).read().strip()
    return None if text == NO_ADVICE else text
