"""Train OpenViking on recorded rollouts with its own trainer: runs under OpenViking's Python, not this repo's.

    <openviking python> evals/builds/openviking_train_tau2_lme.py --url http://127.0.0.1:9600 --account tau2-fold1 \
        --user tau2 --rollouts rollouts.jsonl --out commits.jsonl [--concurrency 8] [--run-id tau2-fold1]

Each line of `--rollouts` is one rollout as evals/builds/openviking_learned_tau2_lme.py writes it: a Case (name, task signature,
input, rubric), the rollout's messages and the grader's RubricEvaluation. The training is OpenViking 0.4.23's own
batch-training path, `SessionCommitPolicyTrainer` (what its `run_batch_train_eval` uses): per rollout it opens a
session in the account and user given, adds the "Batch Training CaseSpec v1" control message, the rollout's messages
and the "OutcomeEvaluation" message, and commits it. The server's commit (SessionCompressorV3's CaseSpec fast path)
writes the case, extracts its trajectories, estimates the experience gradients and merges them into the user's
experiences (`viking://user/<user>/memories/experiences`) with its streaming policy trainer.

The first rollout is committed alone (it makes the account's folders; commits racing it fail on their locks), and a
failed commit is retried with fresh session ids. Rollouts already committed (a line in `--out` with no error) are
skipped, so a stopped training resumes.
"""
import argparse
import asyncio
import json
import os
import sys
import time


def _objects(row):
    from openviking.message import Message, TextPart
    from openviking.session.train.domain import (Case, CriterionResult, Rollout, Rubric, RubricCriterion,
                                                 RubricEvaluation)
    c = row["case"]
    rubric = Rubric(name=c["rubric"]["name"], description=c["rubric"]["description"],
                    criteria=[RubricCriterion(name=k["name"], description=k["description"], required=k["required"],
                                              weight=k["weight"]) for k in c["rubric"]["criteria"]])
    case = Case(name=c["name"], task_signature=c["task_signature"], input=c["input"], rubric=rubric,
                metadata=c.get("metadata") or {})
    e = row["evaluation"]
    evaluation = RubricEvaluation(
        passed=e["passed"], score=e["score"], feedback=list(e["feedback"]), metadata=e.get("metadata") or {},
        criterion_results=[CriterionResult(criterion_name=r["criterion_name"], passed=r["passed"], score=r["score"],
                                           feedback=list(r["feedback"]), evidence=list(r["evidence"]))
                           for r in e["criterion_results"]])
    messages = [Message(id=f"{row['key']}#{i}", role=m["role"], parts=[TextPart(text=m["text"])],
                        created_at=m.get("created_at"))
                for i, m in enumerate(row["messages"])]
    return Rollout(case=case, messages=messages, policy_snapshot_id=row.get("policy_snapshot_id", "practice"),
                   evaluation=evaluation, metadata=row.get("metadata") or {})


async def train(a):
    from openviking.session.train.components.session_commit import SessionCommitPolicyTrainer
    from openviking.session.train.domain import ExperienceSet
    from openviking_cli.client.http import AsyncHTTPClient

    rows = [json.loads(line) for line in open(a.rollouts)]
    done, prior = set(), 0
    if os.path.exists(a.out):
        for line in open(a.out):
            r = json.loads(line)
            prior += 1
            if not r.get("error"):
                done.add(r["key"])
    # a resumed run's session ids must be new too: OpenViking keeps every session an earlier attempt created
    run_id = a.run_id + (f"-s{prior}" if prior else "")
    todo = [r for r in rows if r["key"] not in done]
    print(f"{a.account}/{a.user}: {len(rows)} rollouts, {len(done)} committed, {len(todo)} to commit",
          file=sys.stderr, flush=True)
    client = AsyncHTTPClient(url=a.url, account=a.account, user=a.user, timeout=a.timeout + 30)
    await client.initialize()
    policy = ExperienceSet(root_uri=f"viking://user/{a.user}/memories/experiences", policies=[])

    async def commit(rows, attempt):
        """Commit `rows`; returns the rows that failed. A retry gets fresh session ids (the run id's attempt)."""
        trainer = SessionCommitPolicyTrainer(client=client, run_id=run_id + (f"-r{attempt}" if attempt else ""),
                                             commit_concurrency=a.concurrency, timeout_seconds=a.timeout)
        res = await trainer.train_rollouts([_objects(r) for r in rows], policy)
        commits = sorted(res.apply_result.metadata.get("commit_results") or [], key=lambda c: c["index"])
        failed = []
        with open(a.out, "a") as f:
            for r, c in zip(rows, commits):
                f.write(json.dumps({"key": r["key"], "attempt": attempt, "session_id": c.get("session_id"),
                                    "task_status": c.get("task_status"), "stage": c.get("stage"),
                                    "error": c.get("error"), "score": c.get("score"),
                                    "archive_uri": c.get("archive_uri")}) + "\n")
                if c.get("error"):
                    failed.append(r)
        return failed

    try:
        # The first commit makes the account's folders; commits racing it fail on their locks, so it goes alone.
        batches = [todo[:1]] + [todo[i:i + a.chunk] for i in range(1, len(todo), a.chunk)]
        for chunk in (b for b in batches if b):
            t0 = time.time()
            failed = await commit(chunk, 0)
            for attempt in range(1, a.retries + 1):
                if not failed:
                    break
                await asyncio.sleep(5 * attempt)
                failed = await commit(failed, attempt)
            print(f"  {len(chunk)} committed in {time.time() - t0:.0f}s" + (f", {len(failed)} failed after "
                  f"{a.retries} retries" if failed else ""), file=sys.stderr, flush=True)
    finally:
        await client.close()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--account", required=True)
    ap.add_argument("--user", required=True)
    ap.add_argument("--rollouts", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--run-id", required=True)
    ap.add_argument("--concurrency", type=int, default=8)
    ap.add_argument("--chunk", type=int, default=16, help="rollouts handed to the trainer at once")
    ap.add_argument("--retries", type=int, default=2, help="retries of a failed commit, with fresh session ids")
    ap.add_argument("--timeout", type=float, default=1800.0, help="seconds to wait for one commit's task")
    asyncio.run(train(ap.parse_args()))


if __name__ == "__main__":
    main()
