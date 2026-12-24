# SDK replay

Plays real Agent SDK runs back through the Python SDK into a local `ampup-memory serve`, with no Claude Code and no
model, and checks the session and trace the server ends up with against what the recording says happened.

Each recording (`cassettes/<scenario>.json`) holds everything Claude Code sent and received for one scenario: the
SDK's control messages (initialize, hook callbacks, in-process MCP tool calls) and every message it read, plus the
transcripts Claude Code wrote. A replay swaps the SDK's subprocess transport for one that answers from the recording
at the pace it was recorded (hooks and transcript readers keep time), so the SDK, our integration and our tracer run
exactly as they did live.

| scenario | what it covers |
| --- | --- |
| `oneshot` | `query()` with in-process tools, one of them failing |
| `client_two_queries` | `ClaudeSDKClient`, two prompts in one session |
| `streaming_input` | `query()` fed by an async generator |
| `subagent_foreground` | an Agent-tool sub-agent the main agent waits for |
| `subagent_background` | a background sub-agent that replies after the result |
| `tool_raises` | a tool handler that raises |
| `resume` | a second `query(resume=…)` on the first one's session |
| `resume_fork` | the same with `fork_session`: a new session whose transcript starts with a copy of the first's |

## Run

```bash
export BIN=target/debug/ampup-memory PY=/path/to/venv/bin/python  # ampup-memory[tracing] + claude-agent-sdk
tools/dev/sdk-replay/drive.sh replay oneshot          # resume, resume_fork: drive.sh replay resume 2
```

`drive.sh` starts a fresh `serve --local` on its own home and store, runs the scenario, waits for the session to end
and the trace to export, then runs `check.py`, which prints the counts on both sides and a `DIFF:` line for each that
disagrees (exit 1). A dylib build also needs `DYLD_LIBRARY_PATH` (or `LD_LIBRARY_PATH`) set as for `cargo run`.

`TS=clients/sdk/typescript tools/dev/sdk-replay/drive.sh replay oneshot` drives the same scenarios through the
TypeScript SDK (built, with its packages installed: `npm ci` there): `ts/run.mjs` is the program, and `ts/claude.py`
is what the SDK runs in place of Claude Code. It plays the same recordings, unless `cassettes/ts/` has one of its own.
To record one, set `CLAUDE` to the real `claude`.

Scenarios import the SDK before `tracing.instrument()`, as an app does; `INSTRUMENT_FIRST=1` imports them after it,
to see the trace a `query()` run gets once it is traced at all.

`check.py` compares:

- the session's tokens with the transcripts' (every reply, sub-agents' included, once per message id), and its tool
  calls and failed tool calls with the transcripts';
- that each session was settled by the program's grade;
- the trace's tokens and tool spans with what the run held: the replies the program read and its sub-agents' work up
  to the run's last result, and the calls no transcript keeps (the one that titles a session). What came after the
  program stopped reading (a background sub-agent still at work, Claude Code's reply to its report) is in the session
  only;
- a model-call span (kind LLM) per reply the run held, no more, each with that reply's tokens as its transcript says,
  a sub-agent's under its agent span and the main agent's under the run's;
- where a trace has a span for the calls no transcript keeps, that its tokens and cost are what the run's result
  added to Claude Code's totals (which count every earlier run of the session);
- each tool span under the model call that asked for it, and each sub-agent's span under the tool call that started
  it.

`FAST=1` replays as fast as the SDK takes it instead of at the recorded pace, as a run that follows another sooner
than it did live (a resumed run must still count only its own replies).

## Record

`drive.sh record <scenario>` runs it live (Haiku; a logged-in Claude Code or `CLAUDE_CODE_OAUTH_TOKEN`) and
overwrites the recording. Record again when the SDK or Claude Code changes the wire format. Paths in a recording are
placeholders, transcript entries that carry Claude Code's own prompt keep only their type, date and ids, and the
recorder refuses a recording that names your account or home folder, so keep `OUT` (default `/tmp/sdk-replay`)
outside your home folder: Claude Code loads every CLAUDE.md above the folder a run starts in.

The recordings here were made with claude-agent-sdk 0.2.200.
