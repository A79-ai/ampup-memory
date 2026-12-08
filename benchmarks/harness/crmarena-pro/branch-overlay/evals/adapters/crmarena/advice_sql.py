"""CRMArena-Pro (B2B) answered with read-only SQL over CRMArena's own SQLite, optionally with memstore's
`get_advice`: the two arms of the advice experiment (baseline = SQL, memory arm = SQL + memstore).

    OPENROUTER_API_KEY=... python3 -m evals.adapters.crmarena.advice_sql <eval dir> <crmarena_b2b.db> <out.jsonl> \
        --idx 12,40,... [--advice-url http://127.0.0.1:7821] [--trace trace.jsonl]

`--kb-url` adds generic memory (the generic-memory arm, evals/adapters/crmarena/openviking_arms.py): `kb_search` and
`kb_read` over the knowledge articles in OpenViking. `--mem0-docs` adds the same two tools over the mem0 baseline's
store instead (evals/builds/crmarena-pro/mem0-runs.yaml): the Mem0 Platform, with the build's docs.jsonl.gz for reads.

One row per question in <out.jsonl>; rerunning skips the questions already there. `ok` is token F1 >= 0.5 against
the gold answer (the rule every CRMArena arm here is scored with); `exact` is CRMArena's own exact match. With a
knowledge base, each row and trace line also says which (`kb`: the backend, its collections and, for mem0, the build).
"""
import argparse
import hashlib
import json
import os
import re
import sqlite3
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from evals import mem0_platform

# CRM_API_URL points the agent at another OpenRouter-style endpoint, such as evals/claude_shim.py on the subscription.
API = os.environ.get("CRM_API_URL", "https://openrouter.ai/api/v1/chat/completions")
MAX_TURNS = 30
MAX_TOOL_CHARS = 20_000

CONTRACT = """You are a CRM analyst answering ONE question from the company's CRM database (SQLite), using the sql tool.
Records are Salesforce objects (Account, Case, Lead, Opportunity, Quote, Knowledge__kav, VoiceCallTranscript__c, ...);
the schema is below. Follow the task POLICY exactly. "Today" is the date the policy gives, else {today}.

# Schema
{schema}
"""

OUTPUT_RULE = """
Output rule: your FINAL message must be ONLY the answer - no prose, no explanation, no code
fences. For a list, comma-separate the items in the required order. If the policy says to refuse, or the
request is for confidential/internal/private information, or there is no record that satisfies the
constraints, output exactly: None
"""

KB_NOTE = """
You also have `kb_search` and `kb_read`: a search over the company's knowledge base (its knowledge articles, such as
policies, products and competitors) and a way to read one result in full. Use them when the question or its policy
depends on what an article says.
"""

KB_RUNS_NOTE = """
You also have `kb_search` and `kb_read`: a search over the company's knowledge base (its knowledge articles, such as
policies, products and competitors) and over records of past questions answered on this CRM, each with the queries
run, the answer given and whether it was graded right, and a way to read one result in full. Use them when the
question or its policy depends on what an article says or on how similar questions were answered.
"""

ADVICE_NOTE = """
You also have `get_advice`: memory of what was learned from past questions like this one (how to compute the
answer, pitfalls). Call it once first, with the question and the policy's title; follow the advice it returns
unless the data contradicts it. It may return nothing relevant: then ignore it.
"""


def user_prompt(t):
    md = t.get("metadata") or {}
    user = f"# Question\n{t['query']}\n\n# Policy (follow exactly)\n{md.get('required', '')}"
    if md.get("optional"):
        user += f"\n\n# Domain details\n{md['optional']}"
    return user


def token_f1(got, want):
    norm = lambda x: [w for w in re.sub(r"[^a-z0-9 ]", " ", x.lower()).split() if w not in ("a", "an", "the")]  # noqa: E731
    g, w = norm(got), norm(want)
    common = sum((Counter(g) & Counter(w)).values())
    if not g or not w or not common:
        return 0.0
    p, r = common / len(g), common / len(w)
    return 2 * p * r / (p + r)


