"""A thin client for an AmpUp Memory server's HTTP API."""

from __future__ import annotations

import math
from collections.abc import Sequence
from datetime import datetime, timedelta, timezone
from email.utils import parsedate_to_datetime
from typing import Any, Literal, TypedDict, cast
from urllib.parse import quote

import httpx

from ampup_memory import credentials

INGEST_BATCH = 500


class _EpisodeRequired(TypedDict):
    source: str
    body: str
    occurred_at: int  # microseconds since the epoch, see micros()
    acl: list[str]  # at least one reader, never "*"


class Episode(_EpisodeRequired, total=False):
    about: list[str]
    index_text: bool
    document: str


class Hit(TypedDict, total=False):
    entity: str
    predicate: str
    value: Any
    valid_from: str | None
    valid_to: str | None
    fact_id: str
    source_episodes: list[str]
    quote: str | None
    score: float
    written_by: str | None


class SearchResult(TypedDict, total=False):
    """What `search` answers: on the first page, what the query names (`named`) and the source text that matches
    (`passages`: pull requests, tickets, threads, sessions, advice notes, skills, notes), each one item; then the
    facts a graph walk from them reached (`hits`), few where the server extracts none."""

    named: list[dict[str, Any]]  # what the query names, first; each an item, as `passages` are
    passages: list[dict[str, Any]]  # each with its `episode_id`, `kind`, `title`, `text`, `source` and `score`
    hits: list[Hit]  # each with `kind: "fact"`, `source_kind` and `source: {episode_id, source, occurred_at}` too
    cursor: Any  # the next page's cursor, or None
    partial: list[dict[str, Any]]  # what the search left out: each its `part` and `reason`
    groups: list[str]  # the kinds of row, in order of their best
    counts: dict[str, int]  # how many rows of each kind
    ranking: str  # "keyword": the query had no embedding; "partly_keyword": some of the texts had none yet


class Advice(TypedDict, total=False):
    """What the server served: the situation it matched and its advice, both None when it has none yet."""

    situation: str | None
    advice: str | None
    evidence: Any  # how the advice has fared, when it was learned from runs
    skills: list[Any]
    own_situation: str  # your own note, served beside the team's
    advice_pending: str  # still being found: ask again at the next step
    session_id: str  # on a session's opening


Moment = Literal["next", "fork", "stuck", "done"]


class _MessageRequired(TypedDict):
    id: str  # your own id for it, the same each time you send it
    role: Literal["user", "assistant", "tool"]
    content: str


class Message(_MessageRequired, total=False):
    """One message of a session, as `sessions.append` takes it."""

    at: str | int  # when: RFC 3339, or microseconds since the epoch; now if you leave it out
    tool: str  # the tool an assistant message calls, or a tool message answers for


class AmpUpMemoryError(Exception):
    """A failed call: `status` is the HTTP status, or 0 when the server couldn't be reached or didn't answer in time
    (the underlying error is the exception's `__cause__`). `retry_after` is in seconds, on a 429 or 503."""

    def __init__(self, status: int, message: str, retry_after: float | None = None) -> None:
        super().__init__(f"HTTP {status}: {message}" if status else message)
        self.status = status
        self.message = message
        self.retry_after = retry_after


def micros(dt: datetime) -> int:
    """`occurred_at` for an episode: microseconds since the epoch (naive datetimes are taken as local)."""
    return (dt.astimezone() - _EPOCH) // timedelta(microseconds=1)  # exact: no float on the way


_EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)


