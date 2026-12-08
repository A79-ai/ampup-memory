"""Claude Code as DolphinBench's agent harness: one isolated `claude -p` per conversation, on the Claude Code
subscription's sign-in, for the runs whose model names a Claude model (evals/models.yaml, `harness: claude`).
The judge stays Codex's (judge_shim.py).

Isolation, as codex.py's: `--setting-sources ""` loads none of the user's or project's settings (no plugins,
hooks or permissions), `--strict-mcp-config` only the MCP servers passed here, `--disable-slash-commands` no
skills or commands, and `--no-session-persistence` keeps no session. `--system-prompt` replaces Claude Code's
own, which names the machine's date (the test's date is in the instructions instead). `--tools` offers no
built-in tool but Bash, for the files arm only, and `--permission-mode dontAsk` refuses every call that
`--allowedTools` doesn't list: the test's apps and the arm's memstore tools. The files arm's Bash runs in Claude
Code's sandbox (SANDBOX, below), where every command is allowed but can't write outside the run's folder.
`--bare` would also disable the subscription's sign-in, so it isn't used (as in evals/claude_shim.py).

Usage: the subscription's windows come back with each run (`rate_limit_event`). A run on extra usage, or one
that finds a window at STOP_AT, pauses the runner until that window resets: the runs meanwhile fail as
infrastructure, unscored, for a later run of the session to redo.
"""
import json
import os
import subprocess
import time

from evals.claude_shim import QUIET

CLAUDE = os.environ.get("CLAUDE_BIN", "claude")
STOP_AT = float(os.environ.get("DOLPHINBENCH_CLAUDE_STOP_AT", "0.9"))
_paused_until = 0.0


def mcp_config(mcp):
    """Claude Code's --mcp-config for the run's servers: {command, args, env} for stdio, {url} for HTTP."""
    servers = {}
    for name, s in (mcp or {}).items():
        if "url" in s:
            servers[name] = {"type": "http", "url": s["url"]}
        else:
            servers[name] = {"type": "stdio", "command": s["command"], "args": s.get("args", []),
                             "env": s.get("env") or {}}
    return {"mcpServers": servers}


def allowed(mcp, shell):
    out = []
    for name, s in (mcp or {}).items():
        tools = s.get("enabled_tools")
        out += [f"mcp__{name}__{t}" for t in tools] if tools is not None else [f"mcp__{name}"]
    return out


# The files arm's shell: Claude Code's sandbox (macOS seatbelt), in which every Bash command is allowed but can't
# write outside the run's folder or reach the network, as codex exec's `-s read-only` shell. A read-only prefix
# allowlist refused ordinary searches (haiku-mini-1: 20 of 24 files tests; smoke-haiku-2: compound commands), so
# it isn't used. breaches() still marks a run
# whose commands read outside its folder.
SANDBOX = {"sandbox": {"enabled": True, "autoAllowBashIfSandboxed": True, "allowUnsandboxedCommands": False}}


def command(model, effort, cwd, instructions=None, mcp=None, shell=False):
    cmd = [CLAUDE, "-p", "--model", model, "--effort", effort, "--output-format", "stream-json", "--verbose",
           "--setting-sources", "", "--strict-mcp-config", "--mcp-config", json.dumps(mcp_config(mcp)),
           "--disable-slash-commands", "--no-session-persistence", "--permission-mode", "dontAsk",
           "--tools", "Bash" if shell else "", "--allowedTools", *allowed(mcp, shell)]
    if shell:
        cmd += ["--settings", json.dumps(SANDBOX)]
    if instructions:
        cmd += ["--system-prompt", instructions]
    return cmd


def calls_of(events):
    """The agent's tool calls, in order, as codex calls_of keeps them: MCP tools by server and tool, the shell
    as server "shell"."""
    uses, results = [], {}
    for ev in events:
        msg = ev.get("message")
        for part in (msg.get("content") or [] if isinstance(msg, dict) else []):
            if not isinstance(part, dict):
                continue
            if ev.get("type") == "assistant" and part.get("type") == "tool_use":
                uses.append(part)
            elif ev.get("type") == "user" and part.get("type") == "tool_result":
                c = part.get("content")
                text = c if isinstance(c, str) else "".join(x.get("text", "") for x in c or [] if isinstance(x, dict))
                results[part.get("tool_use_id")] = (text, bool(part.get("is_error")))
    out = []
    for u in uses:
        text, err = results.get(u.get("id"), ("", False))
        name, args = u.get("name", ""), u.get("input") or {}
        if name.startswith("mcp__"):
            _, server, tool = name.split("__", 2)
            out.append({"server": server, "tool": tool, "arguments": args,
                        "result": ("tool failed" if err and not text else text)[:20000], "error": text[:500] if err else None})
        else:
            out.append({"server": "shell" if name == "Bash" else name, "tool": "command",
                        "arguments": {"command": args.get("command", json.dumps(args))},
                        "result": text[:20000], "exit_code": 1 if err else 0})
    return out


def run(prompt, model, effort, cwd, instructions=None, mcp=None, shell=False, timeout=1800):
    """Run one conversation. Returns codex.run's shape: {events, text, usage, error, seconds, ...}."""
    global _paused_until
    cmd = command(model, effort, cwd, instructions, mcp, shell)
    t0 = time.time()
    if time.time() < _paused_until:
        return {"events": [], "text": "", "usage": {}, "seconds": 0.0, "returncode": None, "stderr": "",
                "command": cmd, "error": "claude subscription paused until "
                                         + time.strftime("%H:%M", time.localtime(_paused_until))}
    try:
        r = subprocess.run(cmd, input=prompt, capture_output=True, text=True, timeout=timeout, cwd=cwd,
                           env={**os.environ, **QUIET})
        out, err, code = r.stdout, r.stderr, r.returncode
    except subprocess.TimeoutExpired as e:
        out = e.stdout.decode() if isinstance(e.stdout, bytes) else (e.stdout or "")
        err, code = f"timeout after {timeout}s", -1
    events = []
    for line in out.splitlines():
        try:
            events.append(json.loads(line))
        except json.JSONDecodeError:
            pass
    text, usage, error, usd = "", {}, None, None
    for ev in events:
        if ev.get("type") == "result":
            text = ev.get("result") or ""
            u = ev.get("usage") or {}
            cached = u.get("cache_read_input_tokens") or 0
            usage = {"input_tokens": (u.get("input_tokens") or 0) + cached + (u.get("cache_creation_input_tokens") or 0),
                     "cached_input_tokens": cached, "output_tokens": u.get("output_tokens") or 0}
            usd = ev.get("total_cost_usd")
            if ev.get("is_error"):
                error = f"claude: {ev.get('subtype')}: {text[:400]}"
        elif ev.get("type") == "rate_limit_event":
            info = ev.get("rate_limit_info") or {}
            full = [w for w in (info.get("unifiedWindows") or {}).values() if (w.get("utilization") or 0) >= STOP_AT]
            if info.get("isUsingOverage") or info.get("status") not in (None, "allowed", "allowed_warning"):
                full.append(info)
            for w in full:
                _paused_until = max(_paused_until, w.get("resetsAt") or time.time() + 3600)
    if code != 0 and not error:
        error = f"claude exited {code}: {err.strip()[-500:]}"
    if not error and not any(ev.get("type") == "result" for ev in events):
        error = "claude ended without a result"
    return {"events": events, "text": text, "usage": usage, "usd": usd, "error": error,
            "seconds": round(time.time() - t0, 2), "returncode": code, "stderr": err[-4000:], "command": cmd}
