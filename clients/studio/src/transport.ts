import type { Selection } from "./memory/types";

// How the pages reach the memory. The pages never fetch a URL themselves: every read and change goes through the
// `Transport` the host gives `MemoryStudio`. `ampup-memory serve --local` serves them with `LocalTransport`
// (same-origin calls to the server's own routes); a hosted console gives one that reaches the memory through its
// own routes, as the signed-in person, and adds what it keeps itself (saved arms, area owners, an org's members).

/** A refused or failed call: the server's status and its `error`, and the whole reply. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
    /** The whole reply, for routes that say more than `error`. */
    readonly body: Record<string, unknown> = {},
  ) {
    super(message);
  }
}

/**
 * What a failed reply that says nothing (no JSON `error`) means. A 502, 503 or 504 like that comes from a gateway
 * in front of the server giving up on it (slow, or restarting), not from the server refusing: worth trying again.
 */
export function failedWithout(status: number): string {
  if (status === 504)
    return "The server took too long to answer (504). Nothing was lost: try again.";
  if (status === 502 || status === 503) {
    return `The server couldn't be reached just now (${status}). Try again in a moment.`;
  }
  return `request failed (${status})`;
}

/** Whether asking again may well work: the server or a gateway in front of it gave up, or the connection dropped. */
export function retryable(e: unknown): boolean {
  if (e instanceof ApiError) return e.status === 429 || e.status >= 500;
  // fetch's own failure: the connection dropped or never opened.
  return e instanceof TypeError;
}

/**
 * The memory's routes the pages call, each taking and answering what memstore's route of the same purpose does:
 *
 * - `browse`  `{op, path?, id?, limit?, after?, days?}`: memstore's `/browse` (the tree, an episode, the
 *             branches, the schema, advice usage).
 * - `search`  `{query}`: the 30 best-matching facts, answered as `{facts}` (memstore's `/search` answers
 *             `{replies: [[...facts]]}` to `{calls: [[query, 30, -1]]}`). With `{query, options, cursor?}`:
 *             one search for everything, answered as memstore's `/search` answers its sixth argument
 *             (`{calls: [[query, 30, -1, null, cursor, options]]}`): `{named, hits, passages, groups, counts,
 *             judged, cursor}`. A host that doesn't pass `options` on answers `{facts}`, and the page shows those.
 * - `me`      `{}`: who the memory says the caller is (memstore's `GET /me`).
 * - `lessons` `{space?, person?, key?, since?, limit?}`: what the memory learned (memstore's `/lessons`).
 * - `mcp`     `{method: "tools/list" | "tools/call", params?}`: one JSON-RPC call to memstore's `/mcp`, answered
 *             as its JSON-RPC reply.
 * - `agent`   `{question, tools, model?, maxToolCalls?, history?}`: an agent answers with those tools
 *             (memstore's `/agent/run`, `max_tool_calls`), and its trace. Streamed (`Transport.stream`), the same
 *             run is told as it goes.
 * - `admin`   `{op, …}`: an org admin's reads and changes (memstore's `/admin`): `activity` (with `sinceDays`),
 *             `conversation`, `user_facts`, `advice_trail`, `ratify_advice`, `branch_diff`, `merge_branch`,
 *             and `set_activity {on}` (memstore's `set_settings`).
 * - `review`  `{op, …}`: owner review and the entity graph (memstore's `/admin` governance ops), for any member.
 * - `learn`   `{op: "add", items, for?}`: add files, pasted text or an answer to the memory (memstore's `/learn`);
 *             `{op: "status", episode_ids}`: what it learned from them so far (memstore's `/learn/status`).
 * - `skills`  `{op: "list" | "get" | "review", skill?, origin?}`: the skills (a repository's and the compiled ones), how the sessions that
 *             loaded them went, and the revisions proposed from that (memstore's `/skills/review`).
 * - `trace_feedback`  `{trace_id, span_id?, value, note?}`, `{conversation_id, service?, value, note?}`, or either
 *             with `withdraw: true` in place of a value: the reader's feedback on a span, a trace or a session of
 *             OpenTelemetry traces (memstore's `/traces/feedback`). What was given is read through `browse`.
 * - `trace_sets`  `{op: "create", name}`, `{op: "add", set, trace_id, span_id?, expected? | expected_label?, note?}`,
 *             `{op: "remove", set, trace_id, span_id?}`: test sets made from traces (memstore's `/traces/sets`).
 *             Read through `browse` (`otel_sets`, `otel_set`, `otel_set_export`).
 * - `trace_queues`  `{op: "create", name, rule?}`, `{op: "add", queue, trace_id, span_id?, note?}`, `{op: "next",
 *             queue, days?, skip?}`, `{op: "done", queue, trace_id, span_id?}`: review queues over traces
 *             (memstore's `/traces/queues`). Read through `browse` (`otel_queues`, `otel_queue`).
 * - `trace_monitors`  `{op: "list"}`, `{op: "set_score_rule", name, check, value?, service?}`, `{op:
 *             "set_alert_rule", name, metric, over, window_hours?, service?, kind?, model?, prompt?}`, `{op:
 *             "delete_rule", kind: "score" | "alert", name}`, `{op: "set_webhook", url}`, `{op: "delete_webhook"}`,
 *             `{op: "firings", days?}`, `{op: "evaluate"}`: an org admin's scoring rules, alert rules, own webhook and
 *             own alerts that fired (memstore's `/traces/monitors`, refused to anyone else). The scores and figures
 *             they watch are read through `browse` (`otel_scores`, `otel_metrics`, `otel_prompts`).
 * - `trace_replay`  `{op: "open", trace_id, span_id}`, `{op: "run", trace_id, span_id, messages?, model?, params?:
 *             {temperature?, max_tokens?}}`: a model call from a trace the caller reads, opened as its span carries it
 *             and asked again on a model the engine offers (memstore's `/traces/replay`). Nothing is kept.
 * - `forget`  `{trace}`: deletes one of the reader's own transcripts whole, for everyone (memstore's `/forget`).
 *
 * The selection's team and branch go along (`?team=`, `?branch=`); its org is the transport's to place (a
 * console names it in its own path; the local server serves one memory and names none).
 */
