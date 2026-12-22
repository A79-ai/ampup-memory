"""Calls to an AmpUp Memory server's HTTP API, shared by the provider and the tools.

Any server works: one on this machine (`ampup-memory serve --local`, which takes no key), a personal server reached
with a key, or the hosted service with an API key. The key, org and team go only when they are set.
"""

from collections.abc import Mapping
from datetime import datetime, timedelta, timezone
from typing import Any

import httpx

TIMEOUT = 60.0
EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)


class AmpUpMemoryError(Exception):
    """The server refused: its own reason, with what to do about it where there is something."""


def _headers(credentials: Mapping[str, Any]) -> dict[str, str]:
    headers = {"content-type": "application/json"}
    key = str(credentials.get("api_key") or "").strip()
    org = str(credentials.get("org") or "").strip()
    team = str(credentials.get("team") or "").strip()
    if key:
        headers["authorization"] = f"Bearer {key}"
    # The wire names keep the engine's original prefix.
    if org:
        headers["x-memstore-org"] = org
    if team:
        headers["x-memstore-team"] = team
    return headers


def _hint(status: int, path: str) -> str:
    if status == 401:
        return " (the server wants a key: set the API key in the credentials)"
    if status == 403:
        return " (the key may not do this here: check the org and team)"
    if status == 503 and path == "/advice":
        return " (set up a model on the server, e.g. `ampup-memory service save-model`)"
    if status == 429:
        return " (past the rate limit: try again in a moment)"
    return ""


def call(credentials: Mapping[str, Any], method: str, path: str, body: Any = None) -> Any:
    server = str(credentials.get("server_url") or "").strip().rstrip("/")
    if not server:
        raise AmpUpMemoryError("no server URL in the credentials")
    try:
        r = httpx.request(method, server + path, headers=_headers(credentials), json=body, timeout=TIMEOUT)
    except httpx.HTTPError as e:
        raise AmpUpMemoryError(f"could not reach {server}: {e}") from e
    try:
        data = r.json()
    except ValueError:
        data = None
    if r.status_code >= 400:
        reason = data.get("error") if isinstance(data, dict) and "error" in data else (r.text or r.reason_phrase)
        raise AmpUpMemoryError(f"HTTP {r.status_code}: {reason}{_hint(r.status_code, path)}")
    return data


def row(credentials: Mapping[str, Any], path: str, *args: Any) -> Any:
    """The read routes' row protocol: one row in, that row's value out."""
    value = call(credentials, "POST", path, {"data": [[0, *args]]})["data"][0][1]
    if isinstance(value, dict) and set(value) == {"error"}:
        raise AmpUpMemoryError(str(value["error"]))
    return value


def _instant(us: Any) -> Any:
    """Microseconds since the epoch, as an RFC 3339 time."""
    if not isinstance(us, int):
        return us
    return (EPOCH + timedelta(microseconds=us)).isoformat().replace("+00:00", "Z")


def search(credentials: Mapping[str, Any], query: str, k: int) -> dict[str, Any]:
    """Source text and facts matching `query`, from the memory's one search: what the query names and the source text
    that matches (searchable from the moment it is saved), then the facts a graph walk reached from them."""
    found = row(credentials, "/search", query, k) or {}
    # A server before this answers its facts alone, as a list.
    if isinstance(found, list):
        found = {"hits": found}
    items = [*(found.get("named") or []), *(found.get("passages") or [])][:k]
    passages = [
        {
            "id": p.get("episode_id"),
            "kind": p.get("kind"),
            "title": p.get("title"),
            "text": p.get("text"),
            "source": p.get("source"),
            "occurred_at": _instant(p.get("occurred_at")),
        }
        for p in items
    ]
    # A weak fact is only the nearest to a query nothing matched well: left out.
    facts = [f for f in found.get("hits") or [] if not f.get("weak")][:k]
    return {"query": query, "facts": facts, "passages": passages}
