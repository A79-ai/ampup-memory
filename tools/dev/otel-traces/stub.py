"""A model for tools/dev/otel-traces/check.sh: OpenAI-compatible chat completions and the decisions API, answering
at once and the same way each time. The first chat call is refused, so a failed call's span is checked too."""
import json
import sys
import http.server

port = int(sys.argv[1])
seen = {"chat": 0, "decisions": 0}


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, obj):
        out = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        print(self.path, flush=True)
        if self.path.endswith("/decisions"):
            seen["decisions"] += 1
            n = seen["decisions"]
            # Each call answers a little differently, as a model does: replies that repeat are not told apart.
            ans = [
                {"name": q["name"], "type": "predicate", "probability": round(0.5 + (n % 40) / 100, 2)}
                if q["type"] == "predicate"
                else {"name": q["name"], "type": "choice", "choice": q["choices"][0]["value"], "confidence": round(0.5 + (n % 40) / 100, 2)}
                for q in body.get("questions", [])
            ]
            return self.reply(200, {"model": "stub-decider-1", "answers": ans,
                                    "usage": {"prompt_tokens": 120, "completion_tokens": 8, "cost": 0.0001}})
        seen["chat"] += 1
        if seen["chat"] == 1:
            return self.reply(400, {"error": {"message": "stub: the first chat call is refused"}})
        content = json.dumps({"rows": [{"kind": "owner", "feature": "payments on-call",
                                        "value": f"Sam is on call for the payments API this week (answer {seen['chat']})",
                                        "quote": "Sam is on call for the payments API this week"}]})
        return self.reply(200, {"id": "stub", "model": "stub-chat-1",
                                "choices": [{"index": 0, "finish_reason": "stop",
                                             "message": {"role": "assistant", "content": content}}],
                                "usage": {"prompt_tokens": 900, "completion_tokens": 40, "cost": 0.0002}})


http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
