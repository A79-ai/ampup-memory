"""The async clients: `AsyncAmpUpMemory` and `AsyncMemory`, for asyncio apps (FastAPI, LlamaIndex Workflows, ...).

    from ampup_memory import AsyncMemory
    async with AsyncMemory() as m:
        alice = m.for_user("alice@example.com")
        await alice.add("Alice wants her reports in euros.")
        await alice.search("reports")

Every method is its sync twin's, awaited: the same arguments, answers and errors. None is written twice. An async
method runs the sync method itself (`_twin`), with a stand-in for its `httpx.Client` (`_Wire`) that stops it where it
would send a request; the request goes out on an `httpx.AsyncClient`, and the sync method, run again, reads the
response. So how a request is built and how its answer is read is only ever in `client.py` and `local.py`; a method
added to a client there needs one line here.

Nothing blocks the event loop: what isn't HTTP (starting and stopping the local server, reading and renewing the
sign-in) runs in a thread. A client works in any event loop, though an `httpx.AsyncClient` works in one: it keeps one for
each (`_Connections`), so a module's global outlives an `asyncio.run()` or a test's loop.
"""

from __future__ import annotations

import asyncio
import functools
import os
import threading
from collections.abc import Callable, Coroutine
from concurrent.futures import Future
from typing import Any, Concatenate, ParamSpec, TypeVar, cast

import httpx

from ampup_memory import credentials
from ampup_memory import local as _local
from ampup_memory.client import (
    INGEST_BATCH,
    Advice,
    AmpUpMemory,
    AmpUpMemoryError,
    Episode,
    Session,
    Tenants,
    _http_settings,
    _identity,
)
from ampup_memory.local import Memory, _folder, _Notes

P = ParamSpec("P")
R = TypeVar("R")
S = TypeVar("S")


class _Unsent(BaseException):
    """A sync method reached a request with no response yet (a BaseException: no method's own handling takes it)."""

    def __init__(self, method: str, url: str, options: dict[str, Any]) -> None:
        super().__init__(method, url)
        self.method, self.url, self.options = method, url, options


class _Wire:
    """In place of a sync client's `httpx.Client`: hands back what the async one got, in order, then raises
    `_Unsent`."""

    def __init__(self, base_url: httpx.URL | str, got: list[httpx.Response | httpx.HTTPError]) -> None:
        self.base_url = base_url
        self._got = iter(got)

    def request(self, method: str, url: str, **options: Any) -> httpx.Response:
        for r in self._got:
            if isinstance(r, httpx.HTTPError):
                raise r
            return r
        raise _Unsent(method, url, options)


def _twin(method: Callable[Concatenate[S, P], R]) -> Callable[Concatenate[Any, P], Coroutine[Any, Any, R]]:
    """The async twin of a sync class's `method`, for an async class whose `_run` runs a function on that sync class."""

    @functools.wraps(method)
    async def call(self: Any, *args: P.args, **kwargs: P.kwargs) -> R:
        return cast(R, await self._run(lambda sync: method(sync, *args, **kwargs)))

    return cast(Callable[Concatenate[Any, P], Coroutine[Any, Any, R]], call)


class _Connections:
    """A client's connections, shared with its copies: an `httpx.AsyncClient` for each event loop that uses it."""

    def __init__(self, **settings: Any) -> None:
        self._settings = settings
        # The first is made now, for whichever loop comes first: a bad setting fails here, as it does in the sync client.
        self._of: dict[asyncio.AbstractEventLoop | None, httpx.AsyncClient] = {None: httpx.AsyncClient(**settings)}
        self._closed = False

    def here(self) -> httpx.AsyncClient:
        """The running loop's."""
        if self._closed:
            raise RuntimeError("Cannot send a request, as the client has been closed.")  # httpx's own words
        loop = asyncio.get_running_loop()
        http = self._of.get(loop)
        if http is None:
            for gone in [x for x in list(self._of) if x is not None and x.is_closed()]:
                self._of.pop(gone, None)  # its connections died with it
            http = self._of.pop(None) if None in self._of else httpx.AsyncClient(**self._settings)
            self._of[loop] = http
        return http

    def move(self, url: str) -> None:
        """The server is at `url` now."""
        self._settings["base_url"] = url
        for http in list(self._of.values()):
            http.base_url = httpx.URL(url)

    async def close(self) -> None:
        self._closed = True
        here = asyncio.get_running_loop()
        mine = [http for loop, http in self._of.items() if loop is None or loop is here]
        self._of.clear()  # another loop's can't be closed from here: they go with it
        for http in mine:
            await http.aclose()


