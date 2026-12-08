#!/usr/bin/env python3
"""CRMArena-Pro's generic memory: the organization's 194 knowledge articles as one OpenViking collection
(evals/builds/crmarena-pro/openviking.yaml says what it holds and pins the archive this makes).

    python3 evals/builds/crmarena-pro/openviking_ingest.py --db <crmarena_b2b.db> --out <dir> \
        --vlm-base http://127.0.0.1:<shim port>/api/v1 [--key-file ~/.config/openrouter/key] [--port 9540] [--meter 9541]

The articles (Knowledge__kav) are the organization's documents: its policies, product and competitor notes. Every other
table is structured data the SQL agent already queries, so the generic memory gets what a company would put in a
knowledge base, as the τ²-bench arm gets the bank's policy documents.

1. Writes each article as `crm-knowledge/<UrlName>.md`: its title, id, summary and full text, as the database holds them.
2. Starts openviking-server 0.4.23 on a new workspace (<out>/ws) on 127.0.0.1:<port>, with Claude Haiku 5.5 summaries
   answered by `claude -p` on the Claude Code subscription (`--vlm-base`: evals/claude_shim.py, which logs each call) and
   text-embedding-3-small embeddings through OpenRouter (through the meter, tools/meter.py, which logs OpenRouter's
   charge), as the other benchmarks' OpenViking arms.
3. `ov add-resource <articles> --to viking://resources/crm-knowledge --include '*.md' --wait`, waits for an empty queue,
   then checks the collection holds one entry per article, and saves OpenViking's model usage (observer/models).
4. Stops the server and archives the workspace as <out>/ws-<sha8>.tar.gz (root `ws/`), the build's archive.
"""
import argparse
import hashlib
import json
import os
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)

from evals.builds import openviking  # noqa: E402

