"""The Codex CLI as an experiment's agent, through OpenRouter; and the Codex judge, kept apart from it.

Two Codex configurations, never mixed:

- **The agent** (`harness: codex` in evals/models.yaml, `llm: openrouter/<OpenRouter model id>`). `codex exec` runs
  against OpenRouter's Responses API, as a model provider set with `-c` (`agent_config`):
      model_provider = "openrouter"
      model_providers.openrouter = {name = "OpenRouter", base_url = "https://openrouter.ai/api/v1",
                                    env_key = "OPENROUTER_API_KEY", wire_api = "responses"}
      model_reasoning_effort = "<the model spec's reasoning_effort>"
  with `-m <OpenRouter model id>`, in a CODEX_HOME of the run's own: an empty folder, so no ~/.codex config, auth.json
  or plugin reaches it (`agent_env`), and with OPENROUTER_API_KEY the only key in its environment. Codex 0.161 speaks
  only the Responses API to a provider (`wire_api = "chat"` is refused), and OpenRouter serves it for OpenAI's and
  Anthropic's models: GPT-6 Luna, GPT-6 Sol and Claude Haiku 5.5 each ran a shell command through it, and Luna and
  Haiku an MCP tool call (2026-10-20; evals/models.yaml records each check and its cost). The effort goes as the
  Responses API's `reasoning.effort`, which OpenRouter passes to OpenAI as is and turns into a thinking budget for
  Anthropic. Codex has no model metadata for Claude, so it runs Haiku with its fallback metadata (and says so in an
  `error` item of its JSON events).
- **The judge** (`judge_env`): Codex's own provider on the ChatGPT sign-in (CODEX_HOME's auth.json, ~/.codex unless
  the shell names another), with no API key in its environment, after the run, on the laptop:
  orca-bench/scripts/judge_codex.py and `python -m evals judge`. Nothing here changes that path.

OpenRouter bills the agent's calls. Codex's JSON events report tokens, not charges, so a row's cost is the tokens at the
model spec's OpenRouter list price (`cost`): uncached input, cache reads, cache writes and output, as OpenRouter
charges them; on the checks above it equalled the charge OpenRouter reported for each call. Prompts past the long-
context threshold (OpenAI's 272k tokens, Haiku's 100k, per request) cost more than this says.
"""
import json
import os

from evals import keys

PROVIDER = "openrouter"
OPENROUTER = {"name": "OpenRouter", "base_url": "https://openrouter.ai/api/v1", "env_key": keys.ONLY,
              "wire_api": "responses"}
ADAPTERS = ("swe-context", "swe-context-practice", "code-review", "alerts")   # the benchmarks whose agent is `codex exec`


def is_agent(model):
    """A model spec that runs the Codex CLI as the agent, through OpenRouter, or through the laptop's claude -p shim
    (`via: claude-shim`, `llm: claude-shim/<OpenRouter model id>`: sonnet55-sub-swe, evals/models.yaml)."""
    return model.get("harness") == "codex" and (model["llm"].startswith("openrouter/") or shim(model))


def shim(model):
    """A Codex agent whose provider is evals/claude_shim.py's Responses API (Claude Code's subscription), not OpenRouter."""
    return model.get("via") == "claude-shim" and model["llm"].startswith("claude-shim/")


def slug(model):
    """The OpenRouter model id Codex is given (`-m`): `openai/gpt-6-luna` for `llm: openrouter/openai/gpt-6-luna`; a
    shim agent's is the same id, so Codex runs it with the same metadata as through OpenRouter."""
    if not is_agent(model):
        raise SystemExit(f"model {model.get('name')} ({model['llm']}) isn't a Codex agent through OpenRouter "
                         "(`harness: codex`, `llm: openrouter/...` in evals/models.yaml)")
    return model["llm"].removeprefix("openrouter/").removeprefix("claude-shim/")


def effort(model):
    return model.get("reasoning_effort") or "medium"


def _toml(v):
    if isinstance(v, dict):
        return "{" + ", ".join(f"{k} = {_toml(x)}" for k, x in v.items()) + "}"
    return json.dumps(v)


