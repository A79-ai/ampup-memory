// A thin client for an AmpUp Memory server's HTTP API.
import { endpoint, loadProfile } from "./credentials.js";

export { endpoint, loadProfile, localUrl, personal, type Endpoint, type Profile } from "./credentials.js";


export const INGEST_BATCH = 500;

export interface Episode {
  source: string;
  body: string;
  occurred_at: number; // microseconds since the epoch, see micros()
  acl: string[]; // at least one reader, never "*"
  about?: string[];
  index_text?: boolean;
  document?: string;
}

export interface Hit {
  entity: string;
  predicate: string;
  value: unknown;
  valid_from?: string | null;
  valid_to?: string | null;
  fact_id: string;
  source_episodes: string[];
  quote?: string | null;
  score: number;
  written_by?: string | null;
  [k: string]: unknown;
}

export type Json = Record<string, any>;

/** What a run's model calls used, as a session's end takes it. */
export interface Usage {
  models: Record<string, { input: number; cache_write: number; cache_write_1h?: number; cache_read: number; output: number; calls: number }>;
  tool_calls?: number;
  tool_errors?: number;
  tools?: Record<string, { calls: number; errors: number }>;
}

/** How a session ended: see `AmpUpMemory.endSession`. */
export interface EndSessionOptions {
  outcome?: string;
  reward?: number;
  transcript?: string;
  reason?: string;
  usage?: Usage;
  keep?: boolean;
  /** The reward is your program's grade of the run, not the agent's word. Sent only with a reward. */
  graded?: boolean;
}

/**
 * `search(query, k, { passages: true })`: the facts, and the source text no fact shown cites (notes, documents,
 * threads, sessions), on the first page.
 */
export interface SearchResult {
  hits: Hit[];
  passages?: Json[]; // each with its `episode_id`, `kind`, `title`, `text`, `source` and `score`
  cursor: unknown; // the next page's cursor, or null
  partial?: Json[]; // what was left out, when the source text failed or took too long
  [k: string]: unknown;
}

/** What the server served: the situation it matched and its advice, both null when it has none yet. */
export interface Advice {
  situation: string | null;
  advice: string | null;
  evidence?: unknown; // how the advice has fared, when it was learned from runs
  skills?: unknown[];
  own_situation?: string; // your own note, served beside the team's
  advice_pending?: string; // still being found: ask again at the next step
  session_id?: string; // on a session's opening
  [k: string]: unknown;
}

/** Where a session is when it asks: moving to the next step, choosing an approach, stuck, or done. */
export type Moment = "next" | "fork" | "stuck" | "done";

/**
 * A failed call: `status` is the HTTP status, or 0 when the server couldn't be reached or didn't answer in time (the
 * underlying error is its `cause`). `retryAfter` is in seconds, on a 429 or 503.
 */
export class AmpUpMemoryError extends Error {
  constructor(
    readonly status: number,
    message: string,
    readonly retryAfter?: number,
    options?: { cause?: unknown },
  ) {
    super(status ? `HTTP ${status}: ${message}` : message, options);
    this.name = "AmpUpMemoryError";
  }
}

/** Seconds to wait: a number, or a Retry-After header's HTTP date (RFC 9110). undefined when it is neither. */
function retryAfter(v: unknown): number | undefined {
  if (v === null || v === undefined || v === "") return undefined;
  const n = Number(v);
  if (Number.isFinite(n)) return Math.max(n, 0);
  const at = Date.parse(String(v));
  return Number.isNaN(at) ? undefined : Math.max((at - Date.now()) / 1000, 0);
}

/** `occurred_at` for an episode: microseconds since the epoch. */
export function micros(d: Date): number {
  return d.getTime() * 1000;
}

export interface Options {
  org?: string;
  team?: string;
  /** A platform key's tenant: the platform's own id for one of its customers. */
  tenant?: string;
  /** A readable label for the tenant, used when this request creates it. */
  tenantName?: string;
  /** The platform's id for the user acting in the tenant; without one, the request is the tenant's own. */
  user?: string;
  /** The user's email and display name: stored and kept up to date, never the user's identity. */
  userEmail?: string;
  userName?: string;
  timeoutMs?: number;
}

