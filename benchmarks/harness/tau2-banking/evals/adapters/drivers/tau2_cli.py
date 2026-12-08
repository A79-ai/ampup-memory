"""tau2-bench's own CLI, with its natural-language-assertion judge deferred until after the run.

Run with the harness's Python, as evals/adapters/tau2.py runs every task:

    python tau2_cli.py --nl-after codex:gpt-6.1-sol [--register memstore_tau.py] run --domain ... --task-ids ...

- `--nl-after <judge>`: tau2's NL-assertion judge (NLAssertionsEvaluator) makes no model call. A task whose reward_basis
  names NL_ASSERTION (task_102) is graded on the rest of its basis, and its reward_info says the assertions are pending:
  no NL part in reward_breakdown, nl_assertions null, info.nl = {"pending": <judge>}. tau2 multiplies the parts its
  basis names, so the reward it records is the reward without the assertions. `python -m evals judge tau2-banking`
  judges them after the run, on the laptop, through Codex, and multiplies the verdict in (tau2.combine).
- `--register <script>`: a script that registers retrieval configs on import (memstore_tau.py's memstore ones) runs
  first, as its own `__main__` does before it calls tau2's CLI.
Everything after these goes to tau2's CLI unchanged.

tau2 then runs with no API key but OPENROUTER_API_KEY: every other `*_API_KEY` is dropped from its environment once
tau2 is imported, since tau2 loads its checkout's .env on import, which could bring one back.
"""
import os
import runpy
import sys


def defer_nl_assertions(judge):
    """tau2's NL-assertion evaluators return a pending verdict and call no model."""
    from tau2.data_model.simulation import RewardInfo
    from tau2.evaluator import evaluator_nl_assertions as nl

    def pending(cls, task, full_trajectory):
        return RewardInfo(reward=1.0, nl_assertions=None, reward_breakdown=None,
                          info={"pending": judge, "note": "judged after the run (python -m evals judge)"})

    def no_model(*_, **__):
        raise RuntimeError(f"NL assertions are judged after the run ({judge}); no model is called in it")

    for name in ("NLAssertionsEvaluator", "FullDuplexNLAssertionsEvaluator"):   # an older tau2 has only the first
        if hasattr(nl, name):
            getattr(nl, name).calculate_reward = classmethod(pending)
    nl.generate = no_model


def openrouter_key_only():
    for k in [k for k in os.environ if k.endswith("_API_KEY") and k != "OPENROUTER_API_KEY"]:
        del os.environ[k]


def main(argv):
    register, judge = None, None
    while argv and argv[0] in ("--register", "--nl-after"):
        flag, value, argv = argv[0], argv[1], argv[2:]
        register, judge = (value, judge) if flag == "--register" else (register, value)
    import tau2  # noqa: F401  (its .env loaded)
    openrouter_key_only()
    if judge:
        defer_nl_assertions(judge)
    if register:
        sys.argv = [register, *argv]
        runpy.run_path(register, run_name="__main__")   # registers its configs, then runs tau2's CLI
        return
    from tau2.cli import main as tau2_main
    sys.argv = ["tau2", *argv]
    tau2_main()


if __name__ == "__main__":
    main(sys.argv[1:])
