#!/usr/bin/env python3
"""Extract memstore facts from the ORCA corpus with a code-aware variant of memstore's ingest prompt.

memstore's production extraction (deploy/gcp/ingest.sh) asks Gemini for {kind, feature, value, quote} rows and keeps a
row only if its quote occurs verbatim in the text. This keeps that shape, the model (gemini-2.5-flash) and the
grounding filter, and swaps the kinds for ones that fit source code, configuration and docs. It sees only the corpus
(kb/build_corpus.py output); nothing from the benchmark tasks.

Writes <out>/episodes.jsonl (one episode per corpus file) and <out>/facts.jsonl in memstore's load format, plus
<out>/extract_log.jsonl (per call: file, chunk, rows kept and dropped, tokens).

    OPENROUTER_API_KEY=... python extract_facts.py <corpus dir> <out dir> [--workers 8] [--only N]
"""
import argparse
import concurrent.futures as cf
import hashlib
import json
import os
import re
import sys
import threading
import time
import urllib.request
import uuid

MODEL = "google/gemini-2.5-flash"
OCCURRED_AT = 1776902400000000  # 2026-04-23 00:00 UTC, the snapshot's date; every file is one version
ACL = ["group:bench"]
CHUNK = 30000  # bytes per call; longer files are split at line boundaries
KINDS = ("how_it_works", "dependency", "config", "feature_flag", "telemetry", "failure_mode", "how_to_enable")

PROMPT = """Extract durable facts an engineer would need to understand, operate and debug this system from this file of its source code, configuration or documentation.

Kinds:
- how_it_works: what a component does, or how a request flows through it
- dependency: a component calls, reads from or writes to another (service, queue, database, address, protocol)
- config: a setting, environment variable, port, limit or default, with its value
- feature_flag: a feature flag's name, what it changes when on, and where it is read
- telemetry: a metric, span, span attribute, event or log message a component emits (the exact name)
- failure_mode: an error path: what fails, what the code does then (error, retry, timeout, fallback), what is logged
- how_to_enable: how to turn something on or configure it (the exact flag, setting or command)

Rules:
- Only facts the text states outright. No guesses.
- Keep identifiers exact: metric, span, attribute, flag, service, environment variable and port names as written.
- value = one self-contained sentence stating the fact: what the component does or has, with the exact names and values. Never just a bare name.
- quote = an exact, verbatim span of the text (under 300 chars) supporting the fact.
- feature = the short name of the component the fact is about, as the code names it (for example checkout, payment, ad, frontend-proxy, otel-collector, kafka).
- Skip license headers, generated code and build tooling that doesn't affect how the system runs.

Reply with JSON only: {"rows": [{"kind": str, "feature": str, "value": str, "quote": str}]}. Return {"rows": []} when there is nothing.

File: %s

Text:
%s"""

LOCK = threading.Lock()
ROW = re.compile(r'"kind":\s*"(.*?)",\s*"feature":\s*"(.*?)",\s*"value":\s*"(.*?)",\s*"quote":\s*"(.*?)"\s*\}', re.S)


def norm(s):
    return re.sub(r"[^a-z0-9]+", " ", s.lower()).strip()


def chunks(text):
    if len(text.encode()) <= CHUNK:
        return [text]
    out, cur, size = [], [], 0
    for line in text.splitlines(keepends=True):
        b = len(line.encode())
        if cur and size + b > CHUNK:
            out.append("".join(cur)); cur, size = [], 0
        cur.append(line); size += b
    if cur:
        out.append("".join(cur))
    return out