def agent_config(model, base_url=None, headers=None):
    """The agent's Codex settings, each a `-c key=value` (TOML) value: OpenRouter as the model provider, the effort.
    `base_url` sends the calls through a pass-through to OpenRouter instead (evals/or_proxy.py: it turns on Anthropic's
    prompt caching and logs each call's charge), and `headers` go with every call (the proxy's `X-Evals-Run`)."""
    slug(model)
    provider = dict(OPENROUTER, **({"base_url": base_url} if base_url else {}),
                    **({"http_headers": dict(headers)} if headers else {}))
    out = [f"model_provider={_toml(PROVIDER)}", f"model_providers.{PROVIDER}={_toml(provider)}",
           f"model_reasoning_effort={_toml(effort(model))}"]
    for k, v in sorted((model.get("codex") or {}).items()):   # e.g. model_context_window, for a model Codex doesn't know
        out.append(f"{k}={_toml(v)}")
    return out


def agent_args(model, base_url=None, headers=None):
    """`codex exec` arguments that make it the agent through OpenRouter: the model and every `agent_config` setting."""
    out = ["-m", slug(model)]
    for c in agent_config(model, base_url, headers):
        out += ["-c", c]
    return out


def agent_env(env, home=None):
    """The agent's environment: `env` with no key but OPENROUTER_API_KEY, and CODEX_HOME the run's own folder `home`
    (empty: no config.toml, no auth.json, so Codex can only reach OpenRouter, with that key). With no `home`, Codex runs
    elsewhere with a CODEX_HOME of its own (SWE-ContextBench's container), and CODEX_HOME is left out."""
    out = {k: v for k, v in keys.scrub(env).items() if k != "CODEX_HOME"}
    if not out.get(keys.ONLY):
        raise SystemExit(f"the Codex agent runs through OpenRouter and needs {keys.ONLY} (evals/MINI.md, The one key)")
    if home is None:
        return out
    if os.path.realpath(home) == os.path.realpath(os.path.expanduser("~/.codex")):
        raise SystemExit("the Codex agent never runs in ~/.codex, the judge's sign-in")
    if os.listdir(home):
        raise SystemExit(f"the Codex agent's CODEX_HOME starts empty, and {home} isn't")
    return {**out, "CODEX_HOME": home}


def judge_env(env):
    """The Codex judge's environment: no key at all (OPENROUTER_API_KEY included), so `codex exec` answers on the
    ChatGPT sign-in in CODEX_HOME (~/.codex unless the shell names another), as orca-bench/scripts/judge_codex.py's is."""
    return {k: v for k, v in env.items() if not keys.keylike(k)}


def usage_of(events):
    """Tokens of a `codex exec --json` run, summed over its turns: {input_tokens, cached_input_tokens,
    cache_write_input_tokens, output_tokens, reasoning_output_tokens}; input_tokens counts cached and written ones."""
    out = {}
    for ev in events:
        if ev.get("type") == "turn.completed":
            for k, v in (ev.get("usage") or {}).items():
                if isinstance(v, (int, float)):
                    out[k] = out.get(k, 0) + v
    return out


def cost(usage, price):
    """USD for a Codex run's tokens at OpenRouter's list price ({in, out, cache_read, cache_write}, USD per million);
    None when there's no usage or no price (never a zero bill)."""
    if not usage or usage.get("input_tokens") is None or not price:
        return None
    rate = {k: float(v) / 1e6 for k, v in price.items()}
    inp = usage["input_tokens"]
    read, write = usage.get("cached_input_tokens") or 0, usage.get("cache_write_input_tokens") or 0
    return round((inp - read - write) * rate["in"] + read * rate.get("cache_read", rate["in"])
                 + write * rate.get("cache_write", rate["in"]) + (usage.get("output_tokens") or 0) * rate["out"], 8)


def setup(model):
    """What a row's `setup` records about the agent."""
    if shim(model):
        return {"harness": "Codex CLI", "provider": "Claude Code subscription (claude -p through evals/claude_shim.py, "
                f"{OPENROUTER['wire_api']} API)", "agent": slug(model), "reasoning_effort": effort(model),
                "cost_basis": "tokens x Anthropic's API list price (evals/models.yaml price); not billed"}
    return {"harness": "Codex CLI", "provider": f"OpenRouter ({OPENROUTER['wire_api']} API)", "agent": slug(model),
            "reasoning_effort": effort(model),
            "cost_basis": "tokens x OpenRouter list price (evals/models.yaml price; short-context rates)"}