type Method = "GET" | "POST" | "PUT" | "DELETE";

export class AmpUpMemory {
  readonly server: string;
  /** A platform key's tenants: ensure, get, list, delete, forgetUser. */
  readonly tenants: Tenants;
  private readonly token: string | null;
  private readonly headers: Record<string, string>;
  private readonly tenant?: string;
  private readonly tenantName?: string;
  private readonly timeoutMs: number;

  constructor(server: string, token: string | null, opts: Options = {}) {
    // A loop, not `/\/+$/`: that regex rescans a long run of slashes once per slash.
    let end = server.length;
    while (end > 0 && server[end - 1] === "/") end--;
    this.server = server.slice(0, end);
    this.token = token;
    this.headers = identity(opts);
    this.tenant = opts.tenant;
    this.tenantName = opts.tenantName;
    this.timeoutMs = opts.timeoutMs ?? 60_000;
    this.tenants = new Tenants(this);
  }

  /** The server, org, team and sign-in that `ampup-memory-client join` saved for a context. */
  static async fromProfile(context?: string, opts: { timeoutMs?: number } = {}): Promise<AmpUpMemory> {
    const p = await loadProfile(context);
    return new AmpUpMemory(p.server, p.token, { org: p.org, team: p.team, ...opts });
  }

  /**
   * The memory this machine's agents use, found as the plugin finds it: AMPUP_MEMORY_URL (with AMPUP_MEMORY_TOKEN,
   * AMPUP_MEMORY_ORG and AMPUP_MEMORY_TEAM if set); else, in personal mode, the local server (port
   * AMPUP_MEMORY_LOCAL_PORT, else personal.json's, else 8080; with AMPUP_MEMORY_TOKEN as its key if set, for an
   * engine's keyed port); else the CLI's current context.
   */
  static async connect(opts: { timeoutMs?: number } = {}): Promise<AmpUpMemory> {
    const e = await endpoint();
    return new AmpUpMemory(e.server, e.token, { org: e.org, team: e.team, ...opts });
  }

  /** A copy of this client for another tenant, as the tenant itself (no user). `name` labels it when created. */
  forTenant(tenant: string, opts: { name?: string } = {}): AmpUpMemory {
    return new AmpUpMemory(this.server, this.token, { tenant, tenantName: opts.name, timeoutMs: this.timeoutMs });
  }

  /** A copy of this client for another user of the same tenant, with that user's email and display name. */
  forUser(user: string, opts: { email?: string; name?: string } = {}): AmpUpMemory {
    if (this.tenant === undefined) throw new Error("forUser needs a client with a tenant");
    return new AmpUpMemory(this.server, this.token, {
      tenant: this.tenant,
      tenantName: this.tenantName,
      user,
      userEmail: opts.email,
      userName: opts.name,
      timeoutMs: this.timeoutMs,
    });
  }

