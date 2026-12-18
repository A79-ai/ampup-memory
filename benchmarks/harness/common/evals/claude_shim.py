"""memstore's model calls answered by Claude Code on its subscription: an OpenAI-compatible endpoint over `claude -p`.

memstore calls a model at `<MEMSTORE_<STEP>_URL>/chat/completions` (OpenRouter's API) with one user message.
This endpoint answers each call with one `claude -p` of the same model, so a step (goal compile, advice learning,
routing) runs on the signed-in Claude Code subscription instead of an API key. memstore names the model as
OpenRouter does (`anthropic/claude-opus-5.5`); that name is kept, so a step's compiler id, and with it what it has
already read, stays the same whichever way it is called.

    python3 -m evals.claude_shim --port 18600            # then MEMSTORE_COMPILE_URL=http://127.0.0.1:18600/api/v1

An agent harness's calls (ORCA-bench's terminus-2, model spec `sonnet55-sub`) are multi-turn: the request's messages
alternate user and assistant turns, the conversation so far. `claude -p` answers one user message, so such a call
gets the whole conversation as one user message, each turn its own text block marked with its role
(`<turn role="user">` ... `</turn>`), sent with `--input-format stream-json`; a marker the model echoes around its
reply is taken off. The system prompt (`--system-prompt`) is the request's own system message, if it has one, then
AGENT_SYSTEM, which explains the markers and asks for the assistant's next turn only; terminus-2 sends none, so it
gets AGENT_SYSTEM alone. A turn per block, and the ask in the system prompt, keep each call's prompt a prefix of the
next one's at a block boundary, so Claude's prompt cache serves the conversation so far (one text block, or the ask
at the end, would miss the cache on every call: 14 times the cost of a cached call, measured 2026-10-21). A call with
one user message and no system message (memstore's) is sent as before, as plain text, word for word. A call with a
system message and one user message (a caller's fixed instructions, then its question) gets the system message, word
for word, as the system prompt and the user message as plain text, with no turn marker and no AGENT_SYSTEM.

Prompt cache (measured 2026-10-30, Claude Code 2.1.312, Haiku 5.5 and Sonnet 5.5). Claude Code marks one cache point,
at the end of the prompt, and on the subscription writes it for an hour, at twice the input price (Sonnet: $4 a
million tokens written, against $2 for input it doesn't cache). A later call reads it back only up to a point an earlier call
wrote: the system prompt, or the end of an earlier call's last block. So:
- a call that shares nothing with the next (one user message and no system message: memstore's, PRBench's answers)
  never reads what it wrote, and paid twice its input for it. These run with caching off (DISABLE_PROMPT_CACHING),
  at the plain input price, unless `--one-off-cache on`; an identical call asked again then misses the cache too;
- a system message and one user message: the system prompt is the shared part, read back by the next call that has
  it (84% of a 3,500-token prompt on the second of two calls, about 80% cheaper input). Its cache is written for
  `--shared-cache-ttl` (5m: 1.25 times the input price, against 2 times for an hour);
- a conversation (and a call with tools, and a Responses request) keeps Claude Code's own cache, as before;
- `cache_control` on a block sent with `--input-format stream-json` is no way in: such a call came back with no reply.
Each call logs the mode it ran with (`cache`: off, auto, 5m or 1h).

Each call is isolated:
- the system prompt is replaced by one plain sentence (the request's own, for a multi-turn call that has one);
- no tools and no MCP servers;
- no settings, so none of the user's plugins or hooks;
- no session file, and an empty working folder, so no CLAUDE.md and no project memory;
- the effort is DEFAULT_EFFORT unless the request names one;
- `claude` runs without the caller's API keys or Claude Code session variables (`clean_env`): it signs in with the
  subscription alone, and is not taken for a child of a Claude Code session the shim was started from.

Throttling: at most `--workers` calls at once. A usage-limit reply answers 429, which memstore counts as the API
being down: the step stops, and the caller runs it again later. A 429 while paused says how long in Retry-After
(header and message), which evals/infra.py reads to hold a run's workers before trying again.

Subscription only: each call reports the account's usage windows (`rate_limit_event`). Once a window is at
`--stop-at` of its allowance (0.9: room for the calls still running), or a call ran on extra usage, every call
answers 429 at once until that window resets, so nothing runs on extra usage.

Every call is appended to `--log` (JSON lines): the model, tokens in (all of them, and of those `cached`, read from
the prompt cache, and `cache_write`) and out, the API-equivalent cost Claude Code reports, seconds, and the request's
turns. The subscription bills none of it.

`--dump DIR` writes each multi-turn call to DIR (one JSON file per call: the request as the harness sent it, the
system prompt, what `claude -p` was given on stdin, and the reply), so a call can be checked against the harness's
own transcript. Off by default: it holds whole conversations.

Hard stops on runaway calls. Sonnet, offered tools in the prompt, sometimes repeats its call block until the output
cap (in its namespaced form, which the API takes out of the text, so the reply looks short). Uncapped, Claude Code's
cap is 128,000 tokens and it continues a cut reply three times ("Output token limit hit. Resume directly"): each
such call cost 128,000 output tokens, about $1.70 API-equivalent and 9 minutes (τ², 2026-10-22). So:
- every reply is capped at `--max-output-tokens` (16,384, the OpenRouter specs' max_tokens; 0 turns the cap off, and
  only that does), as CLAUDE_CODE_MAX_OUTPUT_TOKENS, and `claude -p` gives one response (`--max-turns 1`), always. A
  reply cut at the cap is logged `capped`; a tool request's is asked for again (RESAMPLES), and identical calls in one
  reply are sent back once;
- each `claude -p` is killed, with its whole process group, after `--timeout` seconds (120: 3 times the p99.9 of
  4,351 normal calls, 26.9 s, rounded up to the 120 s floor). It is logged `killed` and answers 503, which a harness
  takes as an infrastructure failure;
- a call whose reply ran past `--runaway-out-tokens` (20,000: more than one capped reply, so Claude Code continued it)
  is logged `runaway`. It is the reply that runs away, so the prompt's size doesn't count: memstore's note writing
  sends coding traces of 80,000+ tokens and pays $0.40+ API-equivalent for a normal 5,000-token note, which the old
  cost bar (`--runaway-usd`, $0.32, now off unless given) took for a runaway and tripped the shim on (VibeMemBench,
  2026-11-03);
- circuit breaker: `--trip` (3) capped, killed or runaway calls within `--trip-window` seconds (600) stop the shim. It
  writes TRIPPED beside its log, with those calls, and answers every call 429 until a person deletes the file and
  restarts it (a shim started with TRIPPED there refuses everything too);
- kill switch: while a file named STOP is beside the log, every call is refused (429) at once.

A safety classifier sometimes stops a reply part way, a false positive on ordinary text (about one call in six of
OpenViking's memory-merge prompt, 2026-11-04): Claude Code then streams a synthetic user turn naming the refused
message. The shim stops that `claude -p` and asks again, up to REFUSAL_RETRIES times; the reply that comes back is
logged with `refused` (how many times it was stopped). Stopped every time, the call answers 503, which a caller
retries. Before this, such a turn was taken for a reply cut at the output cap and answered as an empty reply.

`--answer-with NAME=MODEL` answers the calls naming NAME with MODEL instead, under NAME, so a step keeps its
compiler id while another model does the rest of its reading. The log records the model that answered each call
(`answered_by`), which is then the only record of it.
"""
import argparse
import json
import os
import re
import signal
import subprocess
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CLAUDE = os.environ.get("CLAUDE_BIN", "claude")
SYSTEM = "You are a careful assistant. Follow the user's instructions exactly and reply with only what they ask for."
AGENT_SYSTEM = ("You are the model behind an agent harness. The prompt holds the conversation so far, each turn marked "
                "with its role. Write the assistant's next turn now: only its text, in exactly the format the "
                "conversation asks for, with no role marker.")
