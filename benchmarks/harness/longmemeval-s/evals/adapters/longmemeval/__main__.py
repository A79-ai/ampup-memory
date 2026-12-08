"""LongMemEval-S data, from the repo root:

    python3 -m evals.adapters.longmemeval fetch                         # download the dataset, check its sha256
    python3 -m evals.adapters.longmemeval split [--check]               # write (or check) data/longmemeval/*.txt
    python3 -m evals.adapters.longmemeval corpus <out> [--splits pilot,test]   # the memstore corpus, a scope per question
    python3 -m evals.adapters.longmemeval judge-answers <answers.jsonl>... [--model gpt-6.1-sol] [-j 16] [--redo]
        # lme_mem0.py's and lme_memstore.py's answers, judged in place after the run through Codex (codex_judge.py)
    python3 -m evals.adapters.longmemeval openviking-ingest --url <openviking-server> --src <dir> [--split mini] [-j 4]
        # each question's sessions into its own OpenViking collection (openviking.py); `--check` only checks them
"""
import argparse
import os
import sys

from evals import results as R
from evals import specs
from evals.adapters import longmemeval as L


def main(argv=None):
    p = argparse.ArgumentParser(prog="python3 -m evals.adapters.longmemeval", description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("fetch")
    s = sub.add_parser("split")
    s.add_argument("--check", action="store_true", help="fail unless the committed ids are the split made again")
    c = sub.add_parser("corpus")
    c.add_argument("out")
    c.add_argument("--splits", default="pilot,test")
    j = sub.add_parser("judge-answers")
    j.add_argument("files", nargs="+")
    j.add_argument("--model", help="the Codex model that judges (default: the benchmark spec's judge.model)")
    j.add_argument("--effort", help="its reasoning effort (default: the spec's judge.reasoning_effort)")
    j.add_argument("-j", "--workers", type=int, default=16)
    j.add_argument("--redo", action="store_true", help="judge every answer again, not only those not yet judged")
    o = sub.add_parser("openviking-ingest")
    o.add_argument("--url", required=True, help="the openviking-server the build is made on")
    o.add_argument("--src", help="where each question's session files are written (required unless --check)")
    o.add_argument("--split", default="mini", help="the questions: a benchmark split (default mini)")
    o.add_argument("--first", type=int, help="only the split's first N questions")
    o.add_argument("-j", "--workers", type=int, default=4)
    o.add_argument("--check", action="store_true", help="only check that every collection holds its sessions")
    a = p.parse_args(argv)
    if a.cmd == "openviking-ingest":
        from evals.adapters.longmemeval import openviking as OV
        L.fetch()
        ids = specs.tasks(specs.benchmark("longmemeval"), a.split)   # sorted, so --first N is the same anywhere
        qs = [L.questions()[i] for i in ids[: a.first or None]]
        if a.check:
            c = OV.Client(a.url)
            n = {q["question_id"]: OV.check(c, q) for q in qs}
        else:
            if not a.src:
                sys.exit("--src: where the session files are written")
            n = OV.ingest(a.url, qs, a.src, a.workers)
        print(f"{len(n)} collections under {OV.ROOT}, {sum(n.values())} sessions, each holding its question's own")
    elif a.cmd == "judge-answers":
        from evals import keys
        from evals.adapters.longmemeval import codex_judge
        keys.scrub_environ()   # Codex answers on the ChatGPT sign-in; no key reaches it
        model, effort = codex_judge.settings(specs.benchmark("longmemeval"), a.model, a.effort)
        codex_judge.judge_answer_files(a.files, model, effort, a.workers, a.redo)
    elif a.cmd == "fetch":
        print(f"{R.rel(L.fetch())}: sha256 matches the spec")
    elif a.cmd == "split":
        L.fetch()
        made = L.split(list(L.questions().values()))
        bad = []
        for name, ids in made.items():
            path = os.path.join(L.DATA, f"{name}.txt")
            if a.check:
                if L.read_ids(name) != ids:
                    bad.append(name)
            else:
                with open(path, "w") as f:
                    f.write("\n".join(ids) + "\n")
        if bad:
            sys.exit(f"the committed {', '.join(bad)} ids aren't the split made again")
        sealed = specs.benchmark("longmemeval")["tasks"]["sealed"]
        got = specs.split_hash(made["test"])
        print(f"pilot {len(made['pilot'])}, dev {len(made['dev'])}, test {len(made['test'])}; test sha256 {got}"
              + ("" if got == sealed.get("sha256") else f" (the spec pins {sealed.get('sha256')})"))
    else:
        L.fetch()
        nq, ne = L.corpus(a.out, a.splits.split(","))
        print(f"{nq} questions, {ne} episodes -> {a.out}/episodes.jsonl")


if __name__ == "__main__":
    main()
