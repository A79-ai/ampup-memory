"""One adapter per agent harness: how the plugin is installed for it, the hook events it fires with their stdin, the
transcript it writes, and where it hands the agent what a hook says. Add a harness by adding an adapter to ADAPTERS.
"""

import json
import re
import shutil
import subprocess
import time
import uuid
from datetime import datetime, timedelta, timezone
from pathlib import Path


REPO = Path(__file__).resolve().parents[3]
PLUGIN = REPO / "clients/plugins/ampup-memory"
T0 = datetime(2026, 1, 5, 9, 0, tzinfo=timezone.utc)


def stamp(t):
    return t.strftime("%Y-%m-%dT%H:%M:%S.") + f"{t.microsecond // 1000:03d}Z"


def uid():
    return str(uuid.uuid4())


# --- the server's view -------------------------------------------------------------------------------------------


def advice_learned(sb):
    """How many notes of advice learning wrote (Studio's Advice list): the team's, or on a personal engine the one
    person's own (`mine`)."""
    r = sb.call("POST", "/advice/list", {"filters": {}}, next(iter(sb.tokens))) or {}
    mine = [str(a.get("key", a.get("path", ""))).startswith("mine") for a in r.get("advice") or []]
    return sum(mine) if sb.personal else mine.count(False)


def wait_open(sb, sid, timeout=90):
    """Until the session the start hook opens in the background is open (its `session-<id>` marker): a person takes
    seconds at least before the next hook, so a replay that went on at once would end a session still opening, which
    the hooks then discard as opened for nothing. A session that never opens fails the run, with the markers."""
    end = time.time() + timeout
    while time.time() < end:
        if (sb.marks() / f"session-{sid}").exists():
            return
        time.sleep(0.2)
    marks = sorted(p.name for p in sb.marks().iterdir()) if sb.marks().is_dir() else []
    log = sb.marks() / "log-session-end"
    raise TimeoutError(f"the start hook opened no session for {sid} in {timeout}s (markers: {marks}; "
                       f"session-end log: {log.read_text()[-300:] if log.exists() else 'none'})")


def wait_inbox(sb, sid, since, timeout=60):
    """A late answer the hook's copy filed for the session's next hook (advice arrives one hook late). Nothing is coming
    only once a copy was seen at work and has finished, or none has started at all in 15 s: on a loaded machine a copy
    can take seconds to start, so its absence at first says nothing."""
    start, seen, quiet = time.time(), False, None
    has = lambda: sb.marks().is_dir() and any(f.name.startswith(f"inbox-{sid}") for f in sb.marks().iterdir())
    while time.time() < start + timeout:
        if has():
            return True
        if sb.copies_running(since):
            seen, quiet = True, None
        else:
            quiet = quiet or time.time()
            if (seen and time.time() - quiet > 1.5) or (not seen and time.time() - start > 15):
                return has()
        time.sleep(0.3)
    return has()


def idle(sb, since, timeout=5):
    """Until no copy a hook left at work is running (1.5 s without one): a person ends a session long after its last
    prompt's lookups have finished, so a replay that ended it at once would end it under a lookup still running. A
    copy that waits on the conversation (the stop hook's) can outlast that: after a few seconds the session ends."""
    start, quiet = time.time(), None
    while time.time() < start + timeout:
        if sb.copies_running(since):
            quiet = None
        elif time.time() - (quiet := quiet or time.time()) > 1.5:
            return
        time.sleep(0.3)



# --- Claude Code -------------------------------------------------------------------------------------------------