DEFAULT_EFFORT = "medium"   # Opus 5.5's API default, as the same calls ran through OpenRouter
# What `claude` must not see: a key would bill an API instead of the subscription; a parent session's variables would
# tie the call to that session.
DROP = {"ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "OPENAI_API_KEY", "OPENROUTER_API_KEY",
        "GITHUB_TOKEN", "CLAUDECODE", "CLAUDE_EFFORT", "CLAUDE_PID", "CLAUDE_PLUGIN_DATA"}


# The caller's own prompt-cache settings aren't passed on either: each call's mode is the shim's (`cache_env`).
CACHE_VARS = ("DISABLE_PROMPT_CACHING", "FORCE_PROMPT_CACHING", "ENABLE_PROMPT_CACHING")


# What every `claude` is given: the AmpUp Memory Claude Code plugin, if installed or turned on by managed settings,
# does nothing (HOOKS=off: no session, no advice wait; CAPTURE=off for clients older than that). `--setting-sources ""`
# doesn't reach managed settings, so without this each benchmark call could be saved to a memory as a session of
# whoever ran it.
QUIET = {"AMPUP_MEMORY_HOOKS": "off", "AMPUP_MEMORY_CAPTURE": "off"}
# Kept: a subscription's OAuth token (`claude setup-token`) picks the account `claude -p` bills, as signing in would.
KEEP = {"CLAUDE_CODE_OAUTH_TOKEN"}


def clean_env(env=None):
    env = os.environ if env is None else env
    return {**{k: v for k, v in env.items()
               if k in KEEP or (k not in DROP and not k.startswith(("CLAUDE_CODE_",) + CACHE_VARS))}, **QUIET}


def cache_env(mode):
    """What `claude` is given for a cache mode: off, auto (Claude Code's own: an hour on the subscription), 5m or 1h."""
    if mode == "off":
        return {"DISABLE_PROMPT_CACHING": "1"}
    if mode in ("5m", "1h"):
        return {"CLAUDE_CODE_PROMPT_CACHE_TTL": mode}
    return {}


LIMITED = re.compile(r"limit|too many requests|overloaded|529|429", re.I)
RUN_HEADER = "X-Evals-Run"   # what a call belongs to, logged with it (evals/or_proxy.py's header, which it passes on)


def text(content):
    """A message's content: a string, or a list of parts (a cache_control part list, as litellm sends Claude's)."""
    return content if isinstance(content, str) else "".join(p.get("text", "") for p in content or [])


def kind(messages):
    """What a request's messages can share with the next call's: `one-off` (one user message and no system message),
    `shared` (a system message and one user message: the system message) or `conversation`."""
    messages = messages or []
    system = any(m.get("role") == "system" for m in messages)
    turns = [m for m in messages if m.get("role") != "system"]
    if len(turns) <= 1 and all(m.get("role", "user") == "user" for m in turns):
        return "shared" if system else "one-off"
    return "conversation"


def render(messages):
    """(system prompt, prompt) for a request's messages. One user message and no system message: SYSTEM and its text,
    as memstore's calls always were. A system message and one user message: the system message and the user's text,
    both word for word. Otherwise the request's system message (if any) then AGENT_SYSTEM, and a list of text blocks,
    one per turn, each marked with its role."""
    messages = messages or []
    system = "\n\n".join(text(m.get("content")) for m in messages if m.get("role") == "system")
    turns = [m for m in messages if m.get("role") != "system"]
    if kind(messages) == "one-off":
        return SYSTEM, "\n\n".join(text(m.get("content")) for m in turns)
    if kind(messages) == "shared":
        return system, "\n\n".join(text(m.get("content")) for m in turns)
    blocks = [{"type": "text", "text": f'<turn role="{m.get("role", "user")}">\n{text(m.get("content"))}\n</turn>'}
              for m in turns]
    return (f"{system}\n\n{AGENT_SYSTEM}" if system else AGENT_SYSTEM), blocks


def stdin_line(blocks):
    """What `claude -p --input-format stream-json` is given for a list of content blocks: one user message of them."""
    return json.dumps({"type": "user", "message": {"role": "user", "content": blocks}}) + "\n"


ECHO = re.compile(r'^\s*<turn role="assistant">\s*\n?(.*?)\n?\s*</turn>\s*$', re.S)


def unwrap(reply):
    """The reply without a `<turn role="assistant">` marker the model echoed around it."""
    m = ECHO.match(reply or "")
    return m.group(1) if m else reply


