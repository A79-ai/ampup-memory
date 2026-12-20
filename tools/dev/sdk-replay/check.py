"""check.py CASSETTE MEM [SESSIONS]: what Claude Code said happened in a recorded run, against what the AmpUp Memory
server at MEM recorded of it. The recording is the ground truth: every reply Claude Code sent (by message id, its last
usage), every tool call and failed tool result, and the run's transcripts (which also hold replies the program's
stream never carried). SESSIONS is how many memory sessions the scenario opens (default 1; a resumed conversation's are parts of one row). Prints a table and the
differences; exits 1 if there are any.
"""

import json
import sys
import urllib.request
from datetime import datetime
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


def _when(entry: dict[str, Any]) -> float:
    try:
        return datetime.fromisoformat(str(entry["timestamp"]).replace("Z", "+00:00")).timestamp()
    except (KeyError, ValueError):
        return 0.0


def truth(cassette: dict[str, Any]) -> dict[str, Any]:
    """What happened, from the recording. A session counts everything its transcripts hold (as the SDK reads them);
    a trace what its run held: the replies the program read and its sub-agents' work, up to the run's last result.
    Not what came after the program stopped reading (a background sub-agent still at work, Claude Code's reply to its
    report), which only the session has."""
    replies: dict[str, dict[str, Any]] = {}
    results = 0
    for ev in cassette["events"]:
        m = ev["msg"]
        if ev["dir"] != "r":
            continue
        if m.get("type") == "result":
            results += 1
        msg = m.get("message") if isinstance(m.get("message"), dict) else {}
        if m.get("type") == "assistant" and msg.get("id") and isinstance(msg.get("usage"), dict):
            replies[msg["id"]] = msg["usage"]
    ended = max((float(cassette.get("started") or 0) + ev["at"] for ev in cassette["events"]
                 if ev["dir"] == "r" and ev["msg"].get("type") == "result"), default=0.0)
    transcript: dict[str, dict[str, Any]] = {}
    in_run: set[str] = set()  # replies and tool calls by the run's end
    calls: set[str] = set()
    failed: set[str] = set()
    for rel, text in cassette["transcripts"].items():
        sub = "/subagents/" in rel
        for line in text.splitlines():
            try:
                e = json.loads(line)
            except ValueError:
                continue
            msg = e.get("message") if isinstance(e, dict) else None
            if not isinstance(msg, dict) or (not sub and e.get("isSidechain") is True):
                continue
            early = _when(e) <= ended
            content = msg.get("content") if isinstance(msg.get("content"), list) else []
            for b in content:
                if not isinstance(b, dict):
                    continue
                if e.get("type") == "assistant" and b.get("type") == "tool_use" and b.get("id"):
                    calls.add(b["id"])
                    if early:
                        in_run.add(b["id"])
                if e.get("type") == "user" and b.get("type") == "tool_result" and b.get("is_error") is True:
                    failed.add(str(b.get("tool_use_id")))
            if (e.get("type") == "assistant" and msg.get("id") and isinstance(msg.get("usage"), dict)
                    and msg.get("model") != "<synthetic>"):
                transcript[msg["id"]] = msg["usage"]
                if sub and early:
                    in_run.add(msg["id"])
    # A trace's replies as the transcripts say them, whole: a streamed reply's usage is taken before it ends.
    seen = {i: u for i, u in transcript.items() if i in replies or i in in_run}
    return {
        "results": results,
        "stream_replies": len(replies),
        "transcript_replies": len(transcript),
        "transcript_tokens": sum(tokens(u) for u in transcript.values()),
        "seen_tokens": sum(tokens(u) for u in seen.values()),
        "tool_calls": len(calls),
        "tool_errors": len(failed & calls),
        "seen_tool_calls": len(calls & in_run),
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
    if got["trace_tools"] != t["seen_tool_calls"]:
        diffs.append(f"trace tool spans {got['trace_tools']} vs the run's {t['seen_tool_calls']} tool calls")
    if got["trace_tokens"] != t["seen_tokens"]:
        diffs.append(f"trace tokens {got['trace_tokens']} vs the {t['seen_tokens']} of the replies the program read")
    for d in diffs:
        print(f"DIFF: {d}")
    return 1 if diffs else 0


if __name__ == "__main__":
    sys.exit(main())
