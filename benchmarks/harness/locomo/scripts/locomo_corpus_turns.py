"""LoCoMo -> memstore corpus, one episode per turn, as Mem0's harness ingests it (CHUNK_SIZE = 1).

Mem0 extracts each turn with the conversation's last 10 messages beside it. Here each turn's episode carries the
session's previous turns (up to 10) under a header marking them as context, then the new turn. Scopes are as in
locomo_corpus.py (team:locomo_c<i>); every episode is dated by its session.

    python3 -I locomo_corpus_turns.py <locomo10.json> <out dir>
"""
import hashlib
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from locomo_corpus import parse_date, scope, turn_text  # noqa: E402

CONTEXT = 10


def main(path, out):
    data = json.load(open(path))
    os.makedirs(out, exist_ok=True)
    n, scopes = 0, []
    with open(os.path.join(out, "episodes.jsonl"), "w") as f:
        for i, entry in enumerate(data):
            conv = entry["conversation"]
            scopes.append(scope(i))
            keys = sorted((k for k in conv if re.fullmatch(r"session_\d+", k) and isinstance(conv[k], list)),
                          key=lambda k: parse_date(conv.get(f"{k}_date_time", "")))
            for k in keys:
                when = parse_date(conv.get(f"{k}_date_time", ""))
                lines = [x for x in map(turn_text, conv[k]) if x]
                for j, line in enumerate(lines):
                    ctx = lines[max(0, j - CONTEXT):j]
                    body = (("Earlier in this session (context only, already recorded):\n" + "\n".join(ctx) + "\n\n")
                            if ctx else "") + "New message:\n" + line
                    f.write(json.dumps({
                        "episode_id": hashlib.sha256(f"{i}:{k}:{j}:{line}".encode()).hexdigest(),
                        "source": f"locomo:c{i}:{k}:t{j}",
                        # turns of a session get consecutive microseconds so their order survives
                        "occurred_at": int(when.timestamp() * 1_000_000) + j,
                        "scope": scope(i), "acl": ["*"], "body": body}) + "\n")
                    n += 1
    open(os.path.join(out, "scopes.txt"), "w").write("\n".join(scopes) + "\n")
    print(f"{len(data)} conversations, {n} turns -> {out}/episodes.jsonl")


if __name__ == "__main__":
    main(*sys.argv[1:3])
