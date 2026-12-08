"""tau2-bench with memstore as the knowledge base: `--retrieval-config memstore` or `memstore_goal`.

    MEMSTORE_URL=http://127.0.0.1:8080/mcp uv run python harness/evals/tau/memstore_tau.py run \
        --domain banking_knowledge --retrieval-config memstore --agent-llm ... --user-llm ...

Arguments are tau2's own (`tau2 run --help`); this only adds the config before tau2's CLI starts.
The KB_search tool, its result format and the prompt are bm25's, so only the ranking differs: the
retriever asks memstore's `find: passages` (keyword and meaning, rank-fused) and maps each hit's
source `kb:<document id>` (harness/evals/tau/kb_to_episodes.py) back to the document. memstore
returns no score, so the score shown is by rank. The server must be serving the KB's scope.

`memstore_goal` reads a goal's memory: a goal build's branch snapshot (this harness:
`python -m evals build tau2-banking`), with the goal's facts and its AIP procedures.
- **The playbook.** The system prompt carries the goal's skills as memstore compiled them from the documents
  (MCP `skills`): each one's When, Steps and If, as the hand-compiled playbook was served. Its AIP step graph
  stays in memstore, named by id, and its Sources list is left out: with both, the skills are about 570k
  tokens, and the prose alone about 155k.
- **KB_search.** It ranks documents by fusing two memstore searches: passages, and the goal's facts, each fact
  counting for the documents it was extracted from (`MEMSTORE_EPISODES` maps episodes to documents).

`memstore_advice` is `memstore`'s KB_search exactly, plus the advice memstore chose for the task, in the system
prompt (an "Advice for this kind of request" section): `$MEMSTORE_ADVICE_DIR/<task id>.md`, routed before the run
(memstore's `POST /advice` on the task's opening request) and pinned by sha256. The adapter checks the folder
against the arm's pin and passes each file's sha256 in MEMSTORE_ADVICE_SHA256S (JSON, file name -> sha256); a file
that isn't the one pinned stops the run.

MEMSTORE_HEADERS (JSON) are sent with every request: `x-memstore-org`, `-team` and `-at` pin a workspace
snapshot served by `memstore serve --workspaces`. A `serve --local` store serves one scope and takes none.
"""

import hashlib
import json
import os
import pathlib
import re
import urllib.request
from typing import Any, Dict, List, Tuple

from tau2.domains.banking_knowledge import retrieval as R
from tau2.knowledge.pipeline import RetrievalPipeline
from tau2.knowledge.registry import register_retriever
from tau2.knowledge.retrievers.base import BaseRetriever

URL = os.environ.get("MEMSTORE_URL", "http://127.0.0.1:8080/mcp")
HEADERS = json.loads(os.environ.get("MEMSTORE_HEADERS") or "{}")
# How passages are ranked, as the arm asks (`recency`, `diverse`): a reproduction of memstore 702bc48 ranks by
# match alone.
RANKING = json.loads(os.environ.get("MEMSTORE_RANKING") or "{}")
# The goal whose memory `memstore_goal` reads, and the corpus its episodes came from.
GOAL = os.environ.get("MEMSTORE_GOAL", "banking-service")
EPISODES = os.environ.get("MEMSTORE_EPISODES")
# Fact hits asked for per search: each counts for the documents it came from.
FACTS = 30
# Reciprocal-rank fusion constant: passages and facts are ranked on one scale.
RRF_K = 60
# Hits come 20 at a time, one per document; top_k of them are kept.
LIMIT = 20
PROMPT = pathlib.Path(__file__).with_name("classic_rag_memstore.md")
GOAL_PROMPT = pathlib.Path(__file__).with_name("classic_rag_memstore_goal.md")
PLAYBOOK_MARK = "<<MEMSTORE_GOAL_PLAYBOOK>>"
ADVICE_PROMPT = pathlib.Path(__file__).with_name("classic_rag_memstore_advice.md")
ADVICE_MARK = "<<MEMSTORE_ADVICE>>"