export type Area =
  | "browse"
  | "search"
  | "me"
  | "lessons"
  | "mcp"
  | "agent"
  | "admin"
  | "review"
  | "learn"
  | "skills"
  | "about"
  | "trace_feedback"
  | "trace_sets"
  | "trace_queues"
  | "trace_monitors"
  | "trace_replay"
  | "forget";

/**
 * Whether a transport reaches what a group of sections needs: `true`, `false` (the sections are hidden), or
 * `"probe"`: ask the server once (`probe` in `MemoryStudio`: what `/me` says the caller may do, else a call that
 * only a caller allowed can make) and show them only if it allows them, so they appear on their own once it does.
 */
export type Capability = boolean | "probe";

export interface Capabilities {
  /**
   * The org admins' reads (`admin`): People, Not answered, Branches and Owners, each conversation's trace, the
   * advice trail and its ratification, and Search's "by person" facet.
   */
  admin?: Capability;
  /** Owner review and the entity graph (`review`): Review, Graph, and an entity's owner on its page. */
  review?: Capability;
  /** An agent answering with the memory's tools (`agent`): Ask. */
  agent?: boolean;
  /** What the memory learned (`lessons`): Learned. */
  lessons?: Capability;
  /** Reading one of the org's teams' memories (`?team=`): the memory picker. */
  teams?: boolean;
  /** Changing the org's settings (`admin {op: "set_activity"}`): People's activity switch. */
  settings?: boolean;
  /** Adding to the memory by hand and reading back what it learned (`learn`): Add to memory, Remember this. */
  learn?: boolean;
  /** A connected repository's skills, graded and reviewed (`skills`): Repo skills. */
  repoSkills?: boolean;
  /**
   * The reader's own About you (`about`, memstore's `/about`): About you. `"probe"`: where `/me` says the org has it
   * (a server before About you says nothing, and the page is hidden there).
   */
  about?: Capability;
  /**
   * The org's and its teams' context (`browse` `context`): Context. Unset: shown. `"probe"`: where `/me` says the org
   * has it (a server before the context says nothing, and the page is hidden there).
   */
  context?: Capability;
  /**
   * What apps paired to a local memory wrote, waiting for approval: Waiting, through `admin`'s `held_list`,
   * `held_approve` and `held_reject`. A local server's own caller's alone, on its local port; a console has none.
   */
  held?: Capability;
  /**
   * Every member's traces (`browse` `open_traces` and `open_trace`) and deleting one's own (`forget`): Traces
   * shows them. `"probe"`: where `/me` says the caller reads them (`open_traces`: the org opens its members' traces to each
   * other). A server before them says nothing, and Traces is as it was.
   */
  openTraces?: Capability;
  /**
   * The live feed (`browse` `{op: "live"}`): Feed, the memory's open agent sessions right now. `"probe"`: where
   * `/me` says the caller reads it (`live_feed`: the org's feed is on; on `serve --local`, its own caller), so the
   * page appears once an admin turns it on. A server before the feed says nothing, and the page is hidden there.
   */
  live?: Capability;
  /**
   * Removing one fact for every reader (`admin`'s `retract_facts`), only that fact: an entity page's "Remove this
   * fact". A local server's own caller's alone, on its local port; a console has none.
   */
  removeFacts?: boolean;
  /**
   * The host opens a pull request for a repository skill's proposed revision an admin approves (`skills`'s
   * `approve`): a console with a GitHub connector. Without it, a proposal is copied by hand.
   */
  skillPrs?: boolean;
  /**
   * Giving feedback on a span, a trace or a session of OpenTelemetry traces (`trace_feedback`): the Right / Wrong
   * and Good / Bad controls on Traces. Without it, feedback already given is still shown (it is read through
   * `browse`), with nothing to give it by.
   */
  traceFeedback?: boolean;
  /**
   * Making test sets and review queues from traces, and working a queue (`trace_sets`, `trace_queues`): Traces'
   * Review and Test sets tabs, and "Add to test set" / "Add to review queue" on a trace. Without it, the sets and
   * queues already made are still shown (read through `browse`), with nothing to change them by.
   */
  traceLists?: boolean;
  /**
   * An org admin's trace monitoring (`trace_monitors`): Traces' Alerts tab, its scoring and alert rules, the admin's
   * own webhook and the alerts that fired. The tab shows only where the server answers the caller's `list`: it
   * refuses anyone who isn't an admin, so others never see it. Without it, the tab is hidden (scores already found
   * are still shown, read through `browse`).
   */
  traceMonitors?: boolean;
  /**
   * Replaying a model call (`trace_replay`): "Replay" on a model call's span, in its drawer and on its row, opens its
   * messages, model and parameters to edit and asks it again beside the original. Without it, the Replay tab says
   * replay is not available here.
   */
  traceReplay?: boolean;
  /**
   * Changing the memory: adding to it, deciding a review, resolving a conflict, handing an entity on, running a tool
   * that writes. Left out, it is probed: `/me` says whether the org holds the caller as a viewer, who only reads.
   * The controls that change something are hidden or disabled for a viewer (the server refuses them anyway).
   */
  write?: Capability;
}