class AsyncAmpUpMemory:
    """`AmpUpMemory` for async code: the same methods, awaited. Close it with `await close()` or `async with`."""

    def __init__(
        self,
        server: str,
        token: str | None,
        *,
        org: str | None = None,
        team: str | None = None,
        tenant: str | None = None,
        tenant_name: str | None = None,
        user: str | None = None,
        user_email: str | None = None,
        user_name: str | None = None,
        timeout: float = 60,
    ) -> None:
        """As `AmpUpMemory(...)`."""
        who = _identity(org, team, tenant, tenant_name, user, user_email, user_name)
        self._http = _Connections(**_http_settings(server, token, timeout))
        self._owns_http = True
        self._set_sync(_sync(who, tenant, tenant_name))

    def _set_sync(self, sync: AmpUpMemory) -> None:
        self._sync = sync  # the sync client whose methods these run: who it is for, and no connection
        self.tenants = AsyncTenants(self)

    @classmethod
    async def from_profile(cls, context: str | None = None, *, timeout: float = 60) -> AsyncAmpUpMemory:
        """The server, org, team and sign-in that `ampup-memory-client join` saved for a context."""

        def make() -> AsyncAmpUpMemory:
            p = credentials.load_profile(context)
            return cls(p.server, p.token, org=p.org, team=p.team, timeout=timeout)

        return await asyncio.to_thread(make)

    @classmethod
    async def connect(cls, *, timeout: float = 60) -> AsyncAmpUpMemory:
        """The memory this machine's agents use, found as `AmpUpMemory.connect()` finds it."""

        def make() -> AsyncAmpUpMemory:
            e = credentials.endpoint()
            return cls(e.server, e.token, org=e.org, team=e.team, timeout=timeout)

        return await asyncio.to_thread(make)

    def for_tenant(self, tenant: str, *, name: str | None = None) -> AsyncAmpUpMemory:
        """As `AmpUpMemory.for_tenant`: a copy for another tenant, on this client's connections. Not awaited."""
        return self._copy(self._sync.for_tenant(tenant, name=name))

    def for_user(self, user: str, *, email: str | None = None, name: str | None = None) -> AsyncAmpUpMemory:
        """As `AmpUpMemory.for_user`: a copy for one user, on this client's connections. Not awaited."""
        return self._copy(self._sync.for_user(user, email=email, name=name))

    def _copy(self, sync: AmpUpMemory) -> AsyncAmpUpMemory:
        c = object.__new__(type(self))
        c.__dict__.update(self.__dict__)
        c._owns_http = False
        c._set_sync(sync)
        return c

    async def close(self) -> None:
        """Close the connections; a copy from `for_tenant` or `for_user` leaves them to the client it came from."""
        if self._owns_http:
            await self._http.close()

    async def __aenter__(self) -> AsyncAmpUpMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.close()

    async def _connected(self) -> httpx.AsyncClient:
        return self._http.here()

    async def _run(self, fn: Callable[[AmpUpMemory], R]) -> R:
        """`fn(client)` for the sync client this one stands for, its requests sent here (see the module's text)."""
        http = await self._connected()
        got: list[httpx.Response | httpx.HTTPError] = []
        while True:
            sync = self._sync._copy(self._sync._headers, self._sync._tenant, self._sync._tenant_name)
            sync._http = cast(httpx.Client, _Wire(http.base_url, got))
            try:
                return fn(sync)
            except _Unsent as u:
                ask = u
            try:
                got.append(await http.request(ask.method, ask.url, **ask.options))
            except httpx.HTTPError as e:
                got.append(e)

    async def ingest(self, episodes: list[Episode]) -> list[str]:
        """Commit episodes in batches of 500; the ids of all of them. Needs an ingest or admin key."""
        ids: list[str] = []
        for i in range(0, len(episodes), INGEST_BATCH):
            batch = episodes[i : i + INGEST_BATCH]
            ids += await self._run(lambda sync, batch=batch: sync.ingest(batch))  # type: ignore[misc]
        return ids

    async def session(self, task: str, *, harness: str | None = None) -> AsyncSession:
        """As `AmpUpMemory.session`: start a session for `task`; its opening advice is `session.opening`."""
        s = await self._run(lambda sync: sync.session(task, harness=harness))
        return AsyncSession(self, s.id, s.task, s.opening)

    me = _twin(AmpUpMemory.me)
    remember = _twin(AmpUpMemory.remember)
    forget = _twin(AmpUpMemory.forget)
    search = _twin(AmpUpMemory.search)
    query = _twin(AmpUpMemory.query)
    episode = _twin(AmpUpMemory.episode)
    call_tool = _twin(AmpUpMemory.call_tool)
    end_session = _twin(AmpUpMemory.end_session)
    advice = _twin(AmpUpMemory.advice)
    reward = _twin(AmpUpMemory.reward)


