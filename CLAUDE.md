# AmpUp Memory: notes for coding agents

Only what the checks can't tell you. CI (`.github/workflows/ci.yml`) enforces the rest, and each failure says what to do.

- Build, run and test with `--features dylib` (`cargo test --features dylib`): a rebuild takes half the time. Never in a
  release build.
- `cargo run --features dylib -- serve --local <dir>` is a real server and store (MCP at `http://127.0.0.1:8080/mcp`).
  Verify a change by running the flow it touches there; for a bug, reproduce it first and watch the fix clear it. Say
  in the PR what you ran and what you saw.
- Tests are only for memory reaching someone who must not read it, and deleted memory surviving: a change to one of
  those paths extends the `crates/memstore/tests/it` module that covers it (`isolation`, `access_flow`,
  `offboarding`, `retention`, `org_retract`, ...). Nothing else gets a test.
- A change to sign-in to a self-hosted engine (the client's `join`, sign-in, credentials or MCP bridge in
  `crates/memstore-client`, or the engine's org identity providers, sign-in metadata or `users disable`): run
  `tools/dev/byoc-signin/check.sh`, and `tools/dev/byoc-signin/windows-vm.sh` too when the client changed. Say in the PR
  what passed.
- A change to model-call traces (`genai_trace`, a model call's span, the OTLP receiver, Studio's Traces): run
  `tools/dev/otel-traces/check.sh`, which drives real calls to a stub model and checks every trace as Studio shows it.
  Against a deployment, run it with `--read` and `OTEL_CHECK_SETTLED_MS=900000`. Say in the PR what it reported.
- A change to the plugin, its hooks or client (`clients/plugins/`, `crates/memstore-client`), or to how sessions are
  ingested or advice is learned and served: run `tools/dev/harness-e2e/check.sh` (CI runs it too). It installs the
  plugin per harness, ingests ten sessions through its hooks and checks advice reaches later prompts. A new harness
  gets an adapter there. Say in the PR what passed.
- Before changing the directory, authentication or a read path, read `docs/design/directory.md` and answer its §5 questions
  in the PR, and show that the caller who must be refused is refused.
- Model calls go through OpenRouter only, never a direct Anthropic, OpenAI or Google key. Each call names its app as
  `<component>-<flow>` (`memory-extract`, `memory-dream`, ...): `HTTP-Referer: https://<app>.llm.ampup.ai` and
  `X-Title: <app>`, with `user` set to the org and `session_id` to the run, so its spend shows up under that app.
  Evals run through `claude -p` on your own Claude Code seat, never on an API key.
- Before you push: `cargo fmt --all --check`, `cargo clippy --all-targets --locked -- -D warnings`,
  `python3 .github/scripts/repo-rules.py` and `cargo test --features dylib`.