/** A host's connector reading repositories (`repoConnection`): where it is installed, and how many it syncs. */
export interface RepoConnection {
  /** Where the repositories are: GitHub unless the host says GitLab. */
  provider?: "github" | "gitlab";
  /** The account it is installed on (a GitHub org or user, a GitLab group), when the host knows it. */
  account?: string;
  /** The repositories it syncs: none yet while a connection made just now starts them. */
  repos: number;
}

/** A set of tools an agent answers with, a model and a cap on its tool calls (Ask). */
export interface Arm {
  id: string;
  name: string;
  tools: string[];
  /** A name memstore's `/agent/run` takes (its `MODELS`). */
  model:
    | "haiku"
    | "sonnet"
    | "opus"
    | "fable"
    | "gpt-sol"
    | "gpt-terra"
    | "deepseek"
    | "qwen";
  maxToolCalls: number;
  /** One every memory has, not saved and not deletable. */
  builtin?: boolean;
}

/** Where a host keeps an org's own arms, beside the ones every memory has. */
export interface ArmStore {
  list(sel: Selection): Promise<Arm[]>;
  /** Saves a new arm (no `id`) or changes one; answers it as saved. */
  save(
    sel: Selection,
    arm: Omit<Arm, "id" | "builtin"> & { id?: string },
  ): Promise<Arm>;
  remove(sel: Selection, id: string): Promise<void>;
}

export type AreaOwnerKind = "episode_type" | "category" | "entity_type";

/** Who decides for an area of the memory: a branch's conflicts in it, and the advice learned in it. */
export interface AreaOwner {
  kind: AreaOwnerKind;
  area: string;
  owner: string;
  setBy: string;
  setAt: string;
}

/** Where a host keeps an org's area owners (Owners). Without one, Owners shows the entities' owners alone. */
export interface AreaOwnerStore {
  list(org: string): Promise<AreaOwner[]>;
  /** Sets (or, with `owner` null, removes) an area's owner; answers every owner after. */
  set(
    org: string,
    kind: AreaOwnerKind,
    area: string,
    owner: string | null,
  ): Promise<AreaOwner[]>;
}

