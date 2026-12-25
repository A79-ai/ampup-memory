"""`Memory()`: AmpUp Memory in a folder of your project, with no server to start, no model, no account and nothing
leaving the machine.

    from ampup_memory import Memory
    m = Memory()                                   # ./.ampup-memory/, or Memory("path"), or AMPUP_MEMORY_DIR
    m.add("The Acme renewal is owned by Priya.")
    m.search("Acme renewal")                       # [{"text": "The Acme renewal is owned by Priya.", ...}]

It runs the engine itself, `ampup-memory serve --local <folder>`, as a child process on a free port of 127.0.0.1 and
talks to it over HTTP. The server comes with `pip install "ampup-memory[local]"` (the ampup-memory-cli package): its
launcher downloads the server of its release once, the first time one is needed, and checks it against the sha256 the
package was built with. After that nothing is downloaded.

The child gets none of the app's environment but HOME, PATH, TMPDIR and the locale, and is pinned to keep everything
on the machine: no model (AMPUP_MEMORY_LLM=off), no embeddings (AMPUP_MEMORY_EMBED=off; HF_HUB_OFFLINE=1 for engines
that don't know it yet), so an OPENAI_API_KEY, OPENROUTER_API_KEY or proxy setting of the app's never reaches it.
Search ranks by keyword (an engine from before AMPUP_MEMORY_EMBED=off uses a local embedding model already on the
machine, if there is one, and downloads none). To give it a model: `Memory(env={"AMPUP_MEMORY_LLM": "ollama"})`.

One server per folder: a second `Memory()` on the same folder, in this process or another, uses the one already
running. Which server serves the folder is checked, not assumed: the pid recorded in `<folder>/.sdk/server.json` must
be the one holding the folder's lock (`<folder>/.lock`, which the engine writes) and be running `serve --local` on that
folder, and its `/ready` must answer on the recorded port. The last `Memory` on a folder to close (or its process to
exit) stops the server. macOS and Linux.
"""

from __future__ import annotations

import atexit
import errno
import importlib
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time
import weakref
from typing import Any, cast

import httpx

from ampup_memory.client import AmpUpMemory, AmpUpMemoryError

# The child's environment: these of the app's, and nothing else.
_PASS = ("HOME", "PATH", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "USER", "LOGNAME")
# Pinned so nothing leaves the machine, whatever the app's environment holds.
_PINNED = {
    "AMPUP_MEMORY_LLM": "off",
    "AMPUP_MEMORY_EMBED": "off",  # keyword search only: no ONNX Runtime or model download, no remote embeddings
    "HF_HUB_OFFLINE": "1",  # the same, for an engine from before AMPUP_MEMORY_EMBED=off
}
_START_TIMEOUT = 120.0
_STOP_TIMEOUT = 15.0

_lock = threading.Lock()
_open: weakref.WeakSet[Memory] = weakref.WeakSet()
_users: dict[str, int] = {}  # folder -> open Memory objects on it in this process


class _Notes:
    """`add`, `search`, `get` and `forget`, over whichever client `_call` runs them with."""

    def _call(self, fn: Any) -> Any:
        raise NotImplementedError

    def add(self, text: str, *, source: str = "memory", document: str | None = None) -> str | None:
        """Keep `text`; its id (for `get` and `forget`), or None when the server queued it. `source` says where it
        came from; `document` names a document it belongs to."""
        out = self._call(lambda c: c.remember(source, text, document=document))
        return cast("str | None", out.get("episode_id"))

    def search(self, query: str, k: int = 10) -> list[dict[str, Any]]:
        """Up to `k` matches for `query`, best first: the kept text that matches, then facts that no shown text
        says (with no model, there are none). Each is a dict with `text`, `id` (what `get` and `forget` take),
        `score` and `type` ("passage" or "fact"), and the server's own fields."""
        res = self._call(lambda c: c.search(query, k))
        rows: list[dict[str, Any]] = []
        for p in [*(res.get("named") or []), *(res.get("passages") or [])]:
            rows.append(
                {**p, "type": "passage", "text": p.get("text") or p.get("title") or "", "id": p.get("episode_id")}
            )
        for h in res.get("hits") or []:
            hit = cast(dict[str, Any], h)
            value = hit.get("value")
            if isinstance(value, str) and value:
                text = value
            else:
                text = hit.get("quote") or " ".join(str(hit.get(f, "")) for f in ("entity", "predicate", "value"))
            src = hit.get("source")
            episode = (src.get("episode_id") if isinstance(src, dict) else None) or next(
                iter(hit.get("source_episodes") or []), None
            )
            rows.append({**hit, "type": "fact", "text": text, "id": episode or hit.get("fact_id")})
        return rows[:k]

    def get(self, id: str) -> str | None:
        """The text kept under `id`, or None if there is none."""
        return cast("str | None", self._call(lambda c: c.episode(id)))

    def forget(self, id: str) -> None:
        """Forget what was kept under `id`: it is no longer found or served."""
        self._call(lambda c: c.forget(id))