def post(url, body, headers, tries=4):
    req = urllib.request.Request(url, json.dumps(body).encode(), {"content-type": "application/json", **headers})
    attempt = 0
    while True:
        try:
            with urllib.request.urlopen(req, timeout=300) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            # evals/claude_shim.py paused at a usage limit: wait as long as it says, without spending an attempt. Its
            # kill switch and breaker answer 429 too, but say "shim stopped", and fail the call as before.
            if e.code == 429 and "paused until" in e.read().decode(errors="replace"):
                time.sleep(min(max(int(e.headers.get("Retry-After") or 60), 5), 900))
                continue
            attempt += 1
            if attempt == tries:
                raise
            time.sleep(2 * attempt)
        except (ConnectionError, TimeoutError, urllib.error.URLError):
            attempt += 1
            if attempt == tries:
                raise
            time.sleep(2 * attempt)


class Sql:
    def __init__(self, db):
        self.db = db
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        tables = [r[0] for r in con.execute("select name from sqlite_master where type='table' order by name")]
        cols = {t: [r[1] for r in con.execute('pragma table_info("%s")' % t)] for t in tables}
        self.schema = "\n".join(f"- {t}({', '.join(cols[t])})" for t in tables)
        self.specs = [{"type": "function", "function": {
            "name": "sql", "description": "Run one read-only SQLite query; returns up to 200 rows as JSON.",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}}]

    def call(self, name, args):
        con = sqlite3.connect(f"file:{self.db}?mode=ro", uri=True)
        cur = con.execute(args["query"])
        cols = [d[0] for d in cur.description or []]
        return json.dumps([dict(zip(cols, r)) for r in cur.fetchmany(200)], default=str)


