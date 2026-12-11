"""AmpUp Memory for Vapi voice assistants: a webhook (Vapi's "Server URL") that answers the assistant's
`search_memory` and `remember_memory` tool calls, and records each call as a memory session when it ends. No extra
to install: it is a plain ASGI app.

    from ampup_memory.integrations.vapi import VapiMemory

    vapi = VapiMemory(secret=os.environ["VAPI_WEBHOOK_TOKEN"])
    app = vapi.app  # uvicorn module:app; or in FastAPI: app.mount("/vapi", vapi.app)

    # or from a route of your own (FastAPI, Starlette, ...):
    @app.post("/vapi")
    async def webhook(request: Request):
        if not vapi.authorized(request.headers.get("authorization")):
            raise HTTPException(401)
        return await vapi.handle(await request.json()) or {}

Vapi POSTs server messages to it (`{"message": {"type": ...}}`):

- `tool-calls`: each call in `toolCallList` to `search_memory` (`{"query"}`) or `remember_memory` (`{"body"}`) is
  run, and the answer is `{"results": [{"name", "toolCallId", "result"}]}` with each result on one line, as Vapi
  asks; a call to another tool gets an `error` instead. `tools(url)` is the two tools' definitions, for the
  assistant's `model.tools`.
- `end-of-call-report`: a memory session for the call (thread: Vapi's `call.id`) starts with the caller's first
  message and ends with a transcript of at most 300 words, from `artifact.messages` (else `artifact.transcript`),
  and `endedReason` as its outcome. A report Vapi delivers again for the same call is ignored.
- Anything else is answered with an empty 200.

`secret`, when set, is the token Vapi sends as `Authorization: Bearer <secret>` (a Bearer Token credential on the
assistant's server): a request without it is refused (401). Vapi reaches only public HTTPS addresses, so the
webhook runs where it has one; memory is found as `AmpUpMemory.connect()` finds it (`AMPUP_MEMORY_URL` and
`AMPUP_MEMORY_TOKEN`).

Memory never stops a call: a memory that is down answers the tool call with what went wrong, and a report that
can't be recorded is logged.
"""

from __future__ import annotations

import asyncio
import hmac
import json
from collections import OrderedDict
from collections.abc import Awaitable, Callable, MutableMapping
from typing import Any

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation, log

Scope = MutableMapping[str, Any]
Message = MutableMapping[str, Any]
Receive = Callable[[], Awaitable[Message]]
Send = Callable[[Message], Awaitable[None]]

MAX_BODY = 5 * 1024 * 1024


def tools(url: str, *, credential_id: str | None = None) -> list[dict[str, Any]]:
    """The `search_memory` and `remember_memory` function tools, for an assistant's `model.tools`, calling the
    webhook at `url` (with the Vapi credential `credential_id` that holds its token, if it has one)."""
    server: dict[str, Any] = {"url": url}
    if credential_id:
        server["credentialId"] = credential_id
    return [
        {
            "type": "function",
            "function": {
                "name": "search_memory",
                "description": SEARCH_DESCRIPTION,
                "parameters": {
                    "type": "object",
                    "properties": {"query": {"type": "string", "description": "Words to search for."}},
                    "required": ["query"],
                },
            },
            "server": server,
        },
        {
            "type": "function",
            "function": {
                "name": "remember_memory",
                "description": REMEMBER_DESCRIPTION,
                "parameters": {
                    "type": "object",
                    "properties": {"body": {"type": "string", "description": "What to remember."}},
                    "required": ["body"],
                },
            },
            "server": server,
        },
    ]


