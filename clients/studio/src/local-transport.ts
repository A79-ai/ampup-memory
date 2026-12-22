import type { Selection } from "./memory/types";
import {
  ApiError,
  failedWithout,
  readEvents,
  type Area,
  type Capabilities,
  type RunEvent,
  type Transport,
} from "./transport";

/**
 * The memory of the server that serves these pages (`ampup-memory serve --local`), on its own routes and from
 * the same origin: no sign-in, no CORS. That server reads every request as its one caller and serves one memory,
 * and refuses a request naming an org (`?org=`, `x-memstore-org`): none is ever sent, and the selection's org is
 * only the pages' name for it. The branch read goes as `?branch=`.
 *
 * Admin reads (People, Branches, traces) and owner review are probed once (the server's `/me` says): they appear
 * when the server lets its caller administer its own memory.
 */
export class LocalTransport implements Transport {
  readonly capabilities: Capabilities = {
    admin: "probe",
    review: "probe",
    lessons: "probe",
    agent: true,
    teams: false,
    // The org's settings are the hosted directory's: a local server keeps none to change.
    settings: false,
    learn: true,
    repoSkills: true,
    about: true,
    // What its paired apps wrote, waiting: the server answers its own caller on its local port only.
    held: "probe",
    // Every member's traces: a server whose org opens them says so (`/me`); one person's own memory never does.
    openTraces: "probe",
    // The live feed: always on here, for the local caller alone (`/me` says so).
    live: "probe",
    // A fact taken back by id: the server answers its own caller on its local port only.
    removeFacts: true,
    traceFeedback: true,
    traceLists: true,
    traceMonitors: true,
    traceReplay: true,
  };

  /** `base`: where the server answers, when not the pages' own origin (a dev server proxies it instead). */
  constructor(private readonly base = "") {}

  /** This server, unsigned: the client reaches it by its address (it serves one memory, and names no org). */
  connectCommand(): string {
    return `export AMPUP_MEMORY_URL=${this.base || location.origin}`;
  }

  async call<T>(sel: Selection, area: Area, body: Record<string, unknown> = {}): Promise<T> {
    switch (area) {
      case "browse":
        return this.send<T>("POST", "/browse", sel, body);
      case "search": {
        // With options: one search for everything, answered as the route answers it
        // (`{named, hits, passages, groups, counts, judged, cursor}`).
        if (body.options) {
          const r = await this.send<{ replies?: unknown[] }>("POST", "/search", sel, {
            calls: [[body.query, 30, -1, null, body.cursor ?? null, body.options]],
          });
          const answer = r.replies?.[0] as { error?: string } | undefined;
          if (answer?.error) throw new Error(answer.error);
          return answer as T;
        }
        // The best 30 facts, current and past (memstore's `/search` takes a batch of calls).
        const r = await this.send<{ replies?: unknown[][] }>("POST", "/search", sel, {
          calls: [[body.query, 30, -1]],
        });
        return { facts: r.replies?.[0] ?? [] } as T;
      }
      case "me":
        return this.send<T>("GET", "/me", sel);
      case "lessons":
        return this.send<T>("POST", "/lessons", sel, body);
      case "mcp":
        return this.send<T>("POST", "/mcp", sel, {
          jsonrpc: "2.0",
          id: 1,
          method: body.method,
          params: body.params ?? {},
        });
      case "agent": {
        const { maxToolCalls, ...ask } = body;
        return this.send<T>("POST", "/agent/run", sel, { ...ask, max_tool_calls: maxToolCalls });
      }
      case "admin":
        // The org admins' ops, as memstore's `/admin` names them; the memory is the server's, so no org.
        return this.send<T>("POST", "/admin", {}, adminOp(body));
      case "review":
        return this.send<T>("POST", "/admin", {}, body);
      case "learn": {
        const { op, ...rest } = body;
        return this.send<T>("POST", op === "status" ? "/learn/status" : "/learn", sel, rest);
      }
      case "skills":
        return this.send<T>("POST", "/skills/review", sel, body);
      case "about":
        return this.send<T>("POST", "/about", sel, body);
      case "trace_feedback":
        return this.send<T>("POST", "/traces/feedback", sel, body);
      case "trace_sets":
        return this.send<T>("POST", "/traces/sets", sel, body);
      case "trace_queues":
        return this.send<T>("POST", "/traces/queues", sel, body);
      case "trace_monitors":
        return this.send<T>("POST", "/traces/monitors", sel, body);
      case "trace_replay":
        return this.send<T>("POST", "/traces/replay", sel, body);
      case "forget":
        return this.send<T>("POST", "/forget", sel, body);
    }
  }