class Memory(_Notes):
    """AmpUp Memory in a folder of this project, the engine run for you: `add`, `search`, `get`, `forget`.

    `path` is the folder (created if missing): default `AMPUP_MEMORY_DIR`, else `./.ampup-memory/` in the current
    directory. It is kept apart from personal mode's `~/.ampup-memory`. `env` adds settings for the server (a model:
    `{"AMPUP_MEMORY_LLM": "ollama"}`) over the pinned ones; it applies when this call starts the server. `port`
    picks the server's port (default: a free one). `client` is the full `AmpUpMemory` client for the rest of the API
    (sessions, advice, `query`)."""

    def __init__(
        self,
        path: str | os.PathLike[str] | None = None,
        *,
        env: dict[str, str] | None = None,
        port: int | None = None,
        timeout: float = 60,
    ) -> None:
        self.path = _folder(path)
        self._env = dict(env or {})
        self._port = port
        self._timeout = timeout
        self._pid = os.getpid()
        self._closed = False
        self.url = ""
        self.client: AmpUpMemory | None = None
        with _lock:
            self._connect()
            _users[self.path] = _users.get(self.path, 0) + 1
            _open.add(self)

    def __repr__(self) -> str:
        return f"Memory({self.path!r}, url={self.url!r})"

    def __enter__(self) -> Memory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def for_user(self, user: str) -> UserMemory:
        """The memory of one of your app's users, named by email (an id of your own works as one:
        `f"{user_id}@users.local"`): the same `add`, `search`, `get` and `forget`. What it adds is that user's alone; it
        also finds what this `Memory` adds, which everyone's reads. Your app says who the user is: sign them in first.
        It uses this `Memory`'s server, so there is nothing to close."""
        return UserMemory(self, user)

    def close(self) -> None:
        """Let go of the server; the last `Memory` on this folder in any process stops it. Called at exit too."""
        with _lock:
            if self._closed:
                return
            self._closed = True
            _open.discard(self)
            if self.client is not None:
                self.client.close()
            if os.getpid() != self._pid:
                return  # a forked child's copy: the server is its parent's to stop
            _users[self.path] = _users.get(self.path, 1) - 1
            if _users[self.path] > 0:
                return
            del _users[self.path]
            _release(self.path)

    def _call(self, fn: Any) -> Any:
        if self._closed or self.client is None:
            raise AmpUpMemoryError(0, f"{self!r} is closed")
        try:
            return fn(self.client)
        except AmpUpMemoryError as e:
            # The server went away (the process that last used it stopped it, or it was killed): start it again once.
            if e.status != 0 or not isinstance(e.__cause__, httpx.ConnectError):
                raise
        with _lock:
            self.client.close()
            self._connect()
        return fn(self.client)

    def _connect(self) -> None:
        port = _ensure_server(self.path, self._env, self._port)
        self.url = f"http://127.0.0.1:{port}"
        client = AmpUpMemory(self.url, None, timeout=self._timeout)
        # Never through a proxy from the environment: the server is on this machine, and its traffic stays here.
        client._http.close()
        client._http = httpx.Client(
            base_url=self.url, headers=client._http.headers, timeout=self._timeout, trust_env=False
        )
        self.client = client