class VapiMemory:
    """The webhook: an ASGI app (`app` is the object itself), or `handle(body)` from a route of your own."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        secret: str | None = None,
        harness: str = "vapi",
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()` (made on first use). `secret` is the token Vapi sends as
        a Bearer token; without one every request is taken. `harness` names the app in the session records; never
        one ending in ":sdk". `keep=False` keeps nothing callers say as their memory."""
        self._memory = memory
        self.secret = secret
        self.harness = harness
        self.keep = keep
        self._ended: OrderedDict[str, None] = OrderedDict()  # calls whose report was recorded
        if not secret:
            log.warning("AmpUp Memory: the Vapi webhook takes requests without a token (no secret set)")

    def client(self) -> AmpUpMemory:
        if self._memory is None:
            self._memory = AmpUpMemory.connect(timeout=15)
        return self._memory

    def authorized(self, authorization: str | None) -> bool:
        """Whether a request's `Authorization` header carries the secret (always, with no secret set). The app
        checks it itself; a route of your own that calls `handle` checks it first."""
        if not self.secret:
            return True
        got = authorization or ""
        token = got[7:] if got[:7].lower() == "bearer " else got
        return hmac.compare_digest(token.encode(), self.secret.encode())

    async def handle(self, body: Any) -> dict[str, Any] | None:
        """Answer one server message: the body for a `tool-calls` message, None for anything else. It doesn't
        check the secret: call `authorized` first."""
        message = body.get("message") if isinstance(body, dict) else None
        if not isinstance(message, dict):
            return None
        kind = message.get("type")
        if kind == "tool-calls":
            return await self._tool_calls(message)
        if kind == "end-of-call-report":
            await self._report(message)
        return None

    async def _tool_calls(self, message: dict[str, Any]) -> dict[str, Any]:
        calls = [c for c in message.get("toolCallList") or [] if isinstance(c, dict)]
        results = await asyncio.gather(*(self._tool_call(message, c) for c in calls))
        return {"results": list(results)}

    async def _tool_call(self, message: dict[str, Any], call: dict[str, Any]) -> dict[str, Any]:
        fn = call.get("function") or {}
        name = fn.get("name")
        args = fn.get("arguments")
        if isinstance(args, str):
            try:
                args = json.loads(args)
            except ValueError:
                args = {}
        args = args if isinstance(args, dict) else {}
        out: dict[str, Any] = {"name": name, "toolCallId": call.get("id")}
        try:
            c = self._conversation(message)
        except Exception as e:  # noqa: BLE001 (memory never stops the call)
            out["error"] = _line(f"AmpUp Memory isn't reachable: {e}")
            return out
        if name == "search_memory":
            out["result"] = _line(await c.asearch(str(args.get("query") or "")))
        elif name == "remember_memory":
            out["result"] = _line(await c.aremember(str(args.get("body") or "")))
        else:
            out["error"] = f"No tool named {name} here: this webhook answers search_memory and remember_memory."
        return out

    def _conversation(self, message: dict[str, Any]) -> Conversation:
        return Conversation(self.client(), harness=self.harness, thread=_call_id(message), keep=self.keep)

    async def _report(self, message: dict[str, Any]) -> None:
        call_id = _call_id(message)
        if call_id and call_id in self._ended:
            return
        artifact = message.get("artifact")
        turns = _turns(artifact if isinstance(artifact, dict) else {})
        if not turns:
            return  # a call that never connected: nothing was said
        try:
            c = self._conversation(message)
            first = next((text for who, text in turns if who == "User"), turns[0][1])
            if await c.aopen(first) is None:
                return
            c.turns = turns
            ended = await c.aend(_outcome(message))
        except Exception as e:  # noqa: BLE001 (memory never stops the call)
            log.warning("AmpUp Memory: call %s wasn't recorded: %s", call_id, e)
            return
        if call_id and ended is not None:
            self._ended[call_id] = None
            while len(self._ended) > 10_000:
                self._ended.popitem(last=False)

    @property
    def app(self) -> VapiMemory:
        """The ASGI app (this object): mount it, or serve it with any ASGI server."""
        return self

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        """ASGI: POST a server message to any path the app is mounted at."""
        if scope["type"] == "lifespan":
            while True:
                event = await receive()
                if event["type"] == "lifespan.startup":
                    await send({"type": "lifespan.startup.complete"})
                elif event["type"] == "lifespan.shutdown":
                    await send({"type": "lifespan.shutdown.complete"})
                    return
        if scope["type"] != "http":
            return
        if scope["method"] != "POST":
            return await _respond(send, 405, {"error": "POST a Vapi server message"})
        auth = next((v.decode("latin-1") for k, v in scope.get("headers") or [] if k.lower() == b"authorization"), None)
        if not self.authorized(auth):
            return await _respond(send, 401, {"error": "unauthorized"})
        chunks, size = [], 0
        while True:
            event = await receive()
            chunk = event.get("body", b"")
            size += len(chunk)
            if size > MAX_BODY:
                return await _respond(send, 413, {"error": "too large"})
            chunks.append(chunk)
            if not event.get("more_body"):
                break
        try:
            body = json.loads(b"".join(chunks) or b"{}")
        except ValueError:
            return await _respond(send, 400, {"error": "not JSON"})
        await _respond(send, 200, await self.handle(body) or {})


async def _respond(send: Send, status: int, body: dict[str, Any]) -> None:
    data = json.dumps(body).encode()
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [(b"content-type", b"application/json"), (b"content-length", str(len(data)).encode())],
        }
    )
    await send({"type": "http.response.body", "body": data})


def _call_id(message: dict[str, Any]) -> str | None:
    call = message.get("call")
    cid = call.get("id") if isinstance(call, dict) else None
    return str(cid) if cid else None


def _line(text: str) -> str:
    """Vapi takes a tool's result as one flat line."""
    return " ".join(text.split())


def _turns(artifact: dict[str, Any]) -> list[tuple[str, str]]:
    """The call's turns: `artifact.messages` (the caller and the assistant, not system or tool messages), else
    the plain-text `artifact.transcript` ("AI: ..." and "User: ..." lines)."""
    out: list[tuple[str, str]] = []
    for m in artifact.get("messages") or []:
        if not isinstance(m, dict):
            continue
        who = {"user": "User", "bot": "Assistant", "assistant": "Assistant"}.get(str(m.get("role")))
        text = m.get("message")
        if who and isinstance(text, str) and text.strip():
            out.append((who, text))
    if out:
        return out
    transcript = artifact.get("transcript")
    if isinstance(transcript, str):
        for line in transcript.splitlines():
            who, _, text = line.partition(": ")
            role = {"User": "User", "AI": "Assistant", "Assistant": "Assistant"}.get(who.strip())
            if role and text.strip():
                out.append((role, text))
            elif out and line.strip():
                out[-1] = (out[-1][0], f"{out[-1][1]} {line.strip()}")
    return out


def _outcome(message: dict[str, Any]) -> str | None:
    reason = message.get("endedReason")
    analysis = message.get("analysis")
    summary = analysis.get("summary") if isinstance(analysis, dict) else None
    parts = [f"Call ended: {reason}." if reason else "", summary if isinstance(summary, str) else ""]
    return " ".join(p for p in parts if p) or None