  /** An agent run told as it goes (`Transport.stream`): `/agent/run` with `stream: true`. */
  async stream<T>(
    sel: Selection,
    _area: "agent",
    body: Record<string, unknown>,
    on: (event: RunEvent) => void,
  ): Promise<T> {
    const { maxToolCalls, ...ask } = body;
    const q =
      sel.branch && sel.branch !== "main" ? `?branch=${encodeURIComponent(sel.branch)}` : "";
    const res = await fetch(`${this.base}/agent/run${q}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ ...ask, max_tool_calls: maxToolCalls, stream: true }),
    });
    return readEvents<T>(res, on);
  }

  private async send<T>(
    method: "GET" | "POST",
    path: string,
    sel: { branch?: string },
    body?: unknown,
  ): Promise<T> {
    const q =
      sel.branch && sel.branch !== "main" ? `?branch=${encodeURIComponent(sel.branch)}` : "";
    for (let tries = 1; ; tries++) {
      const res = await fetch(`${this.base}${path}${q}`, {
        method,
        headers: body === undefined ? {} : { "content-type": "application/json" },
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      const wait = tries < BUSY_TRIES ? busyWait(res) : null;
      if (wait === null) return this.answer<T>(res);
      await res.body?.cancel();
      await new Promise((r) => setTimeout(r, wait));
    }
  }

  private async answer<T>(res: Response): Promise<T> {
    const text = await res.text();
    let data: Record<string, unknown>;
    try {
      data = text ? (JSON.parse(text) as Record<string, unknown>) : {};
    } catch {
      // A gateway's own page (HTML) says nothing the pages can show: its status says it all.
      data = {
        error: [502, 503, 504].includes(res.status)
          ? failedWithout(res.status)
          : text.slice(0, 500) || res.statusText,
      };
    }
    if (!res.ok) {
      const error = typeof data.error === "string" ? data.error : failedWithout(res.status);
      throw new ApiError(res.status, error, data);
    }
    return data as T;
  }
}

/** How many times a call refused as busy is sent in all before its refusal is shown. */
const BUSY_TRIES = 5;
/** The longest wait a busy refusal may ask for and still be waited out here: past it (a daily cap), it is shown. */
const BUSY_WAIT_MAX_SECS = 5;

/**
 * How long to wait before sending again a call the server refused as busy (a 429 with `Retry-After`): it turned
 * the call away before doing any of it (too many of this caller's requests under way, a full write budget, a
 * listing shed while memory is short), so sending it again is safe, writes too. Not a 503: some come from part
 * way through a route (a throttled catalog). `null` when the reply is anything else, or asks for a wait longer
 * than [`BUSY_WAIT_MAX_SECS`] (a daily cap). A little jitter keeps a page's reads from all coming back in the same
 * instant.
 */
function busyWait(res: Response): number | null {
  if (res.status !== 429) return null;
  const secs = Number(res.headers.get("retry-after"));
  if (!Number.isFinite(secs) || secs <= 0 || secs > BUSY_WAIT_MAX_SECS) return null;
  return secs * 1000 + Math.random() * 500;
}

/** An `admin` call's body as memstore's `/admin` takes it (the pages' names for two of its ops differ). */
function adminOp(body: Record<string, unknown>): Record<string, unknown> {
  if (body.op === "set_activity") return { op: "set_settings", settings: { activity: body.on } };
  if (body.op === "activity") {
    const { sinceDays, ...rest } = body;
    return typeof sinceDays === "number" ? { ...rest, since_secs: sinceDays * 86_400 } : rest;
  }
  return body;
}