# --- tools: an agent that calls functions (τ²'s agent through Chat Completions, Codex through the Responses API)
#
# `claude -p` runs with no tools of its own (`--tools ""`), so a request's tools are described in the system prompt,
# after AGENT_SYSTEM, and the model calls them by writing a `<function_calls>` block of `<invoke>`s, the form Claude
# writes tool calls in (the τ² smoke, 2026-10-22: asked for JSON blocks, Sonnet still wrote `<invoke>` for some calls).
# The conversation's earlier calls are written the same way in their assistant turns, and each result is a turn of
# role "tool", so the conversation shows the form it asks for. A JSON `<tool_call>` block is read too. The reply's
# calls go back as the API's own tool calls.
TOOLS_SYSTEM = (
    "You can call tools. Each one, with the JSON Schema of its arguments:\n<tools>\n{tools}\n</tools>\n"
    "To call tools, end your turn with a block\n<function_calls>\n<invoke name=\"TOOL_NAME\">\n"
    "<parameter name=\"ARGUMENT_NAME\">VALUE</parameter>\n</invoke>\n</function_calls>\n"
    "with one <invoke> per call and one <parameter> per argument; several <invoke>s in the block call several tools "
    "at once. A string value is written as it is, any other value (number, boolean, array, object) as JSON. You may "
    "write text before the block. Write nothing after it: each call's result comes back in a turn of role \"tool\", "
    "in the order of the calls. A turn with no function_calls block is your reply to the user.")
CALL = re.compile(r"<tool_call>\s*(.*?)\s*(?:</tool_call>|\Z)", re.S)
CALLS_START = re.compile(r"<(?:antml:)?function_calls>|<(?:antml:)?invoke name=|<(?:antml:)?parameter name=|<tool_call>")
WRAP = re.compile(r"</?(?:antml:)?function_calls>")
TOKEN = re.compile(r'<(?:antml:)?invoke name="(?P<open>[^"]+)">|</(?:antml:)?invoke>'
                   r'|<(?:antml:)?parameter name="(?P<param>[^"]+)">(?P<value>.*?)</(?:antml:)?parameter>', re.S)
MAX_OUTPUT = 16384   # tokens per reply (the OpenRouter specs' max_tokens); see "Hard stops" above
WATCH_S = 5          # how often the hard timeout's watchdog looks at the wall clock
TIMEOUT_S = 120      # wall clock per `claude -p`: 3 x the p99.9 of normal calls (26.9 s), at least 120 s
RUNAWAY_OUT = 20_000  # output tokens: past one capped reply (MAX_OUTPUT), so Claude Code continued it
RUNAWAY_USD = 0       # optional cost bar (was $0.32, 25 x the median call): off, since a big prompt costs that legitimately
# Claude Code's prices for Sonnet 5.5 ($ per million tokens), to estimate a call stopped before its result
PRICE = {"input_tokens": 2.0, "cache_read_input_tokens": 0.2, "cache_creation_input_tokens": 4.0, "output_tokens": 10.0}
REFUSAL_RETRIES = 2   # a reply a safety classifier stopped is asked for again this many times
TRIP, TRIP_WINDOW_S = 3, 600   # capped, killed or runaway calls within this many seconds stop the shim
ONE_OFF_CACHE = "off"   # a call that shares nothing: no cache write, which it would never read (see "Prompt cache")
SHARED_TTL = "5m"       # a shared system prompt's cache: read back within seconds, written at 1.25 x, not 2 x
RESAMPLES = 1   # a reply whose tool call can't be read is asked for again this many times, then goes back as text


def tool_specs(tools):
    """{name, description, parameters} of each function tool a request offers, Chat Completions' (`{"type":
    "function", "function": {...}}`) or the Responses API's (`{"type": "function", "name": ...}`). Other kinds (the
    Responses API's hosted tools, such as web_search, and tool namespaces) aren't offered to the model."""
    out = []
    for t in tools or []:
        if t.get("type") != "function":
            continue
        f = t.get("function") or t
        out.append({k: f[k] for k in ("name", "description", "parameters") if f.get(k) is not None})
    return out


def tools_prompt(specs):
    return TOOLS_SYSTEM.format(tools="\n".join(json.dumps(s, ensure_ascii=False) for s in specs))


def arguments_of(arguments):
    """A call's arguments as a dict: Chat Completions and the Responses API send them as a JSON string."""
    if isinstance(arguments, str):
        try:
            arguments = json.loads(arguments) if arguments.strip() else {}
        except ValueError:
            return {"arguments": arguments}   # not JSON: kept as the string the conversation holds
    return arguments if isinstance(arguments, dict) else {"arguments": arguments}


def calls_block(calls):
    """An assistant turn's tool calls [(name, arguments)], as the model is asked to write them."""
    out = ["<function_calls>"]
    for name, arguments in calls:
        out.append(f'<invoke name="{name}">')
        for k, v in arguments_of(arguments).items():
            out.append(f'<parameter name="{k}">{v if isinstance(v, str) else json.dumps(v, ensure_ascii=False)}'
                       "</parameter>")
        out.append("</invoke>")
    out.append("</function_calls>")
    return "\n".join(out)


def turn(role, body, name=None):
    attr = f' name="{name}"' if name else ""
    return {"type": "text", "text": f'<turn role="{role}"{attr}>\n{body}\n</turn>'}


def render_chat_tools(messages, tools):
    """(system prompt, blocks) for a Chat Completions request with tools: the request's system message, AGENT_SYSTEM
    and the tools, then a marked block per turn. An assistant turn's tool calls are written as the model is asked to
    write them, and a tool message is a turn of role "tool" named for the function it answers."""
    system = "\n\n".join(text(m.get("content")) for m in messages if m.get("role") == "system")
    names, blocks = {}, []
    for m in messages:
        role = m.get("role", "user")
        if role == "system":
            continue
        if role == "assistant":
            parts = [text(m.get("content"))] if text(m.get("content")) else []
            calls = []
            for tc in m.get("tool_calls") or []:
                f = tc.get("function") or {}
                names[tc.get("id")] = f.get("name")
                calls.append((f.get("name"), f.get("arguments")))
            if calls:
                parts.append(calls_block(calls))
            blocks.append(turn("assistant", "\n".join(parts)))
        elif role == "tool":
            blocks.append(turn("tool", text(m.get("content")), names.get(m.get("tool_call_id")) or m.get("name")))
        else:
            blocks.append(turn(role, text(m.get("content"))))
    head = f"{system}\n\n{AGENT_SYSTEM}" if system else AGENT_SYSTEM
    return f"{head}\n\n{tools_prompt(tool_specs(tools))}", blocks


