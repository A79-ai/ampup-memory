#!/usr/bin/env python3
"""The records OpenViking's trainer learns from: the frozen run's 120 graded training attempts, exactly as memstore's
learner read them (`training-runs.jsonl`, written by ../frozen-ampup/train.py; ALFWORLD_TRAINING_RUNS), each given the
one OpenViking user they train (`alfworld-train`) and fold 1. No scored game is a training game.

    python3 ov_records.py <out records.jsonl>
"""
import hashlib
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RUNS = os.environ.get("ALFWORLD_TRAINING_RUNS", os.path.join(HERE, "..", "frozen-ampup", "training-runs.jsonl"))
USER = "alfworld-train"


def main(out):
    with open(RUNS, "rb") as f:
        raw = f.read()
    rows = [json.loads(l) for l in raw.decode().splitlines() if l.strip()]
    assert len(rows) == 120 and len({r["id"] for r in rows}) == 120
    with open(out, "w") as f:
        for r in rows:
            f.write(json.dumps({**r, "user": USER, "fold": 1}, ensure_ascii=False) + "\n")
    print(json.dumps({"records": len(rows), "won": sum(r["reward"] > 0 for r in rows),
                      "source_sha256": hashlib.sha256(raw).hexdigest()}))


if __name__ == "__main__":
    main(sys.argv[1])
