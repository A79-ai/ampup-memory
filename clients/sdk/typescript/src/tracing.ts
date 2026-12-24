// Trace an agent built on the Claude Agent SDK (TypeScript): take `query` from here instead of the SDK.
//
//   import { instrument } from "ampup-memory/tracing";
//   const { query } = instrument({ readers: "group:eng" });
//   for await (const m of query({ prompt: "..." })) { ... }
//
// Every run then goes out over OTLP/HTTP as OpenInference spans, the ones the Python SDK's
// `ampup_memory.tracing.instrument()` sends: the run (its prompt, answer, tokens, turns and cost), each model call
// with what came to it and what it said, each tool call under the model call that asked for it, each sub-agent under
// the tool call that started it, and each hook callback the app gave. Any OTLP backend takes them; an AmpUp Memory
// server (`<server>/v1/traces` with an ingest key) groups each session's traces into one conversation its readers can
// search. Where they go is the standard `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_HEADERS`
// (or `OTEL_EXPORTER_OTLP_*`), or `endpoint` and `token` here; `OTEL_SERVICE_NAME` names the service. Set
// `OPENINFERENCE_HIDE_INPUTS` / `OPENINFERENCE_HIDE_OUTPUTS` to keep message text out.
//
// A run's spans are made once, when it ends, from what Claude Code wrote of it (its transcripts, which hold every
// reply whole, sub-agents' too), or from the messages the run gave the app where it kept none. Tracing never stops
// the agent: what goes wrong here is logged and the run goes on.
import { randomBytes } from "node:crypto";
import { readFile, readdir } from "node:fs/promises";
import { createRequire } from "node:module";
import { homedir } from "node:os";
import { basename, join } from "node:path";
import { query as sdkQuery, type Options, type Query, type SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";
import type { Json } from "./index.js";
import { lines, subagentFiles } from "./integrations/core.js";

/** What this needs of an OpenTelemetry tracer provider (`@opentelemetry/api`'s `TracerProvider`). */
export interface TracerProviderLike {
  getTracer(name: string, version?: string): unknown;
}

export interface TracingOptions {
  /**
   * The OTLP traces URL (`https://memory.example.com/v1/traces`); default the `OTEL_EXPORTER_OTLP_*` environment.
   * The environment's headers go with its own endpoint only: give this one its key as `token`.
   */
  endpoint?: string;
  /** Its bearer token. */
  token?: string;
  /**
   * Who may read the traces on an AmpUp Memory server (`group:eng,user:amy@x.com`), which refuses a batch that
   * names none unless its ingest key does.
   */
  readers?: string;
  /** The service the spans name; default `OTEL_SERVICE_NAME`, else `claude-agent-sdk`. */
  serviceName?: string;
  /**
   * The app's own OpenTelemetry tracer provider: spans go through it (its exporters, its resource; under the span
   * the run was started in) and `endpoint`, `token`, `readers` and `serviceName` are not used.
   */
  tracerProvider?: TracerProviderLike;
}

type QueryFn = typeof sdkQuery;

export interface Tracing {
  /** The Claude Agent SDK's `query`, traced. */
  query: QueryFn;
  /** `query`, traced: for an app that has its own (a wrapped one, another copy of the SDK). */
  wrap(query: QueryFn): QueryFn;
  /**
   * Send what is not sent yet. A program that ends by itself needs no call; one that calls `process.exit()`, or a
   * serverless handler about to return, awaits this first.
   */
  flush(): Promise<void>;
}

/** Trace the Claude Agent SDK's runs: use the `query` this returns in place of the SDK's. */
export function instrument(opts: TracingOptions = {}): Tracing {
  const sink = opts.tracerProvider ? new ProviderSink(opts.tracerProvider) : new OtlpSink(opts);
  // One run's end after another: a session's runs are told apart by the order their results came in.
  let ends: Promise<void> = Promise.resolve();
  let sent = true;
  const later = (work: () => Promise<void>) => {
    sent = false;
    ends = ends.then(work).catch((e) => warn("a run was not traced", e));
  };
  const flush = async () => {
    await ends;
    await sink.flush().catch((e) => warn("traces not sent", e));
    sent = true;
  };
  atExit(async () => {
    if (!sent) await flush();
  });
  const wrap = (original: QueryFn): QueryFn =>
    ((params: Parameters<QueryFn>[0]) => {
      const run = new Run(params, (turn) => later(async () => sink.send(await spansOf(turn))), sink.parent());
      return run.start(original);
    }) as QueryFn;
  return { query: wrap(sdkQuery), wrap, flush };
}

const unsent: (() => Promise<void>)[] = [];

/** `flush` once the program's work is done, before it ends: one listener, however many tracers an app makes. */
function atExit(flush: () => Promise<void>) {
  if (!unsent.length) process.on("beforeExit", () => unsent.forEach((f) => void f()));
  unsent.push(flush);
}

// ---------------------------------------------------------------------------------------------------------------
// Watching a run

/** A hook callback the app gave the run, as it ran. */
interface HookRun {
  event: string;
  callback: string;
  toolUseId: string;
  start: number;
  end: number;
  error?: string;
}

/** What a run's result says it used and did itself (see `ownShare`). */
interface Share {
  models: Record<string, Tokens>;
  cost: number;
  apiMs: number;
  /** Whether these are counted from an earlier result of the session, or are all its totals. */
  since: "last" | "start";
}

/** One run of the agent: from a prompt to its result (a streaming-input `query()` makes one per result). */
interface Turn {
  /** From when Claude Code's writing is this run's: the `query()` call, or the result before (ms). */
  from: number;
  start: number;
  end: number;
  /** When Claude Code said it was ready for this run, started and all. */
  ready?: number;
  prompts: string[];
  session: string;
  model: string;
  /** The messages the run gave the app, dated as they came. */
  stream: Entry[];
  hooks: HookRun[];
  result?: Json;
  share?: Share;
  /** Why it ended without a result, where it did. */
  error?: string;
  configDir: string;
  /** Replies already in a span of an earlier run of this `query()`. */
  seen: Set<string>;
  parent: unknown;
}

/** A transcript entry, or a streamed message in the same shape. */
type Entry = Json;

type Methods = Record<string | symbol, (...args: never[]) => unknown>;

/**
 * `target` with `methods` in place of its own. A library that wraps it in turn may replace one on the object itself,
 * with its own that calls the one it found (ours): then that is the one an app gets.
 */
function overlaid<T extends object>(target: T, methods: Methods): T {
  const was = new Map(Reflect.ownKeys(methods).map((key) => [key, Reflect.get(target, key, target)]));
  const outer: T = new Proxy(target, {
    get(_, key) {
      const value = Reflect.get(target, key, target);
      if (typeof value !== "function") return value;
      if (!was.has(key)) return value.bind(target);
      return value === was.get(key) ? methods[key] : value.bind(outer);
    },
  });
  return outer;
}

/** One `query()` call: the messages it gives the app, watched, and a `Turn` handed on at each result. */
class Run {
  private readonly turns: { configDir: string; seen: Set<string>; parent: unknown };
  private turn?: Turn;
  private from = Date.now();
  private session = "";
  private model = "";
  private hooks: HookRun[] = [];

  constructor(
    private readonly params: Parameters<QueryFn>[0],
    private readonly ended: (turn: Turn) => void,
    parent: unknown,
  ) {
    const env = params.options?.env ?? process.env;
    const home = (process.platform === "win32" ? env.USERPROFILE : env.HOME) || homedir();
    const configDir = env.CLAUDE_CONFIG_DIR || join(home, ".claude");
    this.turns = { configDir, seen: new Set(), parent };
  }

  start(original: QueryFn): Query {
    const { prompt, options } = this.params;
    if (typeof prompt === "string") this.asked(prompt);
    const watched = { ...this.params };
    if (typeof prompt !== "string") watched.prompt = this.prompts(prompt);
    if (options?.hooks) watched.options = { ...options, hooks: this.watchedHooks(options.hooks) };
    const query = original(watched);
    const next = async (step: () => Promise<IteratorResult<unknown>>) => {
      let got: IteratorResult<unknown>;
      try {
        got = await step();
      } catch (e) {
        this.safely(() => this.close(`${(e as Error)?.name ?? "Error"}: ${(e as Error)?.message ?? e}`));
        throw e;
      }
      this.safely(() => (got.done ? this.close() : this.saw(got.value as Json)));
      return got;
    };
    const stopped = () => this.safely(() => this.close("stopped before its result"));
    // Read under watch: `next` and the ways to stop. The rest (interrupt, setModel, ...) is the SDK's own.
    const under = <T extends AsyncIterator<unknown>>(from: T, more: Methods = {}): T => {
      const { next: read, return: leave, throw: fail } = from;
      const methods: Methods = { next: (...a: []) => next(() => read.apply(from, a) as Promise<IteratorResult<unknown>>) };
      for (const [key, method] of Object.entries({ return: leave, throw: fail })) {
        if (!method) continue;
        methods[key] = (arg?: unknown) => {
          stopped();
          return method.call(from, arg);
        };
      }
      return overlaid(from, { ...methods, ...more });
    };
    const more: Methods = {};
    for (const key of ["close", Symbol.asyncDispose]) {
      const method = Reflect.get(query, key);
      if (typeof method !== "function") continue;
      more[key] = (...a: unknown[]) => {
        stopped();
        return method.apply(query, a);
      };
    }
    const loop = query[Symbol.asyncIterator];
    more[Symbol.asyncIterator] = () => {
      const inner = loop.call(query) as AsyncIterator<unknown>;
      return inner === (query as unknown) ? proxy : under(inner);
    };
    const proxy: Query = under(query as AsyncIterator<unknown>, more) as Query;
    return proxy;
  }

  private safely(f: () => void) {
    try {
      f();
    } catch (e) {
      warn("a message was not traced", e);
    }
  }

  private open(): Turn {
    const now = Date.now();
    this.turn ??= {
      ...this.turns,
      from: this.from,
      start: now,
      end: now,
      prompts: [],
      session: this.session,
      model: this.model,
      stream: [],
      hooks: [],
    };
    return this.turn;
  }

  private asked(text: string) {
    this.open().prompts.push(text);
  }

  private async *prompts(prompt: AsyncIterable<SDKUserMessage>): AsyncGenerator<SDKUserMessage> {
    for await (const m of prompt) {
      this.safely(() => this.asked(said(m.message as Json).text));
      yield m;
    }
  }

  private watchedHooks(hooks: NonNullable<Options["hooks"]>): NonNullable<Options["hooks"]> {
    const out: NonNullable<Options["hooks"]> = {};
    for (const [event, matchers] of Object.entries(hooks) as [keyof typeof hooks, NonNullable<typeof hooks[keyof typeof hooks]>][]) {
      out[event] = matchers?.map((m) => ({
        ...m,
        hooks: m.hooks.map((callback): typeof callback => async (input, toolUseId, o) => {
          const start = Date.now();
          let error: string | undefined;
          try {
            return await callback(input, toolUseId, o);
          } catch (e) {
            const name = (e as Error)?.name ?? "Error";
            error = hide().outputs ? name : clip(`${name}: ${(e as Error)?.message ?? e}`, 300);
            throw e;
          } finally {
            this.hooks.push({
              event: input?.hook_event_name ?? event,
              callback: callback.name || "callback",
              toolUseId: String(toolUseId ?? ""),
              start,
              end: Date.now(),
              error,
            });
          }
        }),
      }));
    }
    return out;
  }

  private saw(m: Json) {
    if (!m || typeof m !== "object") return;
    if (m.session_id) this.session = String(m.session_id);
    if (m.type === "system" && m.subtype === "init" && m.model) this.model = String(m.model);
    if (m.type === "result") {
      const turn = this.open();
      turn.result = m;
      turn.share = ownShare(this.session, m);
      this.finish(turn);
      return;
    }
    // A run Claude Code starts itself (its reply to a background sub-agent's report) opens with these too; what a
    // sub-agent still at work says after the result does not.
    const main = !m.parent_tool_use_id;
    const speaks = m.type === "assistant" || m.type === "user";
    const ready = m.type === "system" && m.subtype === "init";
    if (main && (speaks || ready)) this.open();
    if (ready) this.turn!.ready ??= Date.now();
    if (this.turn && speaks) this.turn.stream.push(m.timestamp ? m : { ...m, timestamp: new Date().toISOString() });
  }

  /** The stream is over: a run still open ended without a result. */
  private close(why?: string) {
    const turn = this.turn;
    if (!turn) return;
    if (!turn.prompts.length && !turn.stream.length) {
      this.turn = undefined;
      return;
    }
    turn.error = why ?? "ended without a result";
    this.finish(turn);
  }

  private finish(turn: Turn) {
    turn.end = Date.now();
    turn.session = this.session;
    turn.model = this.model;
    turn.hooks = this.hooks;
    this.hooks = [];
    this.turn = undefined;
    this.from = turn.end;
    this.ended(turn);
  }
}

// ---------------------------------------------------------------------------------------------------------------
// What a run used

interface Tokens {
  input: number;
  cache_write: number;
  cache_write_1h: number;
  cache_read: number;
  output: number;
}

const TOKEN_KEYS = ["input", "cache_write", "cache_write_1h", "cache_read", "output"] as const;
const none = (): Tokens => ({ input: 0, cache_write: 0, cache_write_1h: 0, cache_read: 0, output: 0 });
const count = (v: unknown) => (typeof v === "number" && Number.isFinite(v) && v > 0 ? Math.trunc(v) : 0);
const total = (t: Tokens) => t.input + t.cache_write + t.cache_read + t.output;

function add(a: Tokens, b: Tokens): Tokens {
  const out = none();
  for (const k of TOKEN_KEYS) out[k] = a[k] + b[k];
  return out;
}

/** A reply's (or a result's) `usage`. */
function tokensOf(u: Json | undefined): Tokens {
  const write = count(u?.cache_creation_input_tokens);
  return {
    input: count(u?.input_tokens),
    cache_write: write,
    cache_write_1h: Math.min(count(u?.cache_creation?.ephemeral_1h_input_tokens), write),
    cache_read: count(u?.cache_read_input_tokens),
    output: count(u?.output_tokens),
  };
}

// Each session's totals as its last result said them, the oldest dropped past a few hundred sessions.
const totals = new Map<string, { models: Record<string, Tokens>; cost: number; apiMs: number }>();

/**
 * What a result says its own run used: Claude Code's cost, API time and model usage are running totals (a streaming
 * `query()`'s earlier runs, and the runs a resumed or forked session had before, in any process), so a run's share
 * is what they grew by since the session's last result seen here. Where none was, or `/clear` set them back, they
 * are this run's only if its session has no earlier runs, which `spansOf` checks.
 */
function ownShare(session: string, result: Json): Share {
  const models: Record<string, Tokens> = {};
  for (const [model, u] of Object.entries((result.modelUsage ?? {}) as Record<string, Json>)) {
    models[model] = {
      input: count(u?.inputTokens),
      cache_write: count(u?.cacheCreationInputTokens),
      cache_write_1h: count(u?.cacheCreationEphemeral1hInputTokens),
      cache_read: count(u?.cacheReadInputTokens),
      output: count(u?.outputTokens),
    };
  }
  const now = { models, cost: Number(result.total_cost_usd) || 0, apiMs: count(result.duration_api_ms) };
  const before = totals.get(session);
  totals.delete(session);
  totals.set(session, now);
  if (totals.size > 512) totals.delete(totals.keys().next().value!);
  if (!before || now.cost < before.cost) return { ...now, since: "start" };
  const grew: Record<string, Tokens> = {};
  for (const [model, u] of Object.entries(models)) {
    const was = before.models[model] ?? none();
    grew[model] = none();
    for (const k of TOKEN_KEYS) grew[model][k] = u[k] - was[k];
  }
  return {
    models: grew,
    cost: Math.round((now.cost - before.cost) * 1e9) / 1e9,
    apiMs: Math.max(0, now.apiMs - before.apiMs),
    since: "last",
  };
}

// ---------------------------------------------------------------------------------------------------------------
// A run's spans

type Attributes = Record<string, string | number | boolean>;

/** A span to send; `parent` is another of its trace's, none for the run's own. */
interface SpanDraft {
  name: string;
  kind: "client" | "internal";
  start: number;
  end: number;
  attrs: Attributes;
  parent?: SpanDraft;
  ok?: boolean;
  error?: string;
}

interface Trace {
  /** Parents before their children, the run's span first. */
  spans: SpanDraft[];
  parent: unknown;
}

const TEXT = 4_000; // a message's text, each part at most this long: most of what a call read is the calls' before it
const VALUE = 32_000; // a prompt, an answer, a tool's arguments or result

async function spansOf(turn: Turn): Promise<Trace> {
  const result = turn.result;
  const said_ = result?.usage ? tokensOf(result.usage) : undefined;
  const found = await writtenBy(turn, said_);
  if (turn.share?.since === "start" && found.earlier) turn.share = undefined; // earlier runs' and this one's together

  const answer = result?.result ?? (found.main.length ? lastText(found.main) : "");
  const prompt = promptOf(found.main) || turn.prompts.join("\n\n");
  const failed = turn.error ?? (result?.is_error ? String(result.errors?.[0] ?? result.result ?? result.subtype) : undefined);
  const attrs: Attributes = {
    "openinference.span.kind": "AGENT",
    "llm.provider": "anthropic",
    "llm.system": "anthropic",
    "input.value": clip(prompt, VALUE),
    "input.mime_type": "text/plain",
  };
  if (turn.session) attrs["session.id"] = turn.session;
  if (turn.model) attrs["llm.model_name"] = turn.model;
  if (answer) Object.assign(attrs, { "output.value": clip(String(answer), VALUE), "output.mime_type": "text/plain" });
  if (said_) Object.assign(attrs, tokenAttrs(said_));
  if (result?.stop_reason) attrs["llm.finish_reason"] = String(result.stop_reason);
  if (result) Object.assign(attrs, resultAttrs(result, turn.share));
  const root: SpanDraft = {
    name: "ClaudeAgentSDK.query",
    kind: "internal",
    start: turn.start,
    end: turn.end,
    attrs,
    ok: !failed,
    error: failed && (hide().outputs ? (result?.subtype ?? "failed") : clip(failed, 300)),
  };

  const spans: SpanDraft[] = [root];
  const calls: { model: string; tokens: Tokens }[] = [];
  const tools = new Map<string, SpanDraft>();
  const work = (entries: Entry[], parent: SpanDraft) => {
    const asked = new Map<string, SpanDraft>();
    if (found.calls) {
      for (const c of modelCalls(entries, parent, turn.seen)) {
        spans.push(c.span);
        calls.push(c);
        for (const id of c.asked) asked.set(id, c.span);
      }
    }
    for (const [id, span] of toolCalls(entries, parent, asked, turn.end)) {
      spans.push(span);
      tools.set(id, span);
    }
  };
  work(found.main, root);
  // Each sub-agent under the tool call that started it (its own, for one a sub-agent started); one started by an
  // earlier run and still at work, under this run. As they began, so that a starter's span is there.
  for (const s of found.subs.sort((a, b) => at(a.entries[0]) - at(b.entries[0]))) {
    const times = s.entries.map(at).filter((t) => !Number.isNaN(t));
    const used = usageOf(s.entries, turn.seen);
    const span: SpanDraft = {
      name: "ClaudeAgentSDK.Subagent",
      kind: "internal",
      start: Math.min(...times),
      end: Math.max(...times),
      attrs: { "openinference.span.kind": "AGENT", ...(s.type ? { "agent.name": s.type } : {}) },
      parent: tools.get(s.startedBy) ?? root,
    };
    if (used) Object.assign(span.attrs, tokenAttrs(used.tokens), { "llm.model_name": used.model });
    const task = promptOf(s.entries);
    if (task) Object.assign(span.attrs, { "input.value": clip(task, VALUE), "input.mime_type": "text/plain" });
    const reply = lastText(s.entries);
    if (reply) Object.assign(span.attrs, { "output.value": clip(reply, VALUE), "output.mime_type": "text/plain" });
    spans.push(span);
    work(s.entries, span);
  }
  if (found.calls) spans.push(...unlogged(calls, turn, root));
  for (const h of turn.hooks) {
    const about = tools.get(h.toolUseId);
    const attrs: Attributes = {
      "openinference.span.kind": "CHAIN",
      "claude_agent_sdk.hook.event_name": h.event,
      "claude_agent_sdk.hook.callback_name": h.callback,
    };
    if (h.toolUseId) attrs["claude_agent_sdk.hook.tool_use_id"] = h.toolUseId;
    spans.push({ name: `${h.event} hook`, kind: "internal", start: h.start, end: h.end, attrs, parent: about ?? root, error: h.error });
  }
  for (const s of spans) s.attrs = masked(s.attrs);
  return { spans, parent: turn.parent };
}

interface Written {
  main: Entry[];
  subs: { entries: Entry[]; startedBy: string; type: string }[];
  /** Whether the model calls are all there, as the run's result says: else it goes without a span for each. */
  calls: boolean;
  /** Whether the session had runs before this one. */
  earlier: boolean;
}

/**
 * What the run wrote: from the session's transcripts, where the main agent's calls say the tokens the run's result
 * does. Its last reply may be written a moment after the result, so this looks again for a second. Else (a run that
 * keeps no transcript, or runs Claude Code somewhere else) from the messages it gave the app, whose replies say
 * their tokens as they began: `unlogged` has the rest.
 */
async function writtenBy(turn: Turn, claimed?: Tokens): Promise<Written> {
  const own = (entries: Entry[]) => entries.filter((e) => at(e) >= turn.from && at(e) <= turn.end);
  const adds = (entries: Entry[]) => {
    const used = usageOf(entries, turn.seen)?.tokens ?? none();
    return !claimed || total(used) === total(claimed);
  };
  let earlier = false;
  for (let i = 0; i < 6; i++) {
    if (i) await new Promise((done) => setTimeout(done, 200));
    const path = await transcriptOf(turn);
    if (!path) continue;
    const all = (await read(path)).filter((e) => e.isSidechain !== true);
    earlier = all.some((e) => e.type === "assistant" && at(e) < turn.from - 1000);
    const main = own(all);
    if (!main.some((e) => e.type === "assistant") || !adds(main)) continue;
    const files: { id: string; entries: Entry[] }[] = [];
    for (const f of await subagentFiles(path)) {
      const entries = own(await read(f));
      if (entries.length) files.push({ id: basename(f, ".jsonl").replace(/^agent-/, ""), entries });
    }
    // The tool call that started an agent is answered with its id.
    const startedBy = new Map<string, { call: string; type: string }>();
    for (const e of [...main, ...files.flatMap((f) => f.entries)]) {
      const id = e.toolUseResult?.agentId;
      const answer = blocks(e.message).find((b) => b.type === "tool_result");
      if (id && answer) startedBy.set(String(id), { call: String(answer.tool_use_id), type: String(e.toolUseResult.agentType ?? "") });
    }
    // One whose call was never answered (a run cut short): the messages the app got say whose it was.
    for (const m of turn.stream) {
      if (m.agent_id && m.parent_tool_use_id && !startedBy.has(String(m.agent_id))) {
        startedBy.set(String(m.agent_id), { call: String(m.parent_tool_use_id), type: String(m.subagent_type ?? "") });
      }
    }
    const subs = files.map((f) => ({
      entries: f.entries,
      startedBy: startedBy.get(f.id)?.call ?? "",
      type: startedBy.get(f.id)?.type ?? "",
    }));
    return { main, subs, calls: true, earlier };
  }
  // Those messages leave out what the run was asked.
  const asked = turn.prompts.map((content) => ({
    type: "user",
    timestamp: new Date(turn.ready ?? turn.start).toISOString(),
    message: { role: "user", content },
  }));
  const main: Entry[] = [...asked, ...turn.stream.filter((m) => !m.parent_tool_use_id)];
  const byCall = new Map<string, Entry[]>();
  for (const m of turn.stream) {
    if (!m.parent_tool_use_id) continue;
    const id = String(m.parent_tool_use_id);
    byCall.set(id, [...(byCall.get(id) ?? []), m]);
  }
  const subs = [...byCall].map(([startedBy, entries]) => ({ entries, startedBy, type: String(entries[0].subagent_type ?? "") }));
  // Once calls are spans a server counts them alone: they must add up, by themselves or with `unlogged`'s.
  const share = earlier && turn.share?.since === "start" ? undefined : turn.share;
  const calls = adds(main) || (!!share && !!rest([...callsOf(main, turn.seen), ...subs.flatMap((s) => callsOf(s.entries, turn.seen))], share));
  if (!calls) warn("no model-call spans: the run's calls don't add up to its result");
  return { main, subs, calls, earlier };
}

async function transcriptOf(turn: Turn): Promise<string | undefined> {
  if (!turn.session) return undefined;
  const projects = join(turn.configDir, "projects");
  for (const p of await readdir(projects).catch(() => [] as string[])) {
    const files = await readdir(join(projects, p)).catch(() => [] as string[]);
    if (files.includes(`${turn.session}.jsonl`)) return join(projects, p, `${turn.session}.jsonl`);
  }
  return undefined;
}

const read = async (path: string): Promise<Entry[]> => lines(await readFile(path, "utf8").catch(() => ""));
const at = (e: Entry) => Date.parse(String(e.timestamp ?? ""));

function blocks(message: unknown): Json[] {
  const content = (message as Json | undefined)?.content;
  return Array.isArray(content) ? content.filter((b) => b && typeof b === "object") : [];
}

/** The model's replies in `entries`, in order: each one's lines (it is written part by part) and what came before. */
function replies(entries: Entry[], seen: Set<string>): { id: string; lines: Entry[]; came: Entry[] }[] {
  const out = new Map<string, { id: string; lines: Entry[]; came: Entry[] }>();
  let came: Entry[] = [];
  for (const e of entries) {
    const m = e.message;
    if (!m || typeof m !== "object") continue;
    if (e.type === "assistant" && m.id && m.usage && typeof m.usage === "object") {
      if (m.model === "<synthetic>" || seen.has(m.id)) continue; // the harness's own, or an earlier run's
      if (!out.has(m.id)) {
        out.set(m.id, { id: String(m.id), lines: [], came });
        came = [];
      }
      out.get(m.id)!.lines.push(e);
    } else if (e.type === "user") {
      came.push(e);
    }
  }
  return [...out.values()];
}

function callsOf(entries: Entry[], seen: Set<string>): { model: string; tokens: Tokens }[] {
  return replies(entries, seen).map((r) => {
    const m = r.lines[r.lines.length - 1].message;
    return { model: String(m.model ?? ""), tokens: tokensOf(m.usage) };
  });
}

function usageOf(entries: Entry[], seen: Set<string>): { model: string; tokens: Tokens } | undefined {
  const calls = callsOf(entries, seen);
  if (!calls.length) return undefined;
  return { model: calls[0].model, tokens: calls.reduce((t, c) => add(t, c.tokens), none()) };
}

/**
 * A span (OpenInference kind LLM) per model call: its model, reply id, tokens and stop reason, what it said (text
 * and tool calls) and what came to it since the call before (the prompt, tool results), from when that came to its
 * reply's last part. A part is written once the model has finished it, so the first one's time is the first
 * output's, as an app sees it.
 */
function modelCalls(entries: Entry[], parent: SpanDraft, seen: Set<string>) {
  const out: { span: SpanDraft; asked: string[]; model: string; tokens: Tokens }[] = [];
  for (const r of replies(entries, seen)) {
    const m = r.lines[r.lines.length - 1].message;
    const times = [...r.came.slice(-1), ...r.lines].map(at).filter((t) => !Number.isNaN(t));
    if (!times.length) continue;
    const start = Math.min(...times);
    const model = String(m.model ?? "");
    const tokens = tokensOf(m.usage);
    const attrs: Attributes = {
      "openinference.span.kind": "LLM",
      "llm.provider": "anthropic",
      "llm.system": "anthropic",
      "llm.model_name": model,
      "llm.response.id": r.id,
      ...tokenAttrs(tokens),
    };
    if (m.stop_reason) attrs["llm.finish_reason"] = String(m.stop_reason);
    const first = at(r.lines[0]);
    if (!Number.isNaN(first)) attrs["llm.time_to_first_token_ms"] = Math.max(0, Math.round(first - start));
    r.came.forEach((e, i) => {
      const s = saidTo(e);
      attrs[`llm.input_messages.${i}.message.role`] = s.role;
      attrs[`llm.input_messages.${i}.message.content`] = s.text;
    });
    const parts = r.lines.flatMap((e) => blocks(e.message));
    const uses = parts.filter((b) => b.type === "tool_use");
    attrs["llm.output_messages.0.message.role"] = "assistant";
    attrs["llm.output_messages.0.message.content"] = said({ content: parts }).text;
    uses.forEach((b, j) => {
      const key = `llm.output_messages.0.message.tool_calls.${j}.tool_call`;
      attrs[`${key}.id`] = String(b.id);
      attrs[`${key}.function.name`] = String(b.name);
      attrs[`${key}.function.arguments`] = hide().inputs ? REDACTED : clip(json(b.input), TEXT);
    });
    seen.add(r.id);
    out.push({
      span: { name: "anthropic.messages.create", kind: "client", start, end: Math.max(...times), attrs, parent, ok: undefined },
      asked: uses.map((b) => String(b.id)),
      model,
      tokens,
    });
  }
  return out;
}

/** A span (kind TOOL) per tool call, under the model call that asked for it, from its asking to its result. */
function toolCalls(entries: Entry[], parent: SpanDraft, asked: Map<string, SpanDraft>, end: number): Map<string, SpanDraft> {
  const out = new Map<string, SpanDraft>();
  for (const e of entries) {
    for (const b of blocks(e.message)) {
      if (e.type === "assistant" && b.type === "tool_use" && b.id && !out.has(String(b.id))) {
        const id = String(b.id);
        const args = clip(json(b.input), VALUE);
        out.set(id, {
          name: String(b.name),
          kind: "internal",
          start: at(e),
          end,
          attrs: {
            "openinference.span.kind": "TOOL",
            "tool.name": String(b.name),
            "tool.id": id,
            "tool.parameters": args,
            "input.value": args,
            "input.mime_type": "application/json",
          },
          parent: asked.get(id) ?? parent,
          error: "no result by the run's end",
        });
      } else if (e.type === "user" && b.type === "tool_result") {
        const span = out.get(String(b.tool_use_id));
        if (!span) continue;
        const text = clip(resultText(b.content), VALUE);
        span.end = Math.max(at(e), span.start);
        span.attrs["output.value"] = text;
        span.attrs["output.mime_type"] = "text/plain";
        span.ok = b.is_error !== true;
        span.error = b.is_error === true ? (hide().outputs ? "the tool failed" : clip(text, 300) || "the tool failed") : undefined;
      }
    }
  }
  return out;
}

/** What the run's result says it used beyond `calls`, by model; undefined where the calls say more than it does. */
function rest(calls: { model: string; tokens: Tokens }[], share: Share): Record<string, Tokens> | undefined {
  const found: Record<string, Tokens> = {};
  for (const c of calls) found[c.model] = add(found[c.model] ?? none(), c.tokens);
  const out: Record<string, Tokens> = {};
  for (const [model, said] of Object.entries(share.models)) {
    const left = none();
    for (const k of TOKEN_KEYS) left[k] = said[k] - (found[model]?.[k] ?? 0);
    if (TOKEN_KEYS.some((k) => left[k] < 0)) return undefined;
    if (TOKEN_KEYS.some((k) => left[k] > 0)) out[model] = left;
  }
  return out;
}

/** A span (kind LLM) per model for the calls Claude Code makes that no transcript keeps (it titles a session with one). */
function unlogged(calls: { model: string; tokens: Tokens }[], turn: Turn, root: SpanDraft): SpanDraft[] {
  if (!turn.share || !calls.length) return [];
  return Object.entries(rest(calls, turn.share) ?? {}).map(([model, left]) => ({
    name: "anthropic.messages.create (not in transcript)",
    kind: "client",
    start: turn.end,
    end: turn.end,
    attrs: {
      "openinference.span.kind": "LLM",
      "llm.provider": "anthropic",
      "llm.system": "anthropic",
      "llm.model_name": model,
      "claude_agent_sdk.unlogged_calls": true,
      ...tokenAttrs(left),
    },
    parent: root,
  }));
}

/** Tokens as OpenInference says them: a prompt's count holds what was read from and written to the cache. */
function tokenAttrs(t: Tokens): Attributes {
  const prompt = t.input + t.cache_write + t.cache_read;
  return {
    "llm.token_count.prompt": prompt,
    "llm.token_count.completion": t.output,
    "llm.token_count.total": prompt + t.output,
    "llm.token_count.prompt_details.cache_read": t.cache_read,
    "llm.token_count.prompt_details.cache_write": t.cache_write,
    // Of those written, the ones kept for an hour: priced at twice the input rate, not the 5-minute one.
    "llm.token_count.prompt_details.cache_write_1h": Math.min(t.cache_write_1h, t.cache_write),
  };
}

/** What the result says of the run as a whole, named for the SDK: a cost under a name backends add up would be counted with its calls'. */
function resultAttrs(result: Json, share?: Share): Attributes {
  const out: Attributes = {};
  for (const k of ["num_turns", "duration_ms", "stop_reason", "subtype", "is_error", "ttft_ms"]) {
    if (result[k] !== undefined && result[k] !== null) out[`claude_agent_sdk.result.${k}`] = result[k];
  }
  if (share) {
    out["claude_agent_sdk.result.duration_api_ms"] = share.apiMs;
    out["claude_agent_sdk.result.cost_usd"] = share.cost;
  }
  return out;
}

/** A message's role and text: a tool's result as its text, a tool call by name only (its arguments are their own). */
function said(message: Json | undefined): { role: string; text: string } {
  const role = String(message?.role ?? "user");
  if (typeof message?.content === "string") return { role, text: clip(message.content, TEXT) };
  const out: string[] = [];
  let results = 0;
  for (const b of blocks(message)) {
    if (b.type === "text") out.push(clip(String(b.text ?? ""), TEXT));
    else if (b.type === "tool_use") out.push(`[calls ${b.name}]`);
    else if (b.type === "thinking") out.push(b.thinking ? `[thinks] ${clip(String(b.thinking), TEXT)}` : "[thinks]");
    else if (b.type === "tool_result") {
      results += 1;
      out.push(`[${b.is_error ? "error" : "result"} of ${b.tool_use_id}] ${clip(resultText(b.content), TEXT)}`);
    }
  }
  // A user turn that only brings tool results is the tools' turn, as OpenInference has it.
  return { role: results && results === out.length ? "tool" : role, text: out.join("\n") };
}

function resultText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return content === undefined || content === null ? "" : json(content);
  return content.map((b) => (typeof b?.text === "string" ? b.text : json(b))).join(" ");
}