class ClaudeCode:
    """The plugin as Claude Code loads it (`/plugin install`): hooks/hooks.json under CLAUDE_PLUGIN_ROOT, a JSONL
    transcript of `{type, message}` lines, a sub-agent's own lines in `<session>/subagents/agent-<id>.jsonl`."""

    name = "claude-code"
    root_var = "CLAUDE_PLUGIN_ROOT"
    hooks_file = "hooks/hooks.json"

    def install(self, sb):
        dest = sb.home / ".claude/plugins/cache/ampup-memory/ampup-memory"
        shutil.copytree(PLUGIN, dest, symlinks=True)
        self.plugin_root = dest
        spec = json.loads((dest / self.hooks_file).read_text())["hooks"]
        hooks = {}
        for event, groups in spec.items():
            for g in groups:
                for h in g["hooks"]:
                    # A hook Claude Code runs on its own to wake the agent later (asyncRewake): not on the path
                    # that ingests or advises.
                    if h.get("asyncRewake"):
                        continue
                    hooks.setdefault(event, []).append((h["command"], h.get("timeout", 60)))
        return hooks

    def env(self):
        return {self.root_var: str(self.plugin_root)}

    # transcript --------------------------------------------------------------------------------------------------

    def fire(self, sb, hooks, event, payload, cwd):
        out = []
        for cmd, timeout in hooks.get(event, []):
            r = sb.run_hook(cmd, dict(payload, hook_event_name=event), timeout, cwd=cwd, env_extra=self.env())
            out.append(r)
        return out

    def replay(self, sb, hooks, trace, rate=True):
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / trace["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        proj = sb.home / ".claude/projects" / str(cwd).replace("/", "-")
        proj.mkdir(parents=True, exist_ok=True)
        tp = proj / f"{sid}.jsonl"
        tp.touch()
        st = {"parent": None, "t": T0 + timedelta(hours=int(trace["id"][1:]))}

        def line(kind, message, side=None, **more):
            st["t"] += timedelta(seconds=7)
            u = uid()
            e = {"parentUuid": st["parent"] if side is None else side.get("parent"), "isSidechain": side is not None,
                 "userType": "external", "cwd": str(cwd), "sessionId": sid, "version": "2.1.300",
                 "gitBranch": "main", "type": kind, "message": message, "uuid": u, "timestamp": stamp(st["t"]),
                 **more}
            if side is None:
                st["parent"] = u
                path = tp
            else:
                side["parent"] = u
                e["agentId"] = side["id"]
                path = side["path"]
            with open(path, "a") as f:
                f.write(json.dumps(e, separators=(",", ":")) + "\n")

        def said(content, side=None):
            line("assistant", {"id": "msg_" + uuid.uuid4().hex[:24], "type": "message", "role": "assistant",
                               "model": "claude-sonnet-4-5", "content": content,
                               "stop_reason": "tool_use" if content[0]["type"] == "tool_use" else "end_turn",
                               "usage": {"input_tokens": 6, "cache_read_input_tokens": 20000, "output_tokens": 90}},
                 side)

        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd)}

        def tool(name, inp, out, err=False, side=None):
            tid = "toolu_" + uuid.uuid4().hex[:24]
            extra = {"agent_id": side["id"], "agent_type": "general-purpose"} if side else {}
            self.fire(sb, hooks, "PreToolUse", dict(base, tool_name=name, tool_input=inp, **extra), cwd)
            said([{"type": "tool_use", "id": tid, "name": name, "input": inp}], side)
            res = {"tool_use_id": tid, "type": "tool_result", "content": out}
            if err:
                res["is_error"] = True
            line("user", {"role": "user", "content": [res]}, side)
            self.fire(sb, hooks, "PostToolUse", dict(base, tool_name=name, tool_input=inp, tool_response=out,
                                                    **extra), cwd)

        self.fire(sb, hooks, "SessionStart", dict(base, source="startup"), cwd)
        for step in trace["steps"]:
            kind = step[0]
            if kind == "user":
                line("user", {"role": "user", "content": step[1]})
                self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt=step[1]), cwd)
            elif kind == "say":
                said([{"type": "text", "text": step[1]}])
                self.fire(sb, hooks, "Stop", dict(base, stop_hook_active=False), cwd)
            elif kind == "tool":
                tool(step[1], step[2], step[3], len(step) > 4 and step[4])
            elif kind == "agent":
                _, desc, prompt, sub, result = step
                aid = "a" + uuid.uuid4().hex[:16]
                inp = {"description": desc, "prompt": prompt, "subagent_type": "general-purpose"}
                tid = "toolu_" + uuid.uuid4().hex[:24]
                self.fire(sb, hooks, "PreToolUse", dict(base, tool_name="Agent", tool_input=inp), cwd)
                said([{"type": "tool_use", "id": tid, "name": "Agent", "input": inp}])
                sdir = proj / sid / "subagents"
                sdir.mkdir(parents=True, exist_ok=True)
                side = {"id": aid, "path": sdir / f"agent-{aid}.jsonl", "parent": None}
                line("user", {"role": "user", "content": prompt}, side)
                for s in sub:
                    tool(s[1], s[2], s[3], len(s) > 4 and s[4], side=side)
                said([{"type": "text", "text": result}], side)
                self.fire(sb, hooks, "SubagentStop", dict(base, agent_id=aid, agent_type="general-purpose",
                                                          stop_hook_active=False), cwd)
                line("user", {"role": "user", "content": [{"tool_use_id": tid, "type": "tool_result",
                                                          "content": [{"type": "text", "text": result}]}]},
                     toolUseResult={"status": "completed", "agentId": aid,
                                    "content": [{"type": "text", "text": result}]})
                self.fire(sb, hooks, "PostToolUse", dict(base, tool_name="Agent", tool_input=inp,
                                                        tool_response={"content": [{"type": "text",
                                                                                    "text": result}]}), cwd)
        if rate:
            # The person rates the session: a typed `+`.
            line("user", {"role": "user", "content": "+"})
            self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt="+"), cwd)
        idle(sb, began)
        self.fire(sb, hooks, "SessionEnd", dict(base, reason="other"), cwd)
        return sid

    def query(self, sb, hooks, q):
        """A new session's first prompt: what reaches the agent at it and at the hook after (one hook late)."""
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / q["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        proj = sb.home / ".claude/projects" / str(cwd).replace("/", "-")
        proj.mkdir(parents=True, exist_ok=True)
        tp = proj / f"{sid}.jsonl"
        tp.write_text(json.dumps({"type": "user", "message": {"role": "user", "content": q["prompt"]},
                                  "sessionId": sid, "cwd": str(cwd), "uuid": uid(), "timestamp": stamp(T0)}) + "\n")
        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd)}
        ctx = []
        for r in self.fire(sb, hooks, "SessionStart", dict(base, source="startup"), cwd):
            ctx.append(self.context(r["stdout"]))
        for r in self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt=q["prompt"]), cwd):
            ctx.append(self.context(r["stdout"]))
        if not any(ADVICE in c for c in ctx if c):
            wait_inbox(sb, sid, began)
        inp = {"file_path": str(cwd / "README.md")}
        for r in self.fire(sb, hooks, "PreToolUse", dict(base, tool_name="Read", tool_input=inp), cwd):
            ctx.append(self.context(r["stdout"]))
        return "\n".join(c for c in ctx if c)

    def context(self, stdout):
        if not stdout.strip():
            return ""
        try:
            o = json.loads(stdout)
        except ValueError:
            return stdout
        return (o.get("hookSpecificOutput") or {}).get("additionalContext", "") or o.get("systemMessage", "")

    def output_error(self, stdout):
        if not stdout.strip():
            return None
        try:
            o = json.loads(stdout)
        except ValueError:
            return "output that isn't JSON"
        if not isinstance(o, dict):
            return "JSON that isn't an object"
        hso = o.get("hookSpecificOutput")
        if hso is not None and not isinstance(hso.get("additionalContext", ""), str):
            return "a hookSpecificOutput without text additionalContext"
        return None

    def sessions_held(self, sb, titles):
        """The sessions the engine lists under this harness (Studio's sessions/<harness>), by their first ask."""
        got = []
        for person in sb.tokens:
            r = sb.call("POST", "/browse", {"op": "ls", "path": ["sessions", self.name]}, person) or {}
            got += [c.get("title", "") for c in r.get("children", []) if c.get("kind") == "episode"]
        return sorted(got)


