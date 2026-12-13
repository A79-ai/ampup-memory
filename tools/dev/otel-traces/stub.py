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
            # Every call answers alike, as a model often does: a reader must still see each call's reply.
            # A fact check's statement that says how a test run went is judged the second choice (not a fact), so
            # the check sees statements kept and dropped.
            pick = 1 if "ran green" in json.dumps(body.get("state", "")) else 0
            ans = [
                {"name": q["name"], "type": "predicate", "probability": 0.8}
                if q["type"] == "predicate"
                else {"name": q["name"], "type": "choice",
                      "choice": q["choices"][min(pick, len(q["choices"]) - 1)]["value"], "confidence": 0.7}
                for q in body.get("questions", [])
            ]
            return self.reply(200, {"model": "stub-decider-1", "answers": ans,
                                    "usage": {"prompt_tokens": 120, "completion_tokens": 8, "cost": 0.0001}})
        # A replay that asks for a refusal (replay.ts) gets one naming a link, a host, an address, an IPv6 address
        # and a key, as a provider's error might: none of it may reach the caller.
        if "refuse this replay" in json.dumps(body):
            return self.reply(400, {"error": {"message": "stub: refused, see https://models.internal.example/v1/x?key=sk-stub-secret on gw.internal.example or 10.1.2.3:8443 or [fd00::1]:443 with sk-proj-stubKEY123 and api_key=stub-query-secret"}})
        seen["chat"] += 1
        if seen["chat"] == 1:
            return self.reply(400, {"error": {"message": "stub: the first chat call is refused"}})
        rows = [{"kind": "owner", "feature": "payments on-call",
                 "value": "Sam is on call for the payments API this week",
                 "quote": "Sam is on call for the payments API this week"}]
        # A pull request's text (check.sh's): three statements, which a fact check then judges one by one.
        if "retries a failed step three times" in json.dumps(body):
            rows = [{"kind": "how_it_works", "feature": "deploy job", "value": v, "quote": v} for v in (
                "The deploy job retries a failed step three times",
                "The gateway times a request out after 30 seconds",
                "CI ran green on the branch")]
        content = json.dumps({"rows": rows})
        return self.reply(200, {"id": "stub", "model": "stub-chat-1",
                                "choices": [{"index": 0, "finish_reason": "stop",
                                             "message": {"role": "assistant", "content": content}}],
                                "usage": {"prompt_tokens": 900, "completion_tokens": 40, "cost": 0.0002}})


http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