def part_text(content):
    """A Responses API message's or tool output's text: a string, or its text parts (input_text, output_text) joined;
    an image part is named, not sent."""
    if isinstance(content, str):
        return content
    out = []
    for p in content or []:
        if isinstance(p, dict) and p.get("text") is not None:
            out.append(p["text"])
        elif isinstance(p, dict) and p.get("type", "").endswith("image"):
            out.append("[image not shown]")
    return "\n".join(out)


def render_responses(body):
    """(system prompt, blocks) for a Responses API request (Codex's): `instructions`, AGENT_SYSTEM and the tools, then
    a marked block per turn. An assistant turn is its message and the function calls after it, written as the model is
    asked to write them; each function_call_output is a turn of role "tool"; reasoning items (none: the shim returns
    none) are left out."""
    items = body.get("input")
    if isinstance(items, str):
        items = [{"type": "message", "role": "user", "content": items}]
    names, blocks, said, calls = {}, [], [], []

    def flush():
        if said or calls:
            blocks.append(turn("assistant", "\n".join(said + ([calls_block(calls)] if calls else []))))
            said.clear()
            calls.clear()
    for it in items or []:
        kind = it.get("type") or ("message" if it.get("role") else None)
        if kind == "message" and it.get("role") == "assistant":
            if calls:   # a message after calls in the same turn: the calls close the earlier part
                flush()
            if part_text(it.get("content")):
                said.append(part_text(it.get("content")))
        elif kind == "message":
            flush()
            blocks.append(turn(it.get("role", "user"), part_text(it.get("content"))))
        elif kind == "function_call":
            names[it.get("call_id")] = it.get("name")
            calls.append((it.get("name"), it.get("arguments")))
        elif kind == "function_call_output":
            flush()
            blocks.append(turn("tool", part_text(it.get("output")), names.get(it.get("call_id"))))
    flush()
    system = f"{body['instructions']}\n\n{AGENT_SYSTEM}" if body.get("instructions") else AGENT_SYSTEM
    specs = tool_specs(body.get("tools"))
    return (f"{system}\n\n{tools_prompt(specs)}" if specs else system), blocks


def sse(response):
    """The server-sent events a Responses API stream carries for a finished `response`, as Codex reads them."""
    head = dict(response, status="in_progress", output=[])
    head.pop("usage", None)
    events = [{"type": "response.created", "response": head}]
    for i, item in enumerate(response["output"]):
        events.append({"type": "response.output_item.added", "output_index": i, "item": item})
        events.append({"type": "response.output_item.done", "output_index": i, "item": item})
    events.append({"type": "response.completed", "response": response})
    for n, e in enumerate(events):
        yield f"event: {e['type']}\ndata: {json.dumps(dict(e, sequence_number=n))}\n\n".encode()


def types_of(schema):
    """The JSON types a schema allows, its anyOf/oneOf alternatives' included (pydantic's optional arguments)."""
    s = schema or {}
    t = s.get("type")
    out = set(t if isinstance(t, list) else [t] if t else [])
    for k in ("anyOf", "oneOf"):
        for alt in s.get(k) or []:
            out |= types_of(alt)
    return out


def typed(value, schema):
    """A parameter's text as its schema's type: as it is when the schema allows only a string (or null), else read as
    JSON when it parses (a number, boolean, array or object), else as it is."""
    ts = types_of(schema)
    if "string" in ts and not ts - {"string", "null"}:
        return value
    try:
        return json.loads(value)
    except ValueError:
        return value


def infer_tool(args, specs):
    """The one tool whose arguments fit these names (all known to it, its required ones given), else None."""
    fit = [sp["name"] for sp in specs or []
           if set(args) <= set(((sp.get("parameters") or {}).get("properties") or {}))
           and set((sp.get("parameters") or {}).get("required") or []) <= set(args)]
    return fit[0] if len(fit) == 1 else None


def parse_reply(reply, specs=None):
    """(text or None, [(name, arguments)], unreadable parts) of a reply to a request with tools. The turn ends where
    the model closed it or began another (a result it imagined is cut off); its text is what comes before the first
    call. Calls are `<invoke>`s, each parameter typed by the tool's schema in `specs`, or JSON `<tool_call>` blocks.
    The API takes Claude's own namespaced call tags out of plain text, so an `<invoke name=...>` can be missing and its
    `<parameter>`s left alone: such a call is the one tool their names fit (`infer_tool`), else unreadable."""
    props = {sp["name"]: ((sp.get("parameters") or {}).get("properties") or {}) for sp in specs or []}
    r = re.sub(r'^\s*<turn role="assistant"[^>]*>\s*', "", reply or "")
    end = re.search(r'</turn>|<turn role=|<(?:antml:)?function_results>', r)
    if end:
        r = r[:end.start()]
    first = CALLS_START.search(r)
    said = (r if not first else r[:first.start()]).strip() or None
    body = WRAP.sub("", r[first.start():]) if first else ""
    calls, bad, raw = [], [], []
    for m in CALL.finditer(body):   # JSON blocks
        obj = None
        try:
            obj = json.loads(m.group(1))
        except ValueError:
            try:
                obj = json.JSONDecoder().raw_decode(m.group(1)[m.group(1).index("{"):])[0]
            except ValueError:
                pass
        name = obj.get("name") if isinstance(obj, dict) else None
        args = obj.get("arguments", {}) if isinstance(obj, dict) else None
        if isinstance(args, str):
            try:
                args = json.loads(args) if args.strip() else {}
            except ValueError:
                pass
        if not isinstance(name, str) or not name or not isinstance(args, dict):
            bad.append(m.group(0)[:300])
        else:
            calls.append((m.start(), name, args))
    body = CALL.sub(lambda m: " " * len(m.group(0)), body)
    pos, cur = 0, None   # cur: [start, name or None, {parameter: text}]
    for t in TOKEN.finditer(body):
        if body[pos:t.start()].strip():
            bad.append(body[pos:t.start()].strip()[:300])
        pos = t.end()
        if t.group("open"):
            if cur:
                raw.append(cur)
            cur = [t.start(), t.group("open"), {}]
        elif t.group("param") is None:   # </invoke>
            if cur:
                raw.append(cur)
            cur = None
        else:
            k = t.group("param")
            if cur is None or (cur[1] is None and k in cur[2]):   # a call whose <invoke> tag the API took out
                if cur:
                    raw.append(cur)
                cur = [t.start(), None, {}]
            cur[2][k] = t.group("value")
    if cur:
        raw.append(cur)
    if body[pos:].strip():
        bad.append(body[pos:].strip()[:300])
    for at, name, args in raw:
        name = name or infer_tool(args, specs)
        if not name:
            bad.append("parameters of no one tool: " + ", ".join(args))
            continue
        calls.append((at, name, {k: typed(v, props.get(name, {}).get(k)) for k, v in args.items()}))
    return said, [(n, a) for _, n, a in sorted(calls, key=lambda c: c[0])], bad


