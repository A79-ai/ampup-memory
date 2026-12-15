"""A stand-in model for harness-e2e (OpenAI-compatible chat completions and the decisions API), answering at once and
the same way each time, so the suite needs no model and no key.

It knows the three kinds of task of traces.py by their words, and answers the engine's advice prompts by them: the
map puts each task in its kind's situation, a note for a situation says that kind's fix, the router names the kind a
question is of (`none` for a question of none of them), and the fit check says yes only when the advice is for the
question's kind. Every other prompt (extraction, judges, grading) gets `{}`: nothing extracted, nothing judged.

    stub.py PORT LOG    every prompt and reply is appended to LOG as JSON lines
"""

import http.server
import json
import re
import sys

# kind of task -> (category, situation, words that name it, the note's step)
KINDS = {
    "billing-tests": ("billing", "run-tests", r"\b(pytest|tests?|test suite)\b",
                      "start the test database with `docker compose up -d db` before running pytest"),
    "infra-plan": ("infra", "terraform-plan", r"\b(terraform|plan)\b",
                   "run `terraform init -reconfigure` when the plan says the backend changed, then plan again"),
    "web-api-types": ("web", "api-types", r"\b(type-?check|type errors?)\b",
                      "regenerate the API types with `npm run gen:api` before fixing a type error by hand"),
}


def kind_of(text):
    for k, (_, _, words, _) in KINDS.items():
        if re.search(words, text, re.I):
            return k
    return None


def key(k):
    return f"{KINDS[k][0]}/{KINDS[k][1]}"


def fenced(prompt):
    """The data between a prompt's two fence lines."""
    m = re.search(r"^-----\s*(\w+)\s*-----\n(.*?)\n-----\s*\1", prompt, re.S | re.M)
    return m.group(2) if m else prompt


def answer(p):
    if p.startswith("You keep the map"):
        tasks = re.findall(r"^(T\d+): (.*)$", fenced(p), re.M)
        assign = {t: list(KINDS[kind_of(text) or "billing-tests"][:2]) for t, text in tasks}
        m = {}
        for k, (cat, sit, _, _) in KINDS.items():
            m.setdefault(cat, {"description": cat, "situations": {}})["situations"][sit] = {"when": k}
        return json.dumps({"map": m, "assign": assign})
    if p.startswith("You write advice") or p.startswith("You keep an advice note"):
        m = re.search(r'situation, "([^"]+)"', p)
        k = next((k for k, v in KINDS.items() if m and m.group(1) == f"{v[0]}: {v[1]}"), None) or kind_of(p)
        runs = ", ".join(f"R{n}" for n in range(1, 41))
        return (f"# Advice\n\n## When\n{k}\n\n## Steps\n1. [how-to] {KINDS[k][3]} (runs: {runs})\n\n"
                f"## Pitfalls\nfixing the symptom before the cause\n")
    if "Which one line is the kind of task" in p:
        k = kind_of(fenced(p).split("\nAsked:")[0])
        return f"`{key(k)}`" if k and f"`{key(k)}`" in p else "none"
    if "Is the advice for this very task" in p:
        body = fenced(p)
        req = re.search(r"Request: (.*)", body)
        when = re.search(r"The advice's When:\n(.*)", body)
        k = kind_of(req.group(1)) if req else None
        return "yes" if k and when and when.group(1).strip() == k else "no"
    if p.startswith("An AI coding agent was given each request"):
        # A request is accepted when the person's next message thanks the agent or says it works.
        reqs = json.loads(fenced(p)).get("requests", [])
        return json.dumps({str(r["n"]): {"why": "stub", "grade": "accepted" if re.search(
            r"\b(thanks|works)\b", r.get("next message", ""), re.I) else "neither"} for r in reqs})
    if p.startswith("Below are the kinds of task"):
        return json.dumps({"conversation": []})
    return "{}"


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if self.path.endswith("/decisions"):
            ans = [{"name": q["name"], "type": "predicate", "probability": 0.8} if q["type"] == "predicate" else
                   {"name": q["name"], "type": "choice", "choice": q["choices"][0]["value"], "confidence": 0.7}
                   for q in body.get("questions", [])]
            out = {"model": "stub", "answers": ans, "usage": {"prompt_tokens": 1, "completion_tokens": 1}}
        else:
            msgs = body.get("messages") or []
            p = "\n".join(m["content"] if isinstance(m.get("content"), str) else json.dumps(m.get("content"))
                          for m in msgs)
            r = answer(p)
            LOG.write(json.dumps({"path": self.path, "prompt": p[:4000], "reply": r[:400]}) + "\n")
            LOG.flush()
            out = {"id": "stub", "model": "stub", "choices": [{"index": 0, "finish_reason": "stop",
                                                              "message": {"role": "assistant", "content": r}}],
                   "usage": {"prompt_tokens": len(p) // 4, "completion_tokens": len(r) // 4}}
        b = json.dumps(out).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)


if __name__ == "__main__":
    LOG = open(sys.argv[2], "a")
    http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