/**
 * Where a host keeps a page's last complete answer for the person reading (Home's numbers), so the page shows it at
 * once the next time it opens, marked as updating, while it reads the memory again. `name` carries the answer's
 * shape and its version (`home/1`): a host keeps it as given and answers it back unchanged. The host decides for how
 * long and for whom: it must never answer one person's or one org's to another.
 */
export interface KeptAnswers {
  /** The answer last kept under `name` for this selection, if the host still has it. */
  get(sel: Selection, name: string): unknown;
  /** Keeps `value`, an answer the page worked out completely, in place of the one before. */
  set(sel: Selection, name: string, value: unknown): void;
}

export interface Transport {
  /** One call to the memory (see `Area`). Rejects with an `ApiError` on a refusal. */
  call<T>(
    sel: Selection,
    area: Area,
    body?: Record<string, unknown>,
  ): Promise<T>;
  /**
   * An agent run (`agent`) told as it goes: memstore's `/agent/run` with `stream: true`, whose reply is one JSON
   * event a line (`readEvents`). `on` gets each event; the promise answers the run as `call` would. Without it,
   * Ask waits for the whole run.
   */
  stream?<T>(
    sel: Selection,
    area: "agent",
    body: Record<string, unknown>,
    on: (event: RunEvent) => void,
  ): Promise<T>;
  /** Where the slowest pages' last answers are kept between visits; without it, every open reads anew. */
  kept?: KeptAnswers;
  /** What it reaches; what it leaves out is hidden. */
  capabilities: Capabilities;
  /** The org's own saved arms (Ask); without it, the arms every memory has. */
  arms?: ArmStore;
  /** The org's area owners (Owners). */
  owners?: AreaOwnerStore;
  /** The org's members, for the admin's "by person" facet beside who was active. */
  members?(sel: Selection): Promise<string[]>;
  /**
   * Where the host connects a repository whose skills Repo skills reads (a console's GitHub connector), for its
   * empty state. Without one, the page says how a local server reads one (`sources add skills`).
   */
  connectRepos?(sel: Selection): string | undefined;
  /**
   * Whether the host's connector for repositories (a console's GitHub connector) is connected, for Repo skills'
   * empty state. Connected, with no repository's skill read yet, its first syncs are still reading them: the page
   * says so and looks again, rather than offering to connect. Without one, or `null`, it offers `connectRepos`.
   */
  repoConnection?(sel: Selection): Promise<RepoConnection | null>;
  /**
   * The command that connects `ampup-memory-client` on a person's machine to this memory, once (a hosted memory's
   * `ampup-memory-client join <server> --org <org>`), for Skills' "Import skills" CLI tab. Without one, the tab names
   * the server and org as placeholders (until it answers, where it reads them).
   */
  connectCommand?(sel: Selection): string | undefined | Promise<string | undefined>;
  /**
   * The mark Skills shows beside a skill the memory compiled (the host's brand, a console's own). Without one, the
   * Studio's mark.
   */
  compiledMark?(): React.ReactNode;
  /**
   * The Slack workspace's own URL (`https://acme.slack.com`), where a message's link starts, for a source that
   * names a channel and a message but not the workspace (`slack:C0…:#general:<ts>`). Without one, only a source
   * that is a link itself (`slack:https://acme.slack.com/archives/…`) opens in Slack.
   */
  slackWorkspaceUrl?(): string | undefined;
  /** An error as the pages say it. A host may act on one first (sign in again on a 401). */
  errorText?(e: unknown): string;
}

let current: Transport | null = null;

/** The transport the pages call through; `MemoryStudio` sets it. */
export function transport(): Transport {
  if (!current)
    throw new Error(
      "no transport: render the pages inside <MemoryStudio transport={…}>",
    );
  return current;
}

/** Sets the transport the pages call through (`MemoryStudio` does, as it renders). */
export function setTransport(t: Transport) {
  current = t;
}

/** An error as the pages say it: the transport's way, else its message. */
export function errorText(e: unknown): string {
  const own = current?.errorText;
  if (own) return own(e);
  return e instanceof Error ? e.message : String(e);
}

/**
 * The calls each probed capability is checked with where `/me` doesn't say (a server before its `capabilities`): a
 * harmless read that only a caller allowed it can make. A reply is a yes; a refusal is a no.
 */
const PROBES: Record<
  "admin" | "review" | "lessons",
  [Area, Record<string, unknown>]