def once(calls):
    """(calls, how many dropped): each distinct call once, in order. A reply that repeats one call block is a
    runaway (see --max-output-tokens), not a request to run it many times."""
    out, seen = [], set()
    for n, a in calls:
        k = (n, json.dumps(a, sort_keys=True))
        if k not in seen:
            seen.add(k)
            out.append((n, a))
    return out, len(calls) - len(out)


def call_id():
    return "call_" + uuid.uuid4().hex[:24]


def claude_model(name):
    """`anthropic/claude-opus-5.5` -> `claude-opus-5-5`."""
    m = name.split("/", 1)[-1]
    return re.sub(r"(\d)\.(\d)", r"\1-\2", m)


class Shim:
    def __init__(self, workers, log, stop_at, answer_with=None, dump=None, max_output=MAX_OUTPUT, timeout=TIMEOUT_S,
                 runaway_usd=RUNAWAY_USD, runaway_out=RUNAWAY_OUT, trip=TRIP, trip_window=TRIP_WINDOW_S,
                 one_off_cache=ONE_OFF_CACHE, shared_ttl=SHARED_TTL):
        self.slots = threading.BoundedSemaphore(workers)
        # cache modes (see "Prompt cache" above): a one-off call's (off, or Claude Code's own) and a shared prefix's TTL
        self.one_off = "off" if one_off_cache == "off" else "auto"
        self.shared_ttl = shared_ttl
        self.max_output = max_output   # tokens per reply; 0 or None: Claude Code's own cap
        self.timeout, self.runaway_usd, self.trip, self.trip_window = timeout, runaway_usd, trip, trip_window
        self.runaway_out = runaway_out
        here = os.path.dirname(os.path.abspath(log))
        self.stop_file, self.tripped_file = os.path.join(here, "STOP"), os.path.join(here, "TRIPPED")
        self.tripped, self.bad = os.path.exists(self.tripped_file), []   # bad: (time, rec) of capped/killed/runaway
        self.dump, self.dumped = dump, 0
        self.log, self.lock = log, threading.Lock()
        self.cwd = tempfile.mkdtemp(prefix="claude-shim-")
        self.stop_at, self.until = stop_at, 0   # no calls before `until` (epoch seconds)
        self.answer_with = answer_with or {}

    def limits(self, info):
        """Pause until the window resets once it is nearly used up, or once a call ran on extra usage."""
        full = [w for w in (info.get("unifiedWindows") or {}).values() if (w.get("utilization") or 0) >= self.stop_at]
        if info.get("isUsingOverage") or info.get("status") not in (None, "allowed", "allowed_warning"):
            full.append(info)   # the window it names (`resetsAt`) is the one used up
        for w in full:
            self.until = max(self.until, w.get("resetsAt") or time.time() + 3600)

    def call(self, model, prompt, effort, system=SYSTEM, turns=1, run=None, log=True, cache=None):
        """One `claude -p`. `prompt` is text (sent as is) or a list of content blocks (one user message of them).
        `run` (the caller's X-Evals-Run header) is logged with the call; `log=False` leaves the logging to the caller
        (`write_log`), which adds what it read in the reply. `cache` is the call's cache mode (`cache_env`); by default
        a list of blocks (a conversation) keeps Claude Code's own, and text is a one-off call's (`--one-off-cache`)."""
        use = self.answer_with.get(model) or claude_model(model)
        cache = cache or (self.one_off if isinstance(prompt, str) else "auto")
        cmd = [CLAUDE, "-p", "--model", use, "--system-prompt", system, "--tools", "",
               "--strict-mcp-config", "--setting-sources", "", "--no-session-persistence",
               "--output-format", "stream-json", "--verbose", "--effort", effort]
        cmd += ["--max-turns", "1"]   # one response: Claude Code doesn't continue a reply cut at the cap
        env = dict(clean_env(), **cache_env(cache))
        if self.max_output:
            env["CLAUDE_CODE_MAX_OUTPUT_TOKENS"] = str(self.max_output)
        if not isinstance(prompt, str):
            cmd += ["--input-format", "stream-json"]
            prompt = stdin_line(prompt)
        t0 = time.time()
        if self.stopped():
            return {}, self.stopped()
        with self.slots:
            if self.stopped():
                return {}, self.stopped()
            if time.time() < self.until:
                return {}, self.paused()
            r, refusals = self.run(cmd, prompt, env), 0
            while r is not None and r.refused and refusals < REFUSAL_RETRIES:   # a classifier's false stop: ask again
                refusals += 1
                r = self.run(cmd, prompt, env)
        secs = round(time.time() - t0, 1)
        if r is not None and r.refused:   # stopped every time: no reply, which the caller may retry (503)
            rec = {"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "model": model, "answered_by": use, "secs": secs,
                   "in": 0, "cached": 0, "cache_write": 0, "out": 0, "cache": cache, "usd": None,
                   "refused": refusals + 1,
                   "error": f"claude -p's reply was stopped by a safety classifier {refusals + 1} times",
                   "windows": {}, "overage": None, "paused_until": self.until or None}
            if turns > 1:
                rec["turns"] = turns
            if run:
                rec["run"] = run
            if log:
                self.write_log(rec)
            return {}, rec
        if r is None:   # killed at the timeout
            rec = {"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "model": model, "answered_by": use, "secs": secs,
                   "in": 0, "cached": 0, "cache_write": 0, "out": 0, "cache": cache, "usd": None, "killed": True,
                   "error": f"claude -p killed after {self.timeout} s (the shim's hard timeout)",
                   "windows": {}, "overage": None, "paused_until": self.until or None}
            if turns > 1:
                rec["turns"] = turns
            if run:
                rec["run"] = run
            self.watch(rec)
            if log:
                self.write_log(rec)
            return {}, rec
        out, info, said, first = {"is_error": True, "result": (r.stderr or r.stdout)[-500:]}, {}, {}, None
        for line in r.stdout.splitlines():
            try:
                e = json.loads(line)
            except json.JSONDecodeError:
                continue
            if e.get("type") == "result":
                out = e
            elif e.get("type") == "rate_limit_event":
                info = e.get("rate_limit_info") or {}
            elif e.get("type") == "assistant":   # each response's text (its blocks come one event each)
                m = e.get("message") or {}
                first = first or m.get("usage")
                said[m.get("id")] = said.get(m.get("id"), "") + "".join(
                    b.get("text", "") for b in m.get("content") or [] if b.get("type") == "text")
        if r.cut:   # stopped at Claude Code's first "Output token limit hit": no result, so its cost is estimated
            u = first or {}
            out = {"type": "result", "subtype": "cut at the cap", "is_error": False, "num_turns": 1,
                   "usage": {k: u.get(k) or 0 for k in ("input_tokens", "cache_read_input_tokens",
                                                        "cache_creation_input_tokens")},
                   "result": next(iter(said.values()), "")}
            out["usage"]["output_tokens"] = self.max_output
            out["total_cost_usd"] = sum(PRICE[k] * v for k, v in out["usage"].items()) / 1e6
        capped = out.get("type") == "result" and (r.cut or
            out.get("subtype") == "error_max_turns" or (out.get("num_turns") or 1) > 1
            or bool(self.max_output) and ((out.get("usage") or {}).get("output_tokens") or 0) >= self.max_output)
        if capped:   # cut at the output cap (and, without --max-turns 1, continued): the first response is the reply
            out = dict(out, is_error=False, result=next(iter(said.values())) if said else out.get("result") or "")
        with self.lock:
            self.limits(info)
        u = out.get("usage") or {}
        rec = {"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "model": model, "answered_by": use, "secs": secs,
               "in": (u.get("input_tokens") or 0) + (u.get("cache_read_input_tokens") or 0)
                     + (u.get("cache_creation_input_tokens") or 0),
               "cached": u.get("cache_read_input_tokens") or 0, "cache_write": u.get("cache_creation_input_tokens") or 0,
               "out": u.get("output_tokens") or 0, "cache": cache, "usd": out.get("total_cost_usd"),
               "error": (out.get("result") or "")[:300] if (out.get("is_error") or r.returncode) and not capped
               else None,
               "windows": {k: w.get("utilization") for k, w in (info.get("unifiedWindows") or {}).items()},
               "overage": info.get("isUsingOverage"), "paused_until": self.until or None}
        if turns > 1:
            rec["turns"] = turns
        if refusals:
            rec["refused"] = refusals   # stopped by a safety classifier that many times before this reply
        if capped:
            rec["capped"] = {"responses": len(said), "num_turns": out.get("num_turns"), "subtype": out.get("subtype")}
        if r.cut:
            rec["usd_estimated"] = True
        if (self.runaway_out and (rec["out"] or 0) > self.runaway_out) or \
                (self.runaway_usd and (rec["usd"] or 0) > self.runaway_usd):
            rec["runaway"] = True
        if run:
            rec["run"] = run
        self.watch(rec)
        if log:
            self.write_log(rec)
        return out, rec

    def run(self, cmd, prompt, env):
        """`claude -p` in its own process group, read as it streams. Killed whole (none of its children left
        generating) after `timeout` seconds: None. Also stopped, with a cap on, as soon as Claude Code starts to
        continue a reply cut at the cap (its "Output token limit hit" turn; --max-turns 1 doesn't prevent it, and with
        --tools "" no other user turn can come): `cut`."""
        with tempfile.TemporaryFile(mode="w+") as err:
            p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, text=True,
                                 cwd=self.cwd, env=env, start_new_session=True)

            def kill():
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
            # The hard timeout counts wall-clock time. A threading.Timer waits on the monotonic clock, which on macOS
            # (mach_absolute_time) stops while the machine sleeps: calls in flight when a laptop slept ran for hours
            # past it (2026-10-30). The watchdog checks time.time(), which a sleep moves on, every WATCH_S seconds.
            deadline, done, fired = time.time() + self.timeout, threading.Event(), threading.Event()

            def watchdog():
                while not done.wait(WATCH_S):
                    if time.time() >= deadline:
                        fired.set()
                        kill()
                        return
            threading.Thread(target=watchdog, daemon=True).start()
            lines, cut, refused = [], False, False
            try:
                try:
                    p.stdin.write(prompt)
                    p.stdin.close()
                except (BrokenPipeError, OSError):
                    pass
                for line in p.stdout:
                    lines.append(line)
                    if line.startswith("{") and '"user"' in line:
                        try:
                            e = json.loads(line)
                        except ValueError:
                            e = {}
                        if e.get("type") == "user":
                            # a synthetic turn saying a safety classifier stopped the reply (it names the refused
                            # message), or Claude Code continuing a reply cut at the cap
                            refused = bool(e.get("refused_message_id"))
                            cut = not refused and bool(self.max_output)
                        if cut or refused:
                            kill()
                            break
                p.stdout.read()
                p.wait()
            finally:
                done.set()
                timed_out = fired.is_set() and not cut
            err.seek(0)
            r = subprocess.CompletedProcess(cmd, p.returncode, "".join(lines), err.read())
        r.cut, r.refused = cut, refused
        return None if timed_out else r

    def watch(self, rec):
        """The circuit breaker: `trip` capped, killed or runaway calls within `trip_window` seconds stop the shim."""
        if not (rec.get("capped") or rec.get("killed") or rec.get("runaway")):
            return
        with self.lock:
            now = time.time()
            self.bad = [(t, r) for t, r in self.bad if now - t < self.trip_window] + [(now, rec)]
            if self.trip and len(self.bad) >= self.trip and not self.tripped:
                self.tripped = True
                with open(self.tripped_file, "w") as f:
                    f.write(f"# tripped {time.strftime('%Y-%m-%dT%H:%M:%S')}: {len(self.bad)} capped, killed or "
                            f"runaway calls within {self.trip_window} s. Delete this file and restart the shim.\n")
                    for _, r in self.bad:
                        f.write(json.dumps(r) + "\n")

    def stopped(self):
        """A refusal while the kill switch (STOP) is there or the breaker has tripped, else None."""
        why = ("the kill switch is on (" + self.stop_file + ")" if os.path.exists(self.stop_file) else
               "the circuit breaker tripped (" + self.tripped_file + ")" if self.tripped or
               os.path.exists(self.tripped_file) else None)
        if why is None:
            return None
        return {"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "retry_after": 600, "error": f"shim stopped: {why}"}

    def write_log(self, rec):
        with self.lock, open(self.log, "a") as f:
            f.write(json.dumps(rec) + "\n")

    def write_dump(self, body, system, prompt, out, rec):
        with self.lock:
            self.dumped += 1
            n = self.dumped
        os.makedirs(self.dump, exist_ok=True)
        with open(os.path.join(self.dump, f"{n:06d}.json"), "w") as f:
            json.dump({"at": rec.get("at"), "request": body, "system_prompt": system, "stdin": stdin_line(prompt),
                       "reply": out.get("result"), "error": rec.get("error")}, f)

    def paused(self):
        until = time.strftime("%H:%M", time.localtime(self.until))
        wait = max(1, int(self.until - time.time()))
        return {"at": time.strftime("%Y-%m-%dT%H:%M:%S"), "retry_after": wait,
                "error": f"subscription usage limit nearly reached: paused until {until} (Retry-After: {wait})"}

    def answer_with_tools(self, body, system, blocks, effort, run=None):
        """(rec, said, calls) for a request with tools: one `claude -p`, its reply read for tool calls. A reply with a
        tool call that can't be read, or with nothing in it, is asked for again (RESAMPLES times); after that its
        readable calls go back, or, with none, its text as the turn's message. Each call is logged with what was read
        in it (`tool_calls`, `unreadable`); `rec` sums the calls' tokens and API-equivalent cost."""
        model = body.get("model", "anthropic/claude-opus-5.5")
        total = None
        for attempt in range(RESAMPLES + 1):
            out, rec = self.call(model, blocks, effort, system, len(blocks), run=run, log=False)
            if self.dump and "in" in rec:   # a refused call (paused, stopped) has nothing to check
                self.write_dump(body, system, blocks, out, rec)
            if rec.get("error"):
                if "in" in rec:
                    self.write_log(rec)
                return rec, None, []
            said, calls, bad = parse_reply(out.get("result"), tool_specs(body.get("tools")))
            calls, dup = once(calls)
            rec["tool_calls"] = len(calls)
            if dup:
                rec["duplicate_calls"] = dup
            if rec.get("capped"):
                rec["unreadable"] = bad + ["(cut at the output cap)"]
            elif bad or not (said or calls):
                rec["unreadable"] = bad or ["(empty reply)"]
            if attempt:
                rec["resample"] = attempt
            self.write_log(rec)
            total = rec if total is None else dict(rec, **{k: (total.get(k) or 0) + (rec.get(k) or 0)
                                                          for k in ("in", "cached", "cache_write", "out", "usd")})
            if not rec.get("unreadable"):
                return total, said, calls
        if not calls:   # still nothing readable: the reply is the turn's message
            said = (out.get("result") or "").strip() or said
        return total, said, calls

    def handle_chat_tools(self, body, run=None):
        """A Chat Completions request with tools (τ²'s agent): the reply's tool calls as the API's `tool_calls`."""
        system, blocks = render_chat_tools(body.get("messages") or [], body.get("tools"))
        rec, said, calls = self.answer_with_tools(body, system, blocks, body.get("reasoning_effort") or DEFAULT_EFFORT,
                                                  run)
        if rec.get("error"):
            return self.refusal(rec)
        msg = {"role": "assistant", "content": said}
        if calls:
            msg["tool_calls"] = [{"id": call_id(), "type": "function",
                                  "function": {"name": n, "arguments": json.dumps(a, ensure_ascii=False)}}
                                 for n, a in calls]
        return 200, {"id": f"claude-shim-{int(time.time() * 1000)}", "object": "chat.completion",
                     "created": int(time.time()), "model": body.get("model"),
                     "choices": [{"index": 0, "finish_reason": "tool_calls" if calls else "stop", "message": msg}],
                     "usage": {"prompt_tokens": rec["in"], "completion_tokens": rec["out"],
                               "total_tokens": rec["in"] + rec["out"],
                               "prompt_tokens_details": {"cached_tokens": rec["cached"]},
                               "cache_creation_input_tokens": rec["cache_write"], "cost": rec["usd"]}}

    def handle_responses(self, body, run=None):
        """A Responses API request (Codex's): the reply as a response object of a message and function_call items,
        which the HTTP layer streams as Codex reads it (`sse`)."""
        system, blocks = render_responses(body)
        effort = (body.get("reasoning") or {}).get("effort") or DEFAULT_EFFORT
        rec, said, calls = self.answer_with_tools(body, system, blocks, effort, run)
        if rec.get("error"):
            return self.refusal(rec)
        items = []
        if said:
            items.append({"type": "message", "id": "msg_" + uuid.uuid4().hex[:24], "role": "assistant",
                          "status": "completed", "content": [{"type": "output_text", "text": said, "annotations": []}]})
        for n, a in calls:
            items.append({"type": "function_call", "id": "fc_" + uuid.uuid4().hex[:24], "call_id": call_id(),
                          "name": n, "arguments": json.dumps(a, ensure_ascii=False), "status": "completed"})
        return 200, {"id": "resp_" + uuid.uuid4().hex[:24], "object": "response", "created_at": int(time.time()),
                     "status": "completed", "model": body.get("model"), "output": items,
                     "usage": {"input_tokens": rec["in"], "input_tokens_details": {"cached_tokens": rec["cached"]},
                               "output_tokens": rec["out"], "output_tokens_details": {"reasoning_tokens": 0},
                               "total_tokens": rec["in"] + rec["out"], "cost": rec["usd"],
                               "cache_write_tokens": rec["cache_write"]}}

    @staticmethod
    def refusal(rec):
        err = {"error": {"message": rec["error"]}}
        if rec.get("retry_after"):
            return 429, dict(err, retry_after=rec["retry_after"])
        return (429 if LIMITED.search(rec["error"]) else 503), err

    def handle(self, body, run=None):
        if tool_specs(body.get("tools")):
            return self.handle_chat_tools(body, run)
        system, prompt = render(body.get("messages"))
        turns = len([m for m in body.get("messages") or [] if m.get("role") != "system"])
        cache = self.shared_ttl if kind(body.get("messages")) == "shared" else None
        out, rec = self.call(body.get("model", "anthropic/claude-opus-5.5"), prompt,
                             body.get("reasoning_effort") or DEFAULT_EFFORT, system, turns, run=run, cache=cache)
        if self.dump and turns > 1 and "in" in rec:
            self.write_dump(body, system, prompt, out, rec)
        if rec["error"]:
            err = {"error": {"message": rec["error"]}}
            if rec.get("retry_after"):
                return 429, dict(err, retry_after=rec["retry_after"])
            return (429 if LIMITED.search(rec["error"]) else 503), err
        reply = out.get("result") or ""
        return 200, {"id": f"claude-shim-{int(time.time() * 1000)}", "object": "chat.completion",
                     "model": body.get("model"),
                     "choices": [{"index": 0, "finish_reason": "stop",
                                  "message": {"role": "assistant", "content": unwrap(reply) if turns > 1 else reply}}],
                     "usage": {"prompt_tokens": rec["in"], "completion_tokens": rec["out"],
                               "total_tokens": rec["in"] + rec["out"]}}


def serve(port, workers, log, stop_at, answer_with=None, dump=None, **stops):
    shim = Shim(workers, log, stop_at, answer_with, dump, **stops)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_POST(self):
            path = self.path.rstrip("/")
            if not path.endswith(("/chat/completions", "/responses")):
                return self._send(404, {"error": {"message": f"no route {self.path}"}})
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            run = self.headers.get(RUN_HEADER)
            if path.endswith("/responses"):
                code, value = shim.handle_responses(body, run)
                if code == 200 and body.get("stream"):
                    return self._stream(value)
                return self._send(code, value)
            code, value = shim.handle(body, run)
            self._send(code, value)

        def _stream(self, response):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                for chunk in sse(response):
                    self.wfile.write(chunk)
                self.wfile.flush()
            except OSError:   # the caller left once it had the final event
                pass
            self.close_connection = True

        def do_GET(self):   # a liveness check (evals/remote.py's tunnels): it is up, and calls nothing
            self._send(404, {"error": {"message": f"no route {self.path}"}})

        def _send(self, code, value):
            wait = value.pop("retry_after", None) if isinstance(value, dict) else None
            data = json.dumps(value).encode()
            self.send_response(code)
            if wait:
                self.send_header("Retry-After", str(wait))
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(f"claude -p at http://127.0.0.1:{srv.server_address[1]}/api/v1 ({workers} at once), log {log}"
          + f", replies capped at {shim.max_output or 128000} tokens, killed after {shim.timeout} s"
          + f", prompt cache: one-off {shim.one_off}, shared {shim.shared_ttl}"
          + f"; kill switch: touch {shim.stop_file}" + (" [TRIPPED: refusing every call]" if shim.tripped else "")
          + "".join(f", {k} answered by {v}" for k, v in (answer_with or {}).items()), flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", type=int, default=18600)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--log", default="claude-shim.jsonl")
    ap.add_argument("--stop-at", type=float, default=0.9, help="pause once a usage window is this full")
    ap.add_argument("--answer-with", action="append", default=[], metavar="NAME=MODEL",
                    help="answer calls naming NAME (anthropic/claude-opus-5.5) with MODEL (claude-sonnet-5-5)")
    ap.add_argument("--dump", metavar="DIR", help="write each multi-turn call (request, prompt given, reply) to DIR")
    ap.add_argument("--max-output-tokens", type=int, default=MAX_OUTPUT, metavar="N",
                    help="cap each reply at N tokens (0: Claude Code's own cap, 128,000)")
    ap.add_argument("--timeout", type=float, default=TIMEOUT_S, help="kill a claude -p after this many seconds")
    ap.add_argument("--runaway-out-tokens", type=int, default=RUNAWAY_OUT,
                    help="log a call whose reply ran past this many tokens as a runaway (0: off)")
    ap.add_argument("--runaway-usd", type=float, default=RUNAWAY_USD,
                    help="also log a call costing more than this as a runaway (0, the default: off)")
    ap.add_argument("--trip", type=int, default=TRIP, help="this many capped/killed/runaway calls stop the shim")
    ap.add_argument("--trip-window", type=float, default=TRIP_WINDOW_S, help="... within this many seconds")
    ap.add_argument("--one-off-cache", choices=("off", "on"), default=ONE_OFF_CACHE,
                    help="prompt cache for a call that shares nothing (off: no write it would never read)")
    ap.add_argument("--shared-cache-ttl", choices=("5m", "1h", "auto"), default=SHARED_TTL,
                    help="how long a shared system prompt's cache is written for (auto: Claude Code's own, 1h)")
    a = ap.parse_args()
    serve(a.port, a.workers, a.log, a.stop_at, dict(x.split("=", 1) for x in a.answer_with), a.dump,
          max_output=a.max_output_tokens, timeout=a.timeout, runaway_usd=a.runaway_usd,
          runaway_out=a.runaway_out_tokens, trip=a.trip,
          trip_window=a.trip_window, one_off_cache=a.one_off_cache, shared_ttl=a.shared_cache_ttl)