def installed_hooks(spec, ms=False):
    """`{event: [(command, timeout seconds)]}` from a Claude-shaped hooks file's `hooks` object."""
    hooks = {}
    for event, groups in spec.items():
        for g in groups:
            for h in g.get("hooks", []):
                t = h.get("timeout", 60)
                hooks.setdefault(event, []).append((h["command"], t / 1000 if ms else t))
    return hooks


# --- Codex -------------------------------------------------------------------------------------------------------


class Codex(ClaudeCode):
    """Codex CLI with `ampup-memory-client hooks install --harness codex`: ~/.codex/hooks.json and config.toml's MCP
    server. Its transcript is the rollout JSONL (`session_meta`, `turn_context`, `response_item`s, `event_msg`s); a
    sub-agent runs as a thread of its own, in a rollout of its own whose `session_meta.source` names it a subagent,
    which the plugin must leave out (it is part of its parent's session)."""

    name = "codex"

    def install(self, sb):
        r = subprocess.run([str(sb.bindir / "ampup-memory-client"), "hooks", "install", "--harness", "codex"],
                           env=sb.hook_env(), capture_output=True, text=True, timeout=60)
        sb.install_log = r.stdout + r.stderr
        if r.returncode != 0:
            raise RuntimeError(f"hooks install --harness codex exited {r.returncode}: {sb.install_log[-500:]}")
        f = sb.home / ".codex/hooks.json"
        cfg = (sb.home / ".codex/config.toml").read_text() if (sb.home / ".codex/config.toml").exists() else ""
        if "ampup-memory" not in cfg:
            raise RuntimeError("hooks install --harness codex wrote no MCP server to ~/.codex/config.toml")
        return installed_hooks(json.loads(f.read_text())["hooks"])

    def env(self):
        return {}

    def rollout_path(self, sb, sid, t):
        d = sb.home / ".codex/sessions" / t.strftime("%Y/%m/%d")
        d.mkdir(parents=True, exist_ok=True)
        return d / f"rollout-{t.strftime('%Y-%m-%dT%H-%M-%S')}-{sid}.jsonl"

    def replay(self, sb, hooks, trace, rate=True):
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / trace["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        st = {"t": T0 + timedelta(hours=int(trace["id"][1:])), "turn": uid()}
        tp = self.rollout_path(sb, sid, st["t"])

        def item(path, kind, payload):
            st["t"] += timedelta(seconds=5)
            with open(path, "a") as f:
                f.write(json.dumps({"timestamp": stamp(st["t"]), "type": kind, "payload": payload}) + "\n")

        def meta(path, thread, source, parent=None):
            p = {"id": thread, "session_id": sid, "timestamp": stamp(st["t"]), "cwd": str(cwd),
                 "originator": "codex_cli_rs", "cli_version": "0.166.0", "source": source,
                 "model_provider": "openai"}
            if parent:
                p["parent_thread_id"] = parent
            item(path, "session_meta", p)

        def turn(path, words):
            st["turn"] = uid()
            item(path, "event_msg", {"type": "task_started", "turn_id": st["turn"]})
            item(path, "turn_context", {"turn_id": st["turn"], "cwd": str(cwd), "model": "gpt-5-codex",
                                        "approval_policy": "on-request"})
            item(path, "response_item", {"type": "message", "role": "user",
                                         "content": [{"type": "input_text", "text": words}]})
            item(path, "event_msg", {"type": "user_message", "message": words})

        def call(path, name, inp, out):
            cid = "call_" + uuid.uuid4().hex[:24]
            if name == "Bash":
                name, args = "shell", {"command": ["bash", "-lc", inp["command"]], "workdir": str(cwd)}
            else:
                name, args = name.lower(), inp
            item(path, "response_item", {"type": "function_call", "name": name, "arguments": json.dumps(args),
                                         "call_id": cid})
            item(path, "response_item", {"type": "function_call_output", "call_id": cid, "output": out})
            item(path, "event_msg", {"type": "token_count", "info": {"total_token_usage": {
                "input_tokens": 9000, "cached_input_tokens": 6000, "output_tokens": 120, "total_tokens": 9120}}})

        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd), "model": "gpt-5-codex"}
        meta(tp, sid, "cli")
        self.fire(sb, hooks, "SessionStart", dict(base, source="startup"), cwd)
        for step in trace["steps"]:
            kind = step[0]
            if kind == "user":
                turn(tp, step[1])
                self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt=step[1], turn_id=st["turn"]), cwd)
            elif kind == "say":
                item(tp, "response_item", {"type": "message", "role": "assistant",
                                           "content": [{"type": "output_text", "text": step[1]}]})
                item(tp, "event_msg", {"type": "task_complete", "turn_id": st["turn"],
                                       "last_agent_message": step[1]})
                self.fire(sb, hooks, "Stop", dict(base, turn_id=st["turn"], stop_hook_active=False,
                                                  last_assistant_message=step[1]), cwd)
            elif kind == "tool":
                call(tp, step[1], step[2], step[3])
            elif kind == "agent":
                _, desc, prompt, sub, result = step
                child = uid()
                cid = "call_" + uuid.uuid4().hex[:24]
                item(tp, "response_item", {"type": "function_call", "name": "spawn_agent",
                                           "arguments": json.dumps({"task_name": desc, "message": prompt}),
                                           "call_id": cid})
                # The sub-agent's own thread: a rollout of its own, which fires no hook of the parent's session.
                cp = self.rollout_path(sb, child, st["t"])
                meta(cp, child, {"subagent": {"thread_spawn": {"parent_thread_id": sid, "depth": 1}}}, parent=sid)
                item(cp, "response_item", {"type": "message", "role": "user",
                                           "content": [{"type": "input_text", "text": prompt}]})
                # The sub-agent's thread fires its own hooks, naming its own rollout (whose `source` says it's a
                # sub-agent's): the plugin must keep it in its parent's session, not record a session of its own.
                child_base = {"session_id": child, "transcript_path": str(cp), "cwd": str(cwd),
                              "model": "gpt-5-codex"}
                self.fire(sb, hooks, "SessionStart", dict(child_base, source="startup"), cwd)
                self.fire(sb, hooks, "UserPromptSubmit", dict(child_base, prompt=prompt), cwd)
                for s in sub:
                    call(cp, s[1], s[2], s[3])
                item(cp, "response_item", {"type": "message", "role": "assistant",
                                           "content": [{"type": "output_text", "text": result}]})
                self.fire(sb, hooks, "Stop", dict(child_base, stop_hook_active=False,
                                                  last_assistant_message=result), cwd)
                # No SessionEnd: a thread ends with its turn; the session ends when the process exits.
                item(tp, "response_item", {"type": "function_call_output", "call_id": cid,
                                           "output": json.dumps({"agent_id": child, "result": result})})
        if rate:
            turn(tp, "+")
            self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt="+", turn_id=st["turn"]), cwd)
        idle(sb, began)
        self.fire(sb, hooks, "SessionEnd", dict(base, reason="exit"), cwd)
        return sid

    def query(self, sb, hooks, q):
        """Codex waits for a first prompt's answer (up to 4 s), and hands later answers on at the next prompt."""
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / q["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        tp = self.rollout_path(sb, sid, T0)
        tp.write_text(json.dumps({"timestamp": stamp(T0), "type": "session_meta",
                                  "payload": {"id": sid, "cwd": str(cwd), "source": "cli"}}) + "\n")
        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd), "model": "gpt-5-codex"}
        ctx = []
        for r in self.fire(sb, hooks, "SessionStart", dict(base, source="startup"), cwd):
            ctx.append(self.context(r["stdout"]))
        for r in self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt=q["prompt"]), cwd):
            ctx.append(self.context(r["stdout"]))
        if not any(ADVICE in c for c in ctx):
            wait_inbox(sb, sid, began)
            for r in self.fire(sb, hooks, "Stop", dict(base, stop_hook_active=False), cwd):
                ctx.append(self.context(r["stdout"]))
            for r in self.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt="go on"), cwd):
                ctx.append(self.context(r["stdout"]))
        return "\n".join(c for c in ctx if c)


