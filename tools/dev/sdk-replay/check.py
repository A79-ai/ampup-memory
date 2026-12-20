"""check.py CASSETTE MEM [SESSIONS]: what Claude Code said happened in a recorded run, against what the AmpUp Memory
server at MEM recorded of it. The recording is the ground truth: every reply Claude Code sent (by message id, its last
usage), every tool call and failed tool result, and the run's transcripts (which also hold replies the program's
stream never carried). SESSIONS is how many memory sessions the scenario opens (default 1; a resumed conversation's are parts of one row). Prints a table and the
differences; exits 1 if there are any.
"""

import json
import sys
import urllib.request
from pathlib import Path
from typing import Any

TOKEN_KEYS = ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens")


def browse(mem: str, op: str, **kw: Any) -> dict[str, Any]:
    req = urllib.request.Request(f"{mem}/browse", json.dumps({"op": op, **kw}).encode(),
                                 {"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=120) as r:
        return json.load(r)


def tokens(u: dict[str, Any]) -> int:
    return sum(int(u.get(k) or 0) for k in TOKEN_KEYS)


def truth(cassette: dict[str, Any]) -> dict[str, Any]:
    replies: dict[str, dict[str, Any]] = {}
    tools = errors = results = 0
    for ev in cassette["events"]:
        m = ev["msg"]
        if ev["dir"] != "r":
            continue
        if m.get("type") == "result":
            results += 1
        msg = m.get("message") if isinstance(m.get("message"), dict) else {}
        content = msg.get("content") if isinstance(msg.get("content"), list) else []
        if m.get("type") == "assistant":
            if msg.get("id") and isinstance(msg.get("usage"), dict):
                replies[msg["id"]] = msg["usage"]
            tools += sum(1 for b in content if isinstance(b, dict) and b.get("type") == "tool_use")
        if m.get("type") == "user":
            errors += sum(1 for b in content if isinstance(b, dict) and b.get("type") == "tool_result"
                          and b.get("is_error") is True)
    transcript: dict[str, dict[str, Any]] = {}
    for text in cassette["transcripts"].values():
        for line in text.splitlines():
            try:
                e = json.loads(line)
            except ValueError:
                continue
            msg = e.get("message") if isinstance(e, dict) else None
            if (isinstance(msg, dict) and e.get("type") == "assistant" and msg.get("id")
                    and isinstance(msg.get("usage"), dict) and msg.get("model") != "<synthetic>"):
                transcript[msg["id"]] = msg["usage"]
    return {
        "results": results,
        "stream_replies": len(replies),
        "stream_tokens": sum(tokens(u) for u in replies.values()),
        "transcript_replies": len(transcript),
        "transcript_tokens": sum(tokens(u) for u in transcript.values()),
        "tool_calls": tools,
        "tool_errors": errors,
    }


def main() -> int:
    cassette = json.loads(Path(sys.argv[1]).read_text())
    mem = sys.argv[2]
    want_sessions = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    t = truth(cassette)
    rows = browse(mem, "agent_sessions", whose="all", days=7).get("rows", [])
    traces = browse(mem, "otel_traces", days=7, limit=200).get("traces", [])
    got = {
        # A resumed conversation is one row with a part per run.
        "sessions": sum(int(r.get("parts") or 1) for r in rows),
        "tokens": sum(int(r.get("tokens") or 0) for r in rows),
        "tool_calls": sum(int(r.get("tool_calls") or 0) for r in rows),
        "tool_errors": sum(int(r.get("tool_errors") or 0) for r in rows),
        "graded": sum(1 for r in rows if r.get("outcome_by") == "its program's grade at its end"),
        "traces": len(traces),
        "trace_tokens": sum(int(x.get("input_tokens") or 0) + int(x.get("output_tokens") or 0) for x in traces),
        "trace_tools": sum(int(x.get("tools") or 0) for x in traces),
    }
    print(json.dumps({"truth": t, "ampup": got}, indent=1))
    diffs = []
    if got["sessions"] != want_sessions:
        diffs.append(f"{got['sessions']} memory sessions, the scenario opens {want_sessions}")
    if got["tokens"] != t["transcript_tokens"]:
        diffs.append(f"session tokens {got['tokens']} vs the transcripts' {t['transcript_tokens']}")
    if got["tool_calls"] != t["tool_calls"]:
        diffs.append(f"session tool calls {got['tool_calls']} vs Claude Code's {t['tool_calls']}")
    if got["tool_errors"] != t["tool_errors"]:
        diffs.append(f"session tool errors {got['tool_errors']} vs Claude Code's {t['tool_errors']}")
    if got["graded"] != len(rows):
        diffs.append(f"{got['graded']} sessions settled by the program's grade, of {len(rows)}")
    if got["trace_tools"] != t["tool_calls"]:
        diffs.append(f"trace tool spans {got['trace_tools']} vs Claude Code's {t['tool_calls']} tool calls")
    if got["trace_tokens"] != t["transcript_tokens"]:
        diffs.append(f"trace tokens {got['trace_tokens']} vs the transcripts' {t['transcript_tokens']}")
    for d in diffs:
        print(f"DIFF: {d}")
    return 1 if diffs else 0


if __name__ == "__main__":
    sys.exit(main())