class Advised:
    """The sql tool plus memstore's own `get_advice` MCP tool, which routes the question to its learned advice."""

    def __init__(self, sql, url, token):
        self.sql, self.url, self.token = sql, url, token
        self.specs = sql.specs + [{"type": "function", "function": {
            "name": "get_advice", "description": "Advice learned from past questions like this one, if memory has any.",
            "parameters": {"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}}}]

    def call(self, name, args):
        if name != "get_advice":
            return self.sql.call(name, args)
        body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "get_advice", "arguments": {"question": args["question"]}}}
        r = post(f"{self.url}/mcp", body, {"authorization": f"Bearer {self.token}"})
        return r["result"]["content"][0]["text"]


# The knowledge base's two tools, as the agent sees them whichever store answers them (OpenViking or mem0).
KB_SPECS = [
    {"type": "function", "function": {
        "name": "kb_search", "description": "Search the company's knowledge base; returns the top 10 hits.",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}},
    {"type": "function", "function": {
        "name": "kb_read", "description": "Read one knowledge-base result in full, by the path kb_search printed.",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}}]
READ_HINT = "Read one with kb_read and its path."


class Knowledge:
    """The sql tool plus generic memory: `kb_search` and `kb_read` over the knowledge articles as one OpenViking
    collection (evals/builds/crmarena-pro/openviking_ingest.py), with the output of ORCA-bench's OpenViking arm
    (orca-bench/runs/openviking-or/kb/kb_proxy.py): the top 10 hits with a path, kind, score and one-line abstract, and
    a file's full text. The collection is fixed in code, so the agent can neither change the index nor search another."""

    COLLECTION, TOP_K, ABSTRACT_CHARS = "viking://resources/crm-knowledge", 10, 300
    ROOT = "viking://resources"

    def __init__(self, sql, url, collections=None):
        """`collections`: more than one (the knowledge articles and the practice runs) are searched together, their hits
        merged by OpenViking's score; paths are then given from viking://resources, so they name their collection."""
        self.sql, self.url = sql, url.rstrip("/")
        self.collections = [f"{self.ROOT}/{c}" for c in collections] if collections else [self.COLLECTION]
        self.base = self.COLLECTION if len(self.collections) == 1 and self.collections[0] == self.COLLECTION else self.ROOT
        self.specs = sql.specs + KB_SPECS
        self.info = {"backend": "openviking", "url": self.url, "collections": [c[len(self.ROOT) + 1:]
                                                                               for c in self.collections]}

    def ov(self, method, route, args=None, body=None):
        url = self.url + route + ("?" + urllib.parse.urlencode(args) if args else "")
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(url, data=data, method=method, headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=120) as r:
            return json.load(r)

    def rel(self, uri):
        return uri[len(self.base) + 1:] if uri.startswith(self.base + "/") else uri

    def search(self, q):
        if not q.strip():
            return "Empty query.\n"
        hits = []
        for c in self.collections:
            res = self.ov("POST", "/api/v1/search/find", body={"query": q, "target_uri": c, "limit": self.TOP_K * 2})
            hits += (res.get("result") or {}).get("resources") or []
        hits.sort(key=lambda h: -float(h.get("score") or 0))
        lines, seen = [], set()
        for h in hits:
            path, kind = self.rel(h.get("uri", "")), "file" if str(h.get("level")) == "2" else "folder"
            for leaf in ("/.abstract.md", "/.overview.md"):   # folder-level hits point at OpenViking's summary files
                if path.endswith(leaf):
                    path, kind = path[: -len(leaf)], "folder"
            if path in seen:
                continue
            seen.add(path)
            abstract = " ".join(str(h.get("abstract") or "").split())
            if len(abstract) > self.ABSTRACT_CHARS:
                abstract = abstract[:self.ABSTRACT_CHARS].rstrip() + " ..."
            lines.append(f"{len(lines) + 1}. {path}  ({kind}, score {float(h.get('score') or 0):.2f})\n   {abstract}")
            if len(lines) == self.TOP_K:
                break
        return ("\n".join(lines) if lines else "No results.") + f"\n\n{READ_HINT}\n"

    def read(self, path):
        path = path.strip()
        if path.startswith(self.base + "/"):
            path = self.rel(path)
        path = path.strip("/")
        if not path or ".." in path.split("/") or "://" in path:
            return "Give a path exactly as kb_search printed it.\n"
        uri = f"{self.base}/{path}"
        if not any(uri == c or uri.startswith(c + "/") for c in self.collections):
            return f"No such path: {path}\n"
        try:
            stat = self.ov("GET", "/api/v1/fs/stat", {"uri": uri}).get("result") or {}
        except urllib.error.HTTPError:
            return f"No such path: {path}\n"
        if stat.get("isDir") or stat.get("is_dir") or stat.get("type") == "dir":
            overview = self.ov("GET", "/api/v1/content/overview", {"uri": uri}).get("result") or ""
            items = self.ov("GET", "/api/v1/fs/ls", {"uri": uri}).get("result") or []
            kids = [f"  {self.rel(x.get('uri', ''))}{'/' if x.get('isDir') or x.get('is_dir') else ''}" for x in items
                    if isinstance(x, dict)]
            return f"Folder {path}\n\n{overview}\n\nContents:\n" + "\n".join(kids) + "\n"
        content = self.ov("GET", "/api/v1/content/read", {"uri": uri}).get("result") or ""
        return content if content.endswith("\n") else content + "\n"

    def call(self, name, args):
        if name == "kb_search":
            return self.search(str(args.get("query") or ""))
        if name == "kb_read":
            return self.read(str(args.get("path") or ""))
        return self.sql.call(name, args)


class Mem0Knowledge:
    """The sql tool plus the mem0 baseline's generic memory: Knowledge's `kb_search` and `kb_read` (the same specs, the
    same output, the same paths) answered by the Mem0 Platform (evals/mem0_platform.py) in OpenViking's place, so the
    two arms differ only in the store. A search asks mem0 for its best memories over every user id (shard) of the
    collections and names the documents they came from, best first, each with its memories as the one-line abstract; a
    read prints the document's own text from the build's docs.jsonl.gz, the text OpenViking's read printed
    (evals/builds/mem0_ingest.py names each document by its OpenViking path: crm-knowledge/<UrlName>/<UrlName>.md,
    crm-runs/<id>)."""

    ARTICLES = "crm-knowledge"

    def __init__(self, sql, docs, collections=None, mem=None):
        """`docs`: the build's docs.jsonl.gz; summary.json beside it, once `mem0_ingest.py export` has written it, is
        what mem0 held when the build was exported. `mem`: the mem0 client (a test's fake)."""
        self.sql, self.docs_path = sql, str(docs)
        self.collections = list(collections) if collections else [self.ARTICLES]
        # As Knowledge: the articles alone are shown from their collection, anything more from the root
        self.prefix = self.ARTICLES + "/" if self.collections == [self.ARTICLES] else ""
        self.docs = mem0_platform.Docs(self.docs_path)
        missing = set(self.collections) - set(self.docs.collection.values())
        if missing:
            raise SystemExit(f"{self.docs_path} holds no documents in {sorted(missing)}")
        self.readable = {d for d, c in self.docs.collection.items() if c in self.collections}
        self.uids = self.docs.uids(self.collections)
        self.mem = mem or mem0_platform.Mem0()
        self.specs = sql.specs + KB_SPECS
        sha = hashlib.sha256(Path(self.docs_path).read_bytes()).hexdigest()
        p = Path(self.docs_path).parent / "summary.json"
        self.summary = json.loads(p.read_text()) if p.exists() else None
        if self.summary and self.summary.get("docs_sha256") not in (None, sha):
            raise SystemExit(f"{self.docs_path} isn't the documents {p} was exported from")
        # summary.json counts memories per user id; a row says each collection's total and how many shards it has
        # (the ids themselves are in docs.jsonl.gz, which docs_sha256 pins)
        counts = (self.summary or {}).get("memories") or {}
        of = {c: self.docs.uids([c]) for c in self.collections}
        self.info = {"backend": "mem0", "collections": self.collections,
                     "shards": {c: len(of[c]) for c in self.collections}, "docs": self.docs_path, "docs_sha256": sha,
                     "memories_sha256": (self.summary or {}).get("memories_sha256"),
                     "memories": {c: sum(counts.get(u) or 0 for u in of[c]) for c in self.collections}
                     if self.summary else None}

    def check(self):
        """The Platform keeps no snapshots, so before a run: every user id still holds as many memories as when the
        build was exported (summary.json). Without summary.json there is nothing to check against, so say so."""
        if not self.summary:
            print(f"no summary.json beside {self.docs_path}: mem0's memories unchecked", file=sys.stderr)
            return
        for uid in self.uids:
            r = self.mem.call("POST", "/v2/memories/?page=1&page_size=1", {"filters": {"AND": [{"user_id": uid}]}})
            have, want = (r or {}).get("count"), self.summary["memories"].get(uid)
            if have != want:
                raise SystemExit(f"mem0 holds {have} memories for {uid}, the build exported {want}")

    def shown(self, doc):
        return doc[len(self.prefix):] if self.prefix and doc.startswith(self.prefix) else doc

    def search(self, q):
        if not q.strip():
            return "Empty query.\n"
        mems = [m for m in self.mem.search(q, self.uids) if (m.get("metadata") or {}).get("doc") in self.readable]
        # Every hit is a document kb_read prints in full, as OpenViking's file hits were
        lines = [f"{i}. {self.shown(doc)}  (file, score {score:.2f})\n   {text}"
                 for i, (doc, score, text) in enumerate(mem0_platform.hits(mems, Knowledge.TOP_K,
                                                                           Knowledge.ABSTRACT_CHARS), 1)]
        return ("\n".join(lines) if lines else "No results.") + f"\n\n{READ_HINT}\n"

    def resolve(self, path):
        """The document a path names: as kb_search printed it, or as the agent may rewrite it after OpenViking's
        paths (with viking://resources/ or its collection in front, or without the collection, a trailing slash, an
        article's folder, a run's file inside its folder, no .md). A folder holding several documents lists them."""
        cands = [path] + [f"{c}/{path}" for c in self.collections if not path.startswith(c + "/")]
        for p in cands:
            for doc in (p, p + ".md", p.rsplit("/", 1)[0] if "/" in p else None):
                if doc in self.readable:
                    return doc, None
            kids = sorted(d for d in self.readable if d.startswith(p + "/"))
            if len(kids) == 1:   # an article's folder in OpenViking holds that article alone
                return kids[0], None
            if kids:
                return None, f"Folder {self.shown(p)}\n\nContents:\n" + "\n".join(f"  {self.shown(d)}" for d in kids) + "\n"
        return None, None

    def read(self, path):
        path = path.strip()
        if path.startswith(Knowledge.ROOT + "/"):
            path = path[len(Knowledge.ROOT) + 1:]
        path = path.strip("/")
        if not path or ".." in path.split("/") or "://" in path:
            return "Give a path exactly as kb_search printed it.\n"
        doc, folder = self.resolve(path)
        if folder:
            return folder
        if not doc:
            return f"No such path: {path}\n"
        content = self.docs.text[doc]
        return content if content.endswith("\n") else content + "\n"

    def call(self, name, args):
        if name == "kb_search":
            return self.search(str(args.get("query") or ""))
        if name == "kb_read":
            return self.read(str(args.get("path") or ""))
        return self.sql.call(name, args)


class Filed:
    """The sql tool plus a `get_advice` that answers from a file written for this one question (`<idx>.md`): advice
    routed ahead of time, delivered through the same tool and the same note to the agent as `Advised`."""

    def __init__(self, sql, path):
        self.sql, self.path = sql, path
        self.specs = Advised(sql, "", "").specs

    def call(self, name, args):
        return self.path.read_text() if name == "get_advice" else self.sql.call(name, args)


def run(task, system, user, tools, model, key, trace, effort=None, tag="", kb=None):
    msgs = [{"role": "system", "content": system}, {"role": "user", "content": user}]
    usage, calls, t0, final, tool_s = defaultdict(float), 0, time.time(), "", 0.0
    extra = {"reasoning_effort": effort} if effort else {}
    for turn in range(MAX_TURNS):
        # x-evals-run: what the call belongs to, which evals/claude_shim.py logs with it
        r = post(API, {"model": model, "messages": msgs, "tools": tools.specs, "temperature": 0, **extra},
                 {"authorization": f"Bearer {key}", "x-evals-run": f"{tag}/{task['idx']}/turn-{turn + 1}"})
        if "error" in r:
            raise RuntimeError(json.dumps(r["error"])[:300])
        u = r.get("usage") or {}
        for k, v in u.items():
            if isinstance(v, (int, float)):
                usage[k] += v
        if u.get("is_byok"):  # a bring-your-own-key call reports cost 0; what the provider charged is upstream
            usage["cost"] += (u.get("cost_details") or {}).get("upstream_inference_cost") or 0
        m = r["choices"][0]["message"]
        msgs.append({k: v for k, v in m.items() if k in ("role", "content", "tool_calls")})
        if not m.get("tool_calls"):
            final = (m.get("content") or "").strip()
            break
        for tc in m["tool_calls"]:
            calls += 1
            t1 = time.time()
            try:
                out = tools.call(tc["function"]["name"], json.loads(tc["function"]["arguments"] or "{}"))
            except Exception as e:  # the model sees its mistake, as an agent would
                out = f"error: {e}"
            tool_s += time.time() - t1
            msgs.append({"role": "tool", "tool_call_id": tc["id"], "content": out[:MAX_TOOL_CHARS]})
    if trace:
        with open(trace, "a") as f:
            f.write(json.dumps({"idx": task["idx"], "task": task["task"], **({"kb": kb} if kb else {}),
                                "messages": msgs[1:]}) + "\n")
    return final, time.time() - t0, tool_s, calls, dict(usage)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("eval_dir")
    ap.add_argument("db")
    ap.add_argument("out")
    ap.add_argument("--idx", required=True, help="the comma-separated task idx to answer")
    ap.add_argument("--trace", default="")
    ap.add_argument("--advice-url", default="", help="a memstore serve: adds its get_advice tool")
    ap.add_argument("--advice-files", default="", help="a folder of <idx>.md: adds get_advice, answered from them")
    ap.add_argument("--kb-url", default="", help="an openviking-server over the knowledge articles: adds kb_search, kb_read")
    ap.add_argument("--mem0-docs", default="",
                    help="the mem0 build's docs.jsonl.gz: adds kb_search, kb_read over the Mem0 Platform instead")
    ap.add_argument("--kb-collections", default="",
                    help="comma-separated collections to search together (crm-knowledge,crm-runs); default the articles")
    ap.add_argument("--model", default="anthropic/claude-haiku-5.5")
    ap.add_argument("--today", default="2024-07-05")
    ap.add_argument("--conc", type=int, default=8)
    ap.add_argument("--effort", default="", help="sent as reasoning_effort (evals/claude_shim.py's --effort)")
    a = ap.parse_args()
    if a.kb_url and a.mem0_docs:
        sys.exit("--kb-url (OpenViking) or --mem0-docs (mem0): one knowledge base")
    key = os.environ.get("OPENROUTER_API_KEY") or sys.exit("set OPENROUTER_API_KEY")
    by_idx = {str(t["idx"]): t for t in json.load(open(Path(a.eval_dir) / "tasks_b2b.json"))}
    sample = [by_idx[i] for i in a.idx.split(",")]
    out = Path(a.out)
    done = {json.loads(x)["idx"] for x in out.read_text().splitlines()} if out.exists() else set()
    tools = Sql(a.db)
    system = CONTRACT.replace("{today}", a.today).replace("{schema}", tools.schema) + OUTPUT_RULE
    kb = None
    if a.kb_url or a.mem0_docs:
        cols = [c for c in a.kb_collections.split(",") if c]
        if a.kb_url:
            tools = Knowledge(tools, a.kb_url, cols or None)
        else:
            tools = Mem0Knowledge(tools, a.mem0_docs, cols or None)
            tools.check()
        kb = tools.info
        system += KB_RUNS_NOTE if len(cols) > 1 else KB_NOTE
    if a.advice_url:
        tools = Advised(tools, a.advice_url, os.environ.get("MEMSTORE_TOKEN", "local"))
    if a.advice_url or a.advice_files:
        system += ADVICE_NOTE
    print(f"{len(sample)} questions, {len(done)} done", file=sys.stderr)

    def one(t):
        task_tools = Filed(tools, Path(a.advice_files) / f"{t['idx']}.md") if a.advice_files else tools
        try:
            final, dt, tool_s, calls, usage = run(t, system, user_prompt(t), task_tools, a.model, key, a.trace,
                                                  a.effort, out.stem, kb)
            err = None
        except Exception as e:
            final, dt, tool_s, calls, usage, err = "", 0.0, 0.0, 0, {}, f"{type(e).__name__}: {e}"[:300]
        last = final.strip().splitlines()[-1] if final.strip() else ""
        gold = " ".join(map(str, t["answer"]))
        f1 = token_f1(last, gold)
        row = {"idx": t["idx"], "task": t["task"], "model": a.model, "ok": f1 >= 0.5,
               "exact": last.strip().lower() == gold.strip().lower(), "f1": round(f1, 3), "latency": round(dt, 1),
               "tool_s": round(tool_s, 2), "tool_calls": calls, "cost": usage.get("cost", 0),
               "prompt_tokens": int(usage.get("prompt_tokens", 0)), "completion_tokens": int(usage.get("completion_tokens", 0)),
               "got": last[:200], "gt": t["answer"], "err": err, **({"kb": kb} if kb else {})}
        with open(out, "a") as f:
            f.write(json.dumps(row) + "\n")

    with ThreadPoolExecutor(a.conc) as ex:
        list(ex.map(one, [t for t in sample if t["idx"] not in done]))


if __name__ == "__main__":
    main()