class lines_of:
    """A pipe's lines, read on a thread of their own, so a reader can wait for the next one with a deadline."""

    def __init__(self, pipe):
        import queue
        import threading
        self.q = queue.Queue()

        def pump():
            for line in pipe:
                self.q.put(line)
            self.q.put(None)
        threading.Thread(target=pump, daemon=True).start()

    def get(self, deadline):
        import queue
        try:
            return self.q.get(timeout=max(0.0, deadline - time.time()))
        except queue.Empty:
            return None


def mcp_call(sb, config, root_var, root, cwd, tool, args, timeout=60):
    """One tool call through the MCP server a harness's config names (command, args, env), the way the harness
    starts it: initialize, then the call; the text of its answer. A failed call is recorded as a failed hook run."""
    server = json.loads(Path(config).read_text())["mcpServers"]["ampup-memory"]
    cmd = [server["command"].replace("${" + root_var + "}", str(root))] + server.get("args", [])
    env = sb.hook_env()
    env.update(server.get("env", {}))
    env[root_var] = str(root)
    msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize",
             "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": {"name": "harness-e2e", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": args}}]
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                         env=env, cwd=str(cwd))
    for m in msgs:
        p.stdin.write(json.dumps(m) + "\n")
        p.stdin.flush()
    out, answer, end = "", None, time.time() + timeout
    lines = lines_of(p.stdout)
    while time.time() < end:
        line = lines.get(end)
        if line is None:
            break
        out += line
        try:
            o = json.loads(line)
        except ValueError:
            continue
        if o.get("id") == 2:
            answer = o
            break
    p.stdin.close()
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
    err = p.stderr.read()
    ok = bool(answer) and "result" in answer and not answer["result"].get("isError")
    sb.hook_runs.append({"cmd": " ".join(cmd) + f" ({tool})", "event": f"mcp {tool}", "code": 0 if ok else 1,
                         "stdout": "", "stderr": "" if ok else (json.dumps(answer) if answer else out)[-300:] + err,
                         "took": 0, "timeout": timeout})
    if not ok:
        return ""
    return "".join(c.get("text", "") for c in answer["result"].get("content", []))