> = {
  // Each answers without reading every session: the categories' names alone, and the lessons' probe.
  admin: ["admin", { op: "advice_trail", categories_only: true }],
  review: ["review", { op: "entity_owners" }],
  lessons: ["lessons", { probe: true }],
};

/** Each capability resolved to yes or no (a probed one once its probe answers; until then, no). */
export type Resolved = {
  admin: boolean;
  /**
   * Reads every person's own advice at once (`advice_usage` with `person: "*"`): the platform's operator, signed in as
   * themselves, for support. Only `/me` says it (`advice_everyone`); no probe asks.
   */
  everyone: boolean;
  review: boolean;
  agent: boolean;
  lessons: boolean;
  teams: boolean;
  settings: boolean;
  repoSkills: boolean;
  /** Approves what paired apps wrote (`held`): a local server's own caller. */
  held: boolean;
  /** May change the memory: false for a viewer of the org. */
  write: boolean;
  /** About you: given, or `/me` says the org has it. */
  about: boolean;
  /** Context: unless given as false, or probed and `/me` doesn't say the org has it. */
  context: boolean;
  /** Traces shows every member's: given, or `/me` says the caller reads them. */
  openTraces: boolean;
  /** Feed: given, or `/me` says the caller reads the org's live feed. */
  live: boolean;
};

/**
 * What memstore's `/me` says the caller may do in each org they belong to (`capabilities`), their role in each
 * (`memberships`), and the org the request was in (`org`). A server before them says none.
 */
interface MeCapabilities {
  org?: string | null;
  memberships?: Record<string, { role?: string } | null>;
  capabilities?: Record<
    string,
    {
      admin?: boolean;
      activity?: boolean;
      review?: boolean;
      lessons?: boolean;
      advice_everyone?: boolean;
      about?: boolean;
      context?: boolean;
      open_traces?: boolean;
      live_feed?: boolean;
    }
  >;
}

/**
 * What `/me` says, or undefined where it failed. `can`: the probed capabilities as it says them, or undefined where
 * it doesn't (a server before them): then each is probed. `write`: false only where the org holds the caller as a
 * viewer. The selection's org, else the one the request was in (a local server's, which the pages name as they
 * like). Each answers as its probe did: `admin` only where the org shows its people's activity, which the admin
 * probe (`advice_trail`) needs too.
 */
async function told(
  t: Transport,
  sel: Selection,
): Promise<
  | {
      can?: Record<keyof typeof PROBES, boolean>;
      write: boolean;
      everyone: boolean;
      /** The pages `/me` says the org has; none where it doesn't say. */
      about: boolean;
      context: boolean;
      openTraces: boolean;
      live: boolean;
    }
  | undefined
> {
  let me: MeCapabilities;
  try {
    me = await t.call<MeCapabilities>(sel, "me");
  } catch {
    return undefined;
  }
  const inOrg = <T>(all: Record<string, T> | undefined): T | undefined =>
    all && typeof all === "object"
      ? (all[sel.org] ?? (me.org ? all[me.org] : undefined))
      : undefined;
  const write = inOrg(me?.memberships)?.role !== "viewer";
  const c = inOrg(me?.capabilities);
  if (!me?.capabilities || typeof me.capabilities !== "object")
    return { write, everyone: false, about: false, context: false, openTraces: false, live: false };
  return {
    everyone: c?.advice_everyone === true,
    about: c?.about === true,
    context: c?.context === true,
    openTraces: c?.open_traces === true,
    live: c?.live_feed === true,
    can: {
      admin: c?.admin === true && c.activity !== false,
      review: c?.review === true,
      lessons: c?.lessons === true,
    },
    write,
  };
}

/**
 * Asks the server about each capability given as `"probe"`: `/me` once, else a call per capability. Whether the
 * caller may write is `/me`'s to say (unless the transport says): where it can't, they may, and the server decides.
 */