/** What came to a model call. A tool's result, and a sub-agent's report, are outputs wherever they are quoted. */
function saidTo(e: Entry): { role: string; text: string } {
  const s = said(e.message);
  const output = e.origin?.kind === "task-notification" || blocks(e.message).some((b) => b.type === "tool_result");
  return output && hide().outputs ? { ...s, text: REDACTED } : s;
}

/** The first thing asked in `entries`: text from the user that is no tool's result. */
function promptOf(entries: Entry[]): string {
  for (const e of entries) {
    if (e.type !== "user" || e.isMeta === true) continue;
    if (e.origin?.kind === "task-notification" && hide().outputs) return REDACTED;
    const m = e.message;
    if (typeof m?.content === "string") return m.content;
    const text = blocks(m).filter((b) => b.type === "text").map((b) => b.text).join("\n");
    if (text) return text;
  }
  return "";
}

function lastText(entries: Entry[]): string {
  for (let i = entries.length - 1; i >= 0; i--) {
    if (entries[i].type !== "assistant") continue;
    const text = blocks(entries[i].message).filter((b) => b.type === "text").map((b) => b.text).join("\n");
    if (text) return text;
  }
  return "";
}

function json(v: unknown): string {
  try {
    return JSON.stringify(v) ?? "";
  } catch {
    return String(v);
  }
}

