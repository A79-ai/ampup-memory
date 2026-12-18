"""A local OpenAI-compatible /v1/chat/completions answered by `claude -p` on the Claude Code subscription.

    CLAUDE_CODE_OAUTH_TOKEN=... python3 -I claude_api.py --port 18710 --workers 12 --log calls.jsonl \
        [--fallback claude-opus-5-5]

Each call: one `claude -p --model <request's model>` in an empty folder, no tools, no MCP servers, no user or project
settings, no session saved, one turn, a neutral system prompt
(the request's system message if it has one), the user message on stdin. A `response_format` JSON schema is appended
to the prompt as an instruction. A reply refused by the model's safety classifier (Claude Code's "safeguards flagged"
API error) is asked again of --fallback, and the log line says so (`fallback`). A usage-limit error waits and retries.
The log holds no prompt or reply.
"""
import argparse
import json
import os
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SYSTEM = "You are a helpful assistant."
REFUSED = ("safeguards flagged", "stopped by a safety classifier", "model_refusal")
LIMIT = ("usage limit", "rate limit", "rate_limit", "overloaded", "529", "too many requests")
KEEP_ENV = {"PATH", "HOME", "USER", "LANG", "TMPDIR", "CLAUDE_CODE_OAUTH_TOKEN"}
# `--setting-sources ""` keeps user and project settings out, but not managed (organization) settings: a managed
# setting that turns on the AmpUp Memory Claude Code plugin would record every benchmark call as a session. This
# turns its hooks off in each `claude -p` (public harness addition; the published runs did not set it).
QUIET = {"AMPUP_MEMORY_HOOKS": "off", "AMPUP_MEMORY_CAPTURE": "off"}


def text_of(content):
    if isinstance(content, str):
        return content
    return "".join(p.get("text", "") for p in content or [] if isinstance(p, dict))


def run_claude(model, system, prompt, timeout):
    env = {k: v for k, v in os.environ.items() if k in KEEP_ENV}
    env.update(QUIET)
    env["CLAUDE_CODE_MAX_OUTPUT_TOKENS"] = "32000"
    with tempfile.TemporaryDirectory() as d:
        r = subprocess.run(["claude", "-p", "--model", model, "--tools", "", "--max-turns", "1",
                            "--system-prompt", system, "--output-format", "stream-json", "--verbose",
                            "--setting-sources", "", "--strict-mcp-config", "--no-session-persistence"],
                           input=prompt, capture_output=True, text=True, cwd=d, env=env, timeout=timeout)
    result, refused, usage, texts, windows = None, False, {}, [], {}
    for line in r.stdout.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        t = e.get("type")
        if t == "rate_limit_event":
            info = e.get("rate_limit_info") or {}
            windows = {k: w.get("utilization") for k, w in (info.get("unifiedWindows") or {}).items()}
            windows["_status"] = info.get("status")
        elif t == "result":
            result = e
        elif t == "system" and e.get("subtype") == "model_refusal_no_fallback":
            refused = True
        elif t == "user":
            if any(m in json.dumps(e) for m in REFUSED):
                refused = True
        elif t == "assistant":
            texts.append(text_of((e.get("message") or {}).get("content")))
    reply = (result or {}).get("result") or ""
    is_error = bool((result or {}).get("is_error")) or result is None
    # Claude Code answers a used-up usage limit with a synthetic reply ("You've reached your Fable limit ...") and no
    # tokens: never an answer
    if any(m in reply for m in REFUSED) or "safeguards flagged" in reply:
        refused = True
    used_up = "reached your" in reply and "limit" in reply or windows.get("_status") == "rejected"
    if not refused and used_up:
        return {"reply": "", "refused": False, "error": True, "usage": {}, "usd": 0, "windows": windows,
                "limit": True, "stderr": "usage limit: " + reply[:200], "rc": r.returncode}
    if not refused and (result or {}).get("terminal_reason") == "api_error":
        # any other API error (a dropped connection, overload): transient, never an answer; tried again below
        return {"reply": "", "refused": False, "error": True, "usage": {}, "usd": 0, "windows": windows,
                "limit": False, "stderr": "rate limit (transient api error): " + reply[:200], "rc": r.returncode}
    return {"reply": reply, "refused": refused, "error": is_error, "usage": (result or {}).get("usage") or {},
            "usd": (result or {}).get("total_cost_usd"), "stderr": r.stderr[-300:], "rc": r.returncode,
            "windows": windows, "limit": False}


