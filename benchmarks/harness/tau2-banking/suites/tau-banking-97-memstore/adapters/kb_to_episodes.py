"""tau2-bench banking_knowledge documents -> a memstore corpus dir (episodes.jsonl, facts.jsonl).

    python3 harness/evals/tau/kb_to_episodes.py <tau2-bench>/data/tau2/domains/banking_knowledge/documents <out dir> [scope]

Each document becomes one episode in `scope` (default team:taubank), shared with everyone, its
source `kb:<document id>` so a passage hit maps back to the document tau2 grades against. The body
is the title and content as the agent would read them. No facts: KB_search searches passages.
"""

import hashlib
import json
import pathlib
import sys

docs_dir, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
scope = sys.argv[3] if len(sys.argv) > 3 else "team:taubank"
OCCURRED = 1_763_078_400_000_000  # 2025-11-14, the domain's simulation date (microseconds)

out.mkdir(parents=True, exist_ok=True)
n = 0
with open(out / "episodes.jsonl", "w") as f:
    for p in sorted(docs_dir.glob("*.json")):
        d = json.loads(p.read_text())
        body = f"# {d['title']}\n\n{d['content']}"
        f.write(json.dumps({
            "episode_id": hashlib.sha256(body.encode()).hexdigest(),
            "source": f"kb:{d['id']}",
            "occurred_at": OCCURRED,
            "scope": scope,
            "acl": ["*"],
            "body": body,
        }) + "\n")
        n += 1
(out / "facts.jsonl").write_text("")
print(f"{n} documents -> {out}/episodes.jsonl (scope {scope})")
