#!/usr/bin/env python3
"""A metering pass-through to OpenRouter: forwards POSTs unchanged and logs each reply's usage as a JSON line.

ampup-goal-1's meter, plus what each call was, read from the request's prompt (AmpUp Memory engine d449757, src/advice.rs):
`sort` (SORT_PROMPT), `link` (LINK_PROMPT), `note` (NOTE_PROMPT, with the situation it was written for, as the prompt
names it: "<category>: <situation>"), `route` (anything else: get_advice's routing call). Nothing else of the request
or the reply is kept.

    python3 meter.py <port> <log.jsonl>      # then MEMSTORE_ADVICE_URL=http://127.0.0.1:<port>/api/v1
"""
import json
import re
import sys
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = "https://openrouter.ai"
SITUATION = re.compile(r'Below are past runs of one situation, "(.*?)" \(when: ', re.S)


def kind(body):
    """(kind, situation label or None) of one chat request."""
    try:
        msgs = json.loads(body).get("messages") or []
    except ValueError:
        return "unknown", None
    text = "\n".join(m["content"] if isinstance(m.get("content"), str) else
                     "".join(c.get("text", "") for c in m.get("content") or [] if isinstance(c, dict))
                     for m in msgs if isinstance(m, dict))
    if "You keep the map of the situations" in text:
        return "sort", None
    if "Procedures were compiled from the organization's documents. For each situation, name the procedures" in text:
        return "link", None
    if text.startswith("You write advice for an organization's agents.") or "You write advice for an organization" in text:
        m = SITUATION.search(text)
        return "note", (m.group(1)[:300] if m else None)
    return "route", None


class H(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        headers = {k: v for k, v in self.headers.items() if k.lower() in ("authorization", "content-type")}
        headers["X-Title"] = "memstore"
        headers["HTTP-Referer"] = "https://github.com/A79-ai/ampup-memory"
        req = urllib.request.Request(UPSTREAM + self.path, data=body, headers=headers, method="POST")
        k, situation = kind(body)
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
                                "kind": k, "situation": situation,
                                "in": u.get("prompt_tokens"), "out": u.get("completion_tokens"),
                                "cost": u.get("cost"), "req_bytes": len(body)}) + "\n")
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


if __name__ == "__main__":
    PORT, LOG = int(sys.argv[1]), sys.argv[2]
    ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