/** `text`, at most `n` characters, never ending inside a surrogate pair. */
function clip(text: string, n: number): string {
  if (text.length <= n) return text;
  const cut = text.slice(0, n);
  return /[\uD800-\uDBFF]$/.test(cut) ? cut.slice(0, -1) : cut;
}

/** OpenInference's settings for what spans may say, read each time as an app may set them after this loads. */
function hide() {
  const on = (name: string) => (process.env[`OPENINFERENCE_${name}`] ?? "").trim().toLowerCase() === "true";
  const inputs = on("HIDE_INPUTS");
  const outputs = on("HIDE_OUTPUTS");
  return {
    inputs,
    outputs,
    inputMessages: inputs || on("HIDE_INPUT_MESSAGES"),
    outputMessages: outputs || on("HIDE_OUTPUT_MESSAGES"),
    inputText: on("HIDE_INPUT_TEXT"),
    outputText: on("HIDE_OUTPUT_TEXT"),
  };
}

const REDACTED = "__REDACTED__";

function masked(attrs: Attributes): Attributes {
  const h = hide();
  const out: Attributes = {};
  for (const [k, v] of Object.entries(attrs)) {
    const input = k.startsWith("llm.input_messages.");
    const output = k.startsWith("llm.output_messages.");
    if ((input && h.inputMessages) || (output && h.outputMessages)) continue;
    if ((k === "input.mime_type" && h.inputs) || (k === "output.mime_type" && h.outputs)) continue;
    const text = k.endsWith(".message.content");
    const redact =
      ((k === "input.value" || k === "tool.parameters") && h.inputs) ||
      (k === "output.value" && h.outputs) ||
      (input && text && h.inputText) ||
      (output && text && h.outputText);
    out[k] = redact ? REDACTED : v;
  }
  return out;
}

