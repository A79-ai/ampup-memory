#!/usr/bin/env python3
"""Generic memory given the graded practice runs: add each run to an OpenViking workspace as a document, summarised by
the model memstore's advice learner uses (Claude Opus 5.5), beside the benchmark's sources.

memstore extracts facts from the sources with Haiku 5.5 and learns advice from the graded practice runs with Opus 5.5.
The generic memory gets the same inputs and the same models: its index of the sources (summaries by Haiku, the
`openviking` build) and, here, the same graded runs, each written as one document and summarised by Opus. It stores and
retrieves them; it learns nothing from their outcomes beyond what a search returns.

    python3 evals/builds/openviking_runs_ingest.py --records <records.jsonl> --out <dir> \
        --vlm-base http://127.0.0.1:<shim port>/api/v1 [--base <sources ws-*.tar.gz> --base-sha256 <sha>] \
        [--collection-field fold --collection-prefix <name>-runs] [--port 9580] [--meter 9581]

Each record is one practice run exactly as memstore recorded it: `id`, `task`, `trace`, `outcome`, `reward` (+1 right,
-1 wrong) and `reason` (the grader's). Runs go to viking://resources/<collection>/<id>.md: one collection,
`<collection-prefix>`, or with `--collection-field` one per value of that field (`<prefix>-<value>`), so a task can be
served only the runs it may see (a fold, a persona). The base workspace (the sources' index, its pinned archive) is
unpacked first, so the result holds the sources and the runs; without `--base` it holds the runs alone.

The VLM is answered by evals/claude_shim.py (`--vlm-base`, `--vlm-model` default Opus 5.5 under its OpenRouter name);
embeddings are text-embedding-3-small through the meter to OpenRouter (the key from --key-file), as the sources' index.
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
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
sys.path = [p for p in sys.path if os.path.abspath(p or ".") != HERE]
sys.path.insert(0, ROOT)
from evals.builds import openviking  # noqa: E402

METER = os.path.join(ROOT, "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")
EMBED = {"provider": "openai", "model": "openai/text-embedding-3-small", "dimension": 1536}
OPUS = "openrouter/anthropic/claude-opus-5.5"


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run_text(r):
    """One practice run as a document: what memstore recorded, in plain words."""
    graded = "right (+1)" if r["reward"] > 0 else "wrong (-1)"
    return (f"# Practice run {r['id']}\n\n## Task\n\n{r['task'].strip()}\n\n## Outcome\n\n{str(r['outcome']).strip()}\n\n"
            f"Graded: {graded}. Grader's reason: {str(r['reason']).strip()}\n\n## What the agent did\n\n"
            f"{str(r['trace']).strip()}\n")


def safe(name):
    return "".join(c if c.isalnum() or c in "-_." else "_" for c in name)


def get(url, path):
    with urllib.request.urlopen(url + path, timeout=120) as r:
        return json.load(r)


def ls(url, uri):
    r = get(url, f"/api/v1/fs/ls?uri={urllib.request.quote(uri, safe='')}&limit=10000")
    if r.get("has_more"):
        raise SystemExit(f"OpenViking listed only part of {uri}")
    return sorted(e["uri"].rstrip("/").rsplit("/", 1)[-1] for e in r.get("result") or [])


def queue_busy(url):
    table = (get(url, "/api/v1/observer/queue").get("result") or {}).get("status") or ""
    busy = 0
    for line in table.splitlines():
        cells = [c.strip() for c in line.strip("|").split("|")]
        if len(cells) > 2 and cells[0] not in ("Queue", "TOTAL") and cells[1].isdigit():
            busy += int(cells[1]) + int(cells[2])
    return busy


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--records", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--vlm-base", required=True)
    ap.add_argument("--vlm-model", default=OPUS)
    ap.add_argument("--base", help="the sources' index archive (root ws/)")
    ap.add_argument("--base-sha256")
    ap.add_argument("--collection-prefix", required=True, help="e.g. crm-runs")
    ap.add_argument("--collection-field", help="one collection per value of this record field (fold, user)")
    ap.add_argument("--key-file", default=os.path.expanduser("~/.config/openrouter/key"))
    ap.add_argument("--port", type=int, default=9580)
    ap.add_argument("--meter", type=int, default=9581)
    a = ap.parse_args()
    key = open(a.key_file).read().strip()
    out = os.path.abspath(a.out)
    ws = os.path.join(out, "ws")
    if os.path.exists(out):
        raise SystemExit(f"{out} exists: an ingest makes a new workspace")
    os.makedirs(out)
    if a.base:
        if _sha(a.base) != a.base_sha256:
            raise SystemExit(f"{a.base} isn't the pinned base")
        with tarfile.open(a.base) as t:
            t.extractall(out, filter="data")
    else:
        os.makedirs(ws)
    recs = [json.loads(l) for l in open(a.records) if l.strip()]
    groups = {}
    for r in recs:
        c = a.collection_prefix + (f"-{safe(str(r[a.collection_field]))}" if a.collection_field else "")
        groups.setdefault(c, []).append(r)
    src = os.path.join(out, "src")
    names = {}
    for c, rs in groups.items():
        d = os.path.join(src, c)
        os.makedirs(d)
        for r in rs:
            n = safe(str(r["id"])) + ".md"
            assert n not in names.get(c, set()), f"two runs named {n} in {c}"
            names.setdefault(c, set()).add(n)
            with open(os.path.join(d, n), "w") as f:
                f.write(run_text(r))
    print(json.dumps({c: len(v) for c, v in names.items()}), flush=True)
    priv = tempfile.mkdtemp(prefix="ov-runs-")
    usage = os.path.join(out, "embedding-usage.jsonl")
    meter = subprocess.Popen([sys.executable, METER, str(a.meter), usage], stdout=subprocess.DEVNULL,
                             stderr=open(os.path.join(out, "meter.log"), "a"), start_new_session=True)
    conf = {"server": {"host": "127.0.0.1", "port": a.port, "auth_mode": "dev"}, "storage": {"workspace": ws},
            "embedding": {"dense": {**EMBED, "api_base": f"http://127.0.0.1:{a.meter}/api/v1", "api_key": key}},
            "vlm": {"provider": "litellm", "model": a.vlm_model, "api_key": "shim", "max_retries": 3,
                    "api_base": a.vlm_base}}
    path = os.path.join(priv, "ov.conf")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.write(fd, json.dumps(conf).encode())
    os.close(fd)
    env = {"HOME": os.environ.get("HOME", "/tmp"), "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LANG": "en_US.UTF-8"}
    log = open(os.path.join(out, "server.log"), "a")
    srv = subprocess.Popen([openviking.server_binary(), "--config", path], stdout=log, stderr=log, env=env,
                           start_new_session=True)
    url = f"http://127.0.0.1:{a.port}"
    t0 = time.time()
    try:
        for _ in range(300):
            try:
                urllib.request.urlopen(url + "/health", timeout=2)
                break
            except OSError:
                if srv.poll() is not None:
                    raise SystemExit(f"openviking-server exited: {out}/server.log")
                time.sleep(1)
        os.remove(path)
        cli = os.path.join(priv, "ovcli.conf")
        with open(cli, "w") as f:
            json.dump({"url": url, "timeout": 14400}, f)
        ov_env = {**env, "OPENVIKING_CLI_CONFIG_FILE": cli}

        def ov(*args):
            r = subprocess.run(["ov", *args], env=ov_env, capture_output=True, text=True)
            with open(os.path.join(out, "ingest.log"), "a") as f:
                f.write(f"$ ov {' '.join(args)} -> {r.returncode}\n{r.stdout}{r.stderr}\n")
            return r

        ov("language", "en")
        for c in sorted(names):
            r = ov("add-resource", os.path.join(src, c), "--to", f"viking://resources/{c}", "--include", "*.md",
                   "--wait", "--timeout", "14400")
            if r.returncode and "Timeout" not in (r.stdout + r.stderr):
                raise SystemExit(f"ov add-resource {c} exited {r.returncode}: {(r.stderr or r.stdout)[-800:]}")
            print(f"{c}: added", flush=True)
        idle = 0
        while idle < 3:   # every queue row empty, three times in a row (`--wait` can return early)
            time.sleep(20)
            busy = queue_busy(url)
            print(f"queue: {busy} pending or in progress ({round(time.time() - t0)} s)", flush=True)
            idle = 0 if busy else idle + 1
        bad = {}
        for c, want in names.items():   # OpenViking keeps each document as a folder named without `.md`
            got = {n for n in ls(url, f"viking://resources/{c}") if not n.startswith(".")}
            w = {n[:-3] for n in want}
            if got != w:
                bad[c] = {"missing": sorted(w - got)[:10], "extra": sorted(got - w)[:10]}
        with open(os.path.join(out, "observer-models.json"), "w") as f:
            json.dump(get(url, "/api/v1/observer/models"), f, indent=1)
        if bad:
            raise SystemExit(f"collections don't hold one entry per run: {json.dumps(bad)}")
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
    summary = {"runs": {c: len(v) for c, v in names.items()}, "base": a.base_sha256, "vlm_model": a.vlm_model,
               "vlm_via": a.vlm_base, "ingest_s": round(time.time() - t0), "archive": final, "sha256": sha,
               "bytes": os.path.getsize(final),
               "embeddings": {"calls": len(rows), "tokens_in": sum(r.get("in") or 0 for r in rows),
                              "usd": round(sum(r.get("cost") or 0 for r in rows), 4)}}
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
