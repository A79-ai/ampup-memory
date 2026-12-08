"""Export readable conversation traces for this suite from a tau2-bench results.json.

Usage: python export_traces.py <tau2 results.json> --out traces/<agent>_<system>
       python export_traces.py --refs <traces dir>...   (add or refresh the refs in traces already exported)

Writes one <task_id>.json per task: customer, agent, tool calls and tool results, and the grade, with the
messages stripped of timing/audio fields and each knowledge-base document's text replaced by a reference
(trace_store.py). `trace_store.py md` renders the readable Markdown (to_md below) when you want it.

Each trace refers to the task definition and the knowledge-base documents by their path from the repo root
(`refs` in the JSON, a header in the Markdown): the task file tau2-bench ran, its required documents, and
every document whose text came back in a tool result (a KB search hit, or a doc file the shell printed).
Golden runs (--golden, or a run folder whose name has "golden") also list `provided_documents`: the documents
tau2-bench's golden prompt gave the agent, which are the task file's required documents.
"""

import argparse
import json
import re
from fnmatch import fnmatchcase
from pathlib import Path

from score import SHELL_TOOLS, doc_file_stem, opened_files
from trace_store import load_trace, strip_trace

KEEP = ("role", "content", "tool_calls", "id", "turn_idx")
ROOT = Path(__file__).resolve().parents[2]
DATA = "data/tau2-banking-knowledge"
DOCS = sorted(p.stem for p in (ROOT / DATA / "documents").glob("*.json"))
DOC_SET = set(DOCS)
DOC_FILES = {doc_file_stem(d) + ".md": d for d in DOCS}  # the file names the shell sandbox gives the docs


def task_path(task_id):
    return f"{DATA}/tasks/{task_id}.json"


def doc_path(doc_id):
    return f"{DATA}/documents/{doc_id}.json"


def refs_for(task_id, messages, golden=False) -> dict:
    """Paths from the repo root to the task definition, its required documents and the documents the tools returned."""
    task = json.load(open(ROOT / task_path(task_id)))
    calls = {tc["id"]: tc for m in messages if m["role"] == "assistant" for tc in (m.get("tool_calls") or [])}
    seen = []
    for m in messages:
        if m["role"] != "tool":
            continue
        text, tc = m.get("content") or "", calls.get(m.get("id"))
        if tc and tc["name"] in SHELL_TOOLS:
            args = tc.get("arguments") or {}
            args = json.loads(args) if isinstance(args, str) else args
            for f in opened_files(args.get("command") or "", text):
                seen += [d for name, d in DOC_FILES.items() if fnmatchcase(name, f)]
        else:
            seen += [d for d in re.findall(r"ID: (doc_\S+)", text) if d in DOC_SET]
    refs = {"task": task_path(task_id), "required_documents": {d: doc_path(d) for d in task.get("required_documents") or []}}
    if golden:
        # golden_retrieval puts the task's required_documents (as tau2-bench loads the task) into the agent's prompt
        refs["provided_documents"] = dict(refs["required_documents"])
    refs["retrieved_documents"] = {d: doc_path(d) for d in dict.fromkeys(seen)}
    return refs


def refs_md(refs) -> str:
    """The Markdown header for a trace's refs; links start at the repo root."""
    link = lambda label, path: f"[`{label}`](</{path}>)"
    docs = lambda ds: ", ".join(link(d, p) for d, p in ds.items()) or "none"
    return "\n".join([
        "<!-- refs -->",
        f"**Task definition:** {link(refs['task'], refs['task'])}  ",
        f"**Required documents ({len(refs['required_documents'])}):** {docs(refs['required_documents'])}  ",
        *([f"**Golden documents given in the prompt ({len(refs['provided_documents'])}):** {docs(refs['provided_documents'])}  "]
          if "provided_documents" in refs else []),
        f"**Retrieved documents ({len(refs['retrieved_documents'])}):** {docs(refs['retrieved_documents'])}",
        "<!-- /refs -->",
    ])


