#!/usr/bin/env python3
"""DolphinBench's generic memory: each persona's history as its own OpenViking collection
(evals/builds/dolphinbench/openviking.yaml says what it holds and pins the archive this makes).

    python3 evals/builds/dolphinbench/openviking_ingest.py --out <dir> --vlm-base http://127.0.0.1:<shim port>/api/v1 \
        [--key-file ~/.config/openrouter/key] [--port 9760] [--meter 9761] [--vlm-concurrency 10]

The text is exactly the `files` arm's: the persona's history as one markdown file per month, each message under its
date and id (evals.adapters.dolphinbench.history_files, made from the pinned release).

1. Copies each persona's month files to <out>/src/<persona>/ and writes their sha256s to <out>/sources.tsv (the spec's
   source manifest, evals/builds/dolphinbench/openviking-sources.tsv, is this file).
2. Starts openviking-server 0.4.23 on a new workspace (<out>/ws) on 127.0.0.1:<port>, with Claude Haiku 5.5's summaries
   answered by `claude -p` on the Claude Code subscription (`--vlm-base`: evals/claude_shim.py, which logs each call
   and its API-equivalent cost) and text-embedding-3-small embeddings through OpenRouter, through the meter
   (orca-bench/runs/ampup-goal-1/tools/meter.py, which logs OpenRouter's charge), as the other OpenViking arms.
3. Per persona, `ov add-resource <src>/<persona> --to viking://resources/dolphinbench-<persona> --include '*.md'
   --wait`; `--wait` can return (or the CLI time out: it gives up after about a minute whatever --timeout says) with
   work still queued, so every row of the queue (`queue_busy`) must then be empty three times in a row. Each
   collection must hold one entry per month file. OpenViking's model usage is saved.
4. Stops the server and archives the workspace as <out>/ws-<sha8>.tar.gz (root `ws/`), the build's archive.
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)

from evals.adapters import dolphinbench as D  # noqa: E402
from evals.builds import openviking  # noqa: E402

COLLECTION = "viking://resources/dolphinbench-{persona}"
EMBED = {"provider": "openai", "model": "openai/text-embedding-3-small", "dimension": 1536}
VLM = "openrouter/anthropic/claude-haiku-5.5"
METER = os.path.join(ROOT, "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write(src, personas):
    """The files arm's month files, copied; {persona: [file names]}, and the manifest rows."""
    by, rows = {}, []
    for p in personas:
        d = D.history_files(p)
        os.makedirs(os.path.join(src, p))
        names = sorted(n for n in os.listdir(d) if n.endswith(".md"))
        for n in names:
            shutil.copyfile(os.path.join(d, n), os.path.join(src, p, n))
            rows.append((p, n, _sha(os.path.join(src, p, n)), os.path.getsize(os.path.join(src, p, n))))
        by[p] = names
    return by, rows


def get(url, path):
    with urllib.request.urlopen(url + path, timeout=120) as r:
        return json.load(r)


def ls(url, uri):
    r = get(url, f"/api/v1/fs/ls?uri={urllib.request.quote(uri, safe='')}&limit=10000")
    if r.get("has_more"):
        raise SystemExit(f"OpenViking listed only part of {uri}")
    return sorted(e["uri"].rstrip("/").rsplit("/", 1)[-1] for e in r.get("result") or [])