class AmpUpMemory:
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
        """A client for `server`. A platform key names a `tenant` (its own id for one of its customers) and,
        optionally, the `user` acting in it; see `for_tenant` and `for_user`. On a local server (`serve --local`)
        `user` alone, an email, is the person your app serves."""
        self._http = httpx.Client(**_http_settings(server, token, timeout))
        self._owns_http = True
        self._headers = _identity(org, team, tenant, tenant_name, user, user_email, user_name)
        self._tenant, self._tenant_name = tenant, tenant_name
        self.tenants = Tenants(self)
        self.sessions = Sessions(self)

    @classmethod
    def from_profile(cls, context: str | None = None, *, timeout: float = 60) -> AmpUpMemory:
        """The server, org, team and sign-in that `ampup-memory-client join` saved for a context."""
        p = credentials.load_profile(context)
        return cls(p.server, p.token, org=p.org, team=p.team, timeout=timeout)

    @classmethod
    def connect(cls, *, timeout: float = 60) -> AmpUpMemory:
        """The memory this machine's agents use, found as the plugin finds it: `AMPUP_MEMORY_URL` (with
        `AMPUP_MEMORY_TOKEN`, `AMPUP_MEMORY_ORG` and `AMPUP_MEMORY_TEAM` if set); else, in personal mode, the local
        server (port `AMPUP_MEMORY_LOCAL_PORT`, else personal.json's, else 8080; with `AMPUP_MEMORY_TOKEN` as its key if
        set, for an engine's keyed port); else the CLI's current context."""
        e = credentials.endpoint()
        return cls(e.server, e.token, org=e.org, team=e.team, timeout=timeout)

    def for_tenant(self, tenant: str, *, name: str | None = None) -> AmpUpMemory:
        """A copy of this client for another tenant, as the tenant itself (no user). `name` labels the tenant
        when this request creates it. The copy shares this client's connections: close this one, not the copy."""
        return self._copy(_identity(None, None, tenant, name, None, None, None), tenant, name)

    def for_user(self, user: str, *, email: str | None = None, name: str | None = None) -> AmpUpMemory:
        """A copy of this client for one user. The copy shares this client's connections.

        With a platform key: another user of the same tenant. `email` and `name` describe the user (they are stored
        and kept up to date, never the user's identity).

        On a local server (`serve --local`, no tenant): the person your app serves, named by email (an id of your
        own works as one: `f"{user_id}@users.local"`). What they remember is theirs alone; they also read what was
        kept for everyone. The server takes your app's word for who it is, so sign people in before you name them.
        Any other server refuses it."""
        if self._tenant is None:
            if "x-memstore-org" in self._headers:
                raise ValueError("for_user needs a tenant (a platform key), or a local server, which takes no org")
            return self._copy(_identity(None, None, None, None, user, email, name), None, None)
        headers = _identity(None, None, self._tenant, self._tenant_name, user, email, name)
        return self._copy(headers, self._tenant, self._tenant_name)

    def _copy(self, headers: dict[str, str], tenant: str | None, tenant_name: str | None) -> AmpUpMemory:
        c = object.__new__(AmpUpMemory)
        c._http = self._http
        c._owns_http = False
        c._headers = headers
        c._tenant, c._tenant_name = tenant, tenant_name
        c.tenants = Tenants(c)
        c.sessions = Sessions(c)
        return c

    def close(self) -> None:
        """Close the connections; a copy from `for_tenant` or `for_user` leaves them to the client it came from."""
        if self._owns_http:
            self._http.close()

    def __enter__(self) -> AmpUpMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def _call(
        self, method: str, path: str, body: Any = None, *, params: dict[str, Any] | None = None, scoped: bool = True
    ) -> Any:
        """One request. `scoped=False` leaves out the org, team, tenant and user headers."""
        try:
            r = self._http.request(method, path, json=body, params=params, headers=self._headers if scoped else None)
        except httpx.HTTPError as e:  # not reached, timed out, cut off: no HTTP status
            raise AmpUpMemoryError(0, f"{method} {self._http.base_url}{path}: {type(e).__name__}: {e}") from e
        try:
            data = r.json()
        except ValueError as e:
            data = None
            bad_json: ValueError | None = e
        else:
            bad_json = None
        if r.is_error:
            msg = data.get("error") if isinstance(data, dict) else None
            retry = (data.get("retry_after_secs") if isinstance(data, dict) else None) or r.headers.get("retry-after")
            raise AmpUpMemoryError(r.status_code, msg or r.text or r.reason_phrase, _retry_after(retry))
        if bad_json is not None and r.content.strip():
            raise AmpUpMemoryError(
                r.status_code, f"{method} {self._http.base_url}{path}: answer was not JSON"
            ) from bad_json
        return data

    def _row(self, path: str, *args: Any) -> Any:
        """The row protocol: send one row `[0, *args]`, get back that row's value."""
        out = self._call("POST", path, {"data": [[0, *args]]})["data"][0][1]
        if isinstance(out, dict) and set(out) == {"error"}:
            raise AmpUpMemoryError(200, out["error"])
        return out

    def me(self) -> dict[str, Any]:
        """Who you are: user, groups, scope and memberships."""
        return cast(dict[str, Any], self._call("GET", "/me"))

    def ingest(self, episodes: list[Episode]) -> list[str]:
        """Commit episodes in batches of 500; the ids of all of them. Needs an ingest or admin key."""
        ids: list[str] = []
        for i in range(0, len(episodes), INGEST_BATCH):
            ids += self._call("POST", "/ingest", {"episodes": episodes[i : i + INGEST_BATCH]})["episode_ids"]
        return ids

    def remember(
        self, source: str, body: str, *, acl: list[str] | None = None, document: str | None = None
    ) -> dict[str, Any]:
        """Add a note: `{episode_id, scope, readers}`, or `{queued, message}` when the server queues it."""
        req: dict[str, Any] = {"source": source, "body": body}
        if acl is not None:
            req["acl"] = acl
        if document is not None:
            req["document"] = document
        return cast(dict[str, Any], self._call("POST", "/remember", req))

    def forget(self, episode_id: str) -> str:
        """Forget an episode you wrote; its id."""
        return cast(str, self._call("POST", "/forget", {"episode_id": episode_id})["forgotten"])

    def search(self, query: str, k: int = 10, *, passages: bool = True) -> SearchResult:
        """What best matches `query` (a `SearchResult`): what it names and the source text that matches (`named`,
        `passages`: pull requests, tickets, threads, notes, ...), then the facts reached from them (`hits`). Facts are
        extracted by the server's model: without one (`serve --local` with no model key), or before extraction
        catches up, there may be none. `passages` is still taken and changes nothing: every search searches the
        source text."""
        return cast(SearchResult, self._row("/search", query, k))

    def query(self, q: dict[str, Any]) -> dict[str, Any]:
        """A query-language request, e.g. {"find": "passages", "text": "renewal"}."""
        return cast(dict[str, Any], self._row("/query", q))

    def episode(self, episode_id: str) -> str | None:
        """An episode's text, or None if it doesn't exist or you can't read it."""
        return cast("str | None", self._row("/episode", episode_id))

    def call_tool(self, name: str, arguments: dict[str, Any]) -> str:
        """Call one of the server's MCP tools (`start_session`, `get_advice`, `end_session`, `search_memory`,
        `remember_memory`, ...) over `POST /mcp`, as an agent connected to it would: its text answer. A tool's own
        error raises `AmpUpMemoryError` with status 200."""
        params = {"name": name, "arguments": arguments}
        out = self._call("POST", "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})
        if not isinstance(out, dict):
            raise AmpUpMemoryError(200, f"{name}: not a JSON-RPC answer")
        if out.get("error"):
            raise AmpUpMemoryError(200, f"{name}: {out['error'].get('message', out['error'])}")
        result = out.get("result") or {}
        text = "\n".join(c.get("text", "") for c in result.get("content", []) if c.get("type") == "text")
        if result.get("isError"):
            raise AmpUpMemoryError(200, f"{name}: {text}")
        return text

    # The learning loop: a session per task, advice as it goes, and how it went at the end. Advice is learned from
    # sessions that ended with a reward.

    def session(self, task: str, *, harness: str | None = None) -> Session:
        """Start a session for `task`; its opening advice is `session.opening`.

        `harness` names what runs the session (your app, say). A name ending in ":sdk" marks the session a
        program's: advice isn't learned from it, nor served to it unless the org turns that on. A platform's agent
        sessions use their own harness name, never one ending in ":sdk".
        """
        req: dict[str, Any] = {"context": task}
        if harness is not None:
            req["harness"] = harness
        opening = cast(Advice, self._call("POST", "/sessions", req))
        return Session(self, opening["session_id"], task, opening)

    def end_session(
        self,
        session_id: str,
        outcome: str | None = None,
        reward: float | None = None,
        *,
        transcript: str | None = None,
        reason: str | None = None,
        task: str | None = None,
        usage: dict[str, Any] | None = None,
        keep: bool | None = None,
        graded: bool = False,
    ) -> dict[str, Any]:
        """End a session by its id (from `Session.id`, or one a hook or another process opened): what came of it,
        and a reward from -1 (failed) to 1 (succeeded) if you know it now: with `graded=True`, your program's own
        grade of the run (a task's check, a test's result), which settles how it went; else the agent's word about
        its work. `transcript` is what
        happened; `task` names it if it was opened without one; `usage` what its model calls used (`models`, each
        model's `input`, `cache_write`, `cache_read`, `output` and `calls`; `tool_calls`, `tool_errors`, `tools`).
        `keep=False` keeps nothing of it as the user's memory. `Session.end` is the same for a session you hold."""
        req: dict[str, Any] = {"session_id": session_id}
        for k, v in (
            ("task", task),
            ("outcome", outcome),
            ("reward", reward),
            ("transcript", transcript),
            ("reason", reason),
            ("usage", usage),
            ("keep", keep),
            ("graded", True if graded and reward is not None else None),
        ):
            if v is not None:
                req[k] = v
        return cast(dict[str, Any], self._call("POST", "/sessions/end", req))

    def advice(self, question: str) -> Advice:
        """Advice for `question` outside any session. Needs a server with a routing model (503 without one)."""
        return cast(Advice, self._call("POST", "/advice", {"question": question}))

    def reward(self, run_id: str, reward: float, reason: str | None = None) -> str:
        """Reward a session or run you recorded, from -1 to 1, after it ended (say, once its change merged).

        An ended session can be rewarded once the server has written it, within a minute of its end by default
        (404 before then). To reward it as it ends, pass `reward` to `Session.end`."""
        req: dict[str, Any] = {"run_id": run_id, "reward": reward}
        if reason is not None:
            req["reason"] = reason
        return cast(str, self._call("POST", "/runs/reward", req)["run_id"])


def _http_settings(server: str, token: str | None, timeout: float) -> dict[str, Any]:
    """What the httpx client of a server is made with, sync or async."""
    # The server's logs name the app a call came from by its User-Agent.
    headers = {"user-agent": f"ampup-memory-python/{_version()}"}
    if token:
        headers["authorization"] = f"Bearer {token}"
    return {"base_url": server.rstrip("/"), "headers": headers, "timeout": timeout}


def _retry_after(v: Any) -> float | None:
    """Seconds to wait: a number, or a Retry-After header's HTTP date (RFC 9110). None when it is neither."""
    if v is None or v == "":
        return None
    try:
        secs = float(v)
    except (TypeError, ValueError):
        pass
    else:
        return max(secs, 0.0) if math.isfinite(secs) else None
    try:
        when = parsedate_to_datetime(str(v))
    except (TypeError, ValueError, IndexError):
        return None
    if when.tzinfo is None:
        when = when.replace(tzinfo=timezone.utc)
    return max((when - datetime.now(timezone.utc)).total_seconds(), 0.0)


def _version() -> str:
    try:
        from importlib.metadata import version

        return version("ampup-memory")
    except Exception:  # noqa: BLE001 (not installed as a package)
        return "0"


def _identity(
    org: str | None,
    team: str | None,
    tenant: str | None,
    tenant_name: str | None,
    user: str | None,
    user_email: str | None,
    user_name: str | None,
) -> dict[str, str]:
    """The headers that say which org or tenant, and which user, a request is for."""
    if team and not org:
        raise ValueError("team needs an org")
    if tenant is not None and org:
        raise ValueError("pass a tenant or an org, not both: a platform key reaches its tenants by their own ids")
    if tenant is None and (tenant_name or user_email or user_name):
        raise ValueError("tenant_name, user_email and user_name need a tenant")
    if tenant is None and user is not None and org:
        raise ValueError("user needs a tenant (a platform key), or a local server, which takes no org")
    if tenant is None and user is not None and "@" not in user:
        raise ValueError(f"without a tenant, user is an email (say, {user + '@users.local'!r}), not {user!r}")
    if user is None and (user_email or user_name):
        raise ValueError("user_email and user_name need a user")
    # The wire names keep the engine's original prefix: headers are an interface, not what a person types.
    h: dict[str, str] = {}
    if org:
        h["x-memstore-org"] = org
    if team:
        h["x-memstore-team"] = team
    # Ids go as they are, checked; the tenant's name and the user's email and name are attributes, sent as
    # percent-encoded UTF-8 (RFC 3986, everything outside the unreserved set encoded) so any text travels.
    for header, param, value, is_id in (
        ("x-memstore-tenant", "tenant", tenant, True),
        ("x-memstore-tenant-name", "tenant_name", tenant_name, False),
        ("x-memstore-user", "user", user, True),
        ("x-memstore-user-email", "user_email", user_email, False),
        ("x-memstore-user-name", "user_name", user_name, False),
    ):
        if is_id and value is not None:
            h[header] = _id(param, value)
        elif value:
            h[header] = quote(value, safe="")
    return h


def _id(param: str, value: str) -> str:
    """A tenant or user id: 1 to 128 printable ASCII characters."""
    if not (1 <= len(value) <= 128 and all(" " <= c <= "~" for c in value)):
        raise ValueError(f"{param} must be 1 to 128 printable ASCII characters: {value!r}")
    return value


class Sessions:
    """The word-for-word messages of the signed-in user's own sessions: `memory.sessions`. Theirs alone: every call is
    about the user the token signs in, and a key has none."""

    def __init__(self, memory: AmpUpMemory) -> None:
        self._memory = memory

    def append(self, app: str, session_id: str, messages: Sequence[Message], *, repo: str | None = None) -> dict[str, Any]:
        """Keep `messages` (at most 200, 2 MB) at the end of a session, which starts with its first. The server numbers
        them from 1: `{first_seq, last_seq, stored, duplicates, messages}`, `messages` giving each one's `seq`.

        Safe to send again, as after a timeout: a message whose `id` is among the session's last 200 keeps the number
        it got and isn't stored twice. `off: True` where the memory keeps no sessions, `forgotten: True` where the
        user forgot this one."""
        req: dict[str, Any] = {"app": app, "session_id": session_id, "messages": [*messages]}
        if repo is not None:
            req["repo"] = repo
        return self._post("/turns", req, "stored")

    def list(
        self, *, app: str | None = None, since: str | None = None, limit: int | None = None, offset: int | None = None
    ) -> dict[str, Any]:
        """The user's sessions, the latest first: `{sessions, more}`."""
        return self._post("/turns/sessions", {"app": app, "since": since, "limit": limit, "offset": offset}, "sessions")

    def get(
        self,
        session_id: str,
        *,
        app: str | None = None,
        from_seq: int | None = None,
        kind: str | None = None,
        limit: int | None = None,
    ) -> dict[str, Any]:
        """A session's messages in order: `{turns, next_seq, next_kind}`. For the next page pass `next_seq` as
        `from_seq` and `next_kind` as `kind`."""
        req = {"session_id": session_id, "app": app, "from_seq": from_seq, "kind": kind, "limit": limit}
        return self._post("/turns/read", req, "turns")

    def search(
        self,
        query: str,
        *,
        app: str | None = None,
        session_id: str | None = None,
        role: str | None = None,
        since: str | None = None,
        until: str | None = None,
        limit: int | None = None,
    ) -> dict[str, Any]:
        """The messages that match `query`'s words, best first: `{turns, partial}`."""
        req = {"query": query, "app": app, "session_id": session_id, "role": role}
        return self._post("/turns/search", {**req, "since": since, "until": until, "limit": limit}, "turns")

    def forget(self, app: str, session_id: str, seq: int | None = None) -> bool:
        """Forget one message, or with no `seq` everything kept of the session: its messages, its transcript, and what
        a coding agent's hooks keep of it (its conversation, its end, its note). Sent again, none of it is kept. Notes
        the user asked to be remembered stay. False where the user has no such message; a session is forgotten from
        then on whether or not anything of it was found."""
        out = self._post("/turns/forget", {"app": app, "session_id": session_id, "seq": seq}, "forgotten")
        return cast(bool, out["forgotten"])

    def _post(self, path: str, req: dict[str, Any], says: str) -> dict[str, Any]:
        """One call. A server from before these routes answers any path with a success that says nothing: an error
        here, so messages it dropped are never taken for kept."""
        out = self._memory._call("POST", path, {k: v for k, v in req.items() if v is not None})
        if not isinstance(out, dict) or says not in out:
            raise AmpUpMemoryError(200, f"{path}: this server keeps no session messages: update it")
        return out


class Tenants:
    """A platform key's tenants: `AmpUpMemory.tenants`. Each call names its tenant in the path, so it sends no
    tenant or user headers, whatever the client was made for."""

    def __init__(self, memory: AmpUpMemory) -> None:
        self._memory = memory

    def ensure(self, tenant: str, name: str | None = None) -> dict[str, Any]:
        """Create the tenant if it doesn't exist: `{tenant, org, created}`. `name` labels it when it is created."""
        body = {} if name is None else {"name": name}
        return cast(dict[str, Any], self._memory._call("PUT", _tenant_path(tenant), body, scoped=False))

    def get(self, tenant: str) -> dict[str, Any]:
        """`{tenant, org, created_at, limits, usage}`; raises a 404 for a tenant that doesn't exist."""
        return cast(dict[str, Any], self._memory._call("GET", _tenant_path(tenant), scoped=False))

    def list(self, after: str | None = None, limit: int | None = None) -> dict[str, Any]:
        """A page of the platform's tenants with their usage, after the tenant id `after` (up to 500 a page)."""
        params = {k: v for k, v in (("after", after), ("limit", limit)) if v is not None}
        return cast(dict[str, Any], self._memory._call("GET", "/tenants", params=params or None, scoped=False))

    def delete(self, tenant: str) -> dict[str, Any]:
        """Purge the tenant and everything in it. `{purging: true}` while the purge runs: call again to finish it.
        The same id later starts a new, empty tenant."""
        return cast(dict[str, Any], self._memory._call("DELETE", _tenant_path(tenant), scoped=False) or {})

    def forget_user(self, tenant: str, user: str) -> dict[str, Any]:
        """Forget one of the tenant's users: take them out of it and delete what they wrote there."""
        path = f"{_tenant_path(tenant)}/users/{quote(_id('user', user), safe='')}/forget"
        return cast(dict[str, Any], self._memory._call("POST", path, scoped=False) or {})


def _tenant_path(tenant: str) -> str:
    return f"/tenants/{quote(_id('tenant', tenant), safe='')}"


class Session:
    """One task's session: from `AmpUpMemory.session`."""

    def __init__(self, memory: AmpUpMemory, session_id: str, task: str, opening: Advice) -> None:
        self._memory = memory
        self.id = session_id
        self.task = task
        self.opening = opening

    def advice(
        self, question: str | None = None, *, moment: Moment | None = None, conversation: str | None = None
    ) -> Advice:
        """Advice for this session, recorded in it. `question` is the task (the default) or the step at hand;
        `moment` says where you are: "next" (moving to the next step), "fork" (choosing an approach), "stuck" or
        "done". `conversation` is a condensed account of the session so far."""
        req: dict[str, Any] = {"session_id": self.id, "question": question or self.task}
        if moment is not None:
            req["moment"] = moment
        if conversation is not None:
            req["conversation_so_far"] = conversation
        return cast(Advice, self._memory._call("POST", "/advice", req))

    def end(
        self,
        outcome: str | None = None,
        reward: float | None = None,
        *,
        transcript: str | None = None,
        reason: str | None = None,
        usage: dict[str, Any] | None = None,
        keep: bool | None = None,
        graded: bool = False,
    ) -> dict[str, Any]:
        """End the session: what came of it, and a reward from -1 (failed) to 1 (succeeded) if you know it now
        (else reward it later with `AmpUpMemory.reward(session.id, ...)`). `transcript` is what happened; `usage`
        what its model calls used (`models`, each model's `input`, `cache_write`, `cache_read`, `output` and
        `calls`; `tool_calls`, `tool_errors`, `tools`). `keep=False` keeps nothing of it as the user's memory.
        With `graded=True`, `reward` is your program's own grade of the run (a task's check, a test's result)
        rather than the agent's word."""
        return self._memory.end_session(
            self.id,
            outcome,
            reward,
            transcript=transcript,
            reason=reason,
            task=self.task,
            usage=usage,
            keep=keep,
            graded=graded,
        )
