"""Records learning-set SQL runs in a memstore as runs (`record_run`) and rewards them against the gold answers
(`reward_run`): what memstore's own advice learning (`memstore advice <scope>`) reads. Only the gold answer of a
wrong run reaches memstore, as the reward's reason.

    python3 -m evals.adapters.crmarena.advice_record <memstore url> <eval dir> <runs.jsonl> <trace.jsonl> [idx,...]
"""
import json
import re
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def mcp(url, tool, args):
    body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}
    req = urllib.request.Request(f"{url}/mcp", json.dumps(body).encode(), {"content-type": "application/json"})
    c = json.load(urllib.request.urlopen(req, timeout=120))["result"]
    if c.get("isError"):
        raise RuntimeError(c["content"][0]["text"])
    return c["content"][0]["text"]


def condensed(msgs):
    """The agent's SQL queries and the start of what each returned."""
    out, ids = [], {}
    for m in msgs:
        for c in m.get("tool_calls") or []:
            ids[c["id"]] = json.loads(c["function"]["arguments"] or "{}").get("query", "")
        if m.get("role") == "tool" and m.get("tool_call_id") in ids:
            out.append(f"SQL: {ids[m['tool_call_id']]}\n-> {(m.get('content') or '')[:300]}")
    return "\n".join(out)[-19000:] or "(no queries)"


def run_item(t, r, trace):
    """One scored run as memstore records it: task (question + policy), condensed trace, outcome, reward, reason."""
    policy = re.sub(r"\s+", " ", (t.get("metadata") or {}).get("required") or "").strip()
    reason = "matched the expected answer" if r["ok"] else f"expected answer: {', '.join(map(str, t['answer']))}"
    return {"task": (t["query"] + (f"\n\nPolicy: {policy}" if policy else ""))[:3990], "trace": condensed(trace["messages"]),
            "outcome": r["got"][:2000] or "(no answer)", "reward": 1 if r["ok"] else -1, "reason": reason[:490]}


def main():
    url, eval_dir, run, trace = sys.argv[1:5]
    only = set(sys.argv[5].split(",")) if len(sys.argv) > 5 else None
    tasks = {str(t["idx"]): t for t in json.load(open(Path(eval_dir) / "tasks_b2b.json"))}
    rows = {str(r["idx"]): r for r in map(json.loads, open(run))}
    traces = {str(t["idx"]): t for t in map(json.loads, open(trace))}

    def one(i):
        x = run_item(tasks[i], rows[i], traces[i])
        rid = json.loads(mcp(url, "record_run", {k: x[k] for k in ("task", "trace", "outcome")}))["run_id"]
        mcp(url, "reward_run", {"run_id": rid, "reward": x["reward"], "reason": x["reason"]})
        return rows[i]["ok"]

    ids = [i for i in rows if i in traces and (only is None or i in only)]
    with ThreadPoolExecutor(8) as ex:
        ok = list(ex.map(one, ids))
    print(f"recorded {len(ok)} runs, {sum(ok)} right")


if __name__ == "__main__":
    main()
