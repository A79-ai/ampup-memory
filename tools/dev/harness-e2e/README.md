# Harness end-to-end check

Checks, for each agent harness the plugin supports, that a team's basic flow still works:

1. The plugin installs.
2. Sessions are ingested through its hooks.
3. Advice is learned from them.
4. The advice reaches the agent in a later session, with no hook or engine error along the way.

It is the regression gate for ingestion and advice retrieval. It runs when production promotes an engine build, not on pull requests or pushes; run it here before a change to the hooks or the advice path.

```bash
tools/dev/harness-e2e/check.sh                 # claude-code, codex, cursor, copilot; team and personal; codex-pods
tools/dev/harness-e2e/check.sh codex --keep    # one harness, its sandbox kept
tools/dev/harness-e2e/check.sh --jobs 1        # one run at a time (by default every harness and mode runs at once)
```

A run takes about 30 seconds per harness after the build (89 s for all three on a laptop). It needs no model, no key and no harness installed.

## What one run does

Each harness runs in a sandbox of its own: separate `HOME`, `TMPDIR`, XDG directories and client config. Nothing of
this machine's sign-in or agents is read or written.

- **The deployment.** The engine runs as a team's deployment runs it (`serve org`, token identity, org `acme`), with a
  mock OIDC provider (`../byoc-signin/mock_idp.py`) and a stub model (`stub.py`). The operator creates the org and a
  team. Two members (`eng1@example.com`, `dana@example.org`) sign in with `ampup-memory-client join`, as plugin users
  do. A team note needs runs from at least two people.
- **The install.** The plugin is installed the way that harness gets it, and the hook commands are read back from what
  was installed. A wrong hook file fails the run.
- **The ten sessions** (`traces.py`) are replayed through those commands, alternating between the two people, in
  that harness's hook input and transcript format:
  - three kinds of task: the billing tests, a Terraform plan and the web app's API types;
  - four sessions hand work to a sub-agent;
  - each session ends rated the way the harness lets a person rate it.
- **The checks:**
  - The engine lists exactly those ten sessions, each person reading their own. For Codex, a sub-agent's thread fires
    its own hooks naming its own rollout, so this also shows that rollout is kept in its parent's session rather than
    recorded as an eleventh.
  - A note is learned for each kind of task. The background rounds are sped up to seconds.
  - **Five queries**, each opening a new session: each of the four on a kind of task gets that kind's advice and no
    other, where that harness hands it to the agent. The fifth, of no kind, gets none.
  - Every hook exits 0 within its timeout, writes nothing to stderr, and prints nothing or that harness's JSON.
  - The hooks' logs hold no error. In the engine's log, every request's `outcome=` is `ok`, `none` or `served`, and no
    line reports a failed call or round.
  - The client under test is the one built: a hook's self-update must not have replaced it.

The stub model knows the three kinds of task by their words. It sorts runs, writes each kind's note, routes a question
to its kind (or `none`) and grades a request accepted when the next message thanks the agent. So a pass shows the
engine and the plugin carrying each session's lesson to the right later session. It says nothing about a real model's
judgement.

## Harnesses

| Harness | Install | Rated by | Advice reaches the agent |
|---|---|---|---|
| `claude-code` | plugin directory, `hooks/hooks.json` | a typed `+` | the prompt hook, or the next hook (one hook late) |
| `codex` | `ampup-memory-client hooks install --harness codex` | a typed `+` | the prompt hook, or the next prompt |
| `cursor` | plugin directory, `cursor/hooks.json` | the next message thanking the agent (graded) | `get_advice` through the plugin's MCP server (`cursor/mcp.json`); Cursor's start hook has no prompt |
| `copilot` | plugin directory, `com.github.copilot/hooks/hooks.json` | the next message thanking the agent (graded) | the prompt hook, one prompt late: a task's advice reaches the agent at its second prompt (the plugin's Copilot hooks have no tool hook to hand it on sooner) |

Claude Code's and Codex's transcript formats follow real transcripts. Cursor's and Copilot's follow the plugin's
parser (`hook.rs`: `message_of`, `typed_in`, `copilot_transcript`, `normalized`); no real Cursor or Copilot
transcript was at hand to check them against. Copilot's start hook opens its session in the background, so its
replay waits for the session to open before the next hook, as a person's first message would.

## Codex on two engines (`codex-pods`)

A production deployment runs two or more engine pods on one catalog, and a conversation's calls land on any of them.
Each pod holds its session rows for up to a minute before it commits them, so the call after a session's start or
end often reaches a pod that can't read it yet. The single-engine runs above can't show what goes wrong then.
`codex-pods` runs the deployment with two engines behind a round-robin proxy, on a REST catalog of its own
(`catalog.yml`: the Iceberg REST fixture and MinIO, started empty with docker compose and removed after the run), and
checks the flows Codex users go through (`pods.py` lists them):

- an end that reaches the other engine before the start was committed;
- an end, then a resume and a discard;
- a resume after an end on the other engine, and the agent naming the ended session;
- a first message that mentions a plugin;
- hooks untrusted (only the agent's MCP calls, carrying Codex's thread metadata);
- a task and three `resume`s through the installed hooks.

It needs docker. It takes about four minutes: it waits for one engine's commit before it starts, and for each
session's rows to settle into one afterwards.

```bash
tools/dev/harness-e2e/check.sh codex-pods --keep
```

## Adding a harness

Add a class to `adapters.py` and list it in `ADAPTERS`. Each class defines:

- `install(sb)`: installs the plugin into `sb.home` and returns `{event: [(command, timeout)]}` read from the
  installed file;
- `replay(sb, hooks, trace)`: writes the transcript as the harness would and fires each event through `sb.run_hook`;
- `query(sb, hooks, q)`: returns what reached the agent for a new session's first prompt;
- `context(stdout)` and `output_error(stdout)`: the harness's hook output shape.

Subclass the nearest existing adapter. Gemini, Droid and Qwen are `hooks install` harnesses like Codex.

## When it fails

Run it with `--keep`. Each sandbox keeps:

- `serve.log` (the engine);
- `stub.jsonl` (every prompt the engine sent the model, and the reply);
- `tmp/memstore-hooks/log-*` (the hooks' background work);
- `query-<id>.txt` (everything a query's hooks handed the agent).
