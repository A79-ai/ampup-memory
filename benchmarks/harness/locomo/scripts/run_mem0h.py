"""Run Mem0's own benchmark harness (mem0ai/memory-benchmarks) with Mem0 swapped out.

Same questions, answer prompt, judge prompt and top-k as Mem0's published runs; only what `search` returns changes.

    BENCH_ARM=facts MEMSTORE_URL=http://127.0.0.1:18800 \
      python3 run_mem0h.py <mem0 harness dir> locomo|longmemeval <corpus episodes.jsonl> -- <the harness's own flags>

Arms (BENCH_ARM):
  facts  memstore's extracted facts only (POST /search over the conversation's or question's own scope, no source
         snippets or passages), each dated by the session it came from.
  full   no memory: every turn of the history, in order, each dated by its session (the whole history in context,
         through the same answer prompt).

`add` writes nothing: the memstore store is built beforehand (`ampup-memory load` + `extract`), and the full arm reads
the corpus. The answerer and judge go wherever OPENAI_BASE_URL points (a local claude -p endpoint).
"""
import json
import os
import re
import sys
from collections import defaultdict
from datetime import datetime, timezone

import aiohttp

ARM = os.environ.get("BENCH_ARM", "facts")
URL = os.environ.get("MEMSTORE_URL", "http://127.0.0.1:18800")
# MEMSTORE_SCOPE_MAP: a JSON file {scope: server url}, for memory split across several stores
SCOPE_MAP = json.load(open(os.environ["MEMSTORE_SCOPE_MAP"])) if os.environ.get("MEMSTORE_SCOPE_MAP") else {}


def iso(us):
    return datetime.fromtimestamp(us / 1e6, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


class Corpus:
    def __init__(self, path):
        self.when = {}                      # episode id -> occurred_at (µs)
        self.by_scope = defaultdict(list)   # scope -> [(occurred_at, body)]
        for line in open(path):
            e = json.loads(line)
            self.when[e["episode_id"]] = e["occurred_at"]
            self.by_scope[e["scope"]].append((e["occurred_at"], e["body"]))
        for v in self.by_scope.values():
            v.sort()


def scope_of(bench, user_id):
    if bench == "locomo":   # locomo_<conv idx>_<run id>
        return f"team:locomo_c{int(user_id.split('_')[1])}"
    qid = re.match(r"longmemeval_(.+)_[^_]+$", user_id).group(1)   # longmemeval_<question id>_<run id>
    return "team:q_" + re.sub(r"[^a-z0-9]+", "_", qid.lower()).strip("_")


def make_client(bench, corpus):
    class MemstoreClient:
        def __init__(self, *a, **kw):
            self.session = None
            self.mode = "memstore"

        async def __aenter__(self):
            return self

        async def __aexit__(self, *exc):
            await self.close()

        async def close(self):
            if self.session:
                await self.session.close()

        async def add(self, messages, user_id, **kw):
            return {"results": []}   # built beforehand

        async def delete_user(self, user_id):
            return True

        async def search(self, query, user_id, top_k=200, rerank=None, score_debug=False, **kw):
            sc = scope_of(bench, user_id)
            if ARM == "full":
                out = []
                # one entry per session: its whole text under its date
                for i, (when, body) in enumerate(corpus.by_scope[sc]):
                    out.append({"memory": "\n" + body, "id": f"s{i}", "created_at": iso(when), "score": 0})
                # format_search_results sorts by score (stable), so the history keeps its order
                return out
            if self.session is None:
                self.session = aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=600))
            for attempt in range(5):
                try:
                    async with self.session.post(f"{SCOPE_MAP.get(sc, URL)}/search?scope={sc}",
                                                 json={"calls": [[query, top_k, None, 0]]}) as r:
                        r.raise_for_status()
                        body = await r.json()
                    if "replies" not in body:
                        raise RuntimeError(f"search: {str(body)[:200]}")
                    hits = body["replies"][0] or []
                    break
                except Exception:
                    if attempt == 4:
                        raise
            # a hit groups the facts that corroborate or neighbour it under `facts`: each is a memory of its own,
            # in the order search ranked them, up to top_k in all (Mem0's top-k counts memories)
            flat = []
            for h in hits:
                flat.append(h)
                flat.extend(h.get("facts") or [])
            hits = flat[:top_k]
            out = []
            for rank, f in enumerate(hits):
                src = f.get("source_episodes") or []
                when = next((corpus.when[e] for e in src if e in corpus.when), None) or f.get("valid_from")
                # the fact as stored: what it is about, the relation, its value, and the line it was read from
                text = f"{f.get('entity', '')} — {f.get('predicate', '')}: {f.get('value', '')}"
                if f.get("quote"):
                    text += f' (said: "{f["quote"]}")'
                m = {"memory": text, "id": f.get("id") or f"{rank}", "score": len(hits) - rank}
                if when:
                    m["created_at"] = iso(when)
                out.append(m)
            return out

    return MemstoreClient


def patch_lme_prompts():
    """The one change to Mem0's LongMemEval prompts. Claude models refuse them as written: the answer prompt demands
    the model's full reasoning written out in <mem_thinking> tags and the judge's in <judge_thinking> tags, which
    Claude's safety classifier refuses as reasoning extraction (Fable 5.2 and Opus 5.5 refuse every call). Here the
    same steps are worked through in the model's own thinking and only the answer (or verdict) is written. Every other
    word of both prompts is Mem0's."""
    from benchmarks.longmemeval import prompts as P
    a = P.ANSWER_GENERATION_PROMPT
    swaps = [("Before answering, reason step-by-step inside <mem_thinking> tags:",
              "Before answering, work through these steps in your own thinking (do not write them out):"),
             ("The user will only see text outside the <mem_thinking> tags.", "The user sees only your answer."),
             ("Show date arithmetic in <mem_thinking>.", "Do the date arithmetic carefully."),
             ("Build a numbered list in <mem_thinking>", "Build a numbered list in your thinking"),
             ("IMPORTANT: You MUST provide your full thinking in <mem_thinking> tags BEFORE giving your answer.; "
              "Reasoning and answer:", "Answer:")]
    for old, new in swaps:
        assert old in a, old
        a = a.replace(old, new)
    assert "mem_thinking" not in a
    P.ANSWER_GENERATION_PROMPT = a
    j, old = P.JUDGE_PROMPT, ('Think step-by-step in <judge_thinking> tags, then give your final verdict as exactly '
                              '"yes" or "no" on a new line after the closing tag.')
    assert old in j
    P.JUDGE_PROMPT = j.replace(old, 'Work through it in your own thinking, then reply with only your final verdict: '
                                    'exactly "yes" or "no".')


def main():
    harness, bench, corpus_path = sys.argv[1:4]
    rest = sys.argv[sys.argv.index("--") + 1:] if "--" in sys.argv else []
    sys.path.insert(0, harness)
    os.chdir(harness)
    import importlib
    R = importlib.import_module(f"benchmarks.{bench}.run")
    R.Mem0Client = make_client(bench, Corpus(corpus_path))
    if bench == "longmemeval":
        patch_lme_prompts()
    sys.argv = [f"benchmarks.{bench}.run", *rest]
    R.main()


if __name__ == "__main__":
    main()
