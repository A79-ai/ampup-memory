"""Record a Claude Agent SDK run's traffic with Claude Code, and play it back without Claude Code or a model.

`recording(path)` wraps the SDK's subprocess transport: every line the SDK writes to Claude Code and every message
Claude Code sends back is kept, in order, with the run's transcripts (which hooks name by `transcript_path`).
`replaying(path)` swaps that transport for one that plays the recording back: messages Claude Code sent are sent
again, and before each message that answered the SDK, the replay waits for the SDK to write its side again (a hook's
answer, a tool's result, a prompt), so the program's hooks, tools and our adapter run for real, in the recorded
order. Request ids the SDK makes afresh are mapped onto the recorded ones; paths of the recording's home are mapped
onto the replay's.
"""

from __future__ import annotations

import asyncio
import contextlib
import getpass
import json
import os
import pwd
import time
from collections.abc import AsyncIterator, Iterator
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import claude_agent_sdk._internal.client as _oneshot
import claude_agent_sdk._internal.transport.subprocess_cli as _subprocess
from claude_agent_sdk._internal.transport import Transport

WAIT_FOR_WRITE_S = 60.0
HOME = "{HOME}"  # the run's home folder, in a recording
CWD = "{CWD}"  # the folder the run started in
HOME_DASHED = "-HOME-PATH-"  # the same as Claude Code names a project's folder (its path with dashes)
CWD_DASHED = "-CWD-PATH-"


def _kind(msg: dict[str, Any]) -> str:
    """What a message is, for matching a replayed write: its type and, for control messages, the subtype."""
    t = str(msg.get("type"))
    if t == "control_request":
        return f"control_request:{(msg.get('request') or {}).get('subtype')}"
    if t == "control_response":
        return "control_response"
    return t


def _request_id(msg: dict[str, Any]) -> str | None:
    if msg.get("type") == "control_request":
        return msg.get("request_id")
    if msg.get("type") == "control_response":
        return (msg.get("response") or {}).get("request_id")
    return None


class _Recorder:
    def __init__(self) -> None:
        self.events: list[dict[str, Any]] = []
        self.start = time.monotonic()
        self.wall = time.time()

    def add(self, direction: str, msg: dict[str, Any]) -> None:
        self.events.append({"dir": direction, "at": round(time.monotonic() - self.start, 3), "msg": msg})


@contextlib.contextmanager
def recording(path: Path, home: Path) -> Iterator[None]:
    """Record every SDK run inside the block to `path` (with the transcripts under `home`'s Claude config)."""
    rec = _Recorder()
    original = _subprocess.SubprocessCLITransport

    class RecordingTransport(original):  # type: ignore[misc, valid-type]
        async def write(self, data: str) -> None:
            for line in data.splitlines():
                if line.strip():
                    rec.add("w", json.loads(line))
            await super().write(data)

        def read_messages(self) -> AsyncIterator[dict[str, Any]]:
            inner = super().read_messages()

            async def gen() -> AsyncIterator[dict[str, Any]]:
                async for m in inner:
                    rec.add("r", m)
                    yield m

            return gen()

    _subprocess.SubprocessCLITransport = RecordingTransport
    _oneshot.SubprocessCLITransport = RecordingTransport
    try:
        yield
    finally:
        _subprocess.SubprocessCLITransport = original
        _oneshot.SubprocessCLITransport = original
        save(path, home, rec.wall, rec.events)


def save(path: Path, home: Path, started: float, events: list[dict[str, Any]]) -> None:
    """Write a recording to `path`: its messages, and the transcripts under `home`'s Claude config."""
    transcripts = {}
    for f in sorted((home / ".claude" / "projects").rglob("*.jsonl")):
        transcripts[str(f.relative_to(home))] = "".join(_kept(line) + "\n" for line in f.read_text().splitlines())
    text = json.dumps({"home": HOME, "cwd": CWD, "started": started, "events": events,
                       "transcripts": transcripts}, indent=1)
    # Paths become placeholders, so a recording carries nothing of the machine it was made on; one that still
    # names the user or their home isn't kept (a CLAUDE.md or skill above the run's folder was loaded, say).
    for real, mark, dashed in ((str(home), HOME, HOME_DASHED), (os.getcwd(), CWD, CWD_DASHED)):
        for form in sorted({real, os.path.realpath(real), real.removeprefix("/private")}, key=len, reverse=True):
            text = text.replace(json.dumps(form)[1:-1], mark).replace(form.replace("/", "-"), dashed)
    account = pwd.getpwuid(os.getuid())  # the real account: a run's HOME is its own folder
    for leak in {account.pw_dir, account.pw_name, getpass.getuser()}:
        if leak and len(leak) > 2 and leak in text:
            raise RuntimeError(f"the recording names {leak!r}: run it from a folder outside the home folder")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


