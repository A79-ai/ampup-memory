"""A pass-through to OpenRouter for Codex agents: turns on Anthropic prompt caching, and logs each call's charge.

    python3 -m evals.or_proxy <port> <log.jsonl> [--bind 0.0.0.0] [--no-cache]

Codex 0.161 talks to OpenRouter over the Responses API and can't add a field to a request body. Through that API
OpenRouter caches an Anthropic model's prompt only when the request carries a top-level `cache_control`
(`{"type": "ephemeral"}`: the breakpoint goes on the last cacheable block, so each call reads the prompt the call before
it wrote); `prompt_cache_key` and a `cache_control` on an input part do nothing (measured 2026-10-20; evals/MINI.md,
Cost). This proxy adds that field to every POST to /responses for an `anthropic/` model, and changes
nothing else: the model sees the same prompt, and the reply goes back byte for byte.

A reply is read whole before it goes back. One that OpenRouter accepted but couldn't finish (`response.failed`, "Network
connection lost", or a stream cut off) is asked for again, the same request, up to STREAM_TRIES times in all, before
any of it reaches the agent. Passed on, a failed reply's partial output stays in Codex's history, Codex's own retry
then ends the conversation with it, and Anthropic refuses that ("does not support assistant message prefill"): 14 of
198 Haiku attempts failed that way in 2026-10-21-haiku-none-x2 before this.

Each reply's final usage (OpenRouter's `usage.cost`, its charge in USD with cache discounts and the long-context tier
included) is appended to the log as a JSON line, with the `X-Evals-Run` header the agent sent, so an adapter can sum
what one task run cost (`charges`). The proxy holds no key: it forwards the caller's Authorization header to
https://openrouter.ai and nowhere else. Standard library only (a VM's python3 runs it).
"""
import argparse
import http.client
import json
import os
import ssl
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = "openrouter.ai"
RUN_HEADER = "X-Evals-Run"
CACHE = {"type": "ephemeral"}
FINAL = ("response.completed", "response.incomplete", "response.failed")
STREAM_TRIES = 4   # a reply that fails mid-stream is asked for this many times in all before it goes back as it is
_lock = threading.Lock()


def inject(body, path, enabled=True):
    """(new body, injected?): `cache_control` added to a Responses API request for an Anthropic model."""
    if not enabled or not path.rstrip("/").endswith("/responses"):
        return body, False
    try:
        req = json.loads(body)
    except ValueError:
        return body, False
    if not isinstance(req, dict) or not str(req.get("model", "")).startswith("anthropic/") or "cache_control" in req:
        return body, False
    req["cache_control"] = CACHE
    return json.dumps(req).encode(), True


def usage_row(resp):
    """The fields of a final response object worth keeping: id, model, provider, status and usage (with cost)."""
    u = resp.get("usage") or {}
    d = u.get("input_tokens_details") or {}
    return {"id": resp.get("id"), "model": resp.get("model"), "provider": resp.get("provider"),
            "status": resp.get("status"), "input_tokens": u.get("input_tokens"),
            "cached_tokens": d.get("cached_tokens"), "cache_write_tokens": d.get("cache_write_tokens"),
            "output_tokens": u.get("output_tokens"),
            "reasoning_tokens": (u.get("output_tokens_details") or {}).get("reasoning_tokens"),
            "cost": u.get("cost")}


class SSE:
    """Reads a server-sent event stream as it passes, and keeps the final response object."""
    def __init__(self):
        self.buf, self.final, self.final_type = b"", None, None

    def feed(self, chunk):
        self.buf += chunk
        while b"\n" in self.buf:
            line, self.buf = self.buf.split(b"\n", 1)
            line = line.strip()
            if not line.startswith(b"data:"):
                continue
            try:
                ev = json.loads(line[5:].strip())
            except ValueError:
                continue
            if isinstance(ev, dict) and ev.get("type") in FINAL and isinstance(ev.get("response"), dict):
                self.final, self.final_type = ev["response"], ev["type"]


def failed(sse):
    """Why a streamed reply can't go back to the agent as it is, or None: OpenRouter ended it with response.failed
    (the provider lost the connection mid-reply), or it was cut off before any final event."""
    if sse.final is None:
        return "stream cut off before its final event"
    if sse.final_type == "response.failed" or sse.final.get("status") == "failed":
        err = sse.final.get("error") or {}
        return "response.failed: " + str(err.get("message") if isinstance(err, dict) else err)[:200]
    return None


