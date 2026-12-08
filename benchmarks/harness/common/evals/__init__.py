"""The benchmark harness that ran AmpUp Memory's published benchmarks (`python -m evals`).

Public harness: paths that were fixed folders on the machines the published runs used are read from the environment.

- AMPUP_BENCH_HOME: one folder for memory stores, model-call caches and work folders (default /var/tmp/ampup-bench).
  A `serve --local` store's catalog holds absolute paths, so a store is served only at the path it was made at: keep
  this the same between building a store and running against it. `${AMPUP_BENCH_HOME}` in any spec reads it.
- AMPUP_BENCH_CHECKOUTS: the folder holding your checkouts of the upstream benchmarks (default ~/bench-checkouts),
  read by specs as `${AMPUP_BENCH_CHECKOUTS}`.
- CLAUDE_TOKEN_DIR: where the token files of the Claude Code subscription models are (default ~/.claude-tokens).
"""
import os

os.environ.setdefault("AMPUP_BENCH_HOME", "/var/tmp/ampup-bench")
os.environ.setdefault("AMPUP_BENCH_CHECKOUTS", os.path.expanduser("~/bench-checkouts"))
# Where the Claude Code subscription tokens for the `claude -p` models are kept, one file each (`claude setup-token`)
os.environ.setdefault("CLAUDE_TOKEN_DIR", os.path.expanduser("~/.claude-tokens"))
BENCH_HOME = os.environ["AMPUP_BENCH_HOME"]
CHECKOUTS = os.environ["AMPUP_BENCH_CHECKOUTS"]