class Api:
    def __init__(self, a):
        self.a, self.sem, self.lock = a, threading.Semaphore(a.workers), threading.Lock()
        self.stopped = None

    def log(self, rec):
        with self.lock, open(self.a.log, "a") as f:
            f.write(json.dumps(rec) + "\n")

    def complete(self, req):
        msgs = req.get("messages") or []
        system = "\n\n".join(text_of(m.get("content")) for m in msgs if m.get("role") == "system") or SYSTEM
        turns = [m for m in msgs if m.get("role") != "system"]
        prompt = text_of(turns[-1].get("content")) if len(turns) == 1 else "\n\n".join(
            f"[{m.get('role')}]\n{text_of(m.get('content'))}" for m in turns)
        rf = req.get("response_format") or {}
        if rf.get("type") == "json_schema":
            schema = (rf.get("json_schema") or {}).get("schema")
            prompt += ("\n\nReply with only a JSON object (no prose, no code fence) matching this JSON schema:\n"
                       + json.dumps(schema))
        elif rf.get("type") == "json_object":
            prompt += "\n\nReply with only a JSON object (no prose, no code fence)."
        model = req.get("model", "claude-opus-5-5").split("/")[-1].replace(".", "-")
        used, fallback, waits = model, False, 0
        if self.stopped:
            return 429, {"error": {"message": f"stopped: {self.stopped}"}}
        with self.sem:
            t0 = time.time()
            while True:
                try:
                    out = run_claude(used, system, prompt, self.a.timeout)
                except subprocess.TimeoutExpired:
                    out = {"reply": "", "refused": False, "error": True, "usage": {}, "usd": None,
                           "stderr": "timeout", "rc": None, "windows": {}, "limit": False}
                # the guard: stop everything once a usage window passes --stop-at, or a limit is hit
                high = {k: v for k, v in (out.get("windows") or {}).items()
                        if not k.startswith("_") and (v or 0) >= self.a.stop_at}
                if high or out.get("limit"):
                    self.stopped = f"usage {high or out['stderr'][:120]} at {time.strftime('%H:%M:%S')}"
                    print("STOPPED:", self.stopped, flush=True)
                if out["refused"] and self.a.fallback and not fallback:
                    used, fallback = self.a.fallback, True
                    continue
                low = (out["reply"] + out["stderr"]).lower()
                if (out["error"] and not out["refused"] and not out.get("limit") and any(m in low for m in LIMIT)
                        and waits < 5):
                    waits += 1
                    time.sleep(30 * waits)
                    continue
                break
        reply = "" if out["refused"] else out["reply"]   # never hand a refusal notice back as an answer
        if rf.get("type") in ("json_schema", "json_object"):
            s, e = reply.find("{"), reply.rfind("}")
            if s >= 0 and e > s:
                reply = reply[s:e + 1]
        u = out["usage"]
        self.log({"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "model": model, "answered_by": used, "fallback": fallback,
                  "refused": out["refused"], "error": out["error"] and not reply, "secs": round(time.time() - t0, 1),
                  "in": (u.get("input_tokens") or 0) + (u.get("cache_read_input_tokens") or 0)
                  + (u.get("cache_creation_input_tokens") or 0), "out": u.get("output_tokens"), "usd": out["usd"],
                  "waits": waits, "windows": out.get("windows"),
                  "detail": None if reply else (out["stderr"] or out["reply"])[:300]})
        if not reply:
            return 502, {"error": {"message": "no reply: " + (out["stderr"] or out["reply"])[:300]}}
        return 200, {"id": f"claude-api-{int(time.time() * 1000)}", "object": "chat.completion", "model": used,
                     "choices": [{"index": 0, "finish_reason": "stop",
                                  "message": {"role": "assistant", "content": reply}}],
                     "usage": {"prompt_tokens": u.get("input_tokens") or 0,
                               "completion_tokens": u.get("output_tokens") or 0}}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, default=18710)
    p.add_argument("--workers", type=int, default=12)
    p.add_argument("--timeout", type=int, default=900)
    p.add_argument("--log", required=True)
    p.add_argument("--fallback", default="claude-sonnet-5-5")
    p.add_argument("--stop-at", type=float, default=0.85,
                   help="refuse every call once any usage window's utilization reaches this")
    a = p.parse_args()
    api = Api(a)

    class H(BaseHTTPRequestHandler):
        def log_message(self, *x):
            pass

        def do_POST(self):
            if not self.path.rstrip("/").endswith("/chat/completions"):
                self.send_response(404)
                self.end_headers()
                return
            req = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
            code, body = api.complete(req)
            data = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    srv = ThreadingHTTPServer(("127.0.0.1", a.port), H)
    print(f"claude -p at http://127.0.0.1:{a.port}/v1 ({a.workers} at once, fallback {a.fallback}), log {a.log}",
          flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