export async function probe(t: Transport, sel: Selection): Promise<Resolved> {
  const caps = t.capabilities;
  const keys = Object.keys(PROBES) as (keyof typeof PROBES)[];
  const write = caps.write ?? "probe";
  const said =
    write === "probe" ||
    keys.some((k) => caps[k] === "probe") ||
    caps.about === "probe" ||
    caps.context === "probe" ||
    caps.openTraces === "probe" ||
    caps.live === "probe"
      ? await told(t, sel)
      : undefined;
  const one = async (k: keyof typeof PROBES): Promise<boolean> => {
    const c = caps[k];
    if (c !== "probe") return c ?? false;
    if (said?.can) return said.can[k];
    const [area, body] = PROBES[k];
    return t.call(sel, area, body).then(
      () => true,
      () => false,
    );
  };
  // Held writes: `/me` doesn't say; the list answers only the local server's own caller, on its local port.
  const held =
    caps.held === "probe"
      ? t.call(sel, "admin", { op: "held_list" }).then(
          () => true,
          () => false,
        )
      : Promise.resolve(caps.held ?? false);
  const [admin, review, lessons, mayHold] = await Promise.all([
    one("admin"),
    one("review"),
    one("lessons"),
    held,
  ]);
  return {
    admin,
    everyone: said?.everyone ?? false,
    review,
    agent: caps.agent ?? false,
    lessons,
    teams: caps.teams ?? false,
    settings: caps.settings ?? false,
    repoSkills: caps.repoSkills ?? false,
    held: mayHold,
    write: write === "probe" ? (said?.write ?? true) : write,
    about: caps.about === "probe" ? (said?.about ?? false) : caps.about === true,
    context:
      caps.context === "probe" ? (said?.context ?? false) : caps.context !== false,
    openTraces: caps.openTraces === "probe" ? (said?.openTraces ?? false) : caps.openTraces === true,
    live: caps.live === "probe" ? (said?.live ?? false) : caps.live === true,
  };
}

/** What is known before any probe answers: what is given as true; writing, unless given as false. */
export function given(t: Transport): Resolved {
  const c = t.capabilities;
  return {
    admin: c.admin === true,
    everyone: false,
    review: c.review === true,
    agent: c.agent === true,
    lessons: c.lessons === true,
    teams: c.teams ?? false,
    settings: c.settings ?? false,
    repoSkills: c.repoSkills ?? false,
    held: c.held === true,
    write: c.write !== false,
    about: c.about === true,
    context: c.context === undefined || c.context === true,
    openTraces: c.openTraces === true,
    live: c.live === true,
  };
}

/** Why a control that changes the memory is off: the caller is a viewer of the org. */
export const READS_ONLY = "Viewers can't change this memory";

/**
 * What a streamed agent run tells as it goes (memstore's `/agent/run` with `stream: true`): `tool` (a call starts),
 * `step` (it ended), `text` (more of the answer), `reset` (the text so far wasn't the answer), `ping`, then `done`
 * (the run, as unstreamed) or `error`.
 */
export type RunEvent = { event: string } & Record<string, unknown>;

/**
 * A streamed run's reply, read: each event to `on` as its line comes, the run (`done`) as the answer, and an
 * `ApiError` for `error` or a refusal. A reply that isn't a stream (a server that doesn't stream answers the run
 * whole) is the run itself.
 */
export async function readEvents<T>(res: Response, on: (event: RunEvent) => void): Promise<T> {
  const streamed = (res.headers.get("content-type") ?? "").includes("ndjson");
  if (!res.ok || !streamed || !res.body) {
    const text = await res.text();
    let data: Record<string, unknown> = {};
    try {
      data = text.trim() ? (JSON.parse(text) as Record<string, unknown>) : {};
    } catch {
      data = { error: text.slice(0, 500) || res.statusText };
    }
    // A reply kept alive by its host (whitespace first) carries its failure in the body.
    const status = typeof data.status === "number" ? data.status : res.status;
    if (!res.ok || (typeof data.error === "string" && !("answer" in data)))
      throw new ApiError(status, typeof data.error === "string" ? data.error : failedWithout(status), data);
    return data as T;
  }
  const reader = res.body.getReader();
  const text = new TextDecoder();
  let held = "";
  for (;;) {
    const { value, done } = await reader.read();
    held += done ? text.decode() : text.decode(value, { stream: true });
    const lines = held.split("\n");
    held = done ? "" : (lines.pop() ?? "");
    for (const line of lines) {
      if (!line.trim()) continue;
      let event: RunEvent;
      try {
        event = JSON.parse(line) as RunEvent;
      } catch {
        continue;
      }
      if (event.event === "done") {
        void reader.cancel().catch(() => {});
        return event as unknown as T;
      }
      if (event.event === "error") {
        const status = typeof event.status === "number" ? event.status : 500;
        throw new ApiError(
          status,
          typeof event.error === "string" ? event.error : failedWithout(status),
          event,
        );
      }
      on(event);
    }
    if (done) throw new ApiError(502, failedWithout(502), {});
  }
}