  /** One request. `scoped: false` leaves out the org, team, tenant and user headers. */
  private async call(method: Method, path: string, body?: unknown, scoped = true): Promise<any> {
    // The server's logs name the app a call came from by its User-Agent.
    const headers: Record<string, string> = {
      "content-type": "application/json",
      "user-agent": "ampup-memory-typescript",
    };
    if (this.token) headers.authorization = `Bearer ${this.token}`;
    if (scoped) Object.assign(headers, this.headers);
    let r: Response;
    let text: string;
    try {
      r = await fetch(this.server + path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(this.timeoutMs),
      });
      text = await r.text();
    } catch (e) {
      // Not reached, timed out, cut off: no HTTP status. Node says only "fetch failed"; the reason is its cause.
      const err = e as Error & { cause?: { code?: string; message?: string } };
      const why = [err.name, err.message, err.cause?.code ?? err.cause?.message].filter(Boolean).join(": ");
      throw new AmpUpMemoryError(0, `${method} ${this.server}${path}: ${why}`, undefined, { cause: e });
    }
    let data: any;
    try {
      data = JSON.parse(text);
    } catch {
      data = undefined;
    }
    if (!r.ok) {
      const retry = data?.retry_after_secs ?? r.headers.get("retry-after");
      throw new AmpUpMemoryError(r.status, data?.error ?? (text || r.statusText), retryAfter(retry));
    }
    return data;
  }

  /** The row protocol: send one row `[0, ...args]`, get back that row's value. */
  private async row(path: string, ...args: unknown[]): Promise<any> {
    const out = (await this.call("POST", path, { data: [[0, ...args]] })).data[0][1];
    if (out && typeof out === "object" && !Array.isArray(out) && Object.keys(out).length === 1 && "error" in out) {
      throw new AmpUpMemoryError(200, out.error);
    }
    return out;
  }

  /** Who you are: user, groups, scope and memberships. */
  me(): Promise<Json> {
    return this.call("GET", "/me");
  }

  /** Commit episodes in batches of 500; the ids of all of them. Needs an ingest or admin key. */
  async ingest(episodes: Episode[]): Promise<string[]> {
    const ids: string[] = [];
    for (let i = 0; i < episodes.length; i += INGEST_BATCH) {
      ids.push(...(await this.call("POST", "/ingest", { episodes: episodes.slice(i, i + INGEST_BATCH) })).episode_ids);
    }
    return ids;
  }

  /** Add a note: `{episode_id, scope, readers}`, or `{queued, message}` when the server queues it. */
  remember(source: string, body: string, opts: { acl?: string[]; document?: string } = {}): Promise<Json> {
    return this.call("POST", "/remember", { source, body, ...opts });
  }

  /** Forget an episode you wrote; its id. */
  async forget(episodeId: string): Promise<string> {
    return (await this.call("POST", "/forget", { episode_id: episodeId })).forgotten;
  }

  /**
   * The facts that best match `query`, with the episodes they came from. Facts are extracted by the server's model:
   * without one (`serve --local` with no model key), or before extraction catches up, there may be none.
   * `{ passages: true }` also searches the source text itself and returns a `SearchResult`: `{hits, passages,
   * cursor}`, where `passages` are the notes, documents and threads that match. Passing `{ cursor }` (`0` for the
   * first page, or the previous page's `cursor`) returns a `SearchResult` with `{hits, cursor}`.
   */
  search(query: string, k?: number, opts?: { passages?: false; cursor?: undefined }): Promise<Hit[]>;
  search(
    query: string,
    k: number | undefined,
    opts: { passages: true; cursor?: string | number | null },
  ): Promise<SearchResult>;
  search(query: string, k: number | undefined, opts: { passages?: boolean; cursor: string | number }): Promise<SearchResult>;
  search(
    query: string,
    k?: number,
    opts?: { passages?: boolean; cursor?: string | number | null },
  ): Promise<Hit[] | SearchResult>;
  search(
    query: string,
    k = 10,
    opts: { passages?: boolean; cursor?: string | number | null } = {},
  ): Promise<Hit[] | SearchResult> {
    if (opts.passages) return this.row("/search", query, k, null, 0, opts.cursor ?? null, true);
    if (opts.cursor !== undefined && opts.cursor !== null) return this.row("/search", query, k, null, 0, opts.cursor);
    return this.row("/search", query, k);
  }

  /** Yield every fact that matches `query`, reading `k` per page until the server has no more. */
  async *searchAll(query: string, k = 10): AsyncGenerator<Hit> {
    let cursor: string | number | null | undefined = 0;
    while (cursor !== null && cursor !== undefined) {
      const page = await this.search(query, k, { cursor });
      yield* page.hits ?? [];
      cursor = page.cursor as string | null | undefined;
    }
  }

  /** A query-language request, e.g. {find: "passages", text: "renewal"}. */
  query(q: Json): Promise<Json> {
    return this.row("/query", q);
  }

  /** An episode's text, or null if it doesn't exist or you can't read it. */
  episode(episodeId: string): Promise<string | null> {
    return this.row("/episode", episodeId);
  }

  /**
   * Call one of the server's MCP tools (start_session, get_advice, end_session, search_memory, remember_memory,
   * ...) over `POST /mcp`, as an agent connected to it would: its text answer. A tool's own error throws
   * `AmpUpMemoryError` with status 200.
   */
  async callTool(name: string, args: Json): Promise<string> {
    const out = await this.call("POST", "/mcp", {
      jsonrpc: "2.0",
      id: 1,
      method: "tools/call",
      params: { name, arguments: args },
    });
    if (!out || typeof out !== "object") throw new AmpUpMemoryError(200, `${name}: not a JSON-RPC answer`);
    if (out.error) throw new AmpUpMemoryError(200, `${name}: ${out.error.message ?? JSON.stringify(out.error)}`);
    const result = out.result ?? {};
    const text = (result.content ?? [])
      .filter((c: Json) => c.type === "text")
      .map((c: Json) => c.text ?? "")
      .join("\n");
    if (result.isError) throw new AmpUpMemoryError(200, `${name}: ${text}`);
    return text;
  }

  // The learning loop: a session per task, advice as it goes, and how it went at the end. Advice is learned from
  // sessions that ended with a reward.

  /**
   * Start a session for `task`; its opening advice is `session.opening`. `harness` names what runs the session
   * (your app, say). A name ending in ":sdk" marks the session a program's: advice isn't learned from it, nor
   * served to it unless the org turns that on. A platform's agent sessions use their own harness name, never one
   * ending in ":sdk".
   */
  async session(opts: { task: string; harness?: string }): Promise<Session> {
    const opening: Advice = await this.call("POST", "/sessions", { context: opts.task, harness: opts.harness });
    return new Session(this, opening.session_id as string, opts.task, opening);
  }

  /**
   * End a session by its id (from `session.id`, or one a hook or another process opened): what came of it, and a
   * reward from -1 (failed) to 1 (succeeded) if you know it now: with `graded: true`, your program's own grade of the
   * run (a task's check, a test's result), which settles how it went; else the agent's word about its work.
   * `transcript` is what happened; `task` names it if it was opened without one; `usage` what its model calls used
   * (`models`, each model's `input`, `cache_write`, `cache_read`, `output` and `calls`; `tool_calls`, `tool_errors`,
   * `tools`). `keep: false` keeps nothing of it as the user's memory. `session.end` is the same for a session you hold.
   */
  endSession(sessionId: string, opts: EndSessionOptions & { task?: string } = {}): Promise<Json> {
    const { graded, ...rest } = opts;
    const body: Json = { session_id: sessionId };
    for (const [k, v] of Object.entries(rest)) if (v !== undefined && v !== null) body[k] = v;
    if (graded && opts.reward !== undefined && opts.reward !== null) body.graded = true;
    return this.call("POST", "/sessions/end", body);
  }

  /** Advice for `question` outside any session. Needs a server with a routing model (503 without one). */
  advice(question: string): Promise<Advice> {
    return this.call("POST", "/advice", { question });
  }

  /**
   * Reward a session or run you recorded, from -1 to 1, after it ended (say, once its change merged). An ended
   * session can be rewarded once the server has written it, within a minute of its end by default (404 before
   * then). To reward it as it ends, pass `reward` to `session.end`.
   */
  async reward(runId: string, reward: number, reason?: string): Promise<string> {
    return (await this.call("POST", "/runs/reward", { run_id: runId, reward, reason })).run_id;
  }
}