def queue_busy(url):
    """(pending, in progress, errors) summed over every row of OpenViking's queue table, or None when nothing is
    pending or in progress. Every row, not TOTAL's: TOTAL leaves out Semantic-Nodes (each passage's and folder's
    summary), which still has work queued after the AddResource and Semantic rows are done."""
    table = (get(url, "/api/v1/observer/queue").get("result") or {}).get("status") or ""
    pending = progress = errors = rows = 0
    for line in table.splitlines():
        cells = [c.strip() for c in line.strip("|").split("|")]
        if len(cells) >= 6 and cells[1].isdigit() and cells[0] != "TOTAL":
            pending, progress, errors, rows = pending + int(cells[1]), progress + int(cells[2]), errors + int(cells[5]), rows + 1
    if not rows:
        raise SystemExit(f"no rows in OpenViking's queue status: {table[:500]}")
    return (pending, progress, errors) if pending or progress else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--vlm-base", required=True, help="the VLM's OpenAI-compatible /api/v1 (evals/claude_shim.py)")
    ap.add_argument("--key-file", default=os.path.expanduser("~/.config/openrouter/key"),
                    help="the OpenRouter key, for embeddings only (else OPENROUTER_API_KEY)")
    ap.add_argument("--port", type=int, default=9760)
    ap.add_argument("--meter", type=int, default=9761)
    ap.add_argument("--vlm-concurrency", type=int, default=10, help="OpenViking's VLM calls in flight (the shim's workers)")
    ap.add_argument("--personas", default=",".join(D.PERSONAS))
    a = ap.parse_args()
    key = os.environ.get("OPENROUTER_API_KEY") or (open(a.key_file).read().strip() if os.path.exists(a.key_file) else "")
    if not key:
        raise SystemExit("OpenViking embeds through OpenRouter: set OPENROUTER_API_KEY or --key-file")
    personas = a.personas.split(",")
    out = os.path.abspath(a.out)
    ws, src = os.path.join(out, "ws"), os.path.join(out, "src")
    if os.path.exists(ws) or os.path.exists(src):
        raise SystemExit(f"{out} holds a workspace or sources already: an ingest makes a new workspace")
    os.makedirs(src)
    by, rows = write(src, personas)
    with open(os.path.join(out, "sources.tsv"), "w") as f:
        f.write("persona\tfile\tsha256\tbytes\n")
        f.writelines(f"{p}\t{n}\t{h}\t{b}\n" for p, n, h, b in rows)
    print(f"{len(rows)} month files ({', '.join(f'{p} {len(v)}' for p, v in by.items())}) -> {src}", flush=True)
    priv = tempfile.mkdtemp(prefix="dolphin-ov-")
    usage = os.path.join(out, "embedding-usage.jsonl")
    meter = subprocess.Popen([sys.executable, METER, str(a.meter), usage], stdout=subprocess.DEVNULL,
                             stderr=open(os.path.join(out, "meter.log"), "a"), start_new_session=True)
    conf = {"server": {"host": "127.0.0.1", "port": a.port, "auth_mode": "dev"}, "storage": {"workspace": ws},
            "embedding": {"dense": {**EMBED, "api_base": f"http://127.0.0.1:{a.meter}/api/v1", "api_key": key}},
            "vlm": {"provider": "litellm", "model": VLM, "api_key": "shim", "max_retries": 3, "api_base": a.vlm_base,
                    "max_concurrent": a.vlm_concurrency}}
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
        os.remove(path)   # the server has read its config (it holds the key)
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
        for p in personas:
            r = ov("add-resource", os.path.join(src, p), "--to", COLLECTION.format(persona=p), "--include", "*.md",
                   "--wait", "--timeout", "14400")
            if r.returncode and "Timeout" not in (r.stdout + r.stderr):
                raise SystemExit(f"ov add-resource {p} exited {r.returncode}: {(r.stderr or r.stdout)[-800:]}")
            print(f"{p}: added ({round(time.time() - t0)} s)", flush=True)
        idle = 0
        while idle < 3:   # `--wait` can return, or the CLI time out, with summaries still queued
            time.sleep(20)
            busy = queue_busy(url)
            idle = 0 if busy else idle + 1
            if busy:
                print(f"queue: {busy[0]} pending, {busy[1]} in progress, {busy[2]} errors "
                      f"({round(time.time() - t0)} s)", flush=True)
            if time.time() - t0 > 8 * 3600:
                raise SystemExit(f"OpenViking's queue didn't drain in 8 hours: {busy}")
        took = time.time() - t0
        bad, layout = {}, {}
        for p in personas:
            got = {n for n in ls(url, COLLECTION.format(persona=p)) if not n.startswith(".")}
            want = {n[:-3] for n in by[p]}   # a month file is a folder of its passages, or one file
            got_months = {n[:-3] if n.endswith(".md") else n for n in got}
            if got_months != want:
                bad[p] = {"missing": sorted(want - got_months)[:20], "extra": sorted(got_months - want)[:20]}
            layout[p] = len(got)
        with open(os.path.join(out, "observer-models.json"), "w") as f:
            json.dump(get(url, "/api/v1/observer/models"), f, indent=1)
        if bad:   # archived all the same, so the spec can say what it holds; the summary carries the mismatch
            print(f"a collection doesn't hold one entry per month file: {json.dumps(bad)[:1500]}", flush=True)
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
    rows_u = [json.loads(l) for l in open(usage)] if os.path.exists(usage) else []
    summary = {"month_files": {p: len(v) for p, v in by.items()}, "collections": layout, "layout_mismatch": bad,
               "ingest_s": round(took),
               "archive": final, "sha256": sha, "bytes": os.path.getsize(final), "vlm_via": a.vlm_base,
               "embeddings": {"calls": len(rows_u), "tokens_in": sum(r.get("in") or 0 for r in rows_u),
                              "usd": round(sum(r.get("cost") or 0 for r in rows_u), 4),
                              "failed": sum(r.get("status") != 200 for r in rows_u)}}
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
