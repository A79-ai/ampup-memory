#!/usr/bin/env python3
"""The frozen protocol's model calls through OpenRouter, logged the way run.py reads evals/claude_shim.py's log.

The 2026-10-31 frozen run called Claude Haiku 5.5 through OpenRouter (its budget gateway), and Figure 1's ALFWorld bars
come from it. This pass-through forwards run.py's chat completion requests to OpenRouter as they are (model, messages,
max_tokens 4096, reasoning effort medium; the shim-only `reasoning_effort` field is dropped) and appends one JSON line per
call: the model, the tokens, OpenRouter's charge as `usd`, and the request's X-Evals-Run tag as `run`.

    OPENROUTER_API_KEY=... python3 or_proxy.py --port 18990 --log <log.jsonl>
"""
import argparse
import json
import os
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = "https://openrouter.ai/api/v1/chat/completions"
LOCK = threading.Lock()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=18990)
    ap.add_argument("--log", required=True)
    a = ap.parse_args()
    key = os.environ["OPENROUTER_API_KEY"]

    class H(BaseHTTPRequestHandler):
        def log_message(self, *x):
            pass

        def do_GET(self):
            self.send_response(404)
            self.end_headers()

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)))
            body.pop("reasoning_effort", None)
            run = self.headers.get("X-Evals-Run")
            req = urllib.request.Request(UPSTREAM, json.dumps(body).encode(), method="POST",
                                         headers={"Content-Type": "application/json", "Authorization": f"Bearer {key}"})
            t0 = time.time()
            try:
                with urllib.request.urlopen(req, timeout=300) as r:
                    status, data = r.status, r.read()
            except urllib.error.HTTPError as e:
                status, data = e.code, e.read()
            except Exception as e:   # transport: the runner records it as an infrastructure error
                status, data = 502, json.dumps({"error": {"message": f"{type(e).__name__}: {e}"}}).encode()
            out = {}
            try:
                out = json.loads(data)
            except ValueError:
                pass
            u = out.get("usage") or {}
            ans = str(out.get("model") or "")
            rec = {"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "model": body.get("model"),
                   "answered_by": "claude-haiku-5-5" if "haiku-5.5" in ans or "haiku-5-5" in ans else ans,
                   "provider": out.get("provider"), "secs": round(time.time() - t0, 1),
                   "in": u.get("prompt_tokens") or 0,
                   "cached": (u.get("prompt_tokens_details") or {}).get("cached_tokens") or 0, "cache_write": 0,
                   "out": u.get("completion_tokens") or 0, "usd": u.get("cost"), "status": status,
                   "error": None if status == 200 else str(data[:300]), "run": run}
            with LOCK, open(a.log, "a") as f:
                f.write(json.dumps(rec) + "\n")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(data)

    ThreadingHTTPServer(("127.0.0.1", a.port), H).serve_forever()


if __name__ == "__main__":
    main()
