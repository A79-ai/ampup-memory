"""Benchmark adapters (EV3): each runs one task for one arm and returns its result row.

An adapter never builds memory; it reads the build its arm names. It raises InfraError for a
failure that says nothing about the arm (a crashed harness, an API outage, no verdict), which the
benchmark's retry rule may retry; a graded outcome is never retried.
"""


class InfraError(Exception):
    """A failure that says nothing about the arm (evals/infra.py). `kind` names it (`credits`, `rate_limit`,
    `connection`, `harness`, ...) and `retry_after` is how long the server asked us to wait, in seconds; when the
    adapter doesn't give them, the runner reads them from the message."""

    def __init__(self, message="", kind=None, retry_after=None):
        super().__init__(message)
        self.kind, self.retry_after = kind, retry_after


class Adapter:
    # Where an arm's model calls are answered (`evals run --transport`): what the model spec says, through OpenRouter.
    TRANSPORTS = ("openrouter",)
    transport = "openrouter"
    # Set by the runner for `evals run --dry-run`: preflight then only checks the specs and must not touch a host.
    dry_run = False

    def __init__(self, bench, session_dir):
        self.bench, self.session_dir = bench, session_dir

    def preflight(self, arms, model, customer):
        """Check the harness can run these arms; return what the manifest should pin about it."""
        return {}

    def describe(self, task, arm, model, customer, run):
        """What run_task would do, for --dry-run."""
        return f"{task} · {arm['name']} · run {run}"

    def run_task(self, task, arm, model, customer, run):
        """Run one task; return the fields of its result row (evals.results.row)."""
        raise NotImplementedError

    def reuse_key(self, task, arm, model, manifest):
        """What `task` asks of `arm` in a run with `manifest`, beyond what the manifest pins alike for every arm: two
        runs whose keys are equal ask the same, so one's judged row answers the other (`evals run --reuse-from`,
        evals/runner.py `reusable`). None, for an adapter that can't tell: it reuses nothing."""
        return None


def openrouter_only(env):
    """`env` without any API key but OpenRouter's (every `*_API_KEY` else dropped): a run calls models through
    OpenRouter only, and a judge after it through `codex exec` on the ChatGPT sign-in, which then has no key to bill."""
    return {k: v for k, v in env.items() if not k.endswith("_API_KEY") or k == "OPENROUTER_API_KEY"}


def judge_session(bench, session, workers=None, model=None, redo=False, out=print):
    """Judge a session on this machine, after the run, through Codex on the ChatGPT sign-in (`judge: {via: codex}`):
    ORCA-bench's rubric judge, τ²-bench's natural-language assertions, LongMemEval's official answer check."""
    if bench["adapter"] == "longmemeval":
        from evals.adapters.longmemeval import codex_judge
        return codex_judge.judge_session(bench, session, workers or 16, model=model, redo=redo, out=out)
    if bench["adapter"] == "orca":
        from evals.adapters import orca
        return orca.judge_session(bench, session, workers or 32, model=model, redo=redo, out=out)
    if bench["adapter"] == "tau2":
        from evals.adapters import tau2
        return tau2.judge_session(bench, session, workers or 8, model=model, redo=redo, out=out)
    raise SystemExit(f"{bench['name']}: no judge after the run for the {bench['adapter']} adapter")


# The adapters of the published benchmarks, each shipped in its benchmark's folder (harness/<benchmark>/evals/adapters/)
# and assembled beside this package (harness/README.md): name -> (module, class).
ADAPTERS = {
    "orca": ("evals.adapters.orca", "Orca"),
    "swe-context": ("evals.adapters.swe_context", "SWEContext"),
    "swe-context-practice": ("evals.adapters.swe_history", "SWEPractice"),   # the practice runs notes were learned from
    "swe-context-history": ("evals.adapters.swe_history", "SWEHistory"),
    "tau2": ("evals.adapters.tau2", "Tau2"),
    "longmemeval": ("evals.adapters.longmemeval", "LongMemEval"),
    "dolphinbench": ("evals.adapters.dolphinbench", "DolphinBench"),
}


def get(name):
    import importlib
    if name not in ADAPTERS:
        raise SystemExit(f"unknown adapter {name!r} (this harness has {', '.join(sorted(ADAPTERS))})")
    mod, cls = ADAPTERS[name]
    try:
        return getattr(importlib.import_module(mod), cls)
    except ModuleNotFoundError as e:
        if e.name and e.name.startswith("evals.adapters"):
            raise SystemExit(f"the {name} adapter isn't in this tree: assemble its benchmark's folder with "
                             "harness/common (harness/README.md)")
        raise
