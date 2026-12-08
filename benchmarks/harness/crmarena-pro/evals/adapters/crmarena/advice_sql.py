"""CRMArena-Pro (B2B) answered with read-only SQL over CRMArena's own SQLite, optionally with memstore's
`get_advice`: the two arms of the advice experiment (baseline = SQL, memory arm = SQL + memstore).

    OPENROUTER_API_KEY=... python3 -m evals.adapters.crmarena.advice_sql <eval dir> <crmarena_b2b.db> <out.jsonl> \
        --idx 12,40,... [--advice-url http://127.0.0.1:7821] [--trace trace.jsonl]

One row per question in <out.jsonl>; rerunning skips the questions already there. `ok` is token F1 >= 0.5 against
the gold answer (the rule every CRMArena arm here is scored with); `exact` is CRMArena's own exact match.
"""
import argparse
import json
import os
import re
import sqlite3
import sys
import time
import urllib.error
import urllib.request
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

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
    for attempt in range(tries):
        try:
            with urllib.request.urlopen(req, timeout=300) as r:
                return json.load(r)
        except (ConnectionError, TimeoutError, urllib.error.URLError):
            if attempt == tries - 1:
                raise
            time.sleep(2 * (attempt + 1))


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


def run(task, system, user, tools, model, key, trace):
    msgs = [{"role": "system", "content": system}, {"role": "user", "content": user}]
    usage, calls, t0, final, tool_s = defaultdict(float), 0, time.time(), "", 0.0
    for _ in range(MAX_TURNS):
        r = post(API, {"model": model, "messages": msgs, "tools": tools.specs, "temperature": 0},
                 {"authorization": f"Bearer {key}"})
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
            f.write(json.dumps({"idx": task["idx"], "task": task["task"], "messages": msgs[1:]}) + "\n")
    return final, time.time() - t0, tool_s, calls, dict(usage)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("eval_dir")
    ap.add_argument("db")
    ap.add_argument("out")
    ap.add_argument("--idx", required=True, help="the comma-separated task idx to answer")
    ap.add_argument("--trace", default="")
    ap.add_argument("--advice-url", default="", help="a memstore serve: adds its get_advice tool")
    ap.add_argument("--model", default="anthropic/claude-haiku-5.5")
    ap.add_argument("--today", default="2024-07-05")
    ap.add_argument("--conc", type=int, default=8)
    a = ap.parse_args()
    key = os.environ.get("OPENROUTER_API_KEY") or sys.exit("set OPENROUTER_API_KEY")
    by_idx = {str(t["idx"]): t for t in json.load(open(Path(a.eval_dir) / "tasks_b2b.json"))}
    sample = [by_idx[i] for i in a.idx.split(",")]
    out = Path(a.out)
    done = {json.loads(x)["idx"] for x in out.read_text().splitlines()} if out.exists() else set()
    tools = Sql(a.db)
    system = CONTRACT.replace("{today}", a.today).replace("{schema}", tools.schema) + OUTPUT_RULE
    if a.advice_url:
        tools = Advised(tools, a.advice_url, os.environ.get("MEMSTORE_TOKEN", "local"))
        system += ADVICE_NOTE
    print(f"{len(sample)} questions, {len(done)} done", file=sys.stderr)

    def one(t):
        try:
            final, dt, tool_s, calls, usage = run(t, system, user_prompt(t), tools, a.model, key, a.trace)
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
               "got": last[:200], "gt": t["answer"], "err": err}
        with open(out, "a") as f:
            f.write(json.dumps(row) + "\n")

    with ThreadPoolExecutor(a.conc) as ex:
        list(ex.map(one, [t for t in sample if t["idx"] not in done]))


if __name__ == "__main__":
    main()
