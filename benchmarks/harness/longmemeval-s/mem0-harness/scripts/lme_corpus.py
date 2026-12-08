"""LongMemEval-S -> memstore corpus: one episode per session, one team scope per question (team:q_<id>), all 500
questions (Mem0's run). Same session text and scope naming as the evals harness's lme-corpus
(`python3 -m evals.adapters.longmemeval corpus`, harness/longmemeval-s).

    python3 -I lme_corpus.py <longmemeval_s_cleaned.json> <out dir>
"""
import hashlib
import json
import os
import re
import sys
from datetime import datetime, timezone


def when(d):
    return datetime.strptime(d[:10] + d[-5:], "%Y/%m/%d%H:%M").replace(tzinfo=timezone.utc)


def team(qid):
    return "q_" + re.sub(r"[^a-z0-9]+", "_", qid.lower()).strip("_")


def main(path, out):
    data = json.load(open(path))
    os.makedirs(out, exist_ok=True)
    n = 0
    with open(os.path.join(out, "episodes.jsonl"), "w") as f, open(os.path.join(out, "scopes.txt"), "w") as s:
        for q in data:
            s.write(f"team:{team(q['question_id'])}\n")
            for d, sess, sid in zip(q["haystack_dates"], q["haystack_sessions"], q["haystack_session_ids"]):
                body = "\n".join(f"{t['role']}: {t['content']}" for t in sess)
                f.write(json.dumps({"episode_id": hashlib.sha256(body.encode()).hexdigest(), "source": f"lme:{sid}|{d}",
                                    "occurred_at": int(when(d).timestamp() * 1_000_000),
                                    "scope": f"team:{team(q['question_id'])}", "acl": ["*"], "body": body}) + "\n")
                n += 1
    print(f"{len(data)} questions, {n} sessions -> {out}")


if __name__ == "__main__":
    main(*sys.argv[1:3])