function warn(what: string, e?: unknown) {
  console.warn(`AmpUp Memory: ${what}${e === undefined ? "" : `: ${(e as Error)?.message ?? e}`}`);
}

// ---------------------------------------------------------------------------------------------------------------
// Sending

interface Sink {
  /** The span the app is in now, for one that keeps the app's traces together. */
  parent(): unknown;
  send(trace: Trace): Promise<void> | void;
  flush(): Promise<void>;
}

const SCOPE = "ampup-memory";
const MAX_EXPORT = 4 << 20;

/** Sends spans over OTLP/HTTP as JSON, a run's together. */
class OtlpSink implements Sink {
  private readonly url: string;
  private readonly headers: Record<string, string>;
  private readonly resource: Json;
  private readonly timeout: number;
  private readonly sending = new Set<Promise<void>>();

  constructor(opts: TracingOptions) {
    const env = process.env;
    const base = env.OTEL_EXPORTER_OTLP_ENDPOINT;
    const named =
      env.OTEL_EXPORTER_OTLP_TRACES_ENDPOINT || (base ? `${base.replace(/\/+$/, "")}/v1/traces` : undefined);
    // The environment's headers are its endpoint's (another backend's key, say): never another host's, given here,
    // nor one's given here where the environment names no endpoint for them.
    const theirs = !opts.endpoint || (!!named && originOf(named) === originOf(opts.endpoint) && !!originOf(named));
    const to = withoutPassword(opts.endpoint || named || "http://localhost:4318/v1/traces");
    this.url = to.url;
    this.headers = sendable({
      ...(to.basic ? { authorization: to.basic } : {}),
      ...(theirs ? headersOf(env.OTEL_EXPORTER_OTLP_HEADERS) : {}),
      ...(theirs ? headersOf(env.OTEL_EXPORTER_OTLP_TRACES_HEADERS) : {}),
      ...(opts.token ? { authorization: `Bearer ${opts.token.trim()}` } : {}),
      ...(opts.readers ? { "x-memstore-readers": opts.readers } : {}),
      "content-type": "application/json",
    });
    this.timeout = Number(env.OTEL_EXPORTER_OTLP_TRACES_TIMEOUT || env.OTEL_EXPORTER_OTLP_TIMEOUT) || 10_000;
    const attributes: Attributes = {
      "telemetry.sdk.name": SCOPE,
      "telemetry.sdk.language": "nodejs",
      ...headersOf(env.OTEL_RESOURCE_ATTRIBUTES, false),
    };
    attributes["service.name"] =
      opts.serviceName || env.OTEL_SERVICE_NAME || attributes["service.name"] || "claude-agent-sdk";
    this.resource = { attributes: attributesOf(attributes) };
  }