class UserMemory(_Notes):
    """One user's memory in a `Memory`: made by `Memory.for_user`."""

    def __init__(self, memory: Memory, user: str) -> None:
        self._memory = memory
        self.user = user
        if memory.client is not None:
            memory.client.for_user(user)  # refuse a name that is no email now, not at the first call

    def __repr__(self) -> str:
        return f"{self._memory!r}.for_user({self.user!r})"

    @property
    def client(self) -> AmpUpMemory:
        """The full client as this user: sessions, advice, `query`. Get it again after the server restarts."""
        if self._memory._closed or self._memory.client is None:
            raise AmpUpMemoryError(0, f"{self._memory!r} is closed")
        return self._memory.client.for_user(self.user)

    def _call(self, fn: Any) -> Any:
        return self._memory._call(lambda c: fn(c.for_user(self.user)))


def _folder(path: str | os.PathLike[str] | None) -> str:
    """The folder `Memory(path)` keeps its data in."""
    if sys.platform == "win32":
        raise AmpUpMemoryError(0, "Memory() runs on macOS and Linux; on Windows, connect AmpUpMemory to a server")
    folder = path if path is not None else os.environ.get("AMPUP_MEMORY_DIR") or ".ampup-memory"
    return os.path.realpath(os.path.expanduser(os.fspath(folder)))


def _close_all() -> None:
    for m in list(_open):
        try:
            m.close()
        except Exception:  # noqa: BLE001, S110 (at exit, best effort)
            pass


atexit.register(_close_all)


# The folder's state, under <folder>/.sdk: server.json (the server's pid and port), lock (taken around starting and
# stopping), clients/<pid> (each process using it) and serve.log (the server's output).


def _sdk_dir(path: str) -> str:
    return os.path.join(path, ".sdk")


class _FolderLock:
    def __init__(self, path: str) -> None:
        import fcntl

        self._fcntl = fcntl
        os.makedirs(_sdk_dir(path), exist_ok=True)
        self._f = open(os.path.join(_sdk_dir(path), "lock"), "a")  # noqa: SIM115

    def __enter__(self) -> None:
        self._fcntl.flock(self._f, self._fcntl.LOCK_EX)

    def __exit__(self, *exc: object) -> None:
        self._fcntl.flock(self._f, self._fcntl.LOCK_UN)
        self._f.close()


def _ensure_server(path: str, env: dict[str, str], port: int | None) -> int:
    """The port of the server serving `path`: the running one, checked to be that folder's, or one started now. This
    process is recorded as using it."""
    os.makedirs(path, exist_ok=True)
    ignore = os.path.join(path, ".gitignore")
    if not os.path.exists(ignore):
        with open(ignore, "w") as f:
            f.write("# AmpUp Memory's data (ampup_memory.Memory): not for version control\n*\n")
    with _FolderLock(path):
        running = _running(path)
        if running is None:
            owner = _lock_pid(path)
            if owner and _alive(owner) and _serves(owner, path):
                ours = (_state(path) or {}).get("pid") == owner
                why = "isn't answering on its port" if ours else "wasn't started by Memory()"
                raise AmpUpMemoryError(
                    0,
                    f"{path} is served by another ampup-memory process (pid {owner}) that {why}: stop it (kill "
                    f"{owner}), or connect to it with AmpUpMemory('http://127.0.0.1:<its port>', None)",
                )
            running = _start(path, env, port)
        clients = os.path.join(_sdk_dir(path), "clients")
        os.makedirs(clients, exist_ok=True)
        open(os.path.join(clients, str(os.getpid())), "w").close()
        return running


def _release(path: str) -> None:
    """This process no longer uses `path`'s server; stop it if no other live process does."""
    try:
        lock = _FolderLock(path)
    except OSError:
        return
    with lock:
        clients = os.path.join(_sdk_dir(path), "clients")
        try:
            os.remove(os.path.join(clients, str(os.getpid())))
        except OSError:
            pass
        others = []
        for name in os.listdir(clients) if os.path.isdir(clients) else []:
            if name.isdigit() and _alive(int(name)):
                others.append(name)
            else:
                try:
                    os.remove(os.path.join(clients, name))
                except OSError:
                    pass
        if others:
            return
        state = _state(path)
        if state and _alive(state["pid"]) and _serves(state["pid"], path):
            _stop(state["pid"])
        try:
            os.remove(os.path.join(_sdk_dir(path), "server.json"))
        except OSError:
            pass