# --- Cursor ------------------------------------------------------------------------------------------------------


class Cursor(ClaudeCode):
    """The plugin as Cursor loads it: cursor/hooks.json under CURSOR_PLUGIN_ROOT (sessionStart, stop, preCompact,
    sessionEnd; Cursor's prompt hook can't add context, so there is none). Its transcript keeps each line's role
    beside a `message`, the person's words wrapped in `<user_query>`. With no prompt hook a person can't type `+`: a
    session teaches through the engine grading each request by the person's next message, here a thank-you. A
    sub-agent is a Task tool call whose result comes back into the same conversation.

    Written from the plugin's parser (hook.rs `message_of`, `typed_in`), not checked against a real Cursor transcript:
    none was at hand."""

    name = "cursor"
    root_var = "CURSOR_PLUGIN_ROOT"
    hooks_file = "cursor/hooks.json"

    def install(self, sb):
        dest = sb.home / ".cursor/plugins/ampup-memory"
        shutil.copytree(PLUGIN, dest, symlinks=True)
        self.plugin_root = dest
        spec = json.loads((dest / self.hooks_file).read_text())["hooks"]
        return {ev: [(h["command"], h.get("timeout", 60)) for h in hs] for ev, hs in spec.items()}

    def fire(self, sb, hooks, event, payload, cwd):
        p = {"conversation_id": payload["session_id"], "generation_id": uid(), "hook_event_name": event,
             "workspace_roots": [str(cwd)], "transcript_path": payload.get("transcript_path"),
             "model": "claude-4.5-sonnet", "cursor_version": "2.1.0", "user_email": sb.person}
        p.update({k: v for k, v in payload.items() if k not in ("session_id", "cwd")})
        return [sb.run_hook(cmd, p, t, cwd=cwd, env_extra=self.env()) for cmd, t in hooks.get(event, [])]

    def transcript(self, sb, cwd, sid):
        d = sb.home / ".cursor/projects" / str(cwd).strip("/").replace("/", "-") / "agent-transcripts"
        d.mkdir(parents=True, exist_ok=True)
        return d / f"{sid}.jsonl"

    def replay(self, sb, hooks, trace, rate=True):
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / trace["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        tp = self.transcript(sb, cwd, sid)
        tp.touch()

        def line(role, content):
            with open(tp, "a") as f:
                f.write(json.dumps({"role": role, "message": {"content": content}}) + "\n")

        def text(t):
            return [{"type": "text", "text": t}]

        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd)}
        self.fire(sb, hooks, "sessionStart", dict(base, is_background_agent=False), cwd)

        def tool(name, inp, out):
            line("assistant", [{"type": "tool_use", "name": name, "input": inp}])
            line("tool", [{"type": "tool_result", "content": out}])

        steps = list(trace["steps"])
        if rate:
            steps += [("user", "Thanks, that works."), ("say", "Glad it's sorted.")]
        for step in steps:
            if step[0] == "user":
                line("user", text(f"<user_query>\n{step[1]}\n</user_query>"))
            elif step[0] == "say":
                line("assistant", text(step[1]))
                self.fire(sb, hooks, "stop", dict(base, status="completed", loop_count=0), cwd)
            elif step[0] == "tool":
                tool(step[1], step[2], step[3])
            elif step[0] == "agent":
                _, desc, prompt, sub, result = step
                line("assistant", [{"type": "tool_use", "name": "Task",
                                    "input": {"description": desc, "prompt": prompt}}])
                for s in sub:
                    tool(s[1], s[2], s[3])
                line("tool", [{"type": "tool_result", "content": result}])
        idle(sb, began)
        self.fire(sb, hooks, "sessionEnd", dict(base, reason="completed"), cwd)
        return sid

    def query(self, sb, hooks, q):
        """A session start (whose answer carries no task: Cursor's start hook has no prompt), then the agent asking
        for advice on the task itself through the plugin's MCP server (cursor/mcp.json), as its instructions say."""
        sid = uid()
        cwd = sb.root / "src" / q["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        tp = self.transcript(sb, cwd, sid)
        tp.write_text(json.dumps({"role": "user", "message": {"content": [
            {"type": "text", "text": f"<user_query>\n{q['prompt']}\n</user_query>"}]}}) + "\n")
        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd)}
        ctx = [self.context(r["stdout"]) for r in self.fire(sb, hooks, "sessionStart", base, cwd)]
        m = re.search(r"AmpUp Memory session: (\S+)", "\n".join(ctx))
        args = {"question": q["prompt"], "moment": "start"}
        if m:
            args["session_id"] = m.group(1)
        got = mcp_call(sb, self.plugin_root / "cursor/mcp.json", self.root_var, self.plugin_root, cwd,
                       "get_advice", args)
        # get_advice's answer is advice itself, with no hook's lead line: a note (`# Advice`) in it is advice served.
        if "# Advice" in got:
            ctx.append(f"{ADVICE}, through get_advice:\n{got}")
        else:
            ctx.append(got)
        return "\n".join(c for c in ctx if c)

    def context(self, stdout):
        if not stdout.strip():
            return ""
        try:
            return json.loads(stdout).get("additional_context", "")
        except ValueError:
            return stdout

    def output_error(self, stdout):
        if not stdout.strip():
            return None
        try:
            o = json.loads(stdout)
        except ValueError:
            return "output that isn't JSON"
        if not isinstance(o, dict) or not isinstance(o.get("additional_context", ""), str):
            return "JSON without a text additional_context"
        return None