/** The headers that say which org or tenant, and which user, a request is for. */
function identity(o: Options): Record<string, string> {
  if (o.team && !o.org) throw new Error("team needs an org");
  if (o.tenant !== undefined && o.org) {
    throw new Error("pass a tenant or an org, not both: a platform key reaches its tenants by their own ids");
  }
  if (o.tenant === undefined && (o.tenantName || o.user !== undefined))
    throw new Error("tenantName and user need a tenant");
  if (o.user === undefined && (o.userEmail || o.userName)) throw new Error("userEmail and userName need a user");
  // The wire names keep the engine's original prefix: headers are an interface, not what a person types.
  const h: Record<string, string> = {};
  if (o.org) h["x-memstore-org"] = o.org;
  if (o.team) h["x-memstore-team"] = o.team;
  // Ids go as they are, checked; the tenant's name and the user's email and name are attributes, sent as
  // percent-encoded UTF-8 (RFC 3986, everything outside the unreserved set encoded) so any text travels.
  if (o.tenant !== undefined) h["x-memstore-tenant"] = id("tenant", o.tenant);
  if (o.tenantName) h["x-memstore-tenant-name"] = percentEncode(o.tenantName);
  if (o.user !== undefined) h["x-memstore-user"] = id("user", o.user);
  if (o.userEmail) h["x-memstore-user-email"] = percentEncode(o.userEmail);
  if (o.userName) h["x-memstore-user-name"] = percentEncode(o.userName);
  return h;
}