def _sync(headers: dict[str, str], tenant: str | None, tenant_name: str | None) -> AmpUpMemory:
    """A sync client with an identity and no connection."""
    c = object.__new__(AmpUpMemory)
    c._http = cast(httpx.Client, _Wire("", []))
    return c._copy(headers, tenant, tenant_name)


class AsyncTenants:
    """`Tenants` for async code: `AsyncAmpUpMemory.tenants`."""

    def __init__(self, memory: AsyncAmpUpMemory) -> None:
        self._memory = memory

    async def _run(self, fn: Callable[[Tenants], R]) -> R:
        return await self._memory._run(lambda sync: fn(sync.tenants))

    ensure = _twin(Tenants.ensure)
    get = _twin(Tenants.get)
    list = _twin(Tenants.list)
    delete = _twin(Tenants.delete)
    forget_user = _twin(Tenants.forget_user)


class AsyncSession:
    """`Session` for async code: from `await AsyncAmpUpMemory.session(...)`."""

    def __init__(self, memory: AsyncAmpUpMemory, session_id: str, task: str, opening: Advice) -> None:
        self._memory = memory
        self.id = session_id
        self.task = task
        self.opening = opening

    async def _run(self, fn: Callable[[Session], R]) -> R:
        return await self._memory._run(lambda sync: fn(Session(sync, self.id, self.task, self.opening)))

    advice = _twin(Session.advice)
    end = _twin(Session.end)


class _NotesOn(_Notes):
    """`_Notes` over the sync client it is given."""

    def __init__(self, sync: AmpUpMemory) -> None:
        self._sync = sync

    def _call(self, fn: Any) -> Any:
        return fn(self._sync)


class _AsyncNotes:
    """`add`, `search`, `get` and `forget`, awaited."""

    async def _run(self, fn: Callable[[_Notes], R]) -> R:
        raise NotImplementedError

    add = _twin(_Notes.add)
    search = _twin(_Notes.search)
    get = _twin(_Notes.get)
    forget = _twin(_Notes.forget)


# The servers' Memory objects, held until closed: one whose AsyncMemory was dropped without close() is still closed at
# exit (local.py's atexit), and its server with it.
_held: set[Memory] = set()