def _call(tool: str, arguments: Dict[str, Any], url: str = URL) -> str:
    """One MCP tool call's text."""
    req = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}
    r = urllib.request.Request(url, json.dumps(req).encode(), {"Content-Type": "application/json", **HEADERS})
    with urllib.request.urlopen(r, timeout=120) as resp:
        reply = json.load(resp)
    if "error" in reply or reply["result"].get("isError"):
        raise RuntimeError(f"memstore {tool} failed: {json.dumps(reply)[:500]}")
    return reply["result"]["content"][0]["text"]


@register_retriever("memstore")
class MemstoreRetriever(BaseRetriever):
    def __init__(self, query_key: str = "query", top_k: int = 10, url: str = URL, **kwargs):
        super().__init__(query_key=query_key, top_k=top_k, url=url, **kwargs)
        self.query_key, self.top_k, self.url = query_key, top_k, url

    def retrieve(self, input_data: Dict[str, Any], state: Dict[str, Any]) -> List[Tuple[str, float]]:
        query = input_data.get(self.query_key)
        if not query or not query.strip():
            return []
        known = state["doc_content_map"]
        out: List[Tuple[str, float]] = []
        for hit in self._passages(query):
            doc = hit.get("source", "").removeprefix("kb:")
            if doc in known and doc not in (d for d, _ in out):
                out.append((doc, 1.0 / (len(out) + 1)))
                if len(out) == self.top_k:
                    break
        return out

    def _passages(self, text: str) -> List[Dict[str, Any]]:
        q = {"query": {"find": "passages", "text": text, "limit": LIMIT, **RANKING}}
        return json.loads(_call("query_memory", q, self.url))["results"]


def _episode_docs() -> Dict[str, str]:
    """Episode id -> document id, from the corpus the build loaded (`kb:<document id>` sources)."""
    out: Dict[str, str] = {}
    if EPISODES:
        with open(EPISODES) as f:
            for line in f:
                e = json.loads(line)
                if e.get("source", "").startswith("kb:"):
                    out[e["episode_id"]] = e["source"][3:]
    return out


@register_retriever("memstore_goal")
class MemstoreGoalRetriever(MemstoreRetriever):
    """Documents ranked by passages and by the goal's facts, fused by reciprocal rank."""

    def __init__(self, query_key: str = "query", top_k: int = 10, url: str = URL, **kwargs):
        super().__init__(query_key=query_key, top_k=top_k, url=url, **kwargs)
        self.docs_of = _episode_docs()

    def retrieve(self, input_data: Dict[str, Any], state: Dict[str, Any]) -> List[Tuple[str, float]]:
        query = input_data.get(self.query_key)
        if not query or not query.strip():
            return []
        known = state["doc_content_map"]
        score: Dict[str, float] = {}
        seen: List[str] = []
        for hit in self._passages(query):
            doc = hit.get("source", "").removeprefix("kb:")
            if doc in known and doc not in seen:
                seen.append(doc)
        for rank, doc in enumerate(seen):
            score[doc] = score.get(doc, 0) + 1 / (RRF_K + rank + 1)
        facts = json.loads(_call("search_memory", {"query": query, "k": FACTS}, self.url))
        ranked: List[str] = []
        for f in facts if isinstance(facts, list) else []:
            for ep in f.get("source_episodes") or []:
                doc = self.docs_of.get(ep)
                if doc in known and doc not in ranked:
                    ranked.append(doc)
        for rank, doc in enumerate(ranked):
            score[doc] = score.get(doc, 0) + 1 / (RRF_K + rank + 1)
        best = sorted(score, key=lambda d: -score[d])[: self.top_k]
        return [(d, score[d]) for d in best]


def _prose(skill: str) -> str:
    """A skill as memstore serves it, without its AIP step graph and Sources list: When, Steps, If, and the
    line naming the graph."""
    skill = skill.split("\n## AIP step graph", 1)[0]
    return re.sub(r"\n\n\*\*Sources:\*\*[^\n]*(\n(?!\n)[^\n]*)*", "", skill).strip()


def _playbook(url: str = URL, goal: str = GOAL) -> str:
    """The goal's skills as memstore serves them (MCP `skills`), in prose (`_prose`)."""
    index = _call("skills", {}, url)
    slugs = re.findall(r"^- `([^`]+)`:", index, flags=re.M)
    parts = [f"# Rho-Bank playbook: {len(slugs)} procedures memstore compiled for the goal `{goal}`\n"]
    for slug in slugs:
        parts.append(_prose(_call("skills", {"goal": goal, "skill": slug}, url)))
    return "\n\n".join(parts)