  parent() {
    return undefined; // a trace of its own: this sends no span of the app's for it to be under
  }

  send(trace: Trace) {
    const traceId = randomBytes(16).toString("hex");
    const ids = new Map(trace.spans.map((s) => [s, randomBytes(8).toString("hex")]));
    let batch: string[] = [];
    let size = 0;
    const post = () => {
      if (!batch.length) return;
      const body =
        `{"resourceSpans":[{"resource":${JSON.stringify(this.resource)},` +
        `"scopeSpans":[{"scope":{"name":"${SCOPE}"},"spans":[${batch.join(",")}]}]}]}`;
      const sending = this.post(body).catch((e) => warn(`${trace.spans.length} spans not sent`, e));
      this.sending.add(sending);
      void sending.finally(() => this.sending.delete(sending));
      batch = [];
      size = 0;
    };
    for (const s of trace.spans) {
      const one = JSON.stringify({
        traceId,
        spanId: ids.get(s),
        ...(s.parent ? { parentSpanId: ids.get(s.parent) } : {}),
        name: s.name,
        kind: s.kind === "client" ? 3 : 1,
        startTimeUnixNano: nanos(s.start),
        endTimeUnixNano: nanos(Math.max(s.start, s.end)),
        attributes: attributesOf(s.attrs),
        ...(s.error ? { status: { code: 2, message: s.error } } : s.ok ? { status: { code: 1 } } : {}),
      });
      if (size + one.length > MAX_EXPORT) post();
      batch.push(one);
      size += one.length;
    }
    post();
  }