class AsyncMemory(_AsyncNotes):
    """`Memory` for async code: AmpUp Memory in a folder of this project, the engine run for you. The same arguments,
    folder and server (one per folder, shared with any `Memory` on it).

    Making one starts nothing, so it can be a module's global: the server starts, in a thread, at `async with` or the
    first call, and calls made meanwhile wait for it. `client` is the full `AsyncAmpUpMemory` client for the rest of
    the API (sessions, advice, `query`)."""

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
        self._closed = False
        self.url = ""  # known once the server has started
        self.client: AsyncAmpUpMemory = _LocalClient(self)
        self._memory: Memory | None = None  # what starts, shares and stops the server
        self._http: _Connections | None = None
        self._starts = 0
        self._starting: Future[None] | None = None  # a thread's, so any loop's calls can wait for it
        self._lock = threading.Lock()  # around looking at _starting and setting it, never around the start

    def __repr__(self) -> str:
        return f"AsyncMemory({self.path!r}, url={self.url!r})"

    async def __aenter__(self) -> AsyncMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        await self._connected()
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.close()

    def for_user(self, user: str) -> AsyncUserMemory:
        """As `Memory.for_user`: the memory of one of your app's users, named by email. Not awaited."""
        return AsyncUserMemory(self, user)

    async def close(self) -> None:
        """Let go of the server; the last `Memory` or `AsyncMemory` on this folder in any process stops it. The
        server is let go at exit too."""
        if self._closed:
            return
        self._closed = True
        with self._lock:
            starting = self._starting
        if starting is not None:
            await asyncio.wait([asyncio.wrap_future(starting)])
        try:
            if self._http is not None:
                await self._http.close()
        finally:
            if self._memory is not None:
                await asyncio.to_thread(self._memory.close)
                _held.discard(self._memory)

    async def _connected(self) -> httpx.AsyncClient:
        """The connection to the server, started if it hasn't been."""
        await self._start_after(0)
        return cast(_Connections, self._http).here()

    async def _start_after(self, starts: int) -> None:
        """Start the server, unless it has been since the caller counted `starts`. Calls that find it down together
        wait for one start; one that is cancelled leaves it to the others."""
        with self._lock:
            waiting = None
            if self._starts == starts and not self._closed:
                if self._starting is None or self._starting.done():
                    self._starting = Future()
                    self._starting.set_running_or_notify_cancel()  # so a waiting call's cancellation can't cancel it
                    threading.Thread(target=self._start, args=(self._starting,), name="ampup-memory-start").start()
                waiting = self._starting
        if waiting is not None:
            await asyncio.wrap_future(waiting)
        if self._closed:
            raise AmpUpMemoryError(0, f"{self!r} is closed")

    def _start(self, done: Future[None]) -> None:
        try:
            self._start_now()
        except BaseException as e:  # noqa: BLE001 (raised in the calls that wait for it)
            done.set_exception(e)
        else:
            done.set_result(None)

    def _start_now(self) -> None:
        """In a thread: `Memory()`'s own start, or its restart of a server that went away."""
        m = self._memory
        if m is None:
            m = Memory(self.path, env=self._env, port=self._port, timeout=self._timeout)
            _held.add(m)
            # Never through a proxy from the environment, as Memory()'s.
            self._http = _Connections(**_http_settings(m.url, None, self._timeout), trust_env=False)
            self._memory = m
        else:
            with _local._lock:
                if m.client is not None:
                    m.client.close()
                m._connect()
            cast(_Connections, self._http).move(m.url)
        self.url = m.url
        self._starts += 1

    async def _run(self, fn: Callable[[_Notes], R]) -> R:
        return await self._use(lambda sync: fn(_NotesOn(sync)))

    async def _use(self, fn: Callable[[AmpUpMemory], R]) -> R:
        """`fn` on the server, started again once if it went away: what `Memory._call` does."""
        await self._connected()
        starts = self._starts
        try:
            return await self.client._run(fn)
        except AmpUpMemoryError as e:
            if e.status != 0 or not isinstance(e.__cause__, httpx.ConnectError):
                raise
        await self._start_after(starts)
        return await self.client._run(fn)


class _LocalClient(AsyncAmpUpMemory):
    """`AsyncMemory.client`: on that memory's server and connections, whichever port it is on."""

    def __init__(self, memory: AsyncMemory) -> None:
        self._memory = memory
        self._owns_http = False
        self._set_sync(_sync({}, None, None))

    async def _connected(self) -> httpx.AsyncClient:
        return await self._memory._connected()


class AsyncUserMemory(_AsyncNotes):
    """One user's memory in an `AsyncMemory`: made by `AsyncMemory.for_user`."""

    def __init__(self, memory: AsyncMemory, user: str) -> None:
        self._memory = memory
        self.user = user
        memory.client.for_user(user)  # refuse a name that is no email now, not at the first call

    def __repr__(self) -> str:
        return f"{self._memory!r}.for_user({self.user!r})"

    @property
    def client(self) -> AsyncAmpUpMemory:
        """The full client as this user: sessions, advice, `query`."""
        return self._memory.client.for_user(self.user)

    async def _run(self, fn: Callable[[_Notes], R]) -> R:
        return await self._memory._use(lambda sync: fn(_NotesOn(sync.for_user(self.user))))