def _state(path: str) -> dict[str, Any] | None:
    try:
        with open(os.path.join(_sdk_dir(path), "server.json")) as f:
            s = json.load(f)
        return s if isinstance(s.get("pid"), int) and isinstance(s.get("port"), int) else None
    except (OSError, ValueError, AttributeError):
        return None


def _lock_pid(path: str) -> int | None:
    """The pid of the ampup-memory process that holds the folder (the engine writes it to <folder>/.lock)."""
    try:
        with open(os.path.join(path, ".lock")) as f:
            return int(f.read().strip() or 0) or None
    except (OSError, ValueError):
        return None


def _alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except OSError as e:
        return e.errno == errno.EPERM
    return True


def _serves(pid: int, path: str) -> bool:
    """Whether process `pid` is an ampup-memory `serve --local` of `path`, by its command line."""
    args = _argv(pid)
    return args is not None and "serve" in args and "--local" in args and path in args


def _argv(pid: int) -> list[str] | None:
    """Process `pid`'s arguments: from /proc on Linux, from the kernel (sysctl KERN_PROCARGS2) on macOS, where `ps`
    may not be allowed to run (a sandboxed app's)."""
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            return f.read().decode(errors="replace").split("\0")
    except OSError:
        pass
    if sys.platform != "darwin":
        return None
    import ctypes

    libc = ctypes.CDLL(None, use_errno=True)
    mib = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN, KERN_PROCARGS2
    size = ctypes.c_size_t(0)
    if libc.sysctl(mib, 3, None, ctypes.byref(size), None, ctypes.c_size_t(0)) != 0:
        return None
    buf = ctypes.create_string_buffer(size.value)
    if libc.sysctl(mib, 3, buf, ctypes.byref(size), None, ctypes.c_size_t(0)) != 0:
        return None
    raw = buf.raw[: size.value]
    # argc, the executable's path, NUL padding, then the arguments (and the environment after them).
    argc = int.from_bytes(raw[:4], sys.byteorder)
    rest = raw[4:]
    rest = rest[rest.find(b"\0") :].lstrip(b"\0")
    return [a.decode(errors="replace") for a in rest.split(b"\0")[:argc]]


def _ready(port: int, timeout: float = 2) -> dict[str, Any] | None:
    try:
        r = httpx.get(f"http://127.0.0.1:{port}/ready", timeout=timeout, trust_env=False)
        body = r.json()
    except (httpx.HTTPError, ValueError):
        return None
    return body if isinstance(body, dict) and "ready" in body else None


def _running(path: str) -> int | None:
    """The port of the server Memory() started for `path`, if it is still the one serving it."""
    s = _state(path)
    if s is None or not _alive(s["pid"]) or _lock_pid(path) != s["pid"] or not _serves(s["pid"], path):
        return None
    deadline = time.monotonic() + _START_TIMEOUT
    while time.monotonic() < deadline:
        r = _ready(s["port"])
        if r is None:
            return None
        if r.get("ready"):
            return cast(int, s["port"])
        time.sleep(0.2)
    return None


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return cast(int, s.getsockname()[1])