COLLECTION = "viking://resources/crm-knowledge"
EMBED = {"provider": "openai", "model": "openai/text-embedding-3-small", "dimension": 1536}
VLM = "openrouter/anthropic/claude-haiku-5.5"
METER = os.path.join(ROOT, "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def article_text(row):
    aid, title, answer, summary, _ = row
    return f"# {title}\n\nKnowledge article {aid}\n\nSummary: {summary or ''}\n\n{answer or ''}\n"


def write(db, src):
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    rows = con.execute("select Id, Title, FAQ_Answer__c, Summary, UrlName from Knowledge__kav order by Id").fetchall()
    names = {}
    for r in rows:
        name = f"{r[4] or r[0]}.md"
        assert name not in names, f"two articles named {name}"
        names[name] = r[0]
        with open(os.path.join(src, name), "w") as f:
            f.write(article_text(r))
    return names


def get(url, path):
    with urllib.request.urlopen(url + path, timeout=120) as r:
        return json.load(r)


def ls(url, uri):
    r = get(url, f"/api/v1/fs/ls?uri={urllib.request.quote(uri, safe='')}&limit=10000")
    if r.get("has_more"):
        raise SystemExit(f"OpenViking listed only part of {uri}")
    return sorted(e["uri"].rstrip("/").rsplit("/", 1)[-1] for e in r.get("result") or [])


def queue_busy(url):
    """(pending, in progress, errors) of OpenViking's queue TOTAL row, or None when nothing is pending or in progress."""
    table = (get(url, "/api/v1/observer/queue").get("result") or {}).get("status") or ""
    for line in table.splitlines():
        cells = [c.strip() for c in line.strip("|").split("|")]
        if cells and cells[0] == "TOTAL":
            pending, progress, errors = int(cells[1]), int(cells[2]), int(cells[5])
            return (pending, progress, errors) if pending or progress else None
    raise SystemExit(f"no TOTAL row in OpenViking's queue status: {table[:500]}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--vlm-base", required=True, help="the VLM's OpenAI-compatible /api/v1 (evals/claude_shim.py)")
    ap.add_argument("--key-file", default=os.path.expanduser("~/.config/openrouter/key"),
                    help="the OpenRouter key, for embeddings only (else OPENROUTER_API_KEY)")
    ap.add_argument("--port", type=int, default=9540)
    ap.add_argument("--meter", type=int, default=9541)
    a = ap.parse_args()
    key = os.environ.get("OPENROUTER_API_KEY") or (open(a.key_file).read().strip() if os.path.exists(a.key_file) else "")
    if not key:
        raise SystemExit("OpenViking embeds through OpenRouter: set OPENROUTER_API_KEY or --key-file")
    out = os.path.abspath(a.out)
    ws, src = os.path.join(out, "ws"), os.path.join(out, "src", "crm-knowledge")
    if os.path.exists(ws):
        raise SystemExit(f"{ws} exists: an ingest makes a new workspace")
    os.makedirs(src)
    names = write(a.db, src)
    print(f"{len(names)} articles -> {src}", flush=True)
    priv = tempfile.mkdtemp(prefix="crm-ov-")
    usage = os.path.join(out, "embedding-usage.jsonl")
    meter = subprocess.Popen([sys.executable, METER, str(a.meter), usage], stdout=subprocess.DEVNULL,
                             stderr=open(os.path.join(out, "meter.log"), "a"), start_new_session=True)
    conf = {"server": {"host": "127.0.0.1", "port": a.port, "auth_mode": "dev"}, "storage": {"workspace": ws},
            "embedding": {"dense": {**EMBED, "api_base": f"http://127.0.0.1:{a.meter}/api/v1", "api_key": key}},
            "vlm": {"provider": "litellm", "model": VLM, "api_key": "shim", "max_retries": 3, "api_base": a.vlm_base}}
    path = os.path.join(priv, "ov.conf")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.write(fd, json.dumps(conf).encode())
    os.close(fd)
    env = {"HOME": os.environ.get("HOME", "/tmp"), "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LANG": "en_US.UTF-8"}
    log = open(os.path.join(out, "server.log"), "a")
    srv = subprocess.Popen([openviking.server_binary(), "--config", path], stdout=log, stderr=log, env=env,
                           start_new_session=True)
    url = f"http://127.0.0.1:{a.port}"
    try:
        for _ in range(300):
            try:
                urllib.request.urlopen(url + "/health", timeout=2)
                break
            except OSError:
                if srv.poll() is not None:
                    raise SystemExit(f"openviking-server exited: {out}/server.log")
                time.sleep(1)
        os.remove(path)   # the server has read its config (it holds the key)
        cli = os.path.join(priv, "ovcli.conf")
        with open(cli, "w") as f:
            json.dump({"url": url, "timeout": 14400}, f)
        t0 = time.time()
        ov_env = {**env, "OPENVIKING_CLI_CONFIG_FILE": cli}

        def ov(*args):
            r = subprocess.run(["ov", *args], env=ov_env, capture_output=True, text=True)
            with open(os.path.join(out, "ingest.log"), "a") as f:
                f.write(f"$ ov {' '.join(args)} -> {r.returncode}\n{r.stdout}{r.stderr}\n")
            return r

        ov("language", "en")
        r = ov("add-resource", src, "--to", COLLECTION, "--include", "*.md", "--wait", "--timeout", "14400")
        if r.returncode and "Timeout" not in (r.stdout + r.stderr):
            raise SystemExit(f"ov add-resource exited {r.returncode}: {(r.stderr or r.stdout)[-800:]}")
        idle = 0
        while idle < 3:   # `--wait` can return with summaries still queued
            time.sleep(20)
            busy = queue_busy(url)
            idle = 0 if busy else idle + 1
            if time.time() - t0 > 6 * 3600:
                raise SystemExit(f"OpenViking's queue didn't drain in 6 hours: {busy}")
        took = time.time() - t0
        # OpenViking keeps each document as a folder named after it without `.md`, holding the document
        got = {n for n in ls(url, COLLECTION) if not n.startswith(".")}
        want = {n[:-3] for n in names}
        missing, extra = sorted(want - got), sorted(got - want)
        with open(os.path.join(out, "observer-models.json"), "w") as f:
            json.dump(get(url, "/api/v1/observer/models"), f, indent=1)
        if missing or extra:
            raise SystemExit(f"the collection doesn't hold one entry per article: missing {missing[:20]}, extra {extra[:20]}")
    finally:
        srv.terminate()
        try:
            srv.wait(timeout=60)
        except subprocess.TimeoutExpired:
            srv.kill()
        meter.terminate()
        log.close()
        if os.path.exists(path):
            os.remove(path)
    tmp = os.path.join(out, "ws.tar.gz")
    with tarfile.open(tmp, "w:gz") as t:
        t.add(ws, arcname="ws")
    sha = _sha(tmp)
    final = os.path.join(out, f"ws-{sha[:8]}.tar.gz")
    os.rename(tmp, final)
    rows = [json.loads(l) for l in open(usage)] if os.path.exists(usage) else []
    summary = {"articles": len(names), "ingest_s": round(took), "archive": final, "sha256": sha,
               "bytes": os.path.getsize(final), "vlm_via": a.vlm_base,
               "embeddings": {"calls": len(rows), "tokens_in": sum(r.get("in") or 0 for r in rows),
                              "usd": round(sum(r.get("cost") or 0 for r in rows), 4),
                              "failed": sum(r.get("status") != 200 for r in rows)}}
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