  /** Sent, tried again while the server says to, within the timeout in all: a program at its end waits no longer. */
  private async post(body: string) {
    const deadline = Date.now() + this.timeout;
    for (let i = 0; ; i++) {
      let why: string;
      let wait = 500 * 2 ** i;
      try {
        const signal = AbortSignal.timeout(Math.max(1, deadline - Date.now()));
        const r = await fetch(this.url, { method: "POST", headers: this.headers, body, signal });
        if (r.ok) {
          const refused = ((await r.json().catch(() => null)) as Json | null)?.partialSuccess;
          if (Number(refused?.rejectedSpans) > 0) warn(`${refused.rejectedSpans} spans refused: ${refused.errorMessage ?? ""}`);
          return;
        }
        why = `HTTP ${r.status} ${clip(await r.text().catch(() => ""), 200)}`;
        if (![429, 502, 503, 504].includes(r.status)) throw new Error(why);
        const after = Number(r.headers.get("retry-after"));
        if (after > 0) wait = after * 1000;
      } catch (e) {
        if ((e as Error).message?.startsWith("HTTP ")) throw e;
        // Its kind only: the message may quote what was sent, or where.
        const { name, cause } = e as Error & { cause?: { code?: string } };
        why = cause?.code ? `${name} (${cause.code})` : name;
      }
      if (Date.now() + wait >= deadline) throw new Error(why);
      await new Promise((done) => setTimeout(done, wait));
    }
  }

