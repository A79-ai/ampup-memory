"""LoCoMo -> memstore corpus: one episode per session, one team scope per conversation (team:locomo_c<i>).

Session text is built the way Mem0's harness builds what it ingests (benchmarks/locomo/run.py session_to_chunks):
"Speaker: text", with a shared photo's query and caption appended in the same words.

    python3 -I locomo_corpus.py <locomo10.json> <out dir>
"""
import hashlib
import json
import os
import re
import sys
from datetime import datetime, timezone


def parse_date(s):
    for fmt in ("%I:%M %p on %d %B, %Y", "%I:%M %p on %d %b, %Y"):
        try:
            return datetime.strptime(s, fmt).replace(tzinfo=timezone.utc)
        except (ValueError, TypeError):
            pass
    return None


def turn_text(t):
    text, blip, query = t.get("text", ""), t.get("blip_caption", ""), t.get("query", "")
    tag = (f"[Sharing image - query: {query}. The image shows: {blip}]" if query and blip else
           f"[Sharing image - query for: {query}]" if query else
           f"[Sharing image that shows: {blip}]" if blip else "")
    text = f"{text} {tag}".strip() if tag else text
    return f"{t.get('speaker', '')}: {text}" if text else None


def sessions(conv):
    out = []
    for k, turns in conv.items():
        if re.fullmatch(r"session_\d+", k) and isinstance(turns, list):
            when = parse_date(conv.get(f"{k}_date_time", ""))
            body = "\n".join(x for x in map(turn_text, turns) if x)
            if body:
                out.append((when, k, body))
    return sorted(out, key=lambda x: x[0])


def scope(i):
    return f"team:locomo_c{i}"


def main(path, out):
    data = json.load(open(path))
    os.makedirs(out, exist_ok=True)
    n = 0
    with open(os.path.join(out, "episodes.jsonl"), "w") as f:
        for i, entry in enumerate(data):
            for when, key, body in sessions(entry["conversation"]):
                f.write(json.dumps({"episode_id": hashlib.sha256(f"{i}:{body}".encode()).hexdigest(),
                                    "source": f"locomo:c{i}:{key}", "occurred_at": int(when.timestamp() * 1_000_000),
                                    "scope": scope(i), "acl": ["*"], "body": body}) + "\n")
                n += 1
    print(f"{len(data)} conversations, {n} sessions -> {out}/episodes.jsonl")


if __name__ == "__main__":
    main(*sys.argv[1:3])