class ReplayTransport(Transport):
    """One recorded connection, played back. A recording holds one per process the SDK started, in order."""

    def __init__(
        self,
        events: list[dict[str, Any]],
        remap: Any,
        problems: list[str],
        mark: Any = None,
        due: Any = None,
    ) -> None:
        self._events = events
        self._due = due or (lambda _at: 0.0)
        self._mark = mark or (lambda _at: None)
        self._remap = remap
        self._problems = problems
        self._written: list[dict[str, Any]] = []
        self._wrote = asyncio.Event()
        self._ids: dict[str, str] = {}  # recorded request id -> the replay's
        self._ready = False
        self._closed = False

    async def connect(self) -> None:
        self._ready = True

    async def write(self, data: str) -> None:
        for line in data.splitlines():
            if line.strip():
                self._written.append(json.loads(line))
        self._wrote.set()

    async def end_input(self) -> None:
        return None

    async def close(self) -> None:
        self._closed = True
        self._ready = False
        self._wrote.set()

    def is_ready(self) -> bool:
        return self._ready

    async def _await_write(self, want: dict[str, Any]) -> bool:
        """Wait for the SDK to write the counterpart of a recorded write; map its request id. False on a timeout."""
        kind, rid = _kind(want), _request_id(want)
        deadline = time.monotonic() + WAIT_FOR_WRITE_S
        while True:
            for i, got in enumerate(self._written):
                if _kind(got) != kind:
                    continue
                if kind == "control_response" and rid is not None and _request_id(got) != rid:
                    continue
                del self._written[i]
                mine = _request_id(got)
                if kind.startswith("control_request") and rid is not None and mine is not None:
                    self._ids[rid] = mine
                return True
            if self._closed:
                return False
            self._wrote.clear()
            left = deadline - time.monotonic()
            if left <= 0:
                return False
            with contextlib.suppress(asyncio.TimeoutError):
                await asyncio.wait_for(self._wrote.wait(), timeout=left)

    def read_messages(self) -> AsyncIterator[dict[str, Any]]:
        async def gen() -> AsyncIterator[dict[str, Any]]:
            for ev in self._events:
                msg = ev["msg"]
                if ev["dir"] == "w":
                    if not await self._await_write(msg):
                        if not self._closed:
                            self._problems.append(f"the SDK never wrote its {_kind(msg)} (recorded at {ev['at']} s)")
                        self._mark(None)
                        return
                    self._mark(float(ev["at"]))
                    continue
                # No sooner than recorded: hooks and readers keep time, so a replay faster than its recording would
                # be a different run.
                wait = self._due(float(ev["at"])) - time.time()
                if wait > 0:
                    await asyncio.sleep(wait)
                self._mark(float(ev["at"]))
                out = self._remap(msg)
                if out.get("type") == "control_response":
                    r = out.get("response") or {}
                    if r.get("request_id") in self._ids:
                        r["request_id"] = self._ids[r["request_id"]]
                yield out
            self._mark(None)
            for left in self._written:
                self._problems.append(f"the SDK wrote a {_kind(left)} the recording has no counterpart for")

        return gen()


# Transcript entries kept whole; any other is kept as its type, date and ids only, since some carry Claude Code's
# own prompt (its request shapes, prompt snapshots, skill listings), which a recording has no business holding.
KEPT_TYPES = {"user", "assistant", "summary", "result"}
STUB_KEYS = ("type", "subtype", "timestamp", "uuid", "parentUuid", "sessionId", "isSidechain", "agentId")


def _kept(line: str) -> str:
    try:
        e = json.loads(line)
    except ValueError:
        return line
    if not isinstance(e, dict) or e.get("type") in KEPT_TYPES:
        return line
    stub = {k: e[k] for k in STUB_KEYS if k in e}
    if isinstance(e.get("attachment"), dict) and "type" in e["attachment"]:
        stub["attachment"] = {"type": e["attachment"]["type"]}
    return json.dumps(stub)


def _dated(line: str) -> float:
    """When a transcript line was written (recorded time); undated lines count as written at the start."""
    try:
        e = json.loads(line)
        return datetime.fromisoformat(str(e["timestamp"]).replace("Z", "+00:00")).timestamp()
    except (ValueError, KeyError, TypeError):
        return 0.0


def _shifted(line: str, marks: list[tuple[float, float]]) -> str:
    """A transcript line with its `timestamp` moved onto the replay's clock (see `replaying`); a line that isn't
    JSON, or has no date, kept as it is."""
    try:
        e = json.loads(line)
    except ValueError:
        return line
    ts = e.get("timestamp") if isinstance(e, dict) else None
    if not isinstance(ts, str) or not marks:
        return line
    try:
        at = datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return line
    # Between the replayed messages recorded either side of it, in proportion; past the last, the recorded gap.
    ordered = sorted(marks)
    before = [m for m in ordered if m[0] <= at]
    after = [m for m in ordered if m[0] > at]
    if not before:
        when_s = ordered[0][1] - (ordered[0][0] - at)
    elif not after:
        when_s = before[-1][1] + (at - before[-1][0])
    else:
        (r0, p0), (r1, p1) = before[-1], after[0]
        when_s = p0 + (at - r0) * max(p1 - p0, 0.0) / (r1 - r0)
    when = datetime.fromtimestamp(when_s, UTC)
    e["timestamp"] = when.strftime("%Y-%m-%dT%H:%M:%S.") + f"{when.microsecond // 1000:03d}Z"
    return json.dumps(e)