def to_md(sim, refs) -> str:
    ri = sim["reward_info"]
    out = [f"# {sim['task_id']} — reward {ri['reward']}", ""]
    if sim.get("original_reward_info"):  # re-graded with a relaxed rule, keeping the original grade beside it
        out += [f"Relaxed grade: {ri['reward']}; original grade: {sim['original_reward_info']['reward']}. "
                "Original check details below are retained; see JSON regrade metadata.", ""]
    out += [refs_md(refs), ""]
    for ac in ri.get("action_checks") or []:
        a = ac["action"]
        out.append(f"- {'✅' if ac['action_match'] else '❌'} expected `{a['name']}` {json.dumps(a['arguments'])}")
    out.append("")
    for m in sim["messages"]:
        if m["role"] == "tool":
            out.append(f"**tool result** (`{m.get('id')}`)\n\n```\n{m.get('content') or ''}\n```\n")
            continue
        who = {"user": "Customer", "assistant": "Agent"}.get(m["role"], m["role"])
        if m.get("content"):
            out.append(f"**{who}:** {m['content']}\n")
        for tc in m.get("tool_calls") or []:
            out.append(f"**{who} → `{tc['name']}`** (`{tc['id']}`)\n\n```json\n{json.dumps(tc['arguments'], indent=2)}\n```\n")
    return "\n".join(out)


def add_refs(trace_dirs, golden=False) -> None:
    """Add or refresh the refs in traces already exported, leaving everything else as it is."""
    n = 0
    for d in trace_dirs:
        is_golden = golden or "golden" in Path(d).resolve().name
        for jf in sorted(Path(d).glob("task_*.json")):
            t = json.load(open(jf))
            refs = refs_for(t["task_id"], load_trace(jf)["messages"], is_golden)
            t = {"task_id": t["task_id"], "refs": refs, **{k: v for k, v in t.items() if k not in ("task_id", "refs")}}
            jf.write_text(json.dumps(t, indent=1))
            mf = jf.with_suffix(".md")
            if mf.exists():
                md = mf.read_text()
                if "<!-- refs -->" in md:
                    md = re.sub(r"<!-- refs -->.*?<!-- /refs -->", lambda _: refs_md(refs), md, count=1, flags=re.S)
                else:
                    title, _, rest = md.partition("\n")
                    md = f"{title}\n\n{refs_md(refs)}\n{rest}"
                mf.write_text(md)
            n += 1
    print(f"refs added to {n} traces")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("results", nargs="?")
    ap.add_argument("--out")
    ap.add_argument("--config", default=str(Path(__file__).parent / "config.json"), help="suite config listing the tasks")
    ap.add_argument("--refs", nargs="+", metavar="TRACES_DIR", help="add or refresh the refs in these exported trace folders")
    ap.add_argument("--golden", action="store_true", help="a golden_retrieval run: list the documents given in the prompt "
                    "(assumed when the output folder's name has 'golden')")
    a = ap.parse_args()
    if a.refs:
        return add_refs(a.refs, a.golden)
    if not (a.results and a.out):
        ap.error("give a results.json and --out, or --refs")
    ids = {t["task_id"] for t in json.load(open(a.config))["tasks"]}
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    n = 0
    for sim in json.load(open(a.results))["simulations"]:
        if sim["task_id"] not in ids or not sim.get("reward_info"):
            continue
        name = f"{sim['task_id']}" + (f"_trial{sim['trial']}" if sim.get("trial") else "")
        refs = refs_for(sim["task_id"], sim["messages"], a.golden or "golden" in out.resolve().name)
        slim = {"task_id": sim["task_id"], "refs": refs, "reward_info": sim["reward_info"],
                "messages": [{k: m.get(k) for k in KEEP if m.get(k) is not None} for m in sim["messages"]]}
        (out / f"{name}.json").write_text(json.dumps(strip_trace(slim), indent=1))
        n += 1
    print(f"{n} traces -> {out}")


if __name__ == "__main__":
    main()
