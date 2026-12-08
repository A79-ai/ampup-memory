"""A lean memory for an arm whose `serve.lean` is set: a local MCP proxy between the agent and memstore that sends
the agent less of what search_memory returns.

memstore's search_memory answers with a JSON record per fact: its id, the 64-character ids of the episodes it
cites, a score, valid_from in microseconds, written_by and the quote (about 130 tokens a fact), and the agent asks
for 10 to 20 facts a search. In haiku-mini-4 those results were about 90% of what the memory arms read, and the
conversation sends them again at every step. The proxy:
- caps `k` at `serve.lean.k` (default 8) and drops `explain`;
- rewrites each hit as one line, `- <entity> · <predicate>: <value> (<date>; msg <episode>)`, the date being the
  fact's valid_from and the episode a short id;
- takes the short id back to the full one when the agent passes it to get_episode.
Every other request goes through unchanged. The agent's MCP client sees one more hop and nothing else.
"""
import datetime as dt
import json
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SHORT = 12   # characters of an episode id the agent sees


def line(hit, short):
    eps = hit.get("source_episodes") or []
    for e in eps:
        short[e[:SHORT]] = e
    when = hit.get("valid_from")
    date = dt.datetime.fromtimestamp(when / 1e6, dt.timezone.utc).strftime("%Y-%m-%d") if when else "undated"
    ref = ", ".join(f"msg {e[:SHORT]}" for e in eps[:2])
    return f"- {hit.get('entity', '')} · {hit.get('predicate', '')}: {hit.get('value', '')} ({date}; {ref})"


def compact(text, short):
    """search_memory's text, compacted; the text unchanged when it isn't a list of hits."""
    try:
        got = json.loads(text)
    except json.JSONDecodeError:
        return text
    hits, note = (got.get("hits"), got.get("note")) if isinstance(got, dict) else (got, None)
    if not isinstance(hits, list):
        return text
    out = "\n".join(line(h, short) for h in hits if isinstance(h, dict)) or "(no facts match)"
    return out + (f"\n\nNote: {note}" if note else "") + "\n\nOpen a message with get_episode and its msg id."


class Proxy:
    """`with Proxy(upstream, k) as p:` serves on p.url (the upstream's path and query kept) until the block ends."""

    def __init__(self, upstream, k=8):
        self.upstream, self.k, self.short = upstream, k, {}

    def __enter__(self):
        proxy = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):          # no server-to-client stream: the client falls back to POST responses
                self.send_response(405)
                self.end_headers()

            def do_DELETE(self):
                self.send_response(204)
                self.end_headers()

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("content-length") or 0))
                msg, tool = None, None
                try:
                    msg = json.loads(body)
                except json.JSONDecodeError:
                    pass
                if isinstance(msg, dict) and msg.get("method") == "tools/call":
                    params = msg.get("params") or {}
                    tool, args = params.get("name"), params.get("arguments") or {}
                    if tool == "search_memory":
                        args["k"] = min(int(args.get("k") or proxy.k), proxy.k)
                        args.pop("explain", None)
                    elif tool == "get_episode":
                        for key in ("id", "episode", "episode_id"):
                            if isinstance(args.get(key), str) and args[key] in proxy.short:
                                args[key] = proxy.short[args[key]]
                    params["arguments"] = args
                    body = json.dumps(msg).encode()
                headers = {k: v for k, v in self.headers.items()
                           if k.lower() in ("content-type", "accept", "mcp-session-id", "mcp-protocol-version",
                                            "authorization")}
                req = urllib.request.Request(proxy.upstream, body, headers, method="POST")
                try:
                    with urllib.request.urlopen(req, timeout=300) as r:
                        status, rh, raw = r.status, dict(r.headers), r.read()
                except urllib.error.HTTPError as e:
                    status, rh, raw = e.code, dict(e.headers), e.read()
                if tool == "search_memory" and status == 200:
                    text = raw.decode()
                    sse = text.startswith("event:") or text.startswith("data:")
                    data = next((l[5:].strip() for l in text.splitlines() if l.startswith("data:")), text) if sse else text
                    try:
                        out = json.loads(data)
                        for c in (out.get("result") or {}).get("content") or []:
                            if c.get("type") == "text":
                                c["text"] = compact(c["text"], proxy.short)
                        data = json.dumps(out)
                        raw = (f"event: message\ndata: {data}\n\n" if sse else data).encode()
                    except (json.JSONDecodeError, AttributeError):
                        pass
                self.send_response(status)
                for k, v in rh.items():
                    if k.lower() in ("content-type", "mcp-session-id"):
                        self.send_header(k, v)
                self.send_header("content-length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        rest = self.upstream.split("/", 3)[3] if self.upstream.count("/") >= 3 else ""
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/{rest}"
        return self

    def __exit__(self, *a):
        self.server.shutdown()
        self.server.server_close()