def _connections(events: list[dict[str, Any]]) -> list[list[dict[str, Any]]]:
    """A recording's events split by connection: each starts with the SDK's initialize request."""
    out: list[list[dict[str, Any]]] = []
    for ev in events:
        if ev["dir"] == "w" and _kind(ev["msg"]) == "control_request:initialize":
            out.append([])
        if out:
            out[-1].append(ev)
    return out


class Player:
    """A recording being played back: its connections in order, and its transcripts restored under `home` as Claude
    Code had written them by each message. `state` is where it has got to, for the next of several processes that
    play one recording."""

    def __init__(self, path: Path, home: Path, state: dict[str, Any] | None = None) -> None:
        raw = path.read_text().replace(CWD, json.dumps(os.getcwd())[1:-1])
        raw = raw.replace(CWD_DASHED, os.getcwd().replace("/", "-")).replace(HOME_DASHED, str(home).replace("/", "-"))
        cassette = json.loads(raw)
        state = state or {}
        self.home, self.old = home, cassette["home"]
        self.problems: list[str] = []
        self.started = float(cassette.get("started") or time.time())
        self.lines = {
            rel: text.replace(self.old, str(home)).splitlines() for rel, text in cassette["transcripts"].items()
        }
        self.written: dict[str, int] = state.get("written") or dict.fromkeys(self.lines, 0)
        # (recorded time, replay time) of each recorded message as it was replayed: a transcript entry is dated on
        # the replay's clock at the replay time of the last message recorded before it, plus the gap between them. A
        # replay runs faster than its recording, so one shift for all would date a resumed run's earlier entries
        # after its start, and the second run would count them again.
        self.marks: list[tuple[float, float]] = [(a, b) for a, b in state.get("marks", [])]
        self.clock: float | None = state.get("clock")  # the replay's start, matched to the recorded one
        self.conns = _connections(cassette["events"])
        self.first_at = float(self.conns[0][0]["at"]) if self.conns else 0.0
        self.opened = int(state.get("opened", 0))
        self.next_open = float("inf")  # when the next connection opens: a connection's end writes up to it

    def state(self) -> dict[str, Any]:
        return {"written": self.written, "marks": self.marks, "clock": self.clock, "opened": self.opened}

    def open(self) -> ReplayTransport:
        """The next connection."""
        if self.opened >= len(self.conns):
            self.problems.append("the SDK started more connections than the recording holds")
            return ReplayTransport([], self._remap, self.problems)
        conn = self.conns[self.opened]
        self.opened += 1
        self.clock = self.clock or time.time()
        at = self.started + float(conn[0]["at"])
        self.marks.append((at, time.time()))
        self._write(at)
        later = self.conns[self.opened:]
        self.next_open = self.started + float(later[0][0]["at"]) if later else float("inf")
        return ReplayTransport(conn, self._remap, self.problems, self._mark, self._due)

    def unopened(self) -> int:
        return len(self.conns) - self.opened

    def _mark(self, at: float | None) -> None:
        """A recorded message replayed now (`at`, recorded seconds), or its connection done (None): the transcripts
        then hold what Claude Code had written by then, as hooks and readers read them as the run goes."""
        if at is None:
            self._write(self.next_open)
            return
        self.marks.append((self.started + at, time.time()))
        self._write(self.started + at)

    def _due(self, at: float) -> float:
        # FAST=1 replays as fast as the SDK takes it: a run that follows another closer than it did when recorded.
        return self.clock + (at - self.first_at) if self.clock and not os.environ.get("FAST") else 0.0

    def _write(self, until: float) -> None:
        """Append to each transcript, in order, its lines dated up to `until` (recorded time) not yet written."""
        for rel, all_lines in self.lines.items():
            n = self.written[rel]
            new = []
            while n < len(all_lines) and _dated(all_lines[n]) <= until:
                new.append(_shifted(all_lines[n], self.marks))
                n += 1
            if new:
                f = self.home / rel
                f.parent.mkdir(parents=True, exist_ok=True)
                with f.open("a") as fh:
                    fh.write("\n".join(new) + "\n")
                self.written[rel] = n

    def _remap(self, msg: dict[str, Any]) -> dict[str, Any]:
        return json.loads(json.dumps(msg).replace(self.old, str(self.home)))


@contextlib.contextmanager
def replaying(path: Path, home: Path) -> Iterator[list[str]]:
    """Play `path` back to every SDK run inside the block; its transcripts are restored under `home`. Yields the
    problems found (writes the SDK never made, or made with no counterpart), filled in as the block runs."""
    player = Player(path, home)
    original = _subprocess.SubprocessCLITransport

    def factory(*_args: Any, **_kwargs: Any) -> ReplayTransport:
        return player.open()

    _subprocess.SubprocessCLITransport = factory  # type: ignore[assignment, misc]
    _oneshot.SubprocessCLITransport = factory  # type: ignore[assignment, misc]
    try:
        yield player.problems
    finally:
        _subprocess.SubprocessCLITransport = original
        _oneshot.SubprocessCLITransport = original
        if player.unopened():
            player.problems.append(f"{player.unopened()} recorded connection(s) were never opened")