  async flush() {
    await Promise.all(this.sending);
  }
}

function originOf(url: string): string | undefined {
  try {
    return new URL(url).origin;
  } catch {
    return undefined;
  }
}

/** A URL's `user:password@` as the header it stands for: `fetch` takes no such URL, and says it whole in its error. */
function withoutPassword(text: string): { url: string; basic?: string } {
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    return { url: text };
  }
  if (!url.username && !url.password) return { url: text };
  const who = `${decodeURIComponent(url.username)}:${decodeURIComponent(url.password)}`;
  url.username = url.password = "";
  return { url: url.href, basic: `Basic ${Buffer.from(who).toString("base64")}` };
}

/** `headers` without any `fetch` would refuse, named without its value. */
function sendable(headers: Record<string, string>): Record<string, string> {
  return Object.fromEntries(
    Object.entries(headers).filter(([name, value]) => {
      try {
        return !!new Headers([[name, value]]);
      } catch {
        warn(`the header ${JSON.stringify(name)} has a value that can't be sent, and is left out`);
        return false;
      }
    }),
  );
}

/** `a=1,b=2` as the OpenTelemetry environment writes it (values percent-encoded). */
function headersOf(text: string | undefined, lower = true): Record<string, string> {
  const out: Record<string, string> = {};
  for (const pair of (text ?? "").split(",")) {
    const i = pair.indexOf("=");
    if (i <= 0) continue;
    const key = pair.slice(0, i).trim();
    let value = pair.slice(i + 1).trim();
    try {
      value = decodeURIComponent(value);
    } catch {
      // not encoded: as it is
    }
    if (key) out[lower ? key.toLowerCase() : key] = value;
  }
  return out;
}