def call(path, text, key):
    body = json.dumps({"model": MODEL, "temperature": 0, "response_format": {"type": "json_object"},
                       "messages": [{"role": "user", "content": PROMPT % (path, text)}]}).encode()
    for attempt in range(5):
        try:
            req = urllib.request.Request("https://openrouter.ai/api/v1/chat/completions", data=body, headers={
                "Authorization": f"Bearer {key}", "Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=300) as r:
                d = json.load(r)
            return d["choices"][0]["message"]["content"], d.get("usage") or {}
        except Exception as e:  # rate limits and transient errors
            if attempt == 4:
                raise
            time.sleep(5 * 2 ** attempt)


def extract(path, text, key):
    rows, log = [], []
    ntext = norm(text)
    for i, part in enumerate(chunks(text)):
        for attempt in range(4):  # an empty or unparsable reply is retried; {"rows": []} is a real answer
            reply, usage = call(path, part, key)
            m = re.search(r"(?s)\{.*\}", reply or "")
            try:
                got = json.loads(m.group(0)).get("rows")
            except (AttributeError, json.JSONDecodeError):
                got = None
            if isinstance(got, list):
                break
        if got is None:  # code quotes left unescaped inside "quote" break JSON; read the rows field by field
            got = [{"kind": k, "feature": f, "value": v, "quote": q.replace('\\"', '"')}
                   for k, f, v, q in ROW.findall(reply or "")]
        kept = dropped = 0
        for r in got:
            kind, feature = str(r.get("kind", "")).strip(), str(r.get("feature", "")).strip().lower()
            value, quote = str(r.get("value", "")).strip(), str(r.get("quote", "")).strip()
            q = norm(quote)
            # memstore's grounding rule: a real quote (12+ normalised chars) that occurs in the text
            if kind in KINDS and feature and value and len(q) >= 12 and q in ntext:
                rows.append({"kind": kind, "feature": feature, "value": value, "quote": quote}); kept += 1
            else:
                dropped += 1
        log.append({"file": path, "chunk": i, "kept": kept, "dropped": dropped, "attempts": attempt + 1,
                    "prompt_tokens": usage.get("prompt_tokens"), "completion_tokens": usage.get("completion_tokens")})
    return rows, log


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("corpus")
    ap.add_argument("out")
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--only", type=int)
    a = ap.parse_args()
    key = os.environ["OPENROUTER_API_KEY"]
    files = sorted(os.path.relpath(os.path.join(r, f), a.corpus) for r, _, fs in os.walk(a.corpus) for f in fs)
    if a.only:
        files = files[: a.only]
    os.makedirs(a.out, exist_ok=True)
    eps, seen = [], {}
    for p in files:
        body = open(os.path.join(a.corpus, p), encoding="utf-8").read()
        eid = hashlib.sha256(body.encode()).hexdigest()
        if eid in seen:  # identical file bodies are one episode (content address)
            continue
        seen[eid] = p
        eps.append({"episode_id": eid, "source": f"file:{p}", "occurred_at": OCCURRED_AT, "scope": "org",
                    "acl": ACL, "body": body})
    with open(f"{a.out}/episodes.jsonl", "w") as f:
        for e in eps:
            f.write(json.dumps(e) + "\n")
    facts_f = open(f"{a.out}/facts.jsonl", "w"); log_f = open(f"{a.out}/extract_log.jsonl", "w")
    n, ids = 0, set()

    def one(e):
        return e, extract(e["source"][5:], e["body"], key)

    with cf.ThreadPoolExecutor(a.workers) as ex:
        for e, (rows, log) in ex.map(one, eps):
            with LOCK:
                for r in rows:
                    fid = str(uuid.uuid5(uuid.NAMESPACE_URL, f"{e['episode_id']}|{r['kind']}|{r['feature']}|{r['value']}"))
                    if fid in ids:  # the same row twice in one file
                        continue
                    ids.add(fid)
                    facts_f.write(json.dumps({
                        "fact_id": fid,
                        "scope": "org", "entity": r["feature"], "predicate": r["kind"],
                        "value": f"({r['kind']}) {r['value']}", "valid_from": OCCURRED_AT, "valid_to": None,
                        "source_episodes": [e["episode_id"]], "supersedes": None, "quote": r["quote"]}) + "\n")
                for l in log:
                    log_f.write(json.dumps(l) + "\n")
                n += 1
                print(f"{n}/{len(eps)} {e['source'][5:]}: {len(rows)} facts", file=sys.stderr, flush=True)
    facts_f.close(); log_f.close()


if __name__ == "__main__":
    main()
