#!/usr/bin/env bash
# The basic flow of the plugin, per agent harness: installed, ten sessions ingested through its hooks, advice learned
# from them reaching later prompts, no error on the way (check.py says what is checked; README.md how to add a harness).
#
#   tools/dev/harness-e2e/check.sh                  # every harness
#   tools/dev/harness-e2e/check.sh codex cursor     # some
#   tools/dev/harness-e2e/check.sh --keep ...       # keep each sandbox (stores, logs, what each query got)
#
# Builds the engine and the client (`--features dylib`) unless BIN names a directory holding both. Needs python3,
# and uv (or a python3 with cryptography and pyjwt) for the mock sign-in provider. No model, no key, no network
# beyond the embedding model's first download.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
if [ -z "${BIN:-}" ]; then
  (cd "$root" && cargo build -q --features dylib --bin ampup-memory --bin ampup-memory-client)
  BIN="${CARGO_TARGET_DIR:-$root/target}/debug"
  # A dylib build's binaries load the dependencies' library and Rust's std at run time (Linux: from these).
  export LD_LIBRARY_PATH="$BIN/deps:$(rustc --print sysroot)/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
exec python3 "$here/check.py" --bin "$BIN" "$@"