const nanos = (ms: number) => String(BigInt(Math.round(Number.isFinite(ms) ? ms : Date.now())) * 1_000_000n);

function attributesOf(attrs: Attributes): Json[] {
  return Object.entries(attrs).map(([key, v]) => ({
    key,
    value:
      typeof v === "string"
        ? { stringValue: v }
        : typeof v === "boolean"
          ? { boolValue: v }
          : Number.isInteger(v)
            ? { intValue: String(v) }
            : { doubleValue: v },
  }));
}

/** Sends spans through the app's own OpenTelemetry, under the span each run was started in. */
class ProviderSink implements Sink {
  private readonly api: Json;

  constructor(private readonly provider: TracerProviderLike) {
    // The app's copy: it has one, as it has a provider. Loaded here, so that no other app needs it.
    this.api = createRequire(import.meta.url)("@opentelemetry/api");
  }

  parent() {
    return this.api.context.active();
  }

  send(trace: Trace) {
    const { SpanKind, SpanStatusCode, trace: tracing } = this.api;
    const tracer = this.provider.getTracer(SCOPE) as Json;
    const made = new Map<SpanDraft, { span: Json; context: unknown }>();
    for (const s of trace.spans) {
      const under = s.parent ? made.get(s.parent)!.context : trace.parent;
      const kind = s.kind === "client" ? SpanKind.CLIENT : SpanKind.INTERNAL;
      const span = tracer.startSpan(s.name, { kind, startTime: s.start, attributes: s.attrs }, under);
      if (s.error) span.setStatus({ code: SpanStatusCode.ERROR, message: s.error });
      else if (s.ok) span.setStatus({ code: SpanStatusCode.OK });
      made.set(s, { span, context: tracing.setSpan(under, span) });
    }
    for (const s of [...trace.spans].reverse()) made.get(s)!.span.end(Math.max(s.start, s.end));
  }

  async flush() {
    await (this.provider as Json).forceFlush?.();
  }
}
