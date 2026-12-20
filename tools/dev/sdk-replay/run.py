"""run.py record|replay SCENARIO CASSETTE MEM HOME: run one scenario against the AmpUp Memory server at MEM, either
live with Claude Code (recording its traffic to CASSETTE) or played back from CASSETTE with no Claude Code or model.
HOME is the run's home (its Claude config and transcripts). Writes CASSETTE's problems, if any, to stderr.
"""

import asyncio
import os
import sys
from pathlib import Path

import ampup_memory.tracing as tracing

from cassette import recording, replaying
# Imported before instrument() on purpose, as an app does (`from claude_agent_sdk import query` at the top): the
# tracer must trace runs however the app imported the SDK.
from scenarios import SCENARIOS


def main() -> int:
    mode, name, cassette, mem, home = sys.argv[1], sys.argv[2], Path(sys.argv[3]), sys.argv[4], Path(sys.argv[5])
    if not os.environ.get("NO_TRACE"):
        tracing.instrument(endpoint=f"{mem}/v1/traces", readers="group:local")
    scenario = SCENARIOS[name]
    problems: list[str] = []
    if mode == "record":
        with recording(cassette, home):
            asyncio.run(scenario(mem))
    else:
        with replaying(cassette, home) as problems:
            asyncio.run(scenario(mem))
    from opentelemetry import trace

    flush = getattr(trace.get_tracer_provider(), "force_flush", None)
    if flush:
        flush()
    for p in problems:
        print(f"replay: {p}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
