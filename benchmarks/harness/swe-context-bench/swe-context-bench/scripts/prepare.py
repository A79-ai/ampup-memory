"""Pin upstream and export solver-safe tasks and historical experience summaries.

Gold patches and grading tests stay in vendor/, outside the agent containers and compiler inputs.
"""
import hashlib
import json
import re
import subprocess
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
UPSTREAM = BASE / "vendor/SWEContextBench"
REVISION = "12ad6ab14e18e9378e1e293c9edbc3f7ce43d27b"


def text_content(message):
    content = message.get("content", "")
    if isinstance(content, str):
        return content
    return "\n".join(c.get("text", "") for c in content if c.get("type") == "text")


def main():
    commit = subprocess.check_output(["git", "-C", str(UPSTREAM), "rev-parse", "HEAD"], text=True).strip()
    if commit != REVISION:
        raise SystemExit(f"Expected upstream {REVISION}, got {commit}")
    data = BASE / "data"
    data.mkdir(exist_ok=True)
    tasks = []
    for path in sorted((UPSTREAM / "cases/SWEContextBench Lite").glob("*.json")):
        row = json.loads(path.read_text())
        tasks.append({k: row[k] for k in ("instance_id", "repo", "base_commit", "problem_statement")})
    assert len(tasks) == len({t['instance_id'] for t in tasks}) == 99
    (data / "tasks.jsonl").write_text("".join(json.dumps(t) + "\n" for t in tasks))
    (data / "lite_ids.txt").write_text("".join(t['instance_id'] + "\n" for t in tasks))
    sources, malformed = [], []
    for path in sorted((UPSTREAM / "cases/SWEContextBench Lite Past Experience").glob("*.jsonl")):
        rows = []
        for i, line in enumerate(path.read_text().splitlines(), 1):
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                malformed.append({"file": path.name, "line": i})
        prompts = [text_content(r['message']) for r in rows if r.get('type') == 'user' and 'message' in r]
        initial = next((p for p in prompts if 'instance_id:' in p), '')
        match = re.search(r'instance_id:\s*([\w-]+)', initial)
        repo = re.search(r'repo:\s*([\w.-]+/[\w.-]+)', initial)
        if not match or not repo:
            raise ValueError(f"Cannot identify past experience {path.name}")
        answers = [text_content(r['message']) for r in rows if r.get('type') == 'assistant' and 'message' in r]
        answers = [a for a in answers if a.strip()]
        sources.append({"id": match[1], "repo": repo[1], "trajectory": path.name,
                        "trajectory_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                        "problem": initial, "summary": answers[-1] if answers else "No final summary available."})
    assert len(sources) == 300
    overlap = {t['instance_id'] for t in tasks} & {s['id'] for s in sources}
    if overlap:
        raise ValueError(f"Experience/target overlap: {overlap}")
    (data / "experiences.jsonl").write_text("".join(json.dumps(s) + "\n" for s in sources))
    manifest = {"upstream": "https://github.com/jiayuanz3/SWEContextBench", "commit": commit,
                "tasks": len(tasks), "experiences": len(sources), "malformed_trajectory_lines": malformed,
                "representation": "initial problem and final non-empty assistant text; no encrypted reasoning",
                "files": {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in
                          (data/'tasks.jsonl', data/'lite_ids.txt', data/'experiences.jsonl')}}
    (data / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps(manifest, indent=2))


if __name__ == '__main__':
    main()