def _start(path: str, env: dict[str, str], port: int | None) -> int:
    binary = server_binary()
    child_env = {k: os.environ[k] for k in _PASS if k in os.environ}
    child_env.update(_PINNED)
    child_env.update(env)
    log_path = os.path.join(_sdk_dir(path), "serve.log")
    tries = 1 if port else 3
    last = ""
    for _ in range(tries):
        p = port or _free_port()
        with open(log_path, "wb") as log:
            proc = subprocess.Popen(
                [binary, "serve", "--local", path, "--port", str(p)],
                env=child_env,
                cwd=path,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,  # not stopped by the app's Ctrl-C while other processes use it
            )
        deadline = time.monotonic() + _START_TIMEOUT
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            r = _ready(p, timeout=1)
            if r and r.get("ready") and _lock_pid(path) == proc.pid:
                with open(os.path.join(_sdk_dir(path), "server.json"), "w") as f:
                    json.dump({"pid": proc.pid, "port": p, "binary": binary}, f)
                return p
            time.sleep(0.1)
        else:
            _stop(proc.pid)
            raise AmpUpMemoryError(0, f"the AmpUp Memory server didn't get ready in {_START_TIMEOUT:.0f}s: {log_path}")
        last = _tail(log_path)
        if "port" not in last or ("in use" not in last and "already serving" not in last):
            break  # not a port someone took between our check and its bind: no use trying another
    raise AmpUpMemoryError(0, f"the AmpUp Memory server for {path} didn't start:\n{last}\n(its output: {log_path})")


def _stop(pid: int) -> None:
    try:
        os.kill(pid, signal.SIGTERM)
    except OSError:
        return
    deadline = time.monotonic() + _STOP_TIMEOUT
    while time.monotonic() < deadline:
        try:
            done, _ = os.waitpid(pid, os.WNOHANG)  # our child: reap it
            if done:
                return
        except ChildProcessError:
            # Another process's child: gone, or a zombie waiting for it (whose arguments the kernel no longer has).
            if not _alive(pid) or not (_argv(pid) or [""])[0]:
                return
        time.sleep(0.05)
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


def _tail(path: str, lines: int = 8) -> str:
    try:
        with open(path, errors="replace") as f:
            return "".join(f.readlines()[-lines:]).strip()
    except OSError:
        return ""


def server_binary() -> str:
    """The `ampup-memory` server to run: `AMPUP_MEMORY_BIN` if set, else the one the ampup-memory-cli package
    installed, downloaded now (once, by its launcher, checked against the sha256 it was built with) if it hasn't yet."""
    explicit = os.environ.get("AMPUP_MEMORY_BIN")
    if explicit:
        return explicit
    try:
        cli = importlib.import_module("ampup_memory_cli")
    except ImportError:
        raise AmpUpMemoryError(
            0,
            'Memory() runs the AmpUp Memory server, which comes with `pip install "ampup-memory[local]"` (or set '
            "AMPUP_MEMORY_BIN to an ampup-memory binary)",
        ) from None
    pkg = os.path.dirname(os.path.abspath(cast(str, cli.__file__)))
    try:
        with open(os.path.join(pkg, "release.json"), encoding="utf-8") as f:
            tag = json.load(f)["tag"]
        binary = os.path.join(cli.state_dir(), "bin", tag, "ampup-memory")
    except (OSError, ValueError, KeyError, AttributeError) as e:
        raise AmpUpMemoryError(0, f"the ampup-memory-cli package looks broken ({e}): reinstall it") from e
    if os.path.isfile(binary):
        return binary
    # The launcher's own install: it says what it downloads and its size on one line of stderr, shares one download between
    # processes (its lock, where the package has one), and refuses an archive whose sha256 isn't the one the package
    # was built with. In a child, as the launcher exits on a failure.
    run = (
        "import json, os, ampup_memory_cli as c\n"
        "release = json.load(open(os.path.join(os.path.dirname(c.__file__), 'release.json')))\n"
        "home = os.path.join(c.state_dir(), 'bin', release['tag'])\n"
        "if not os.path.isfile(os.path.join(home, 'ampup-memory')):\n"
        "    (getattr(c, 'install_once', None) or c.install)(release, home)\n"
    )
    # Run from the package's own directory, so `-c` imports nothing from the app's working directory.
    where = os.path.dirname(pkg)
    done = subprocess.run([sys.executable, "-c", run], check=False, cwd=where, stdin=subprocess.DEVNULL)
    if done.returncode != 0 or not os.path.isfile(binary):
        raise AmpUpMemoryError(
            0,
            f"couldn't download the AmpUp Memory {tag} server (see above). It is downloaded once; run "
            "`ampup-memory install` while online to install it beforehand",
        )
    return binary
