"""Score a tau2-bench run of this suite into results/<name>.json.

Usage:
  python score.py <tau2 results.json> --system "<memory system>" --agent-llm <id> --user-llm <id> --out results/<name>.json

required_doc_recall = share of a task's required_documents whose id appeared in any
KB_search tool result during the conversation (parsed from the "ID: <doc_id>" lines
tau2-bench prints for each hit). With multiple trials, metrics are averaged per task.

For the shell configs (terminal_use), where each doc is a file <doc_id>.md, a doc counts
once the agent opened it: a reading command (cat, head, tail, sed, awk, ...) that names the
file directly or through a brace or glob pattern (cat doc_x_{001,002}.md, cat doc_x_*) and
printed output. That matches KB_search, which returns each hit's full text. A grep match
line alone doesn't count, nor do file listings (ls, find) or INDEX.md. kb_searches counts
shell calls.
"""

import argparse
import json
import re
from fnmatch import fnmatchcase
from pathlib import Path

from trace_store import load_raw

SEARCH_TOOLS = {"KB_search", "KB_search_bm25", "KB_search_dense"}
SHELL_TOOLS = {"shell"}
READERS = {"cat", "head", "tail", "sed", "awk", "less", "more", "nl"}


def doc_file_stem(doc_id):
    """The file name tau2-bench's sandbox gives a doc (SandboxManager._sanitize_filename)."""
    safe = doc_id.replace("/", "_").replace("\\", "_").replace("..", "_")
    return "".join(c if c.isalnum() or c in "._-" else "_" for c in safe)[:255]


def expand_braces(word):
    m = re.search(r"\{([^{}]*,[^{}]*)\}", word)
    if not m:
        return [word]
    return [w for alt in m.group(1).split(",") for w in expand_braces(word[: m.start()] + alt + word[m.end() :])]


def opened_files(command, output):
    """File names or glob patterns that one shell call's reading commands printed."""
    if not output or output.startswith(("Error", "Command failed")):
        return []
    files = []
    for seg in re.split(r"\|\||&&|[;|]", command):
        words = seg.split()
        if words and words[0].rsplit("/", 1)[-1] in READERS:
            files += [w.removeprefix("./") for x in words[1:] for w in expand_braces(x.strip("'\"")) if w.startswith(("doc_", "./doc_"))]
    return files


def score_sim(sim, required):
    calls = {
        tc["id"]: tc
        for m in sim["messages"]
        if m["role"] == "assistant"
        for tc in (m.get("tool_calls") or [])
        if tc["name"] in SEARCH_TOOLS | SHELL_TOOLS
    }
    seen = set()
    for m in sim["messages"]:
        if m["role"] == "tool" and m.get("id") in calls:
            tc = calls[m["id"]]
            if tc["name"] in SHELL_TOOLS:
                files = opened_files(tc["arguments"].get("command") or "", m.get("content") or "")
                seen |= {d for d in required if any(fnmatchcase(doc_file_stem(d) + ".md", f) for f in files)}
            else:
                seen |= set(re.findall(r"ID: (\S+)", m.get("content") or ""))
    return {
        "reward": sim["reward_info"]["reward"],
        "kb_searches": len(calls),
        "required_doc_recall": len(required & seen) / len(required),
        "missed_required_docs": sorted(required - seen),
        "cost_usd": (sim.get("agent_cost") or 0) + (sim.get("user_cost") or 0),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("results")
    ap.add_argument("--system", required=True)
    ap.add_argument("--agent-llm", required=True)
    ap.add_argument("--user-llm", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--config", default=str(Path(__file__).parent / "config.json"), help="suite config listing the tasks")
    a = ap.parse_args()

    cfg = json.load(open(a.config))
    run = load_raw(a.results)
    sims = [s for s in run["simulations"] if s.get("reward_info")]
    rows = []
    for t in cfg["tasks"]:
        per = [score_sim(s, set(t["required_documents"])) for s in sims if s["task_id"] == t["task_id"]]
        if not per:
            raise SystemExit(f"{t['task_id']} missing from {a.results} (infra error? re-run it)")
        n = len(per)
        rows.append({
            "task_id": t["task_id"],
            "trials": n,
            "reward": round(sum(p["reward"] for p in per) / n, 3),
            "kb_searches": round(sum(p["kb_searches"] for p in per) / n, 1),
            "required_doc_recall": round(sum(p["required_doc_recall"] for p in per) / n, 3),
            "missed_required_docs": sorted({d for p in per for d in p["missed_required_docs"]}),
            "cost_usd": round(sum(p["cost_usd"] for p in per) / n, 2),
        })
    out = {
        "system": a.system,
        "agent_llm": a.agent_llm,
        "user_llm": a.user_llm,
        "run_timestamp": run.get("timestamp"),
        "pass_rate": round(sum(r["reward"] for r in rows) / len(rows), 3),
        "mean_required_doc_recall": round(sum(r["required_doc_recall"] for r in rows) / len(rows), 3),
        "tasks": rows,
    }
    # What KB_search searched, as the run recorded it (OpenViking runs with the collections patch)
    info = run.get("info") or {}
    if info.get("retrieval_index"):
        out = {**{k: out[k] for k in ("system", "agent_llm", "user_llm", "run_timestamp")},
               "retrieval_config": info.get("retrieval_config"), "index": info["retrieval_index"],
               **{k: out[k] for k in ("pass_rate", "mean_required_doc_recall", "tasks")}}
    Path(a.out).write_text(json.dumps(out, indent=2) + "\n")
    print(f"pass {out['pass_rate']}  recall {out['mean_required_doc_recall']}  -> {a.out}")


if __name__ == "__main__":
    main()
