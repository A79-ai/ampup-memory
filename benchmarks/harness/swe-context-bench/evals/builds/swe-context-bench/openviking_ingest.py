#!/usr/bin/env python3
"""SWE-ContextBench's generic memory: the 1,006 historical cases as one OpenViking collection, ingested through
OpenRouter (evals/builds/swe-context-bench/openviking.yaml says what it holds and pins the archive this makes).

    python3 evals/builds/swe-context-bench/openviking_ingest.py --out <dir> [--every N] [--port 9520] [--meter 9521]

1. Writes each case (evals/builds/sources.swe_case_text, the same text the memstore arms hold) as
   `swe-context-cases/<repo slug>/<case id>.md`, one folder per repository, so a search can be kept to a repository's
   folder; `--every N` takes every Nth case only, for an estimate.
2. Starts openviking-server 0.4.23 on a new workspace (<out>/ws) on 127.0.0.1:<port>: Claude Haiku 5.5 summaries
   (litellm, through tools/meter.py, which logs each call's tokens and OpenRouter's charge) and text-embedding-3-small
   embeddings, both through OpenRouter with OPENROUTER_API_KEY alone.
3. `ov add-resource <cases> --to viking://resources/swe-context-cases --include '*.md' --wait`, then checks every
   repository folder holds one entry per case, and saves OpenViking's model usage (observer/models).
4. Stops the server and archives the workspace as <out>/ws-<sha8>.tar.gz (root `ws/`), the build's archive.
"""
import argparse
import hashlib
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)

from evals.builds import openviking, sources  # noqa: E402

CASES = "results/swe-context-history/full-v5/experiences.jsonl"
COLLECTION = "viking://resources/swe-context-cases"
EMBED = {"provider": "openai", "model": "openai/text-embedding-3-small", "api_base": openviking.OPENROUTER,
         "dimension": 1536}
VLM = "openrouter/anthropic/claude-haiku-5.5"
METER = os.path.join(ROOT, "evals", "advice", "swe-context-bench", "tools", "meter.py")


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write(src, every):
    rows = sources.swe_cases_rows(CASES)[::every]
    for r in rows:
        d = os.path.join(src, sources.swe_slug(r["repo"]))
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, r["id"] + ".md"), "w") as f:
            f.write(sources.swe_case_text(r))
    by = {}
    for r in rows:
        by.setdefault(sources.swe_slug(r["repo"]), set()).add(r["id"])
    return by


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
    ap.add_argument("--out", required=True)
    ap.add_argument("--every", type=int, default=1)
    ap.add_argument("--port", type=int, default=9520)
    ap.add_argument("--meter", type=int, default=9521)
    a = ap.parse_args()
    key = os.environ.get("OPENROUTER_API_KEY")
    if not key:
        raise SystemExit("OpenViking calls OpenRouter: set OPENROUTER_API_KEY")
    out = os.path.abspath(a.out)
    ws, src = os.path.join(out, "ws"), os.path.join(out, "src", "swe-context-cases")
    if os.path.exists(ws):
        raise SystemExit(f"{ws} exists: an ingest makes a new workspace")
    os.makedirs(src)
    by = write(src, a.every)
    print(f"{sum(map(len, by.values()))} cases in {len(by)} repositories -> {src}", flush=True)
    priv = tempfile.mkdtemp(prefix="swe-ov-")
    usage = os.path.join(out, "vlm-usage.jsonl")
    meter = subprocess.Popen([sys.executable, METER, str(a.meter), usage], stdout=subprocess.DEVNULL,
                             stderr=open(os.path.join(out, "meter.log"), "a"), start_new_session=True)
    conf = {"server": {"host": "127.0.0.1", "port": a.port, "auth_mode": "dev"}, "storage": {"workspace": ws},
            "embedding": {"dense": {**EMBED, "api_key": key}},
            "vlm": {"provider": "litellm", "model": VLM, "api_key": key, "max_retries": 3,
                    "api_base": f"http://127.0.0.1:{a.meter}/api/v1"}}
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

        r = ov("add-resource", src, "--to", COLLECTION, "--include", "*.md", "--wait", "--timeout", "14400")
        # The CLI can give up waiting (a request timeout) while the server goes on processing what it accepted; and
        # `--wait` can return with a folder's summary still queued. So the queue must be empty (nothing pending or in
        # progress) three times in a row before the workspace is archived, and then every case must be there.
        if r.returncode and "Timeout" not in (r.stdout + r.stderr):
            raise SystemExit(f"ov add-resource exited {r.returncode}: {(r.stderr or r.stdout)[-800:]}")
        idle = 0
        while idle < 3:
            time.sleep(20)
            busy = queue_busy(url)
            idle = 0 if busy else idle + 1
            if time.time() - t0 > 6 * 3600:
                raise SystemExit(f"OpenViking's queue didn't drain in 6 hours: {busy}")
        took = time.time() - t0
        got = {slug: ls(url, f"{COLLECTION}/{slug}") for slug in ls(url, COLLECTION) if not slug.startswith(".")}
        bad = {s: (sorted(by.get(s, set()) - {sources.swe_case_of(n) for n in got.get(s, [])}),
                   sorted({sources.swe_case_of(n) for n in got.get(s, [])} - by.get(s, set()) - {None}))
               for s in set(by) | set(got)}
        bad = {s: v for s, v in bad.items() if v[0] or v[1]}
        models = get(url, "/api/v1/observer/models")
        with open(os.path.join(out, "observer-models.json"), "w") as f:
            json.dump(models, f, indent=1)
        if bad:
            raise SystemExit(f"the collection doesn't hold one entry per case: {json.dumps(bad)[:1500]}")
    finally:
        srv.terminate()
        try:
            srv.wait(timeout=60)
        except subprocess.TimeoutExpired:
            srv.kill()
        meter.terminate()
        log.close()
        os.remove(path)
    tmp = os.path.join(out, "ws.tar.gz")
    with tarfile.open(tmp, "w:gz") as t:
        t.add(ws, arcname="ws")
    sha = _sha(tmp)
    final = os.path.join(out, f"ws-{sha[:8]}.tar.gz")
    os.rename(tmp, final)
    rows = [json.loads(l) for l in open(usage)] if os.path.exists(usage) else []
    summary = {"cases": sum(map(len, by.values())), "repositories": len(by), "ingest_s": round(took),
               "archive": final, "sha256": sha, "bytes": os.path.getsize(final),
               "vlm": {"calls": len(rows), "tokens_in": sum(r.get("in") or 0 for r in rows),
                       "tokens_out": sum(r.get("out") or 0 for r in rows),
                       "usd": round(sum(r.get("cost") or 0 for r in rows), 4),
                       "failed": sum(r.get("status") != 200 for r in rows)}}
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
