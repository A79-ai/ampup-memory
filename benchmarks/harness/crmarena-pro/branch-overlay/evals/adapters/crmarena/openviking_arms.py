"""CRMArena-Pro's generic-memory arm: OpenViking 0.4.23 over the organization's knowledge articles.

- `openviking`: the SQL agent plus `kb_search`/`kb_read` over the 194 knowledge articles as one OpenViking collection
  (evals/builds/crmarena-pro/openviking_ingest.py builds it; advice_sql.py `--kb-url` searches it). No learning from
  runs: generic memory indexes the sources and the agent searches them.

    OPENROUTER_API_KEY=... python3 -m evals.adapters.crmarena.openviking_arms serve --archive <index ws-*.tar.gz> \
        --sha256 <its sha256> --dir <where to unpack> [--port 9545]     # what advice_sql.py --kb-url searches
"""
import argparse
import hashlib
import os
import sys
import tarfile
import time

from evals.builds import openviking


def serve(archive, sha, where, port):
    """openviking-server over a fresh copy of the pinned index (its archive, checked by sha256), until interrupted.
    Queries are embedded through OpenRouter (one call per kb_search)."""
    h = hashlib.sha256()
    with open(archive, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    if h.hexdigest() != sha:
        raise SystemExit(f"{archive} isn't the pinned index")
    ws = os.path.join(where, "ws")
    if not os.path.isdir(ws):
        os.makedirs(where, exist_ok=True)
        with tarfile.open(archive) as t:
            t.extractall(where, filter="data")
    spec = {"openviking": {"embedding": {"model": "openai/text-embedding-3-small", "api_base": openviking.OPENROUTER,
                                         "dimension": 1536}}}
    srv = openviking.Server(spec, ws, port)
    print(f"serving {sha[:12]} at {srv.url} ({srv.count('viking://resources/crm-knowledge')} articles)", flush=True)
    try:
        while srv.proc.poll() is None:
            time.sleep(5)
    finally:
        srv.close()


def main(argv=None):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("serve")
    s.add_argument("--archive", required=True)
    s.add_argument("--sha256", required=True)
    s.add_argument("--dir", required=True)
    s.add_argument("--port", type=int, default=9545)
    a = ap.parse_args(argv)
    serve(a.archive, a.sha256, a.dir, a.port)


if __name__ == "__main__":
    sys.exit(main())
