"""Judge τ²-bench conversations' natural-language assertions with tau2's own judge, its one model call made through
the Codex CLI.

Run with the harness's Python (tau2 importable), started by evals/adapters/tau2.py's judge_session:

    python tau2_nl_judge.py --model gpt-6.1-sol [--effort high] [-j 8] [--codex codex] < requests.jsonl

Each request line is {key, task, messages}: the task as tau2 recorded it in the run's results and the simulation's
messages, restored exactly (trace_store.load_raw). tau2's NLAssertionsEvaluator.calculate_reward runs unchanged on
them: its prompt, its output format and its rule (1 if every assertion is met, else 0). Only its LLM call
(`generate`) is replaced: the system message goes to `codex exec -m <model>` as developer instructions, the user
message as the prompt, with tau2's output format as the --output-schema, on this machine's Codex sign-in
(orca-bench/scripts/judge_codex.codex_call). tau2's own arguments for that call (temperature 0) have no Codex
equivalent and are recorded as not applied.

Each answer line is {key, reward_info (tau2's NL RewardInfo), usage, judge} or {key, error}.

Nothing else calls a model, or builds tau2's banking environment and its retrieval index (which embeds the 698
documents through OpenAI's API):
- tau2 is imported without its package __init__, which imports its runner, its registry and every domain; the judge
  needs only the data model and the NL evaluator, and refuses to go on if anything more was imported;
- litellm, which tau2 imports, reads its price list from its package, not from GitHub (LITELLM_LOCAL_MODEL_COST_MAP);
- an audit hook refuses every network connection this process would open: the one model call is the `codex exec`
  subprocess. The caller passes no API key but OpenRouter's (evals.adapters.openrouter_only), and Codex gets none.
"""
import argparse
import concurrent.futures as cf
import json
import os
import sys
import threading

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "orca-bench", "scripts"))

import judge_codex  # noqa: E402

# what the judge must never import: tau2's runner, its registry, its domains (the banking environment) and the
# knowledge base's retrievers and embedders
NOT_IMPORTED = ("tau2.runner", "tau2.registry", "tau2.domains", "tau2.knowledge")


def no_network(event, args):
    """An audit hook: this process opens no connection (its model call is the codex subprocess)."""
    if event in ("socket.connect", "socket.getaddrinfo", "socket.sendto", "socket.sendmsg"):
        raise ConnectionRefusedError(f"the NL judge opens no network connection ({event} {args!r:.120}); "
                                     "its one model call is `codex exec`")


def bare_tau2():
    """Import tau2 as a bare package, so `import tau2.<module>` runs only that module and what it imports, not tau2's
    __init__ (its runner, registry and every domain's environment)."""
    import importlib.util
    import types
    spec = importlib.util.find_spec("tau2")
    pkg = types.ModuleType("tau2")
    pkg.__path__, pkg.__file__ = list(spec.submodule_search_locations), spec.origin
    sys.modules["tau2"] = pkg


def imported_too_much():
    return sorted(m for m in sys.modules if m.startswith(NOT_IMPORTED))

# tau2's output format (evaluator_nl_assertions.py's FORMAT), as a schema Codex can hold the answer to
SCHEMA = {"type": "object", "additionalProperties": False, "required": ["results"], "properties": {
    "results": {"type": "array", "items": {
        "type": "object", "additionalProperties": False, "required": ["expectedOutcome", "reasoning", "metExpectation"],
        "properties": {"expectedOutcome": {"type": "string"}, "reasoning": {"type": "string"},
                       "metExpectation": {"type": "boolean"}}}}}}

_call = threading.local()


def install(codex_model, effort, codex):
    """Replace tau2's NL judge's LLM call with one `codex exec`; nothing else of the evaluator changes."""
    from tau2.data_model.message import AssistantMessage
    from tau2.evaluator import evaluator_nl_assertions as nl

    def generate(model=None, messages=(), call_name=None, **kwargs):
        system = "\n\n".join(m.content for m in messages if m.role == "system")
        prompt = "\n\n".join(m.content for m in messages if m.role != "system")
        text, usage = judge_codex.codex_call(prompt, codex_model, effort, SCHEMA, codex, instructions=system)
        _call.record = {"tau2_model": model, "call_name": call_name, "not_applied": kwargs, "usage": usage}
        return AssistantMessage(role="assistant", content=text)

    nl.generate = generate
    return nl.NLAssertionsEvaluator


def judge(req, evaluator):
    from pydantic import TypeAdapter

    from tau2.data_model.message import Message
    from tau2.data_model.tasks import Task
    task = Task.model_validate(req["task"])
    messages = TypeAdapter(list[Message]).validate_python(req["messages"])
    _call.record = None
    ri = evaluator.calculate_reward(task=task, full_trajectory=messages)
    return {"key": req["key"], "reward_info": json.loads(ri.model_dump_json()), **(_call.record or {})}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", default="gpt-6.1-sol")
    ap.add_argument("--effort", default="high")
    ap.add_argument("--codex", default="codex")
    ap.add_argument("-j", type=int, default=8)
    a = ap.parse_args()
    os.environ["LITELLM_LOCAL_MODEL_COST_MAP"] = "True"
    sys.addaudithook(no_network)
    bare_tau2()
    evaluator = install(a.model, a.effort, a.codex)
    from pydantic import TypeAdapter  # noqa: F401  (what judge() imports, imported before the check)

    from tau2.data_model.message import Message  # noqa: F401
    from tau2.data_model.tasks import Task  # noqa: F401
    if imported_too_much():
        raise SystemExit(f"the NL judge imported {', '.join(imported_too_much())}; it imports tau2's NL evaluator only")
    reqs = [json.loads(line) for line in sys.stdin if line.strip()]

    def one(req):
        try:
            return judge(req, evaluator)
        except Exception as e:   # one conversation's failure is reported, the rest still judged
            return {"key": req["key"], "error": f"{type(e).__name__}: {str(e)[:500]}"}

    with cf.ThreadPoolExecutor(max(1, a.j)) as ex:
        for out in ex.map(one, reqs):
            if imported_too_much():
                out = {"key": out["key"], "error": f"imported {', '.join(imported_too_much())}"}
            print(json.dumps({**out, "judge": f"codex:{a.model}", "effort": a.effort}), flush=True)


if __name__ == "__main__":
    main()