class Copilot(Cursor):
    """The plugin as VS Code's Copilot agent loads it: com.github.copilot/hooks/hooks.json under PLUGIN_ROOT
    (sessionStart, userPromptSubmitted, agentStop, preCompact, sessionEnd), each hook's input camelCase with its
    `sessionId`, and its output `{"additionalContext"}`. Its transcript is `~/.copilot/session-state/<id>/events.jsonl`,
    one `{type: "user.message" | "assistant.message", data: {content}}` an event; the plugin reads its text only, so
    tool calls and a sub-agent's work show as the agent's words. With no `+` to type, a session teaches as Cursor's
    does, by the engine grading each request by the person's next message.

    Written from the plugin's hooks file and parser (hook.rs `copilot_transcript`, `normalized`), not checked
    against a real Copilot transcript: none was at hand."""

    name = "copilot"
    root_var = "PLUGIN_ROOT"
    hooks_file = "com.github.copilot/hooks/hooks.json"

    def install(self, sb):
        dest = sb.home / ".vscode/agent-plugins/ampup-memory"
        shutil.copytree(PLUGIN, dest, symlinks=True)
        self.plugin_root = dest
        spec = json.loads((dest / self.hooks_file).read_text())["hooks"]
        return {ev: [(h["command"], h.get("timeoutSec", 30)) for h in hs] for ev, hs in spec.items()}

    def fire(self, sb, hooks, event, payload, cwd):
        p = {"sessionId": payload["session_id"], "hookEventName": event, "timestamp": int(time.time() * 1000),
             "cwd": str(cwd), "transcriptPath": payload.get("transcript_path")}
        p.update({k: v for k, v in payload.items() if k not in ("session_id", "cwd", "transcript_path")})
        return [sb.run_hook(cmd, p, t, cwd=cwd, env_extra=self.env()) for cmd, t in hooks.get(event, [])]

    def transcript(self, sb, cwd, sid):
        d = sb.home / ".copilot/session-state" / sid
        d.mkdir(parents=True, exist_ok=True)
        return d / "events.jsonl"

    def replay(self, sb, hooks, trace, rate=True):
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / trace["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        tp = self.transcript(sb, cwd, sid)
        tp.touch()

        def event(kind, content):
            with open(tp, "a") as f:
                f.write(json.dumps({"type": kind, "id": uid(), "data": {"content": content}}) + "\n")

        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd)}
        self.fire(sb, hooks, "sessionStart", dict(base, source="new"), cwd)
        wait_open(sb, sid)
        steps = list(trace["steps"])
        if rate:
            steps += [("user", "Thanks, that works."), ("say", "Glad it's sorted.")]
        for step in steps:
            if step[0] == "user":
                event("user.message", step[1])
                self.fire(sb, hooks, "userPromptSubmitted", dict(base, prompt=step[1]), cwd)
            elif step[0] == "say":
                event("assistant.message", step[1])
                self.fire(sb, hooks, "agentStop", base, cwd)
            elif step[0] == "tool":
                event("assistant.message", f"Ran {step[1]}: {json.dumps(step[2])}\n{step[3]}")
            elif step[0] == "agent":
                _, desc, prompt, sub, result = step
                event("assistant.message", f"Handed to a sub-agent ({desc}): {prompt}")
                for s in sub:
                    event("assistant.message", f"Sub-agent ran {s[1]}: {json.dumps(s[2])}\n{s[3]}")
                event("assistant.message", f"Sub-agent result: {result}")
        idle(sb, began)
        self.fire(sb, hooks, "sessionEnd", dict(base, reason="complete"), cwd)
        return sid

    def query(self, sb, hooks, q):
        """A session start, then the first prompt, whose hook hands the agent the session's id and advice."""
        began = time.time()
        sid = uid()
        cwd = sb.root / "src" / q["repo"]
        cwd.mkdir(parents=True, exist_ok=True)
        tp = self.transcript(sb, cwd, sid)
        tp.write_text(json.dumps({"type": "user.message", "id": uid(), "data": {"content": q["prompt"]}}) + "\n")
        base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd)}
        ctx = [self.context(r["stdout"]) for r in self.fire(sb, hooks, "sessionStart", dict(base, source="new"), cwd)]
        wait_open(sb, sid)
        ctx += [self.context(r["stdout"])
                for r in self.fire(sb, hooks, "userPromptSubmitted", dict(base, prompt=q["prompt"]), cwd)]
        self.delivered = "first prompt" if any(ADVICE in c for c in ctx) else None
        if not self.delivered and wait_inbox(sb, sid, began):
            # Advice one hook late: Copilot's next hook that adds context is the next prompt.
            self.delivered = "second prompt"
            ctx += [self.context(r["stdout"])
                    for r in self.fire(sb, hooks, "userPromptSubmitted", dict(base, prompt="go on"), cwd)]
        return "\n".join(c for c in ctx if c)

    def context(self, stdout):
        if not stdout.strip():
            return ""
        try:
            return json.loads(stdout).get("additionalContext", "")
        except ValueError:
            return stdout

    def output_error(self, stdout):
        if not stdout.strip():
            return None
        try:
            o = json.loads(stdout)
        except ValueError:
            return "output that isn't JSON"
        if not isinstance(o, dict) or not isinstance(o.get("additionalContext", ""), str):
            return "JSON without a text additionalContext"
        return None


ADVICE = "Advice from the team memory (AmpUp Memory)"

ADAPTERS = {a.name: a for a in (ClaudeCode(), Codex(), Cursor(), Copilot())}
