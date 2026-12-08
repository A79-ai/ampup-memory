"""Codex CLI as DolphinBench's agent harness and judge transport: one isolated `codex exec` per conversation.

Isolation: `--ignore-user-config` keeps the ChatGPT sign-in in CODEX_HOME but none of the user's config (MCP
servers, plugins, profiles); everything the run gets is passed here with `-c`. The features below are turned
off so the agent has only its benchmark tools: no web search, plugins, apps, image generation, hooks, goals,
subagents, browser or computer use, and no question back to the user. The user's skills (in CODEX_HOME and
~/.agents) still load without config, so `skills.include_instructions=false` keeps them out of the context.
`--ephemeral` keeps no session files; `-s read-only` lets a shell (only the files arm keeps one) read but not
write. Codex calls MCP tools directly or from its code tool; either way each call is an `mcp_tool_call` event.
"""
import json
import os
import subprocess
import time

CODEX = os.environ.get("CODEX_BIN", "codex")

OFF = ["apps", "plugins", "remote_plugin", "image_generation", "goals", "multi_agent", "hooks", "skill_search",
       "tool_suggest", "browser_use", "browser_use_external", "computer_use", "in_app_browser", "view_image",
       "sleep_tool"]
NO_SHELL = ["shell_tool", "unified_exec"]


def mcp_config(name, server):
    """`-c` settings for one MCP server: {command, args, env} for stdio or {url} for streamable HTTP, plus
    `enabled_tools` to list only some of its tools. Its tools run without asking (exec can't ask)."""
    out = []
    if "url" in server:
        out.append(f"mcp_servers.{name}.url={json.dumps(server['url'])}")
    else:
        out += [f"mcp_servers.{name}.command={json.dumps(server['command'])}",
                f"mcp_servers.{name}.args={json.dumps(server.get('args', []))}"]
        if server.get("env"):
            out.append(f"mcp_servers.{name}.env={{" + ",".join(f"{k}={json.dumps(v)}" for k, v in server["env"].items()) + "}")
    if server.get("enabled_tools") is not None:
        out.append(f"mcp_servers.{name}.enabled_tools={json.dumps(server['enabled_tools'])}")
    out += [f'mcp_servers.{name}.default_tools_approval_mode="approve"',
            f"mcp_servers.{name}.startup_timeout_sec=120", f"mcp_servers.{name}.tool_timeout_sec=180"]
    return out


def command(model, effort, cwd, instructions=None, mcp=None, shell=False):
    cfg = ['approval_policy="never"', 'web_search="disabled"', f'model_reasoning_effort="{effort}"',
           "skills.include_instructions=false", "tools.experimental_request_user_input.enabled=false"]
    if instructions:
        cfg.append(f"developer_instructions={json.dumps(instructions)}")
    for name, server in (mcp or {}).items():
        cfg += mcp_config(name, server)
    off = OFF + ([] if shell else NO_SHELL)
    return [CODEX, "exec", "--json", "--ignore-user-config", "--ephemeral", "--skip-git-repo-check",
            "-s", "read-only", "-C", str(cwd), "-m", model,
            *[a for c in cfg for a in ("-c", c)], *[a for f in off for a in ("--disable", f)], "-"]


def run(prompt, model, effort, cwd, instructions=None, mcp=None, shell=False, timeout=1800):
    """Run one conversation. Returns {events, text, usage, error, seconds, returncode, stderr}."""
    cmd = command(model, effort, cwd, instructions, mcp, shell)
    t0 = time.time()
    try:
        r = subprocess.run(cmd, input=prompt, capture_output=True, text=True, timeout=timeout)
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
    text, usage, error = "", {}, None
    for ev in events:
        if ev.get("type") == "item.completed" and ev["item"].get("type") == "agent_message":
            text = ev["item"].get("text", "")
        elif ev.get("type") == "turn.completed":
            for k, v in (ev.get("usage") or {}).items():
                usage[k] = usage.get(k, 0) + (v or 0)
        elif ev.get("type") in ("turn.failed", "error"):
            error = json.dumps(ev.get("error") or ev.get("message") or ev)[:500]
    if code != 0 and not error:
        error = f"codex exited {code}: {err.strip()[-500:]}"
    if not error and not any(ev.get("type") == "turn.completed" for ev in events):
        error = "codex ended without a completed turn"
    return {"events": events, "text": text, "usage": usage, "error": error, "seconds": round(time.time() - t0, 2),
            "returncode": code, "stderr": err[-4000:], "command": cmd}