def make_handler(log_path, cache_on, tries=STREAM_TRIES, backoff_s=2.0, upstream=None):
    """`upstream` (host, port): forward over plain HTTP to that address on this machine instead of OpenRouter, with no
    Authorization header: the laptop's evals/claude_shim.py through the VM's tunnel, for an agent on Claude Code's
    subscription (sonnet55-sub-swe). Its replies carry the API-equivalent cost in `usage.cost`, logged as a charge is."""
    class H(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def _connect(self, method, body, headers):
            """(conn, response) from OpenRouter. A connection that fails before any reply (TLS reset, refused) is
            tried again: nothing has reached OpenRouter's model yet, and nothing has gone back to the agent."""
            for attempt in range(3):
                if upstream:
                    conn = http.client.HTTPConnection(upstream[0], upstream[1], timeout=1800)
                else:
                    conn = http.client.HTTPSConnection(UPSTREAM, timeout=900, context=ssl.create_default_context())
                try:
                    conn.request(method, self.path, body=body if method == "POST" else None, headers=headers)
                    return conn, conn.getresponse()
                except (OSError, http.client.HTTPException):
                    conn.close()
                    if attempt == 2:
                        raise
                    time.sleep(1 + attempt)

        def _log(self, t0, status, error, injected, body, final, retried=None):
            # `http` is OpenRouter's status, None if no reply came; `error` is what cut the call off; `retried` says
            # why a reply was asked for again instead of going back to the agent
            row = {"t": round(t0, 3), "s": round(time.time() - t0, 2), "run": self.headers.get(RUN_HEADER),
                   "path": self.path, "http": status, "error": error, "cache_injected": injected,
                   "bytes_in": len(body)}
            if retried:
                row["retried"] = retried
            if final:
                row.update(usage_row(final))
            with _lock, open(log_path, "a") as f:
                f.write(json.dumps(row) + "\n")

        def _send(self, status, headers, chunks):
            self.send_response(status)
            for k, v in headers:
                if k.lower() not in ("transfer-encoding", "connection", "content-length", "content-encoding"):
                    self.send_header(k, v)
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                for chunk in chunks:
                    self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
            except OSError:   # Codex closes the stream once it has the final event: the call is logged all the same
                self.close_connection = True

        def _forward(self, method):
            n = int(self.headers.get("content-length") or 0)
            body = self.rfile.read(n) if n else b""
            injected = False
            if method == "POST" and not self.headers.get("content-encoding"):
                body, injected = inject(body, self.path, cache_on)
            headers = {k: v for k, v in self.headers.items()
                       if k.lower() in ("authorization", "content-type", "accept", "openai-beta", "user-agent",
                                        "http-referer", "x-title")
                       and not (upstream and k.lower() == "authorization")}
            if upstream and self.headers.get(RUN_HEADER):   # the shim logs each call with its run
                headers[RUN_HEADER] = self.headers[RUN_HEADER]
            headers["Accept-Encoding"] = "identity"   # so the stream can be read as it passes
            headers["Content-Length"] = str(len(body))
            for attempt in range(tries):
                t0, conn, status, final, error = time.time(), None, None, None, None
                try:
                    conn, r = self._connect(method, body, headers)
                    status = r.status
                    streaming = "text/event-stream" in (r.getheader("content-type") or "")
                    sse, chunks = SSE(), []
                    try:
                        while True:
                            chunk = r.read1(65536) if hasattr(r, "read1") else r.read(65536)
                            if not chunk:
                                break
                            chunks.append(chunk)
                            if streaming:
                                sse.feed(chunk)
                    except (OSError, http.client.HTTPException) as e:
                        error = f"{type(e).__name__}: {e}"[:300]
                    final = sse.final
                    if not streaming and chunks:
                        try:
                            v = json.loads(b"".join(chunks))
                            final = v if isinstance(v, dict) and "usage" in v else None
                        except ValueError:
                            pass
                    # A reply OpenRouter accepted but couldn't finish is asked for again, the same request, before
                    # anything of it reaches the agent. Passed on, it would leave a failed reply's partial output in
                    # Codex's history, and Codex's own retry would then end the conversation with it, which Anthropic
                    # refuses ("assistant message prefill"). So the whole reply is read before it is passed on.
                    why = failed(sse) if streaming and status == 200 and method == "POST" else None
                    if why and attempt + 1 < tries:
                        if conn is not None:
                            conn.close()
                        self._log(t0, status, error, injected, body, final, retried=why)
                        time.sleep(backoff_s * (attempt + 1))
                        continue
                    self._send(status, r.getheaders(), chunks)
                except Exception as e:   # the agent sees a dropped connection, as it would without the proxy
                    error = error or f"{type(e).__name__}: {e}"[:300]
                    self.close_connection = True
                finally:
                    if conn is not None:
                        conn.close()
                if method == "POST":
                    self._log(t0, status, error, injected, body, final)
                return

        def do_POST(self):
            self._forward("POST")

        def do_GET(self):
            self._forward("GET")

        def log_message(self, *a):
            pass
    return H


def charges(log_path, run):
    """{calls, cost, missing, input_tokens, cached_tokens, cache_write_tokens, output_tokens}: what OpenRouter charged
    for one run's calls (rows whose `run` is `run`). `calls` counts the replies OpenRouter accepted (HTTP 200); one
    with no final usage (a stream cut off) is `missing`, as its charge isn't known. A refused call (4xx, 5xx) or one
    that never reached OpenRouter is charged nothing."""
    out = {"calls": 0, "cost": 0.0, "missing": 0, "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0,
           "output_tokens": 0}
    if not os.path.exists(log_path):
        return out
    with open(log_path) as f:
        for line in f:
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if row.get("run") != run or row.get("http") != 200:
                continue
            out["calls"] += 1
            if row.get("cost") is None:
                out["missing"] += 1
                continue
            out["cost"] += float(row["cost"])
            for k in ("input_tokens", "cached_tokens", "cache_write_tokens", "output_tokens"):
                out[k] += int(row.get(k) or 0)
    out["cost"] = round(out["cost"], 8)
    return out


def serve(port, log_path, bind="127.0.0.1", cache_on=True, upstream=None):
    srv = ThreadingHTTPServer((bind, port), make_handler(log_path, cache_on, upstream=upstream))
    srv.daemon_threads = True
    srv.serve_forever()


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("port", type=int)
    p.add_argument("log")
    p.add_argument("--bind", default="127.0.0.1")
    p.add_argument("--no-cache", action="store_true", help="forward and log only; add no cache_control")
    a = p.parse_args(argv)
    serve(a.port, a.log, a.bind, not a.no_cache)


if __name__ == "__main__":
    sys.exit(main())
