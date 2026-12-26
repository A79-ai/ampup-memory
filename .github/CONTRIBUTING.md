# Contributing to AmpUp Memory

Thanks for helping. This file covers building, testing and sending a change. For what AmpUp Memory is and how to
run it, start with the [README](../README.md).

AmpUp Memory is licensed under the [Apache License 2.0](../LICENSE). Before we can accept a contribution, each of its
authors signs our [Contributor License Agreement](#contributor-license-agreement), once. Please follow the
[Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately, as [SECURITY.md](SECURITY.md) describes,
never in a public issue.

If you like AmpUp Memory, please [star the repository](https://github.com/A79-ai/ampup-memory): it helps other people
find it. It is optional, and never affects who gets an issue or what we merge.

## Claiming an issue

1. Pick an open issue that nobody is assigned to, and comment with a short plan.
2. Wait for a maintainer to assign it to you before you start. It is one issue per person at a time, unless the issue
   says otherwise.
3. Open a pull request from your fork that links the issue (`Closes #123`). If you are taking part in an event, such as
   Social Winter of Code or Winter of Code Social, say which, so we can add its labels before merging.

If you can't finish it, say so on the issue, so someone else can take it.

## Contributor License Agreement

AmpUp Memory is developed by A79, Inc., the company behind AmpUp. Every author of the commits in a pull request
signs the [Individual Contributor License Agreement](CLA.md) (CLA), adapted from the Apache Software Foundation's.
You keep the copyright in your work: the CLA doesn't assign it, it licenses it (and any patent claims your
contribution needs) to A79, Inc. and to everyone who receives the software it distributes, and it states that the
work is yours to license.

- **How to sign.** When you open a pull request, the CLA bot checks its commits' authors. If one hasn't signed, it
  comments with a link to the CLA; each of them signs by posting this comment on the pull request, from their own
  GitHub account:

  > I have read the CLA Document and I hereby sign the CLA

  The pull request's **CLA** check then turns green, with no new push needed (comment `recheck` if it doesn't).
  A signature covers all your future contributions, so you sign once. The bot records it (your GitHub username
  and account id, the pull request and the date) in `signatures/v1/cla.json` on this repository's
  `cla-signatures` branch.
- **Commits must be linked to your account.** The bot matches each commit to a GitHub account by its email, so
  commit with an address [added to your GitHub account](https://docs.github.com/articles/adding-an-email-address-to-your-github-account)
  (or your `users.noreply.github.com` address).
- **Contributing for your employer.** If your employer has rights in what you write, as many employment agreements
  give it, it must agree to your contributing. One way is the
  [Corporate Contributor License Agreement](CLA-CORPORATE.md), signed by someone who can sign for the company and
  listing the employees it covers. To sign it, open an issue asking for the Corporate CLA (don't post the signed
  agreement or anyone's contact details there) and a maintainer will reply with how to send it privately. Its
  employees still sign the individual CLA on their first pull request.
- **If the CLA changes,** it gets a new version and a new signatures file, and contributors sign again.

## What you need

- **macOS (Apple Silicon or Intel), or Linux on x86_64 or arm64.** Windows isn't supported. On an Intel Mac, the
  ONNX Runtime library the local embedding model runs on has no prebuilt build for the `ort` crate to download:
  build it first (a few minutes, once) and point the build at it:

  ```bash
  .github/scripts/onnxruntime-x86_64-apple-darwin.sh ~/.cache/onnxruntime-x86_64
  export ORT_LIB_LOCATION=~/.cache/onnxruntime-x86_64 MACOSX_DEPLOYMENT_TARGET=13.4
  ```
- **Rust through [rustup](https://rustup.rs).** `rust-toolchain.toml` pins the toolchain (with rustfmt and
  clippy), and rustup installs it on the first `cargo` command.
- **protoc**, the Protocol Buffers compiler (`brew install protobuf`, `apt install protobuf-compiler`).
- **A C/C++ toolchain** (Xcode Command Line Tools on macOS, `build-essential` on Debian or Ubuntu).
- **Disk space:** a build compiles Lance, DataFusion, Arrow, Iceberg and ONNX Runtime; give `target/` 30 GB or so.
- **Network on the first build and test run:** cargo fetches crates from crates.io, `ort`'s build script downloads
  ONNX Runtime, and the first test that embeds downloads the local embedding model from Hugging Face into
  `~/.cache/memstore/models`. No account, API key or cloud access is needed for any of it.
- **Docker** (optional), only for the REST catalog tests below.

`.cargo/config.toml` sets two environment variables for `cargo test` and `cargo run` and nothing else: a larger
thread stack (`RUST_MIN_STACK`, which debug builds need) and `AMPUP_MEMORY_EMBED=local`, so the tests embed with the local
model and never call an embeddings API, whatever keys your shell holds. No compiler wrapper or private registry is
required; every dependency comes from crates.io.

## Build and run

Build and test locally with the `dylib` feature. It links the dependencies from one dynamic library
(`crates/memstore-deps`), so an edit rebuilds in about half the time:

```sh
cargo build --features dylib
cargo run --features dylib -- serve --local /tmp/memstore-dev   # a local store, MCP at http://127.0.0.1:8080/mcp
```

Release builds stay static: never ship a binary built with `--features dylib`. The default features are the whole
program (what tests, Docker, staging and Tilt build). The release's own server binary is the slim build,
`--no-default-features --features slim`: no cloud storage backends (it runs the release's cloud build when a command
needs them, `crates/memstore/src/cloud_build.rs`) and ONNX Runtime downloaded on first use
(`crates/memstore-core/src/search/ort_lib.rs`). CI runs clippy on it too, so code behind the `cloud` feature must
leave it building. `.github/workflows/release.yml` holds the exact release commands.

## The code

Every crate is under `crates/`; the root `Cargo.toml` is only the workspace (its shared dependency versions,
profiles and patches). The three that matter most:

- `crates/memstore-core` is the store: `Store` (its `lib.rs`), storage, search, query, auth, people, offboarding,
  usage, workspaces, audit, metrics, episode types, platform and retention.
- `crates/memstore` (the `memstore` crate, its binary `ampup-memory`) is what runs on it: the server, agent, advice,
  sessions, extraction, hooks, telemetry and the CLI. Core never depends on `memstore`, and `memstore` re-exports
  core (`pub use memstore_core::*`), so `crate::X` and `memstore::X` paths reach core items from either side. An edit
  in `memstore` doesn't rebuild core: put new code there unless the store itself needs it. A method on `Store` defined
  in `memstore` is an extension trait (see `qa_log::StoreQaLog`).
- `crates/memstore-client` is what runs on a person's machine: the sign-in and contexts, and the coding agents'
  hooks and MCP bridge.

Around them: `crates/memstore/schemas/` holds the built-in scope schemas (compiled into the binary); `tools/dev/` is
the local stack (Apache Polaris over SeaweedFS: `docker compose -f tools/dev/docker-compose.yml up -d`, then
`source tools/dev/env.sh`, or `tilt up -f tools/deploy/Tiltfile` for the stack, a load and `ampup-memory serve` in one
loop), its verification scripts and benchmarks; `tools/packaging/pypi/` builds the `ampup-memory-cli` wheel the
release publishes to PyPI; `tools/deploy/` holds the self-hosting material (container images, GCP, IAM templates, the
Snowflake Native App).

A new dependency goes in `[workspace.dependencies]` in the root `Cargo.toml`, in the crate that uses it, and in
`crates/memstore-deps` (CI checks the first and the last).

## Tests: what gets one, and how to verify everything else

The test suite is deliberately small. It holds only the tests for what can't be undone once it ships:

- **memory reaching someone who must not read it:** `crates/memstore/tests/it/` `isolation`, `access_flow`,
  `security_review`, `local_serve`, and `rest_catalog`'s isolation flow (and the IAM templates' least-privilege
  runs, where `tools/deploy/` has them);
- **memory that was deleted surviving:** `offboarding`, `retention`, `org_retract`, and `rest_catalog`'s forget
  and delete flow.

A change to one of those paths extends the test that already covers it. Nothing else gets a test, unit or
integration (no load, latency, CLI, agent or feature tests), unless a maintainer asks for one. Instead:

- **Verify the change locally before you open a pull request.** Run the flow it touches against a real
  `ampup-memory serve` and store (`serve --local` is fine). For a bug, reproduce it first and watch the fix clear it.
- **Permission and auth changes:** also check that the caller who must be refused is refused.
- **Say in the pull request what you ran and what you saw.**

Those tests drive a user flow end to end (a real `ampup-memory serve` over HTTP and a real store on a local catalog),
not a function in isolation, and no new in-module unit tests: the files that hold some today keep at most what they
have. `crates/memstore/tests/it/` is one test binary: a new flow is a file there plus a `mod` line in its `main.rs`,
never a file directly in `crates/memstore/tests/`, and a new module is added to `TEST_MODULES` in
`.github/scripts/repo-rules.py` with a maintainer's OK. A test that sets a process-wide environment variable calls
`crate::own_process` first, so the other tests never see it. `python3 .github/scripts/repo-rules.py` checks all of
this, locally as in CI.

Run the whole suite before you push; it must pass:

```sh
cargo test --features dylib
```

or, faster, with [cargo-nextest](https://nexte.st) (one process per test; `.config/nextest.toml` holds the `ci`
profile CI uses):

```sh
cargo nextest run --features dylib
cargo nextest run --features dylib --profile ci   # what CI runs: every test even after a failure
```

### REST catalog tests

`crates/memstore/tests/it/rest_catalog.rs` runs the replica, offboarding and isolation flows against a real Iceberg
REST catalog over object storage. Without the fixture those tests skip. To run them, start Apache Iceberg's REST
fixture and MinIO with Docker:

```sh
docker compose -f crates/memstore/tests/fixtures/rest-catalog/docker-compose.yml up -d --wait
source crates/memstore/tests/fixtures/rest-catalog/env.sh
cargo test --features dylib --test it rest_catalog::
docker compose -f crates/memstore/tests/fixtures/rest-catalog/docker-compose.yml down
```

CI runs them nightly (`.github/workflows/catalog-nightly.yml`).

## Lint

```sh
cargo fmt --all
cargo clippy --all-targets --locked -- -D warnings
python3 .github/scripts/repo-rules.py
```

CI fails on any formatting difference, clippy warning or broken repository rule (each failure says what to do).

## Pull requests

- Keep a pull request to one change, and say why it is needed, not only what it does.
- Fill in the template: what you ran locally and what you saw.
- CI (`.github/workflows/ci.yml`) runs fmt, clippy and the test suite on GitHub-hosted runners, with no secrets.
  It must pass before a maintainer merges.
- Open an issue first for a large change or a new feature, so we can agree on the approach before you build it.

### AI tools

You may use AI tools. You are responsible for everything you submit: understand it, run it, and be ready to explain
it. Say in the pull request if AI wrote a significant part of it. We may close bulk or untested AI pull requests.

### How an accepted pull request lands

When your pull request is accepted (its CLA and CI checks green, and reviewed), a maintainer merges it into `main`
here. It shows as merged, and GitHub credits you on it.

## Releases

Maintainers release by pushing a tag: `v*` for the server and CLI, `client-v*` for ampup-memory-client alone. The
release workflow (`.github/workflows/release.yml`) builds Linux x86_64, Linux arm64, Apple Silicon and Intel macOS
binaries, publishes them to this repository's GitHub Releases, and installs them with `install.sh` to check them.
