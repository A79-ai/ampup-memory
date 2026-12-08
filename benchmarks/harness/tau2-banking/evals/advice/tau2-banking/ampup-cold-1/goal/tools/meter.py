#!/usr/bin/env python3
"""A metering pass-through to OpenRouter: forwards POSTs unchanged and logs each reply's usage as a JSON line.

    python3 meter.py <port> <log.jsonl>      # then MEMSTORE_COMPILE_URL=http://127.0.0.1:<port>/api/v1

METER_UPSTREAM names another OpenAI-compatible host to forward to instead. Here it is the claude -p shim
(evals/claude_shim.py, `http://127.0.0.1:9800`), so the router's Haiku 5.5 calls run on the Claude Code subscription
under OpenRouter's model name; the shim logs each call's API-equivalent usage, and `cost` here is then null.
"""
import os
import json
import sys
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = os.environ.get("METER_UPSTREAM", "https://openrouter.ai").rstrip("/")
PORT, LOG = int(sys.argv[1]), sys.argv[2]


class H(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        headers = {k: v for k, v in self.headers.items() if k.lower() in ("authorization", "content-type")}
        headers["X-Title"] = "memstore"
        headers["HTTP-Referer"] = "https://ampup.ai"
        req = urllib.request.Request(UPSTREAM + self.path, data=body, headers=headers, method="POST")
        t0 = time.time()
        try:
            with urllib.request.urlopen(req, timeout=900) as r:
                status, data = r.status, r.read()
        except urllib.error.HTTPError as e:
            status, data = e.code, e.read()
        try:
            v = json.loads(data)
            u = v.get("usage") or {}
            model = v.get("model")
        except Exception:
            u, model = {}, None
        with open(LOG, "a") as f:
            f.write(json.dumps({"t": round(t0), "s": round(time.time() - t0, 1), "status": status, "model": model,
                                "in": u.get("prompt_tokens"), "out": u.get("completion_tokens"),
                                "cost": u.get("cost"), "req_bytes": len(body)}) + "\n")
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