/** A tenant or user id: 1 to 128 printable ASCII characters. */
function id(param: string, value: string): string {
  if (value.length < 1 || value.length > 128 || !/^[\x20-\x7e]*$/.test(value)) {
    throw new Error(`${param} must be 1 to 128 printable ASCII characters: ${JSON.stringify(value)}`);
  }
  return value;
}

/** RFC 3986 percent-encoding of the UTF-8 bytes: only A-Z a-z 0-9 - . _ ~ stay as they are. */
function percentEncode(value: string): string {
  return encodeURIComponent(value).replace(/[!'()*]/g, (c) => "%" + c.charCodeAt(0).toString(16).toUpperCase());
}

const tenantPath = (tenant: string) => `/tenants/${percentEncode(id("tenant", tenant))}`;

/**
 * A platform key's tenants: `memory.tenants`. Each call names its tenant in the path, so it sends no tenant or user
 * headers, whatever the client was made for.
 */
export class Tenants {
  constructor(private readonly memory: AmpUpMemory) {}

  /** Create the tenant if it doesn't exist: `{tenant, org, created}`. `name` labels it when it is created. */
  ensure(tenant: string, opts: { name?: string } = {}): Promise<Json> {
    return this.memory["call"]("PUT", tenantPath(tenant), opts.name === undefined ? {} : { name: opts.name }, false);
  }

  /** `{tenant, org, created_at, limits, usage}`; throws a 404 for a tenant that doesn't exist. */
  get(tenant: string): Promise<Json> {
    return this.memory["call"]("GET", tenantPath(tenant), undefined, false);
  }

  /** A page of the platform's tenants with their usage, after the tenant id `after` (up to 500 a page). */
  list(opts: { after?: string; limit?: number } = {}): Promise<Json> {
    const q = new URLSearchParams();
    if (opts.after !== undefined) q.set("after", opts.after);
    if (opts.limit !== undefined) q.set("limit", String(opts.limit));
    const qs = q.toString();
    return this.memory["call"]("GET", qs ? `/tenants?${qs}` : "/tenants", undefined, false);
  }

  /**
   * Purge the tenant and everything in it. `{purging: true}` while the purge runs: call again to finish it. The
   * same id later starts a new, empty tenant.
   */
  async delete(tenant: string): Promise<Json> {
    return (await this.memory["call"]("DELETE", tenantPath(tenant), undefined, false)) ?? {};
  }

  /** Forget one of the tenant's users: take them out of it and delete what they wrote there. */
  async forgetUser(tenant: string, user: string): Promise<Json> {
    const path = `${tenantPath(tenant)}/users/${percentEncode(id("user", user))}/forget`;
    return (await this.memory["call"]("POST", path, undefined, false)) ?? {};
  }
}

/** One task's session: from `AmpUpMemory.session`. */
export class Session {
  constructor(
    private readonly memory: AmpUpMemory,
    readonly id: string,
    readonly task: string,
    readonly opening: Advice,
  ) {}

  /**
   * Advice for this session, recorded in it. `question` is the task (the default) or the step at hand; `moment`
   * says where you are; `conversation` is a condensed account of the session so far.
   */
  advice(opts: { question?: string; moment?: Moment; conversation?: string } = {}): Promise<Advice> {
    return this.memory["call"]("POST", "/advice", {
      session_id: this.id,
      question: opts.question || this.task,
      moment: opts.moment,
      conversation_so_far: opts.conversation,
    });
  }

  /**
   * End the session: what came of it, and a reward from -1 (failed) to 1 (succeeded) if you know it now (else
   * reward it later with `memory.reward(session.id, ...)`). `transcript` is what happened.
   */
  end(opts: EndSessionOptions = {}): Promise<Json> {
    return this.memory.endSession(this.id, { task: this.task, ...opts });
  }
}
