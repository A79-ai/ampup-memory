"""What the TypeScript SDK runs in place of Claude Code (`pathToClaudeCodeExecutable`), one process per `query()`.

SDK_REPLAY_MODE=record passes the SDK's traffic to the real Claude Code (SDK_REPLAY_CLAUDE) and back, keeping it;
replay answers from a recording (SDK_REPLAY_CASSETTE), as `cassette.py` does for the Python SDK. What the processes
of one scenario share (messages kept so far, how far a replay has got) is in SDK_REPLAY_STATE, a folder.
`claude.py save CASSETTE HOME` then writes a recording from it; `claude.py problems CASSETTE HOME` prints a replay's.
"""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
STATE = Path(os.environ["SDK_REPLAY_STATE"])


def record() -> int:
    began = STATE / "began"
    if not began.exists():
        began.write_text(str(time.time()))
    start = float(began.read_text())
    lock = threading.Lock()
    log = (STATE / "events.jsonl").open("a")

    def keep(direction: str, line: bytes) -> None:
        if line.strip():
            with lock:
                at = round(time.time() - start, 3)
                log.write(json.dumps({"dir": direction, "at": at, "msg": json.loads(line)}) + "\n")
                log.flush()

    claude = subprocess.Popen([os.environ["SDK_REPLAY_CLAUDE"], *sys.argv[1:]],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    assert claude.stdin and claude.stdout
    into = claude.stdin

    def forward() -> None:
        for line in sys.stdin.buffer:
            keep("w", line)
            try:
                into.write(line)
                into.flush()
            except BrokenPipeError:
                return
        into.close()

    threading.Thread(target=forward, daemon=True).start()
    for line in claude.stdout:
        keep("r", line)
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
    return claude.wait()


async def replay() -> int:
    from cassette import Player

    at = STATE / "player.json"
    home = Path(os.environ["HOME"])
    player = Player(Path(os.environ["SDK_REPLAY_CASSETTE"]), home, json.loads(at.read_text()) if at.exists() else None)
    transport = player.open()
    loop = asyncio.get_running_loop()

    def listen() -> None:
        for line in sys.stdin:
            asyncio.run_coroutine_threadsafe(transport.write(line), loop).result()

    threading.Thread(target=listen, daemon=True).start()
    try:
        async for m in transport.read_messages():
            sys.stdout.write(json.dumps(m) + "\n")
            sys.stdout.flush()
    finally:
        at.write_text(json.dumps(player.state()))
        with (STATE / "problems").open("a") as f:
            f.writelines(p + "\n" for p in player.problems)
    return 0


def main() -> int:
    if len(sys.argv) == 4 and sys.argv[1] in ("save", "problems"):
        from cassette import Player, save

        cassette, home = Path(sys.argv[2]), Path(sys.argv[3])
        if sys.argv[1] == "save":
            events: list[dict[str, Any]] = [json.loads(x) for x in (STATE / "events.jsonl").read_text().splitlines()]
            save(cassette, home, float((STATE / "began").read_text()), events)
            return 0
        found = STATE / "problems"
        problems = found.read_text().splitlines() if found.exists() else []
        at = STATE / "player.json"
        left = Player(cassette, home, json.loads(at.read_text()) if at.exists() else None).unopened()
        if left:
            problems.append(f"{left} recorded connection(s) were never opened")
        for p in problems:
            print(f"replay: {p}", file=sys.stderr)
        return 1 if problems else 0
    code = record() if os.environ["SDK_REPLAY_MODE"] == "record" else asyncio.run(replay())
    sys.stdout.flush()
    os._exit(code)  # the thread reading the SDK's side may still be waiting for it


if __name__ == "__main__":
    sys.exit(main())
