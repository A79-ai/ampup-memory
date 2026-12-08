"""DolphinBench's judge, served by Codex: a local endpoint shaped like the Azure OpenAI deployment the grader calls.

DolphinBench grades semantic checks with GPT-5.6 Sol at medium reasoning on Azure (`graders/llm_judge.py`,
backend `azure`). This endpoint takes the same request (`POST /openai/deployments/<model>/chat/completions`,
the grader's system and user messages, its reasoning effort) and answers it with one `codex exec` of that model
and effort on the ChatGPT sign-in, so the grader's code, prompts, model and effort stay as they are and only the
transport changes. The system message goes in as the conversation's developer instructions, the user message as
the prompt; the run has no tools. The ChatGPT sign-in limits each model's use: a 429 waits and tries again,
backing off up to RATE_WAIT seconds in all, so grading pauses rather than fails while the limit lasts. Any other
failed run answers 503, which the grader retries.

    python -m evals.adapters.dolphinbench.judge_shim --port 18555    # stand-alone; the adapter starts its own
"""
import argparse
import json
import os
import re
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from evals.adapters.dolphinbench import codex

PATH = re.compile(r"^/openai/deployments/([^/]+)/chat/completions")
RATE_WAIT = int(os.environ.get("DOLPHINBENCH_JUDGE_RATE_WAIT", 3 * 3600))


class Judge:
    def __init__(self, workers=2):
        self.slots = threading.BoundedSemaphore(workers)
        self.cwd = tempfile.mkdtemp(prefix="dolphinbench-judge-")
        self.calls = 0
        self.lock = threading.Lock()

    def answer(self, model, body):
        msgs = body.get("messages") or []
        system = "\n\n".join(m["content"] for m in msgs if m.get("role") == "system")
        user = "\n\n".join(m["content"] for m in msgs if m.get("role") == "user")
        waited, pause = 0, 30
        while True:
            with self.slots:
                r = codex.run(user, model, body.get("reasoning_effort") or "medium", self.cwd, instructions=system,
                              timeout=600)
            if "429" not in (r["error"] or "") or waited >= RATE_WAIT:
                break
            time.sleep(pause)
            waited += pause
            pause = min(pause * 2, 600)
        with self.lock:
            self.waited = getattr(self, "waited", 0) + waited
        with self.lock:
            self.calls += 1
        if r["error"] or not r["text"].strip():
            return None, r["error"] or "empty judge reply"
        u = r["usage"]
        return {"id": f"codex-judge-{self.calls}", "object": "chat.completion", "model": model,
                "choices": [{"index": 0, "finish_reason": "stop",
                             "message": {"role": "assistant", "content": r["text"]}}],
                "usage": {"prompt_tokens": u.get("input_tokens", 0),
                          "completion_tokens": u.get("output_tokens", 0),
                          "total_tokens": u.get("input_tokens", 0) + u.get("output_tokens", 0),
                          "prompt_tokens_details": {"cached_tokens": u.get("cached_input_tokens", 0)},
                          "completion_tokens_details": {"reasoning_tokens": u.get("reasoning_output_tokens", 0)}},
                "transport": "codex exec (ChatGPT sign-in)"}, None


def serve(port=0, workers=2):
    """Start the endpoint on 127.0.0.1 in a thread; returns (server, base URL)."""
    judge = Judge(workers)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_POST(self):
            m = PATH.match(self.path)
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            if not m:
                return self._send(404, {"error": {"message": f"no route {self.path}"}})
            out, err = judge.answer(m.group(1), body)
            if out is None:
                return self._send(503, {"error": {"message": err}})
            self._send(200, out)

        def _send(self, code, value):
            data = json.dumps(value).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.judge = judge
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=18555)
    ap.add_argument("--workers", type=int, default=2)
    a = ap.parse_args()
    srv, url = serve(a.port, a.workers)
    print(f"judge endpoint at {url} (AZURE_OPENAI_ENDPOINT); Ctrl-C to stop", flush=True)
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        srv.shutdown()