def _goal_prompt(template_path, knowledge_base, task=None) -> str:
    text = R.standard_prompt(template_path, knowledge_base, task)
    if PLAYBOOK_MARK in text:
        global _PLAYBOOK
        if _PLAYBOOK is None:
            _PLAYBOOK = _playbook()
            out = os.environ.get("MEMSTORE_PLAYBOOK_OUT")  # the playbook as served, for trace_store.add_prompt
            if out and not os.path.exists(out):
                pathlib.Path(f"{out}.{os.getpid()}").write_text(_PLAYBOOK)
                os.replace(f"{out}.{os.getpid()}", out)
        text = text.replace(PLAYBOOK_MARK, _PLAYBOOK)
    return text


_PLAYBOOK = None


def advice_for(task_id: str, folder: str = None, pins: Dict[str, str] = None) -> str:
    """The advice pinned for a task: `<folder>/<task id>.md`, which must have the sha256 its pin names."""
    folder = folder or os.environ.get("MEMSTORE_ADVICE_DIR")
    pins = pins if pins is not None else json.loads(os.environ.get("MEMSTORE_ADVICE_SHA256S") or "{}")
    if not folder:
        raise RuntimeError("memstore_advice needs MEMSTORE_ADVICE_DIR, the arm's served advice")
    name = f"{task_id}.md"
    path = pathlib.Path(folder) / name
    if not path.exists():
        raise RuntimeError(f"no advice for {task_id} in {folder}")
    data = path.read_bytes()
    if pins.get(name) != hashlib.sha256(data).hexdigest():
        raise RuntimeError(f"{path} isn't the advice the arm pinned")
    return data.decode().strip()


def _advice_prompt(template_path, knowledge_base, task=None) -> str:
    text = R.standard_prompt(template_path, knowledge_base, task)
    if task is None:
        # tau2 also builds an environment with no task, for the run's info block; every conversation's has its task
        return text.replace(ADVICE_MARK, "(Each conversation's own advice goes here.)")
    return text.replace(ADVICE_MARK, advice_for(task.id))


def _memstore_pipeline(knowledge_base, top_k: int = 10, kind: str = "memstore") -> RetrievalPipeline:
    pipeline = RetrievalPipeline({
        "document_preprocessors": [],
        "input_preprocessors": [],
        "retriever": {"type": kind, "params": {"top_k": top_k}},
        "postprocessors": [],
    })
    pipeline.index_documents(R.get_or_create_docs(knowledge_base))  # titles and contents for the results
    return pipeline


_create_kb_pipeline = R._create_kb_pipeline


def _create_kb_pipeline_with_memstore(spec, knowledge_base):
    if spec.type in ("memstore", "memstore_goal"):
        return _memstore_pipeline(knowledge_base, spec.top_k, spec.type)
    if spec.type == "memstore_advice":   # KB_search is memstore's exactly
        return _memstore_pipeline(knowledge_base, spec.top_k, "memstore")
    return _create_kb_pipeline(spec, knowledge_base)


R._create_kb_pipeline = _create_kb_pipeline_with_memstore
R.RETRIEVAL_VARIANTS["memstore"] = R.RetrievalVariant(
    name="memstore",
    prompt_template=PROMPT,
    build_prompt=R.standard_prompt,
    kb_search=R.PipelineSpec(type="memstore"),
    supports_top_k=True,
)
R.RETRIEVAL_VARIANTS["memstore_goal"] = R.RetrievalVariant(
    name="memstore_goal",
    prompt_template=GOAL_PROMPT,
    build_prompt=_goal_prompt,
    kb_search=R.PipelineSpec(type="memstore_goal"),
    supports_top_k=True,
)
R.RETRIEVAL_VARIANTS["memstore_advice"] = R.RetrievalVariant(
    name="memstore_advice",
    prompt_template=ADVICE_PROMPT,
    build_prompt=_advice_prompt,
    kb_search=R.PipelineSpec(type="memstore_advice"),
    supports_top_k=True,
)

if __name__ == "__main__":
    from tau2.cli import main

    main()
