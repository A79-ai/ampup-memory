import "./studio.css";
import "./trace-page.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { call } from "../memory/api";
import { errorText } from "../transport";
import { usd, when } from "../memory/format";
import { InfoTip } from "../memory/InfoTip";
import { Markdown } from "../memory/markdown";
import type { Selection } from "../memory/types";
import {
  CUT,
  HARNESS,
  mentions,
  noUsageNote,
  openingNote,
  openingOnly,
  readView,
  repliesLost,
  shortTool,
  steps,
  turns,
  writeView,
  type Kind,
  type Step,
  type Turn,
  type View,
} from "./traceSteps";
import { LookupList, OUTCOMES, type Lookup } from "./lookups";
import { distinctPrs, prState, PrRows, RepoChip, type SessionPr } from "./prs";
import { TraceTimeline } from "./traceTimeline";
import { Judge } from "./judge";
import { isSearch, searchArgs, Why } from "../memory/why";
import { COMPARE_MIN, count, type Arm, type ModelUse } from "./traceStats";
import { cutAt, headline, withShortUrls } from "./urls";
import { UrlText } from "./UrlText";
import { WholeTranscript } from "./WholeTranscript";
import { ChainCard, ChainTranscript, useChain } from "./Chain";
import { SidePanelBar } from "./listKit";
import { optionsOf } from "../memory/hashOptions";
import { useSaved } from "../memory/saved";
import { briefOfSession, FixStrip } from "./sendToAgent";

// One conversation from the answer log (`admin {op: "conversation"}`), as a tidy stack read top to bottom: what it
// is (its name, or its first message, who ran it, with what and for how long), what it cost, memory's effect on it
// (what its reads saved, the advice it was given with this session's verdict and what the team's sessions say of
// each, and its situation given advice against held out; one line when memory served nothing), what it changed (the
// repository it ran in, the PRs it opened and where each stands), then the conversation as one row per turn, each
// opening to its replies and the tool calls between them. A harness that ends a session at a compaction or when idle
// opens the next for the same conversation: those sessions are its parts, read so the conversation (and every figure
// over it but memory's, which is this part's) is whole. The lookups, arm, reward and episodes are under Details. A
// step linked to (`#/conversation/<entry>/step=<n>`) opens the turn and the fold holding it.

interface Conversation {
  id: string;
  kind: "session" | "run" | "answer";
  user: string;
  question: string;
  answer?: string;
  goal?: string;
  rating?: string;
  reward?: number;
  reward_reason?: string;
  asked_at: number;
  updated_at: number;
  cited: string[];
  episodes: string[];
  session?: {
    harness?: string | null;
    arm?: string;
    served?: string[];
    /** The version of each note it was served: the episode holding the note's text then. Absent from older
     * engines. */
    served_versions?: Record<string, string>;
    withheld?: string[];
    ended_at?: number | null;
    ended_by?: string | null;
    /** The harness's own session id, shared by every session of one conversation. */
    thread?: string | null;
    fires?: string[];
    /** What each advice lookup in it came to (absent from sessions kept before lookups were). */
    lookups?: Lookup[];
    /** The PRs it opened or pushed to, each with what later came of it (absent from older engines). */
    prs?: SessionPr[];
    /** The repository it ran in: `owner/name`, or a bare name where the client kept no more; `repo_full` the whole
     * name where the engine knows it. */
    repo?: string | null;
    repo_full?: string | null;
    /** The name its harness gave the session (Claude Code's title), absent when it gave none. */
    name?: string | null;
    /** What this session (this part, not the conversation) used, as its client sent it: absent when none was. */
    usage?: Usage | null;
    verdicts?: {
      outcome?: string;
      /** Who settled `outcome`: "people" where the server settled it from what happened and what people did, its
       * judge's own reading then kept as `judge_outcome`; absent where it is the judge's. */
      outcome_by?: string;
      reason?: string;
      notes?: Record<string, { helped?: boolean | null; applied?: boolean | null; why?: string }>;
    };
    /** What memory's reads saved it, as Home's reuse prices them: absent where none is known (it ended before these
     * were kept, or its reads weren't held). */
    savings?: Savings | null;
    /** What the advice it was served, withheld or looked up is known to do over the team's sessions. */
    advice_effect?: AdviceEffect | null;
  };
  transcript_text?: string;
  transcript_cut?: boolean;
  /** The sessions of the same conversation (its harness's own session), this one among them, oldest first:
   * absent from older engines and for a session that names none. */
  thread_sessions?: Part[];
}

/** What memory's reads saved a session (memstore's `fact_reuse::session`): the sources it didn't read again because
 * memory served it facts from them, at `read_as`'s input list price, less what extracting those facts cost. A hook's
 * recall (`recall`) apart, never counted in. */
interface Savings {
  reads: number;
  facts_served: number;
  facts_used: number;
  episodes: number;
  episode_uses: number;
  /** Uses of sources whose size couldn't be read: neither saved nor charged. */
  unsized_uses: number;
  reread_tokens: number;
  reread_usd: number | null;
  extraction_usd: number | null;
  saved_usd: number | null;
  read_as: string;
  recall?: { reads: number; facts_served: number } | null;
}

/** One note's evidence over the team's sessions (memstore's `sessions::Tally`): each person's latest judged session
 * with it. `value_points`, its sessions' success rate less the held-out ones', in points, once each side has
 * `min_sessions` decided. */
interface NoteEffect {
  key: string;
  served: boolean;
  withheld: boolean;
  looked_up: number;
  evidence: { served: number; applied: number; helped: number; not_helped: number; redundant: number };
  decided: { served: number; withheld: number };
  sessions: number;
  value_points: number | null;
  checked_value_points: number | null;
  ratified: boolean;
  proven: boolean | null;
}

/** What a session's advice is known to do: each note's evidence, and its situation given advice against held out. */
interface AdviceEffect {
  min_sessions: number;
  notes: NoteEffect[];
  situation: { key: string; days: number; of: "everyone" | "you"; advice: Arm; holdout: Arm } | null;
}

/** What a model used in a session; `cost_by`, what each kind of token cost at its list price, where the engine says
 * (none does yet: the split is shown by tokens until then). */
type ModelUsage = ModelUse & { cost_by?: Partial<Record<TokenKind, number>> | null };

/** What a session used, as its client sent it (memstore's `activity::entry`). */
interface Usage {
  tokens: number;
  cost_usd: number | null;
  priced: boolean;
  models?: Record<string, ModelUsage> | null;
  tool_calls?: number | null;
  tool_errors?: number | null;
  /** Its models' calls summed (memstore's `pricing::summary`), not the conversation's turns: never shown as turns. */
  turns?: number | null;
}

const LONG = 600;

const ROLE_LABEL: Partial<Record<Kind, string>> = {
  advice: "Advice",
  read: "Memory read",
  write: "Memory write",
  session: "Session",
  error: "Error",
};

/** The view in the link: what follows the entry in `#/conversation/<entry>/<view>`. */
const viewInHash = () => {
  const m = /^#\/(?:conversation|c)\/[^/]*\/(.*)$/.exec(location.hash);
  return decodeURIComponent(m?.[1] ?? "");
};

export function StepView({
  s,
  n,
  linked,
  onLink,
  sel,
  at,
}: {
  s: Step;
  n: number;
  linked: boolean;
  /** Links to the step; without it, its number is only a number. */
  onLink?: (n: number) => void;
  sel: Selection;
  /** When the session ran (µs), for a replayed memory read. */
  at: number;
}) {
  const body = s.result != null ? `${s.text}\n→ ${s.result}` : s.text;
  const [open, setOpen] = useState(body.length <= LONG || linked);
  // A fact search the agent made: its explanation, the recorded query run again with `explain`.
  const args = s.tool && isSearch(s.tool) && s.kind !== "error" ? searchArgs(s.text) : null;
  const [why, setWhy] = useState(false);
  return (
    <li
      className={`st-step st-step-${s.kind} ${linked ? "st-step-linked" : ""}`}
      id={onLink && `st-step-${n}`}
    >
      {onLink ? (
        <button
          className="st-step-n st-fig"
          title={`Link to step ${n}`}
          aria-label={`Link to step ${n}`}
          onClick={() => onLink(n)}
        >
          {n}
        </button>
      ) : (
        <span className="st-step-n st-fig">{n}</span>
      )}
      <div className="st-step-body">
        <div className="st-step-head">
          <span className="st-step-role">
            {s.tool
              ? (ROLE_LABEL[s.kind] ?? "Tool")
              : s.label === HARNESS
                ? "Said by the harness"
                : s.label || s.kind}
          </span>
          {s.tool && <span className="mono st-small st-quiet">{shortTool(s.tool)}</span>}
          {body.length > LONG && (
            <button className="st-link st-small" onClick={() => setOpen(!open)}>
              {open ? "Shorten" : `Show all ${body.length.toLocaleString()} characters`}
            </button>
          )}
          {args && (
            <button className="st-link st-small" aria-expanded={why} onClick={() => setWhy(!why)}>
              {why ? "Hide why" : "Why these results"}
            </button>
          )}
        </div>
        <div className={`st-step-text ${s.tool ? "mono" : ""}`}>
          {open ? body : `${body.slice(0, LONG)}…`}
        </div>
        {args && why && (
          <div className="st-step-why">
            <Why sel={sel} args={args} replay={{ at }} title="Why these results" />
          </div>
        )}
      </div>
    </li>
  );
}

/** A session of the same conversation, as `/admin {op: "conversation"}` names its thread's sessions. */
interface Part {
  id: string;
  asked_at: number;
  updated_at?: number;
  question?: string;
  reward?: number | null;
  outcome?: string | null;
  ended_by?: string | null;
}

/** A part of the tree: one session's steps, `from` up to `to` in the whole run. */
interface Segment {
  part: Part;
  c?: Conversation;
  error?: unknown;
  from: number;
  to: number;
  /** Only its first message reached the memory ([`openingOnly`]). */
  opening: boolean;
}

const conversationOf = (sel: Selection, id: string) =>
  call<Conversation>({ org: sel.org, team: sel.team }, "admin", { op: "conversation", id });

/** The lookup outcomes that gave the session advice. */
const GIVEN = new Set(OUTCOMES.filter((o) => o.given).map((o) => o.id));

/** A note's key as people read it: `code-review/review-a-pull-request` as "Review a pull request", a compiled
 * skill's (`team:ampup/eng#skill:run-the-evals~847aa47c`) as "Run the evals". */
export function noteName(key: string): string {
  const last = (key.split(/[/#:]/).pop() ?? key).replace(/~[0-9a-f]+$/, "");
  const t = last.replace(/-s-/g, "'s ").replace(/-/g, " ").trim();
  return t.charAt(0).toUpperCase() + t.slice(1);
}

type Verdict = "helped" | "redundant" | "not_applied" | "unjudged";
const VERDICT: Record<Verdict, string> = {
  helped: "Helped",
  redundant: "Agent already did it",
  not_applied: "Didn't fit the task",
  unjudged: "Not judged yet",
};
const verdictOf = (v?: { helped?: boolean | null; applied?: boolean | null }): Verdict =>
  v?.helped === true
    ? "helped"
    : v?.applied === false
      ? "not_applied"
      : v?.applied === true && v.helped === false
        ? "redundant"
        : "unjudged";

/** How the reason of a reward the server settled from how the session went starts (memstore's `qa_log::JUDGED`
 * then `sessions::OUTCOME_READ`), what settled it following: "what became of its pull requests", "the person's
 * rating" or "how the person answered its requests". */
const OUTCOME_READ = /^judged: how the session went, by (.+)$/;

/** A reward's reason as a person reads it, or nothing when it is only the engine's mark. The server marks the reasons
 * it writes itself (`qa_log::JUDGED`, `REVIEWED`, `sessions::SAID`): how the session went (said by `wentOf`
 * instead), and the session judge's reading (`the judge's reading of the session's transcript`), are its own words,
 * not a reason; a judge's, a reviewer's or the agent's own reason is theirs, shown after the mark is taken off. Any
 * other reason is the caller's, as written. */
function rewardWhy(reason: string | null | undefined): string | null {
  const r = reason?.trim();
  if (!r) return null;
  if (OUTCOME_READ.test(r) || /^judged: the judge's reading of /.test(r) || r.startsWith(REVIEWED.trim())) return null;
  const marked: [string, (w: string) => string][] = [
    ["judged: can't tell: ", (w) => `The judge couldn't tell: ${w}`],
    ["judged: ", (w) => `The judge: ${w}`],
    ["reviewed: ", (w) => `The reviewer: ${w}`],
    ["said at its end: ", (w) => `The agent, at its end: ${w}`],
  ];
  for (const [mark, say] of marked)
    if (r.startsWith(mark)) {
      const w = r.slice(mark.length).trim();
      return w ? say(w) : null;
    }
  return r;
}

/** How the session went, by whose word: a reviewer's change, else the person's rating, else the outcome the server
 * settled from what happened (its PRs, the rating, how its requests were answered: `outcome_by` "people"), else the
 * judge's. */
type Went = { label: string; tone: "ok" | "bad" | "quiet"; by: string };

/** A reviewer's reward reason starts so (memstore's `qa_log::REVIEWED`); with nothing after it the server writes its
 * own words for a "went well" (`REVIEW_DEFAULT`), which are no one's reason. */
const REVIEWED = "reviewed: ";
const REVIEW_DEFAULT = "right, as a person who read the trace found it";

/** A reviewer's mark on how a session went, if it has one: what they said, why, and what it read as before. The
 * newest review stands over every other word on it (`qa_log::review`). */
function reviewOf(c: Conversation): { went: Went; why: string | null; was: Went } | null {
  const r = c.reward_reason?.trim();
  if (c.reward == null || !r?.startsWith(REVIEWED.trim())) return null;
  const why = r.slice(REVIEWED.length).trim();
  return {
    went: c.reward > 0 ? { label: "Went well", tone: "ok", by: "changed by a reviewer" } : { label: "Went wrong", tone: "bad", by: "changed by a reviewer" },
    why: why && why !== REVIEW_DEFAULT ? why : null,
    was: readOf(c),
  };
}

function wentOf(c: Conversation): Went {
  return reviewOf(c)?.went ?? readOf(c);
}

/** How the session went before anyone reviewed it. */
function readOf(c: Conversation): Went {
  if (c.rating === "helpful") return { label: "Went well", tone: "ok", by: "rated by the person" };
  if (c.rating === "not_helpful") return { label: "Went wrong", tone: "bad", by: "rated by the person" };
  const v = c.session?.verdicts;
  const o = v?.outcome;
  const settledBy = OUTCOME_READ.exec(c.reward_reason?.trim() ?? "")?.[1];
  const by =
    v?.outcome_by === "people"
      ? settledBy
        ? `by ${settledBy}`
        : "by what happened"
      : "by the judge";
  if (o === "succeeded") return { label: "Went well", tone: "ok", by };
  if (o === "failed") return { label: "Went wrong", tone: "bad", by };
  if (v?.outcome_by === "people") return { label: "Not confirmed", tone: "quiet", by: "not settled yet" };
  return { label: "Not confirmed", tone: "quiet", by: o ? "the judge couldn't tell" : "not judged yet" };
}

export const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

/** Whether a step is the agent asking memory for advice itself (`get_advice`). */
const isAdviceCall = (s: Step) => !!s.tool && shortTool(s.tool) === "get_advice" && s.kind !== "error";

/** A string field of a call's arguments, read even where the trace cut the JSON short. */
function argOf(text: string, name: string): string | undefined {
  try {
    const v = (JSON.parse(text) as Record<string, unknown>)[name];
    if (typeof v === "string") return v;
  } catch {
    // Cut short: read the field itself.
  }
  const m = new RegExp(`"${name}"\\s*:\\s*"((?:[^"\\\\]|\\\\.)*)`).exec(text);
  return m?.[1]?.replace(/\\(["\\/])/g, "$1").replace(/\\n/g, " ");
}

/** What a `get_advice` call asked and came back with: the note its answer names (`Situation: \`<key>\``). */
function adviceCall(s: Step): { question?: string; moment?: string; key?: string; empty: boolean } {
  const r = s.result ?? "";
  const key = /Situation:\s*`([^`]+)`/.exec(r)?.[1];
  return {
    question: argOf(s.text, "question") ?? argOf(s.text, "task"),
    moment: argOf(s.text, "moment"),
    key,
    empty: !key && (!r.trim() || /no advice|nothing (?:fit|to serve)/i.test(r)),
  };
}

/** When in its work the agent asked, as `get_advice`'s `moment` names it. */
const MOMENT: Record<string, string> = {
  start: "at the start of its task",
  fork: "at a fork in its work",
  stuck: "when it was stuck",
  done: "before saying it was done",
  next: "between steps",
};

/** A reply, cut to its first lines until opened. */
export function Reply({ text }: { text: string }) {
  const long = text.length > LONG;
  const [open, setOpen] = useState(!long);
  return (
    <div className="tr-reply">
      <div className={open ? "" : "tr-clamp"}>
        <Markdown text={text} />
      </div>
      {long && (
        <button className="tr-link" onClick={() => setOpen(!open)}>
          {open ? "Show less" : "Show all"}
        </button>
      )}
    </div>
  );
}

/** The tool calls between two replies as one line ("Ran 7 steps: Bash, Skill"), opened to the steps themselves. */
export function Steps({
  idx,
  all,
  open,
  onToggle,
  render,
}: {
  idx: number[];
  all: Step[];
  open: boolean;
  onToggle: () => void;
  render: (i: number) => React.ReactNode;
}) {
  const names: string[] = [];
  let errors = 0;
  for (const i of idx) {
    const s = all[i]!;
    if (s.kind === "error") errors++;
    const n = s.tool ? shortTool(s.tool) : s.label === HARNESS ? "harness" : s.label || s.kind;
    if (!names.includes(n)) names.push(n);
  }
  return (
    <div className="tr-steps">
      <button className="tr-steps-line" aria-expanded={open} onClick={onToggle}>
        <span>
          Ran {plural(idx.length, "step")}: {names.slice(0, 4).join(", ")}
          {names.length > 4 ? ` and ${names.length - 4} more` : ""}
          {errors > 0 && <span className="tr-bad"> · {plural(errors, "error")}</span>}
        </span>
        <span aria-hidden="true">{open ? "Hide ▴" : "Show ▾"}</span>
      </button>
      {open && <ol className="st-steps">{idx.map(render)}</ol>}
    </div>
  );
}

/** When a hook handed advice on, as its event names it. */
const HOOK_AT: Record<string, string> = {
  SessionStart: "as the session started",
  UserPromptSubmit: "with this message",
  PreToolUse: "before a tool call",
  PostToolUse: "after a tool call",
  Stop: "as a turn ended",
};

/** Advice AmpUp Memory's hooks handed the agent at this point (a trace's `advice handed` line). */
function Handed({
  n,
  h,
  who,
  verdicts,
  served,
  onAdvice,
  lessonOf,
}: {
  n: number;
  h: { event: string; key?: string };
  who: string;
  verdicts?: Record<string, { helped?: boolean | null; applied?: boolean | null; why?: string }>;
  served: string[];
  onAdvice?: (note: string) => void;
  lessonOf: (k: string) => string;
}) {
  // A step's lines name no note: they are the session's served note's.
  const k = h.key ?? (served.length === 1 ? served[0] : undefined);
  const v = k && served.includes(k) ? verdictOf(verdicts?.[k]) : null;
  return (
    <div className="tr-handed" id={`st-step-${n}`}>
      <span className="tr-given-dot" aria-hidden="true" />
      Advice handed here
      <span className="tr-muted"> {HOOK_AT[h.event] ?? `by the ${h.event} hook`}</span>
      {k ? (
        <>
          {": "}
          <b>{noteName(k)}</b>
          <span className="tr-muted">
            {" · "}
            {k.startsWith("mine:") ? `${who.split("@")[0]}'s own` : "team advice"}
          </span>{" "}
          {v && <span className={`tr-pill tr-pill-${v}`}>{VERDICT[v]}</span>}{" "}
          {onAdvice && (
            <button className="tr-link" onClick={() => onAdvice(lessonOf(k))}>
              Open advice →
            </button>
          )}
        </>
      ) : (
        <span className="tr-muted">: lines of the advice the session was given</span>
      )}
    </div>
  );
}

/** The agent asking memory for advice itself (`get_advice`): what it asked, when, and the advice it got back. */
function AskedFor({
  s,
  n,
  who,
  verdicts,
  served,
  onAdvice,
  lessonOf,
  raw,
}: {
  s: Step;
  n: number;
  who: string;
  verdicts?: Record<string, { helped?: boolean | null; applied?: boolean | null; why?: string }>;
  served: string[];
  onAdvice?: (note: string) => void;
  lessonOf: (k: string) => string;
  raw: React.ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const a = adviceCall(s);
  const v = a.key && served.includes(a.key) ? verdictOf(verdicts?.[a.key]) : null;
  return (
    <div className="tr-asked" id={`st-step-${n}`}>
      <div className="tr-asked-head">
        <span>
          <span className="tr-given-dot" aria-hidden="true" />
          <b>Asked memory for advice</b>
          {a.moment && MOMENT[a.moment] && <span className="tr-muted"> {MOMENT[a.moment]}</span>}
        </span>
        <button className="tr-link tr-quiet tr-small" aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Hide the call ▴" : "The call ▾"}
        </button>
      </div>
      {a.question && <div className="tr-asked-q">&ldquo;{a.question}&rdquo;</div>}
      <div className="tr-asked-got">
        {a.key ? (
          <>
            Got: <b>{noteName(a.key)}</b>
            <span className="tr-muted">
              {" · "}
              {a.key.startsWith("mine:") ? `${who.split("@")[0]}'s own` : "team advice"}
            </span>{" "}
            {v && <span className={`tr-pill tr-pill-${v}`}>{VERDICT[v]}</span>}{" "}
            {onAdvice && (
              <button className="tr-link" onClick={() => onAdvice(lessonOf(a.key!))}>
                Open advice →
              </button>
            )}
          </>
        ) : a.empty ? (
          <span className="tr-muted">Got nothing: no advice fit what it asked.</span>
        ) : (
          <span className="tr-muted">{(s.result ?? "").slice(0, 200)}</span>
        )}
      </div>
      {open && <ol className="st-steps">{raw}</ol>}
    </div>
  );
}

/** The kinds of token a model's usage counts, in the order the spend bar draws them: the costliest share first. */
type TokenKind = "cache_read" | "cache_write" | "output" | "input";
const TOKEN_KINDS: { k: TokenKind; label: string }[] = [
  { k: "cache_read", label: "Cache reads" },
  { k: "cache_write", label: "Cache writes" },
  { k: "output", label: "Output" },
  { k: "input", label: "Input" },
];

/** A conversation's usage over its parts: each part's own, summed. Null when no part sent any. */
interface Spend {
  tokens: number;
  cost: number | null;
  /** Every part's usage was priced. */
  priced: boolean;
  models: Record<string, ModelUsage>;
  calls: number | null;
  toolCalls: number | null;
  toolErrors: number | null;
  byKind: Record<TokenKind, number> | null;
  /** What each kind cost, where every model says (`cost_by`). */
  costByKind: Record<TokenKind, number> | null;
  parts: number;
}

const addOpt = (a: number | null, b: number | null | undefined) => (b == null ? a : (a ?? 0) + b);

function spendOf(us: Usage[]): Spend | null {
  if (!us.length) return null;
  const s: Spend = {
    tokens: 0,
    cost: null,
    priced: true,
    models: {},
    calls: null,
    toolCalls: null,
    toolErrors: null,
    byKind: null,
    costByKind: null,
    parts: us.length,
  };
  let everyModelSplit = true;
  for (const u of us) {
    s.tokens += u.tokens ?? 0;
    s.cost = addOpt(s.cost, u.cost_usd);
    if (!u.priced) s.priced = false;
    s.toolCalls = addOpt(s.toolCalls, u.tool_calls);
    s.toolErrors = addOpt(s.toolErrors, u.tool_errors);
    for (const [name, m] of Object.entries(u.models ?? {})) {
      const had = s.models[name];
      s.models[name] = had
        ? {
            input: had.input + m.input,
            cache_write: had.cache_write + m.cache_write,
            cache_read: had.cache_read + m.cache_read,
            output: had.output + m.output,
            calls: had.calls + m.calls,
            cost_usd: addOpt(had.cost_usd, m.cost_usd),
            cost_by:
              had.cost_by && m.cost_by
                ? Object.fromEntries(
                    TOKEN_KINDS.map(({ k }) => [k, (had.cost_by![k] ?? 0) + (m.cost_by![k] ?? 0)]),
                  )
                : null,
          }
        : { ...m };
      if (!m.cost_by) everyModelSplit = false;
    }
  }
  const models = Object.values(s.models);
  if (models.length) {
    s.calls = models.reduce((n, m) => n + m.calls, 0);
    s.byKind = Object.fromEntries(
      TOKEN_KINDS.map(({ k }) => [k, models.reduce((n, m) => n + (m[k] ?? 0), 0)]),
    ) as Record<TokenKind, number>;
    if (everyModelSplit)
      s.costByKind = Object.fromEntries(
        TOKEN_KINDS.map(({ k }) => [k, models.reduce((n, m) => n + (m.cost_by?.[k] ?? 0), 0)]),
      ) as Record<TokenKind, number>;
  }
  return s;
}

/** Dollars to the cent (the page's headline figure), `<$0.01` under one. */
const cents = (usd: number) =>
  usd > 0 && usd < 0.005
    ? "<$0.01"
    : `$${usd.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;

/** A model's id as people say it: `claude-opus-5-5` (or `claude-opus-5.5`) as "Opus 5.5", `claude-3-5-sonnet-20241022` as "Sonnet 3.5".
 * Any other model keeps its id. */
export function modelName(id: string): string {
  const s = id
    .toLowerCase()
    .replace(/^(?:[a-z]+\.)?anthropic\./, "")
    .replace(/\[1m\]$/, "")
    .replace(/:[a-z-]+$/, "")
    .replace(/@.*$/, "")
    .replace(/-v\d+(?::\d+)?$/, "")
    .replace(/-\d{8}$/, "");
  const cap = (f: string) => f.charAt(0).toUpperCase() + f.slice(1);
  const a = /^claude-(opus|sonnet|haiku|fable)-(\d+)(?:[-.](\d{1,2}))?$/.exec(s);
  if (a) return `${cap(a[1]!)} ${a[2]}${a[3] ? `.${a[3]}` : ""}`;
  const b = /^claude-(\d+)(?:-(\d{1,2}))?-(opus|sonnet|haiku)$/.exec(s);
  if (b) return `${cap(b[3]!)} ${b[1]}${b[2] ? `.${b[2]}` : ""}`;
  return id;
}

/** How long, as a clock reads it: "22 h 55 m", "2 d 3 h", "14 m". */
export function span(us: number): string {
  const m = Math.round(us / 60e6);
  if (m < 1) return "under a minute";
  const d = Math.floor(m / 1440);
  const h = Math.floor((m % 1440) / 60);
  const mm = m % 60;
  if (d) return `${d} d ${h} h`;
  return h ? `${h} h ${mm} m` : `${mm} m`;
}

/** A moment, short: "Dec 7, 1:34 PM"; the time alone for `sameDay`. */
export function stamp(us: number, sameDay = false): string {
  const d = new Date(us / 1000);
  return sameDay
    ? d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" })
    : d.toLocaleString(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
}

/** A part's transcript as its steps, without the outcome its end may append (`sessions::transcript_episode`
 * writes `\nOutcome: …` after the trace, behind a blank line: most often the last reply again). Many ends append none (the idle sweep, a
 * recovered transcript), and then a reply or a tool's result may hold such a line itself: what follows the last one
 * is taken as the outcome only when cutting it drops no step but the text it made, so a step is never lost to it. A
 * transcript cut to its end (`cut`) has lost its heading, but not the outcome after it: there it is read from the
 * start, as `sessions::asks` does. */
function withoutOutcome(t: string, cut = false): { got: Step[]; outcome?: string } {
  const whole = () => ({ got: steps(t) });
  const head = t.indexOf("\nTrace:\n");
  if (head < 0 && !cut) return whole();
  const at = t.lastIndexOf("\n\nOutcome: ");
  if (at < 0 || at < head) return whole();
  const got = steps(t.slice(0, at));
  // With the line kept, the outcome runs on as the last step's text, or is one step of loose text after a call.
  const kept = steps(t);
  const more = kept.slice(got.length);
  if (kept.length > got.length + 1 || more.some((s) => s.kind !== "text")) return { got: kept };
  return { got, outcome: t.slice(at + "\n\nOutcome: ".length).trim() };
}

/** The repository a transcript's heading names (`Repo: owner/name`), when it is cut whole. */
const headRepo = (t: string) => /^Repo: (\S+)$/m.exec(t.slice(0, t.indexOf("\nTrace:\n") + 1 || 400))?.[1];

const squash = (t: string) => t.replace(/\s+/g, " ").trim();

/** A button that copies the session's id (or what `what` names), showing its first characters. */
export function CopyId({ id, what = "session" }: { id: string; what?: string }) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const t = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(t);
  }, [copied]);
  return (
    <>
      <button
        type="button"
        className="tr-id mono"
        title={`${id}: copy`}
        aria-label={`Copy the ${what} id, ${id}`}
        onClick={() => {
          void navigator.clipboard?.writeText(id).then(() => setCopied(true));
        }}
      >
        {copied ? "Copied" : id.slice(0, 8)}
        <svg width="12" height="12" viewBox="0 0 16 16" aria-hidden="true" focusable="false">
          <rect x="5" y="5" width="9" height="9" rx="1.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
          <path d="M11 3.5V3a1 1 0 0 0-1-1H3a1 1 0 0 0-1 1v7a1 1 0 0 0 1 1h.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
        </svg>
      </button>
      <span className="st-sr" role="status">
        {copied ? `${what[0]!.toUpperCase()}${what.slice(1)} id copied` : ""}
      </span>
    </>
  );
}

/** A link that a click follows in the page (`go`) and a middle click opens apart. */
export function PageLink({ href, go, children }: { href: string; go?: () => void; children: React.ReactNode }) {
  return (
    <a
      href={href}
      onClick={(e) => {
        if (!go || e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return;
        e.preventDefault();
        go();
      }}
    >
      {children}
    </a>
  );
}

/** What the conversation cost, and what it spent it on: what it read and how it was priced, then the whole cost as one
 * bar split by kind, each kind keyed under it. Pointing at a part of the bar or its key lights both. Its total is the
 * label column's answer (`data-total`). */
function SpendPanel({ s, merged }: { s: Spend; merged: number }) {
  const [on, setOn] = useState<TokenKind | null>(null);
  const names = Object.keys(s.models);
  const read = s.byKind ? s.byKind.input + s.byKind.cache_write + s.byKind.cache_read : 0;
  const cachedPct = s.byKind && read > 0 ? Math.round((100 * s.byKind.cache_read) / read) : null;
  const byCost = s.costByKind;
  const shares = byCost ?? s.byKind;
  const total = shares ? Object.values(shares).reduce((a, b) => a + b, 0) : 0;
  const unpriced = names.filter((n) => s.models[n]!.cost_usd == null).map(modelName);
  const totalSaid = s.cost != null ? cents(s.cost) : "—";
  const pricedAt =
    s.cost == null
      ? unpriced.length
        ? `no list price for ${unpriced.join(", ")}`
        : "not priced"
      : s.priced
        ? `priced at ${names.length === 1 ? `${modelName(names[0]!)} ` : ""}list rates`
        : "partly priced at list rates";
  const said = [
    `${count(s.tokens)} tokens`,
    cachedPct != null ? `${cachedPct}% from cache` : null,
    pricedAt,
    merged > 0 && s.cost != null ? `${cents(s.cost / merged)} per merged PR` : null,
    s.parts > 1 ? `over ${s.parts} parts` : null,
    byCost ? null : "split by tokens, not by what each kind cost",
  ].filter(Boolean) as string[];
  const kinds =
    shares && total > 0
      ? TOKEN_KINDS.filter(({ k }) => shares[k] > 0).map(({ k, label }) => {
          const pct = Math.round((100 * shares[k]) / total);
          return {
            k,
            label,
            fig: byCost ? cents(byCost[k]) : count(s.byKind![k]),
            tokens: count(s.byKind![k]),
            pct: pct < 1 ? "<1%" : `${pct}%`,
            share: shares[k] / total,
          };
        })
      : [];
  const lit = (k: TokenKind) => (on == null ? "" : on === k ? " on" : " off");
  const point = (k: TokenKind) => ({ onMouseEnter: () => setOn(k), onMouseLeave: () => setOn(null) });
  return (
    <section className="tr-card tr-spend" data-total={totalSaid} aria-labelledby="tr-spend-h">
      <div className="tr-card-head">
        <h2 id="tr-spend-h">Cost</h2>
      </div>
      <div className="tr-cost" data-pointing={on ? "" : undefined}>
        {/* Narrow, the label column is gone: the total leads the section itself. */}
        <div className="tr-cost-total">{totalSaid}</div>
        <p className="tr-cost-said">{said.join(" · ")}</p>
        {kinds.length > 0 && (
          <>
            <div className="tr-cost-stack" aria-hidden="true">
              {kinds.map((x) => (
                <span
                  key={x.k}
                  className={`tr-bar-${x.k}${lit(x.k)}`}
                  style={{ flexGrow: x.share, flexBasis: 0 }}
                  {...point(x.k)}
                />
              ))}
            </div>
            <dl className="tr-keyed">
              {kinds.map((x) => (
                <div key={x.k} className={`tr-keyed-i${lit(x.k)}`} {...point(x.k)}>
                  <dt>
                    <span className={`tr-swatch tr-bar-${x.k}`} aria-hidden="true" />
                    {x.label}
                  </dt>
                  <dd>
                    <span className="tr-keyed-n">{x.fig}</span>
                    <span className="tr-keyed-s">
                      {x.pct} · {x.tokens} tokens
                    </span>
                  </dd>
                </div>
              ))}
            </dl>
          </>
        )}
      </div>
    </section>
  );
}

/** A small share as a person reads it: "4%", "0.4%", "<0.1%". */
function share(part: number, whole: number): string {
  const p = (100 * part) / whole;
  return p < 0.1 ? "<0.1%" : p < 10 ? `${p.toFixed(1).replace(/\.0$/, "")}%` : `${Math.round(p)}%`;
}

/** What memory's reads saved the session: the sources it didn't read again, priced, with how that is worked out. */
function SavedBlock({ s, cost, part }: { s: Savings; cost: number | null; part: boolean }) {
  const saved = s.saved_usd;
  const sources = `${plural(s.facts_served, "fact")} from ${plural(s.episodes, "source")}`;
  const of = part ? "this part's" : "this session's";
  // Unpriced, the tokens are the figure itself.
  const sub =
    saved == null
      ? [sources, "not priced"]
      : [
          `${s.reread_tokens.toLocaleString()} tokens not re-read`,
          sources,
          ...(saved > 0 && cost ? [`${share(saved, cost)} of ${of} ${cents(cost)}`] : []),
        ];
  const recall = s.recall?.facts_served ?? 0;
  return (
    <div className="tr-saved">
      <div className="tr-saved-fig">
        {saved != null ? (
          <span className="tr-tile-n">{usd(saved)}</span>
        ) : (
          <span className="tr-tile-n">{count(s.reread_tokens)}</span>
        )}
        <span className="tr-saved-label">
          {saved == null
            ? "tokens not re-read"
            : saved < 0
              ? "net: extracting its facts cost more than re-reading their sources"
              : "saved by reuse"}
          <InfoTip cls="tr" label="How what reuse saved is worked out">
            <dl className="tr-pop-rows">
              <dt>Tokens not re-read</dt>
              <dd>{s.reread_tokens.toLocaleString()}</dd>
              <dt>Sources stood in for</dt>
              <dd>{s.episodes.toLocaleString()}</dd>
              <dt>Facts served</dt>
              <dd>{s.facts_served.toLocaleString()}</dd>
              <dt>Searches</dt>
              <dd>{s.reads.toLocaleString()}</dd>
              {s.reread_usd != null && (
                <>
                  <dt>Re-reading them</dt>
                  <dd>{usd(s.reread_usd)}</dd>
                </>
              )}
              {s.extraction_usd != null && (
                <>
                  <dt>Extracting the facts</dt>
                  <dd>{usd(-s.extraction_usd)}</dd>
                </>
              )}
            </dl>
            <p>
              Each source a served fact came from, counted once a day, at {modelName(s.read_as)}&rsquo;s input list
              price
              {s.extraction_usd != null ? ", less what extracting the facts cost" : ""}. An estimate, not a
              comparison with sessions without memory.
            </p>
            {s.reread_usd != null && s.extraction_usd == null && (
              <p>What extracting the facts cost isn&rsquo;t known here, so it isn&rsquo;t taken off.</p>
            )}
            {s.reread_usd == null && <p>{modelName(s.read_as)} has no list price here, so it isn&rsquo;t priced.</p>}
            {s.unsized_uses > 0 && (
              <p>
                {plural(s.unsized_uses, "read")} of a source whose size couldn&rsquo;t be read left out.
              </p>
            )}
            {recall > 0 && (
              <p>Hooks also recalled {plural(recall, "fact")} unasked; not counted.</p>
            )}
          </InfoTip>
        </span>
      </div>
      <div className="tr-tile-s">{sub.join(" · ")}</div>
    </div>
  );
}

/** Points of success rate as a line says them: "+12 points over held out". */
function points(v: number): string {
  const n = Math.abs(v) < 1 && v !== 0 ? Math.abs(v).toFixed(1) : String(Math.round(Math.abs(v)));
  return v > 0 ? `+${n} points over held out` : v < 0 ? `${n} points under held out` : "level with held out";
}

/** What a note is known to do over the team's sessions, in one line. */
function NoteEvidence({ e, min }: { e: NoteEffect; min: number }) {
  const v = e.value_points;
  const short = e.decided.withheld < e.decided.served ? "withheld" : "served";
  const k = Math.min(e.decided.served, e.decided.withheld);
  const used =
    e.evidence.applied > 0 ? `helped ${e.evidence.helped} of ${e.evidence.applied} times it was applied` : null;
  return (
    <div
      className="tr-evidence"
      title={
        e.checked_value_points != null
          ? `By the outcomes people gave: ${points(e.checked_value_points)}.`
          : undefined
      }
    >
      Across the team:{" "}
      {v != null ? (
        <>
          <b className={v > 0 ? "tr-good" : v < 0 ? "tr-bad" : undefined}>{points(v)}</b>
          {` · ${plural(e.sessions, "session")}`}
        </>
      ) : (
        <>
          too few sessions to compare yet ({k} of {min} {short === "withheld" ? "held out" : "given it"})
        </>
      )}
      {used ? ` · ${used}` : ""}
      {e.proven === true ? " · proven by people's own outcomes" : ""}
    </div>
  );
}

/** Sessions given advice for the session's situation against those held out, once each side has enough outcomes. */
function SituationLine({ s }: { s: NonNullable<AdviceEffect["situation"]> }) {
  const { advice: a, holdout: h } = s;
  const over = `last ${plural(s.days, "day")}, ${s.of === "everyone" ? "everyone's sessions" : "your sessions"}`;
  const name = <b>{noteName(s.key)}</b>;
  if (a.with_outcome >= COMPARE_MIN && h.with_outcome >= COMPARE_MIN) {
    const ra = a.went_well / a.with_outcome;
    const rh = h.went_well / h.with_outcome;
    return (
      <p
        className="tr-situation"
        title={`Given advice: ${a.went_well} of ${a.with_outcome} went well. Held out: ${h.went_well} of ${h.with_outcome}.`}
      >
        Sessions given advice for {name} went well{" "}
        <b className={ra > rh ? "tr-good" : ra < rh ? "tr-bad" : undefined}>{Math.round(100 * ra)}%</b> vs{" "}
        {Math.round(100 * rh)}% held out <span className="tr-muted tr-small">({over})</span>
      </p>
    );
  }
  return (
    <p className="tr-situation">
      Sessions given advice for {name}: too few outcomes to compare yet,{" "}
      {a.with_outcome} given advice and {h.sessions ? h.with_outcome : "none"} held out so far ({COMPARE_MIN} each
      needed) <span className="tr-muted tr-small">({over})</span>
    </p>
  );
}

/** What a trace shown beside the Traces list does with its bar. */
export type Typical = { tools: number | null; calls: number | null; ms: number | null; of: number };

export type Embedded = {
  /** Narrow, back to the list (the trace stays picked). */
  onBack: () => void;
  /** Opens it as a page of its own (`#/conversation/<entry>`). */
  onFull: () => void;
  /** Closes it, the list alone. */
  onClose: () => void;
};

/**
 * What a trace's page shows while it is read: the shape of the page to come (a title, its line of figures, a waterfall's
 * rows), drawn faint and shimmering, under a thin bar that runs across the top. `label` says what is read, for a screen
 * reader alone.
 */
export function TraceLoading({ label, embedded }: { label: string; embedded?: Embedded | null }) {
  const rows = [
    [0, 92],
    [6, 34],
    [10, 48],
    [52, 8],
    [58, 30],
    [14, 62],
    [20, 40],
  ];
  return (
    <div className="studio tr tr-loading" role="status" aria-live="polite" aria-busy="true">
      {embedded && <PanelBar {...embedded} />}
      <div className="tr-load-bar" aria-hidden="true" />
      <div className="tr-load" aria-hidden="true">
        <span className="tr-sk tr-sk-title" />
        <span className="tr-sk tr-sk-title tr-sk-short" />
        <span className="tr-sk tr-sk-line" />
        <div className="tr-sk-chips">
          {[64, 88, 44, 72, 56].map((w, i) => (
            <span key={i} className="tr-sk tr-sk-chip" style={{ width: w }} />
          ))}
        </div>
        <div className="tr-sk-wf">
          {rows.map(([at, w], i) => (
            <div key={i} className="tr-sk-row">
              <span className="tr-sk tr-sk-name" style={{ width: `${46 + ((i * 17) % 40)}%`, marginLeft: i ? 14 : 0 }} />
              <span className="tr-sk-lane">
                <span className="tr-sk tr-sk-span" style={{ left: `${at}%`, width: `${w}%` }} />
              </span>
            </div>
          ))}
        </div>
      </div>
      <p className="tr-muted tr-small tr-load-said">{label}</p>
    </div>
  );
}

/**
 * A trace's controls beside the list, in the corner of its title row: open it in a new tab, and close it. Narrow, where
 * it takes the list's place, "← All traces" goes back to the list above it.
 */
export function PanelBar({ onBack, onFull, onClose }: Embedded) {
  const open = optionsOf(location.hash).get("open");
  // Its own page's link (`#/conversation/<entry>`), for a new tab; without one, the page opens here.
  const href = open ? `${location.pathname}${location.search}#/conversation/${encodeURIComponent(open)}` : null;
  const icon = (
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true" focusable="false">
      <path d="M9 2.5h4.5V7M13.5 2.5 7.5 8.5M12 9.5v3a1 1 0 0 1-1 1H3.5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1h3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
  return (
    <SidePanelBar
      className="tr-panel-bar"
      what="traces"
      onBack={onBack}
      onClose={onClose}
      actions={
        href ? (
          <a className="tr-panel-ic" href={href} target="_blank" rel="noopener noreferrer" title="Open in a new tab" aria-label="Open in a new tab">
            {icon}
          </a>
        ) : (
          <button type="button" className="tr-panel-ic" onClick={onFull} title="Open as a page" aria-label="Open as a page">
            {icon}
          </button>
        )
      }
    />
  );
}

export function Trace({
  sel,
  id,
  onUser,
  onEpisode,
  onOpen,
  onAdvice,
  onTraces,
  embedded,
  typical,
  traced,
}: {
  sel: Selection;
  id: string;
  /** What else recorded the same session (its OpenTelemetry traces), shown under its header. */
  traced?: React.ReactNode;
  /** Opens a person's traces; none, they are named and not linked. */
  onUser?: (u: string) => void;
  /** Opens a source record; none, it is named and not opened. */
  onEpisode?: (id: string) => void;
  /** Opens another session of the same conversation as the one traced. */
  onOpen: (id: string) => void;
  /** Opens a note on the Advice page, by its lesson id (`key`, or `key@owner` for a person's own). */
  onAdvice?: (note: string) => void;
  /** Opens the list of traces (the breadcrumb's first link; `#/sessions` without it). */
  onTraces?: () => void;
  /** Shown beside the Traces list rather than as a page: a bar to open it as one or close it, in place of the
   * breadcrumb. */
  embedded?: Embedded;
  /** What a session in the list it was opened from typically takes (medians), to say how much work this one was. */
  typical?: Typical;
}) {
  const savedPage = useSaved();
  const [got, setGot] = useState<{ id: string; c?: Conversation; error?: unknown } | null>(null);
  useEffect(() => {
    let live = true;
    conversationOf(sel, id).then(
      (c) => live && setGot({ id, c }),
      (error: unknown) => live && setGot({ id, error }),
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, id]);
  const c = got?.id === id ? got.c : undefined;

  // The other sessions of its conversation, read so the whole conversation is one.
  const parts = useMemo<Part[]>(
    () =>
      c?.thread_sessions && c.thread_sessions.length > 1
        ? [...c.thread_sessions].sort((a, b) => a.asked_at - b.asked_at)
        : [],
    [c],
  );
  const [others, setOthers] = useState<Record<string, { c?: Conversation; error?: unknown }>>({});
  useEffect(() => {
    let live = true;
    setOthers({});
    for (const p of parts) {
      if (p.id === id) continue;
      conversationOf(sel, p.id).then(
        (o) => live && setOthers((m) => ({ ...m, [p.id]: { c: o } })),
        (error: unknown) => live && setOthers((m) => ({ ...m, [p.id]: { error } })),
      );
    }
    return () => {
      live = false;
    };
  }, [parts, sel.org, sel.team, id]);

  const { all, segments, outcomes } = useMemo(() => {
    const all: Step[] = [];
    const segments: Segment[] = [];
    // What each part's end said came of it, where it isn't its last reply again (by the part's index).
    const outcomes = new Map<number, string>();
    const list: Part[] = parts.length
      ? parts
      : c
        ? [{ id, asked_at: c.asked_at, question: c.question }]
        : [];
    for (const part of list) {
      const conv = part.id === id ? c : others[part.id]?.c;
      const from = all.length;
      if (conv?.transcript_text) {
        const { outcome, got } = withoutOutcome(conv.transcript_text, !!conv.transcript_cut);
        all.push(...got);
        const last = [...got].reverse().find((s) => s.kind === "assistant" && !s.tool);
        if (outcome && !(last && squash(last.text).includes(squash(outcome).slice(0, 400))))
          outcomes.set(segments.length, outcome);
      }
      segments.push({
        part,
        c: conv,
        error: others[part.id]?.error,
        from,
        to: all.length,
        opening: openingOnly(conv?.transcript_text),
      });
    }
    return { all, segments, outcomes };
  }, [c, parts, others, id]);
  const loadingParts = segments.some((g) => !g.c && !g.error);

  // The step linked to is kept in the link (`step=<n>`), as before.
  const [view, setView] = useState<View>(() => readView(viewInHash()));
  useEffect(() => {
    const read = () => setView(readView(viewInHash()));
    read();
    addEventListener("hashchange", read);
    addEventListener("popstate", read);
    return () => {
      removeEventListener("hashchange", read);
      removeEventListener("popstate", read);
    };
  }, [id]);
  useEffect(() => {
    const here = `#/conversation/${encodeURIComponent(id)}`;
    const ours = [here, `#/c/${encodeURIComponent(id)}`].some(
      (p) => location.hash === p || location.hash.startsWith(`${p}/`),
    );
    if (!ours) return;
    const v = writeView(view);
    const h = `${here}${v ? `/${encodeURIComponent(v)}` : ""}`;
    if (h !== location.hash) history.replaceState(history.state, "", h);
  }, [id, view]);
  const linkStep = (n: number) => setView((old) => ({ ...old, step: n }));

  // Folds of tool calls opened, by their first step.
  // A review saved from this page, shown at once rather than on the next read.
  const [saved, setSaved] = useState<{ id: string; reward: 1 | -1; why: string } | null>(null);
  const [opened, setOpened] = useState<Set<number>>(new Set());
  // Turns opened or shut by hand, by their first step: the rest open as `opensAs` says.
  const [turnOpen, setTurnOpen] = useState<Map<number, boolean>>(new Map());
  /** The session whose whole transcript is shown in place of its short record. */
  const [wholeOf, setWholeOf] = useState<string | null>(null);
  const [details, setDetails] = useState(false);
  const detailsRef = useRef<HTMLElement>(null);
  const [toDetails, setToDetails] = useState(false);
  useEffect(() => {
    if (!toDetails) return;
    detailsRef.current?.scrollIntoView({ block: "start", behavior: "smooth" });
    detailsRef.current?.querySelector<HTMLElement>(".tr-fold")?.focus({ preventScroll: true });
    setToDetails(false);
  }, [toDetails]);
  const [jump, setJump] = useState<number | null>(null);
  const toggle = (k: number) =>
    setOpened((o) => {
      const n = new Set(o);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });

  /** A turn's steps after its ask: each reply on its own, each run of other steps as one fold (keyed by its first). */
  type Piece = { reply: number } | { cut: number } | { asked: number } | { handed: number } | { run: number[] };
  const pieces = (t: Turn): Piece[] => {
    const out: Piece[] = [];
    for (const i of t.steps) {
      const s = all[i]!;
      if (s.kind === "assistant" && !s.tool) out.push({ reply: i });
      else if (s.label === CUT) out.push({ cut: i });
      else if (isAdviceCall(s)) out.push({ asked: i });
      else if (s.handed) out.push({ handed: i });
      else {
        const last = out[out.length - 1];
        if (last && "run" in last) last.run.push(i);
        else out.push({ run: [i] });
      }
    }
    return out;
  };
  const firstOf = (t: Turn) => t.ask ?? t.steps[0]!;

  // A link to a step opens the turn and the fold holding it, once the steps it counts are read.
  const linked = view.step;
  const [landed, setLanded] = useState<string | null>(null);
  const landKey = `${id}:${linked}`;
  if (linked && !loadingParts && all.length >= linked && landed !== landKey) {
    setLanded(landKey);
    const i = linked - 1;
    for (const g of segments)
      for (const t of turns(all, g.from, g.to)) {
        if (t.ask !== i && !t.steps.includes(i)) continue;
        setTurnOpen((m) => new Map(m).set(firstOf(t), true));
        for (const p of pieces(t))
          if ("run" in p && p.run.includes(i)) setOpened((o) => new Set(o).add(p.run[0]!));
      }
    setJump(i);
  }
  useEffect(() => {
    if (jump == null) return;
    const el = document.getElementById(`st-step-${jump + 1}`);
    el?.scrollIntoView({ block: "center" });
    el?.classList.add("st-step-flash");
    const t = setTimeout(() => el?.classList.remove("st-step-flash"), 1200);
    setJump(null);
    return () => clearTimeout(t);
  }, [jump]);

  /** When the part holding step `i` ran (µs). */
  const segmentAt = (i: number) =>
    segments.find((g) => i >= g.from && i < g.to)?.part.asked_at ?? c?.asked_at ?? 0;
  const stepRow = (i: number) => (
    <StepView
      key={i}
      s={all[i]!}
      n={i + 1}
      linked={linked === i + 1}
      onLink={linkStep}
      sel={sel}
      at={segmentAt(i)}
    />
  );

  const chain = useChain(sel, id, !!c?.session?.thread && (!savedPage || savedPage.has("transcript", id)));
  if (got?.error)
    return (
      <div className="studio tr">
        {embedded && <PanelBar {...embedded} />}
        <p className="tr-bad" role="alert">
          {errorText(got.error)}
        </p>
      </div>
    );
  if (!c) return <TraceLoading label="Reading the session…" embedded={embedded} />;

  const many = segments.length > 1;
  const convs = segments.flatMap((g) => (g.c ? [g.c] : []));
  const served = c.session?.served ?? [];
  const verdicts = c.session?.verdicts;
  const said = served.map((k) => ({ k, v: verdictOf(verdicts?.notes?.[k]) }));
  const helped = said.filter((x) => x.v === "helped").length;
  const judged = said.filter((x) => x.v !== "unjudged").length;
  const asRead: Conversation =
    saved?.id === id && (c.reward_reason ?? "") !== REVIEWED + (saved.why || "")
      ? { ...c, reward: saved.reward, reward_reason: REVIEWED + (saved.why || (saved.reward > 0 ? REVIEW_DEFAULT : "")) }
      : c;
  const review = reviewOf(asRead);
  const went = wentOf(asRead);
  const rewardSaid = rewardWhy(c.reward_reason);
  const person = c.user.split("@")[0] || c.user;

  // What it is: the name its harness gave it, else its first message as a heading.
  const first = segments[0]?.c ?? c;
  const name = convs.map((x) => x.session?.name?.trim()).find(Boolean);
  const prompt = (first.question || segments[0]?.part.question || c.question || "").trim();
  const title =
    name ||
    c.goal ||
    headline(prompt, 90) ||
    (c.kind === "run" ? "Run" : c.kind === "answer" ? "Answer" : "Session");
  // When it ran, over every part: from the first's start to the last's end. Only an end the session says (its
  // `ended_at`) ends it: a row's `updated_at` moves when it is rated or judged. Until every part is read, the
  // conversation's end and what it spent aren't known.
  const start = Math.min(...segments.map((g) => g.c?.asked_at ?? g.part.asked_at));
  const lastSeg = segments[segments.length - 1];
  const endedAt = loadingParts ? null : (lastSeg?.c?.session?.ended_at ?? null);
  const end = endedAt ?? start;
  const stillOpen = !loadingParts && !endedAt && c.kind === "session";
  const sameDay = new Date(start / 1000).toDateString() === new Date(end / 1000).toDateString();
  // What it ran with: the harness, and the model that did most of the work.
  const spend = loadingParts
    ? null
    : spendOf(convs.flatMap((x) => (x.session?.usage ? [x.session.usage] : [])));
  const models = spend ? Object.entries(spend.models).sort((a, b) => b[1].calls - a[1].calls) : [];
  const model = models[0] ? modelName(models[0][0]) : null;
  const ranWith = [
    c.session?.harness,
    model && (models.length > 1 ? `${model} + ${models.length - 1} more` : model),
  ]
    .filter(Boolean)
    .join(" · ");
  // What it changed, over every part: the repository it ran in, and each PR once.
  const ranIn =
    convs.map((x) => x.session?.repo_full).find(Boolean) ??
    convs
      .map((x) => (x.transcript_text && !x.transcript_cut ? headRepo(x.transcript_text) : undefined))
      .find((r) => r?.includes("/")) ??
    convs.map((x) => x.session?.repo).find(Boolean) ??
    null;
  const links = distinctPrs(convs.flatMap((x) => x.session?.prs ?? []));
  const prs = links.filter((p) => p.number != null);
  const branches = [...new Set(links.flatMap((p) => (p.branch ? [`${p.repo}\u0000${p.branch}`] : [])))].map(
    (k) => {
      const [repo, branch] = k.split("\u0000") as [string, string];
      return { repo, branch };
    },
  );
  const prRepos = [...new Set(links.map((p) => p.repo))];
  // A GitLab project's instance, by the merge requests that name it, so its chip links there.
  const hostOf = new Map(links.flatMap((p) => (p.host ? [[p.repo, p.host] as const] : [])));
  // The repository it ran in, said once where it is also one it changed: `owner/name` alike whatever the case, and a
  // bare name (no owner kept) alike with the `owner/name` of that name.
  const sameRepo = (a: string, b: string) => {
    const [x, y] = [a.toLowerCase(), b.toLowerCase()];
    return x === y || (!x.includes("/") && y.endsWith(`/${x}`)) || (!y.includes("/") && x.endsWith(`/${y}`));
  };
  const changedRanIn = !!ranIn && prRepos.some((r) => sameRepo(r, ranIn));
  const changedElse = ranIn ? prRepos.filter((r) => !sameRepo(r, ranIn)) : prRepos;
  // A bare name it ran in is shown as the `owner/name` of the PRs it changed there, which links.
  const ranShown = ranIn && !ranIn.includes("/") ? (prRepos.find((r) => sameRepo(r, ranIn)) ?? ranIn) : ranIn;
  const merged = prs.filter((p) => prState(p) === "merged").length;
  const showWent = !!(verdicts?.outcome || c.rating || c.reward != null || review);

  // The advice each turn was given, by the turn's first step. A hook routes advice on a session's first message
  // only, so its lookups (`prompt`, and `start` with no message yet) are the first turn's. The agent's own call
  // (`get_advice` in the transcript) is the turn's that holds it, and a note the transcript names is that turn's. A
  // hook's later steps (`next`, a tool's step) re-read the served note somewhere in the work: they keep no step to
  // place them by, so they're counted, not placed. A note served with nothing to place it is the first turn's.
  const givenIn = new Map<number, string[]>();
  const give = (turn: number | undefined, k: string) => {
    if (turn == null) return;
    const had = givenIn.get(turn) ?? [];
    if (!had.includes(k)) givenIn.set(turn, [...had, k]);
  };
  const own = segments.find((g) => g.part.id === id);
  const ownTurns = own ? turns(all, own.from, own.to) : [];
  const turnOf = (i: number) =>
    ownTurns.find((t) => i >= firstOf(t) && i <= (t.steps[t.steps.length - 1] ?? firstOf(t)));
  const firstAsk = ownTurns.find((t) => t.ask != null) ?? ownTurns[0];
  const firstTurn = firstAsk ? firstOf(firstAsk) : undefined;
  const placed = new Set<string>();
  let laterSteps = 0;
  // A trace that says where the hooks handed advice (`advice handed` lines, from clients that keep them) places it
  // exactly: the lookups' order isn't read then.
  const exact = own ? all.slice(own.from, own.to).some((s) => s.handed) : false;
  if (exact)
    for (const t of ownTurns)
      for (const i of t.steps) {
        const h = all[i]!.handed;
        if (!h) continue;
        const k = h.key ?? served[0] ?? "advice";
        give(firstOf(t), k);
        placed.add(k);
      }
  for (const l of exact ? [] : (c?.session?.lookups ?? [])) {
    if (!l.key || !GIVEN.has(l.outcome)) continue;
    if (l.moment === "prompt" || l.moment === "start") {
      give(firstTurn, l.key);
      placed.add(l.key);
    } else if (l.moment !== "agent") laterSteps++;
  }
  for (const g of segments)
    for (let i = g.from; i < g.to; i++) {
      const s = all[i]!;
      if (!isAdviceCall(s)) continue;
      const t = turns(all, g.from, g.to).find(
        (t) => i >= firstOf(t) && i <= (t.steps[t.steps.length - 1] ?? firstOf(t)),
      );
      const k = adviceCall(s).key ?? "get_advice";
      if (t) give(firstOf(t), k);
      placed.add(k);
    }
  for (const k of served) {
    const where = mentions(all, k);
    for (const i of where) {
      const t = turnOf(i);
      if (t) give(firstOf(t), k);
    }
    if (!placed.has(k) && !where.length) give(firstTurn, k);
  }
  // A turn opens where advice was given; the rest stay rows until opened.
  const isOpen = (lo: number) => turnOpen.get(lo) ?? givenIn.has(lo);
  const everyLo = segments.flatMap((g) => turns(all, g.from, g.to).map(firstOf));
  const asked = segments.reduce(
    (n, g) => n + turns(all, g.from, g.to).filter((t) => t.ask != null).length,
    0,
  );
  const allOpen = everyLo.length > 0 && everyLo.every(isOpen);
  const lessonOf = (k: string) => (k.startsWith("mine:") ? `${k}@${c.user}` : k);
  const lookups = c.session?.lookups?.length ?? 0;
  // What memory saved it and what its advice is known to do (absent from older engines and sessions). Nothing served
  // and nothing saved folds the whole of it into one line.
  const savings = c.session?.savings ?? null;
  const saves = !!savings && savings.reread_tokens > 0;
  const effect = c.session?.advice_effect ?? null;
  const effectOf = new Map((effect?.notes ?? []).map((n) => [n.key, n]));
  const situation = effect?.situation ?? null;
  const fold = served.length === 0 && !saves;
  const memLine = [
    lookups ? `No advice served in ${plural(lookups, "lookup")}` : "No advice served",
    c.cited.length ? `${plural(c.cited.length, "fact")} cited` : "no facts cited",
    savings && !saves ? "nothing saved by reuse" : null,
    c.session?.arm === "holdout" ? "held out to compare: advice was found and withheld on purpose" : null,
    (c.session?.withheld?.length ?? 0) > 0 ? `withheld: ${c.session!.withheld!.map(noteName).join(", ")}` : null,
    showWent ? null : went.by,
    many && fold ? "in this part" : null,
  ].filter(Boolean) as string[];
  // A step picked on the timeline: its turn and its fold open, the link names it, and the page goes to it.
  const pick = (i: number) => {
    for (const g of segments)
      for (const t of turns(all, g.from, g.to)) {
        const lo = firstOf(t);
        if (i < lo || i > (t.steps[t.steps.length - 1] ?? lo)) continue;
        setTurnOpen((m) => new Map(m).set(lo, true));
        for (const p of pieces(t))
          if ("run" in p && p.run.includes(i)) setOpened((o) => new Set(o).add(p.run[0]!));
      }
    setLanded(`${id}:${i + 1}`);
    linkStep(i + 1);
    setJump(i);
  };

  // A part whose first message alone reached the memory says so over that message.
  const partOf = (g: Segment) => (
    <>
      {g.opening && <p className="tr-muted">{openingNote(g.c?.session?.harness?.endsWith(":sdk"))}</p>}
      {turnsOf(g)}
    </>
  );
  // Turns are numbered over the whole conversation.
  let turnNo = 0;
  const turnsOf = (g: Segment) => {
    const ts = turns(all, g.from, g.to);
    if (!ts.length)
      return (
        <p className="tr-muted">
          {g.error
            ? errorText(g.error)
            : !g.c
              ? "Reading this part…"
              : g.c.kind === "answer"
                ? "A logged answer keeps no transcript: its question and answer are all there is."
                : "No transcript was kept for this part."}
        </p>
      );
    return (
      <ol className="tr-turns">
        {ts.map((t) => {
          const lo = firstOf(t);
          const n = ++turnNo;
          const ask = t.ask != null ? all[t.ask]! : null;
          const notes = givenIn.get(lo) ?? [];
          // The notes the turn was given that its own `get_advice` blocks don't already show.
          const askedKeys = pieces(t).flatMap((p) =>
            "asked" in p
              ? [adviceCall(all[p.asked]!).key]
              : "handed" in p
                ? [all[p.handed]!.handed!.key ?? served[0]]
                : [],
          );
          const marked = notes.filter(
            (k) => k !== "get_advice" && k !== "advice" && !askedKeys.includes(k),
          );
          const who = ask ? (ask.label === "User" || !ask.label ? person : ask.label) : null;
          const replies = t.steps.filter((i) => all[i]!.kind === "assistant" && !all[i]!.tool).length;
          const errors = t.steps.filter((i) => all[i]!.kind === "error").length;
          const rest = t.steps.filter((i) => all[i]!.label !== CUT).length - replies;
          // A turn's one reply goes without saying, unless it is all there is.
          const meta = [
            rest > 0 && plural(rest, "step"),
            (replies !== 1 || rest === 0) && plural(replies, "reply", "replies"),
          ].filter(Boolean) as string[];
          const turnName = ask
            ? headline(ask.text, 72)
            : g.c?.transcript_cut
              ? "Where the kept transcript begins, mid-turn"
              : many && g.from > 0
                ? "Carried on from the part before"
                : "Before the first message";
          const flat = ask ? squash(ask.text) : "";
          const showRaw = !!ask && cutAt(withShortUrls(flat), 400) !== turnName;
          const open = isOpen(lo);
          return (
            <li key={lo} className={`tr-turn ${open ? "tr-turn-open" : ""}`}>
              <button
                type="button"
                className="tr-row"
                aria-expanded={open}
                onClick={() => setTurnOpen((m) => new Map(m).set(lo, !open))}
              >
                <span className="tr-row-n mono">{n}</span>
                <span className="tr-row-main">
                  <span className={`tr-row-name ${ask ? "" : "tr-muted"}`}>{turnName}</span>
                  {showRaw && (
                    <span className="tr-row-said">
                      <UrlText text={flat} link={false} />
                    </span>
                  )}
                </span>
                <span className="tr-row-meta">
                  {notes.length > 0 && (
                    <span className="tr-row-advice">
                      <span className="tr-given-dot" aria-hidden="true" />
                      advice
                    </span>
                  )}
                  <span>
                    {meta.join(" · ")}
                    {errors > 0 && (
                      <span className="tr-row-err">
                        {meta.length ? " · " : ""}
                        {plural(errors, "error")}
                      </span>
                    )}
                  </span>
                  <span className="tr-chev" aria-hidden="true">
                    {open ? "▴" : "▾"}
                  </span>
                </span>
              </button>
              {open && (
                <div className={`tr-turn-body ${notes.length ? "tr-turn-advice" : ""}`}>
                  {ask && (
                    <div className="tr-said">
                      <button
                        type="button"
                        className="tr-who"
                        id={`st-step-${t.ask! + 1}`}
                        onClick={() => linkStep(t.ask! + 1)}
                        title="Link to this message"
                      >
                        {who}
                      </button>
                      <div className="tr-ask">
                        <UrlText text={ask.text} />
                      </div>
                    </div>
                  )}
                  {marked.length > 0 && (
                    <ul className="tr-given">
                      {marked.map((k) => {
                        const v = verdictOf(verdicts?.notes?.[k]);
                        return (
                          <li key={k}>
                            <span className="tr-given-dot" aria-hidden="true" />
                            Advice given here: <b>{noteName(k)}</b>
                            <span className="tr-muted">
                              {" "}
                              · {k.startsWith("mine:") ? `${person}'s own` : "team advice"}
                            </span>{" "}
                            {served.includes(k) && (
                              <span className={`tr-pill tr-pill-${v}`}>{VERDICT[v]}</span>
                            )}
                          </li>
                        );
                      })}
                    </ul>
                  )}
                  {pieces(t).map((p) =>
                    "handed" in p ? (
                      <Handed
                        key={p.handed}
                        n={p.handed + 1}
                        h={all[p.handed]!.handed!}
                        who={c.user}
                        verdicts={verdicts?.notes}
                        served={served}
                        onAdvice={onAdvice}
                        lessonOf={lessonOf}
                      />
                    ) : "asked" in p ? (
                      <AskedFor
                        key={p.asked}
                        s={all[p.asked]!}
                        n={p.asked + 1}
                        who={c.user}
                        verdicts={verdicts?.notes}
                        served={served}
                        onAdvice={onAdvice}
                        lessonOf={lessonOf}
                        raw={stepRow(p.asked)}
                      />
                    ) : "cut" in p ? (
                      <p key={p.cut} id={`st-step-${p.cut + 1}`} className="tr-muted tr-small">
                        {all[p.cut]!.text}
                      </p>
                    ) : "reply" in p ? (
                      <div key={p.reply} id={`st-step-${p.reply + 1}`}>
                        <div className="tr-who tr-who-claude">{all[p.reply]!.label || "Claude"}</div>
                        <Reply text={all[p.reply]!.text} />
                      </div>
                    ) : (
                      <Steps
                        key={p.run[0]}
                        idx={p.run}
                        all={all}
                        open={opened.has(p.run[0]!)}
                        onToggle={() => toggle(p.run[0]!)}
                        render={stepRow}
                      />
                    ),
                  )}
                </div>
              )}
            </li>
          );
        })}
      </ol>
    );
  };
  const outcomeOf = (k: number) => {
    const o = outcomes.get(k);
    return o ? (
      <div className="tr-outcome">
        <div className="tr-who tr-who-claude">How the session ended, as its harness said</div>
        <Reply text={o} />
      </div>
    ) : null;
  };

  // How much work it was, from its transcript (every part read) and what its client sent: the tools it called most,
  // and which of them failed.
  const toolUse = new Map<string, number>();
  const toolFails = new Map<string, number>();
  for (const s of all) {
    if (!s.tool) continue;
    const t = shortTool(s.tool);
    toolUse.set(t, (toolUse.get(t) ?? 0) + 1);
    if (s.kind === "error") toolFails.set(t, (toolFails.get(t) ?? 0) + 1);
  }
  const keptCalls = [...toolUse.values()].reduce((n, v) => n + v, 0);
  // A record that lost its replies to the client's cut (an ended session's: an open one may not have been answered).
  const lost = !stillOpen && c.kind === "session" && segments.some((g) => !g.opening && repliesLost(all, g.from, g.to));
  const whole = wholeOf === id;
  const topTools = [...toolUse].sort((x, y) => y[1] - x[1]);
  const failedSteps = all.filter((s) => s.kind === "error").length;
  const toolCalls = spend?.toolCalls ?? (all.length ? keptCalls : null);
  const toolErrors = spend?.toolErrors ?? failedSteps;
  const ms = end > start ? (end - start) / 1000 : null;
  const vs = (v: number | null, t: number | null | undefined) => (v != null && t ? v / t : null);
  const work: { value: string; label: string; title?: string; bad?: string; vs?: number | null }[] = [];
  if (asked > 0) work.push({ value: asked.toLocaleString(), label: asked === 1 ? `message from ${person}` : `messages from ${person}` });
  if (toolCalls != null)
    work.push({
      value: toolCalls.toLocaleString(),
      label: "tool calls",
      bad: toolErrors > 0 ? `${toolErrors} failed` : undefined,
      vs: vs(toolCalls, typical?.tools),
    });
  if (topTools.length && !lost) work.push({ value: topTools.length.toLocaleString(), label: topTools.length === 1 ? "tool" : "different tools" });
  if (spend?.calls != null) work.push({ value: spend.calls.toLocaleString(), label: "model calls", vs: vs(spend.calls, typical?.calls) });
  if (ms != null) work.push({ value: span(end - start), label: stillOpen ? "so far" : "start to end", vs: vs(ms, typical?.ms) });
  if (many) work.push({ value: String(segments.length), label: "sessions in this conversation" });
  // Against the list's typical session, by tool calls (the steps it took), else model calls.
  const ratio = vs(toolCalls, typical?.tools) ?? vs(spend?.calls ?? null, typical?.calls);
  const workRead =
    ratio == null
      ? null
      : ratio >= 3
        ? { size: "big", text: `${ratio >= 10 ? Math.round(ratio) : ratio.toFixed(1)}× a typical session` }
        : ratio >= 1.5
          ? { size: "more", text: "More than a typical session" }
          : ratio >= 0.67
            ? { size: "usual", text: "About a typical session" }
            : { size: "less", text: "Lighter than a typical session" };
  const typicalNote =
    typical && (typical.tools || typical.calls)
      ? `Typical is the median of the ${typical.of} sessions in the list: ${[
          typical.tools ? `${typical.tools} tool calls` : null,
          typical.calls ? `${typical.calls} model calls` : null,
          typical.ms ? `${span(typical.ms * 1000)}` : null,
        ]
          .filter(Boolean)
          .join(", ")}.`
      : null;
  // Under the strip of steps, beside the step pointed at: the tools it used most, then what typical means.
  const workAside =
    topTools.length > 0 || (typical && typicalNote) ? (
      <>
        {topTools.length > 0 && (
          <div className="tr-tools">
            <div className="tr-tools-h tr-muted tr-small">Tools it used most</div>
            <ol>
              {topTools.slice(0, 6).map(([t, n]) => (
                <li key={t}>
                  <span className="tr-tool-name mono">{t}</span>
                  <span className="tr-tool-bar" aria-hidden="true">
                    <span style={{ width: `${Math.round((100 * n) / topTools[0]![1])}%` }} />
                  </span>
                  <span className="tr-tool-n">
                    {n}
                    {(toolFails.get(t) ?? 0) > 0 && <span className="tr-work-bad"> · {toolFails.get(t)} failed</span>}
                  </span>
                </li>
              ))}
            </ol>
            {topTools.length > 6 && (
              <p className="tr-muted tr-small">and {plural(topTools.length - 6, "other tool")}</p>
            )}
            {toolCalls != null && keptCalls < toolCalls && (
              <p className="tr-muted tr-small">
                Of the {keptCalls.toLocaleString()} of {plural(toolCalls, "tool call")} this record kept.
              </p>
            )}
          </div>
        )}
        {typical && typicalNote && <p className="tr-muted tr-small tr-typical">{typicalNote}</p>}
      </>
    ) : null;
  // What says how it went besides the verdict: its PRs, failed tool calls, how it ended, and the advice it was given.
  const open_ = prs.filter((p) => prState(p) === "open").length;
  const endedBy = lastSeg?.c?.session?.ended_by;
  const signals: { text: string; tone: "ok" | "bad" | "warn" | "quiet" }[] = [];
  if (prs.length)
    signals.push({
      text: `${merged} of ${plural(prs.length, "PR")} merged${open_ ? `, ${open_} open` : ""}`,
      tone: merged ? "ok" : "quiet",
    });
  if (toolErrors > 0 && toolCalls)
    signals.push({ text: `${toolErrors} of ${plural(toolCalls, "tool call")} failed`, tone: went.tone === "bad" ? "bad" : "warn" });
  if (served.length)
    signals.push({
      text:
        judged === 0
          ? `${plural(served.length, "piece")} of advice given, not judged yet`
          : `Advice changed what it did ${helped} of ${served.length} times`,
      tone: helped ? "ok" : "quiet",
    });
  if (!stillOpen && endedBy)
    signals.push({ text: endedBy === "idle" ? "Ended when it went idle" : endedBy === "agent" ? "The agent ended it" : `Ended by ${endedBy}`, tone: "quiet" });
  const fix = went.tone === "bad" || toolErrors > 0;

  const breadcrumb = cutAt(title, 60);
  return (
    <article className="studio tr">
      {embedded ? (
        <PanelBar {...embedded} />
      ) : (
        <nav aria-label="Breadcrumb" className="tr-crumbs">
          <PageLink href="#/sessions" go={onTraces}>
            Traces
          </PageLink>
          <span aria-hidden="true">/</span>
          {onUser ? (
            <PageLink href={`#/sessions?show=all&user=${encodeURIComponent(c.user)}`} go={() => onUser(c.user)}>
              <span title={c.user}>{person}</span>
            </PageLink>
          ) : (
            <span title={c.user}>{person}</span>
          )}
          <span aria-hidden="true">/</span>
          <span aria-current="page">{breadcrumb}</span>
        </nav>
      )}

      <header className="tr-head">
        <div className="tr-head-top">
          <h1 className="tr-title">{title}</h1>
          <div className="tr-head-pills">
            <CopyId id={c.id} />
          </div>
        </div>
        {name && prompt && (
          <p className="tr-prompt">
            &ldquo;
            <UrlText text={cutAt(prompt, 400)} />
            &rdquo;
          </p>
        )}
        <div className="tr-meta">
          {onUser ? (
            <PageLink href={`#/sessions?show=all&user=${encodeURIComponent(c.user)}`} go={() => onUser(c.user)}>
              <span title={c.user} data-l="Who">{person}</span>
            </PageLink>
          ) : (
            <span title={c.user} data-l="Who">{person}</span>
          )}
          {ranWith && <span data-l="Ran with">{ranWith}</span>}
          <span data-l="When">
            {stamp(start)}
            {end > start ? ` → ${stamp(end, sameDay)}` : ""}
            {stillOpen ? " · still open" : ""}
          </span>
          {end > start && <span data-l="Took">{span(end - start)} wall-clock</span>}
          {asked > 0 && <span data-l="Turns">{plural(asked, "turn")}</span>}
          {many && (
            <span data-l="Part">
              part {segments.findIndex((g) => g.part.id === id) + 1} of {segments.length}
            </span>
          )}
        </div>
      </header>
      {traced}

      <section
        className="tr-card tr-went-card"
        data-tone={stillOpen && !showWent ? "run" : went.tone}
        data-judge={(!review && went.by === "by the judge") || undefined}
        data-changed={review ? "" : undefined}
        aria-labelledby="tr-went-h"
      >
        <div className="tr-card-head">
          <h2 id="tr-went-h">How it went</h2>
          {review && review.was.tone !== "quiet" && review.was.label !== review.went.label && (
            <span className="tr-was">
              was <s>{review.was.label}</s>
            </span>
          )}
        </div>
        <div className="tr-verdict">
          <span className="tr-verdict-word">{stillOpen && !showWent ? "Still running" : went.label}</span>
          <span className="tr-muted tr-small">
            {review
              ? review.was.tone === "quiet"
                ? "Marked by a reviewer."
                : review.was.label === review.went.label
                  ? `Confirmed by a reviewer. It read the same ${review.was.by.replace("rated by the person", "by the person's rating")}.`
                  : `Changed by a reviewer. It read as ${review.was.label.toLowerCase()} ${review.was.by.replace("rated by the person", "by the person's rating")}.`
              : stillOpen && !showWent
              ? "no outcome until it ends"
              : went.by === "by the judge" && went.tone !== "quiet"
                ? "the judge's read, not settled yet: the list shows no outcome until what happened confirms it"
                : went.by}
          </span>
        </div>
        {review?.why && <blockquote className="tr-review-why">{review.why}</blockquote>}
        {verdicts?.reason && <p className="tr-text">{verdicts.reason}</p>}
        {rewardSaid && <p className="tr-text tr-muted">{rewardSaid}</p>}
        {signals.length > 0 && (
          <ul className="tr-signals">
            {signals.map((x) => (
              <li key={x.text} data-tone={x.tone}>
                {x.text}
              </li>
            ))}
          </ul>
        )}
        {fix && (
          <FixStrip
            said={went.tone === "bad" ? "Hand it to an agent to find what went wrong." : `${plural(toolErrors, "tool call")} failed; it carried on.`}
            detail="It gets the trace's link, how it went, the steps that failed and what it used."
            brief={briefOfSession({
              id,
              title,
              service: c.user,
              models: models.map(([m]) => m),
              input: spend?.byKind ? spend.byKind.input + spend.byKind.cache_read + spend.byKind.cache_write : null,
              output: spend?.byKind ? spend.byKind.output : null,
              cost: spend?.cost ?? null,
              ms: end > start ? (end - start) / 1000 : null,
              status: went.tone === "bad" ? went.label : plural(toolErrors, "tool error"),
            })}
          />
        )}
        <Judge
          sel={sel}
          id={id}
          reward={asRead.reward}
          reviewed={!!review}
          onSaved={(reward, why) => setSaved({ id, reward, why })}
        />
      </section>

      <section className="tr-card tr-work" aria-labelledby="tr-work-h">
        <div className="tr-card-head">
          <h2 id="tr-work-h">How much work</h2>
          {workRead && <span className="tr-work-read" data-size={workRead.size}>{workRead.text}</span>}
        </div>
        <div className="tr-work-figs">
          {work.map((f) => (
            <div key={f.label} className="tr-work-fig" title={f.title}>
              <div className="tr-work-n">
                {f.value}
                {f.bad && <span className="tr-work-bad"> {f.bad}</span>}
              </div>
              <div className="tr-work-l">{f.label}</div>
              {f.vs != null && (
                <div className="tr-work-vs" aria-hidden="true">
                  <span style={{ width: `${Math.min(100, Math.round(f.vs * 100))}%` }} />
                  {f.vs > 1 && <span className="tr-work-over" style={{ width: `${Math.min(100, Math.round(((f.vs - 1) / f.vs) * 100))}%` }} />}
                </div>
              )}
            </div>
          ))}
        </div>
        {segments.some((g) => g.c?.transcript_text && !g.opening) ? (
          <TraceTimeline
            all={all}
            breaks={segments.slice(1).map((g) => g.from)}
            given={new Map([...givenIn].map(([lo, ks]) => [lo, ks.map(noteName)]))}
            linked={linked ?? undefined}
            onPick={pick}
            aside={workAside}
          />
        ) : (
          workAside
        )}
      </section>

      {c.kind !== "answer" &&
        (fold ? (
          <section className="tr-memline" aria-labelledby="tr-memory-h">
            <h2 id="tr-memory-h">Memory</h2>
            <span>{memLine.join(" · ")}</span>
            {c.kind === "session" && (
              <button
                type="button"
                className="tr-link tr-memline-go"
                onClick={() => {
                  setDetails(true);
                  setToDetails(true);
                }}
              >
                See lookups
              </button>
            )}
          </section>
        ) : (
          <section className="tr-card" aria-labelledby="tr-memory-h">
            <div className="tr-card-head">
              <h2 id="tr-memory-h">Memory&rsquo;s effect</h2>
              {many && <span className="tr-muted tr-small">in this part</span>}
            </div>
            {savings &&
              (saves ? (
                <SavedBlock s={savings} cost={c.session?.usage?.cost_usd ?? null} part={many} />
              ) : (
                <p className="tr-muted tr-small">Nothing saved by reuse: no source it would have read again was sized.</p>
              ))}
            {served.length === 0 ? (
              <p className={`tr-muted tr-small ${saves ? "tr-rule" : ""}`}>{memLine.join(" · ")}.</p>
            ) : (
              <>
                <p className={`tr-lead ${savings ? "tr-rule" : ""}`}>
                  {served.length === 1
                    ? "1 piece of advice was given."
                    : `${served.length} pieces of advice were given.`}{" "}
                  {judged === 0 ? (
                    <span className="tr-muted">The judge hasn't read this session yet.</span>
                  ) : helped === 0 ? (
                    <span>None of it changed what the agent did.</span>
                  ) : (
                    <b className="tr-good">
                      {helped === served.length
                        ? served.length === 1
                          ? "It changed what the agent did."
                          : served.length === 2
                            ? "Both changed what the agent did."
                            : `All ${served.length} changed what the agent did.`
                        : `${helped} of them changed what the agent did.`}
                    </b>
                  )}
                </p>
                <ul className="tr-notes">
                  {said.map(({ k, v }) => {
                    const why = verdicts?.notes?.[k]?.why;
                    const version = c.session?.served_versions?.[k];
                    const e = effectOf.get(k);
                    return (
                      <li key={k}>
                        <span className={`tr-pill tr-pill-${v}`}>{VERDICT[v]}</span>
                        <div className="tr-note">
                          <div>
                            <b>{noteName(k)}</b>
                            <span className="tr-muted">
                              {" · "}
                              {k.startsWith("mine:") ? `${person}'s own` : "team advice"}
                            </span>
                          </div>
                          {why && <div className="tr-why">{why}</div>}
                          {e && <NoteEvidence e={e} min={effect!.min_sessions} />}
                          <div className="tr-acts">
                            {onAdvice && (
                              <button className="tr-link" onClick={() => onAdvice(lessonOf(k))}>
                                Open advice →
                              </button>
                            )}
                            {version && onEpisode && (
                              <button className="tr-link tr-quiet" onClick={() => onEpisode(version)}>
                                The version it was given
                              </button>
                            )}
                          </div>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              </>
            )}
            {situation && <SituationLine s={situation} />}
            {served.length > 0 && (c.session?.withheld?.length ?? 0) > 0 && (
              <p className="tr-muted tr-small">
                Withheld to compare: {c.session!.withheld!.map(noteName).join(", ")}.
              </p>
            )}
            {laterSteps > 0 && (
              <p className="tr-muted tr-small">
                Later in the work, hooks handed on lines of the advice{" "}
                {laterSteps === 1 ? "once" : `${laterSteps} times`}.
              </p>
            )}
            {served.length > 0 && (
              <p className="tr-muted tr-small tr-foot">
                {c.cited.length
                  ? `${plural(c.cited.length, "fact")} from memory cited.`
                  : "No facts from memory were cited."}
              </p>
            )}
          </section>
        ))}

      {(ranIn || links.length > 0) && (
        <section className="tr-card" aria-labelledby="tr-changed-h">
          <div className="tr-card-head">
            <h2 id="tr-changed-h">What it changed</h2>
          </div>
          {(ranIn || links.length > 0) && (
            <div className="tr-where">
              {ranIn && (
                <>
                  <span>{changedRanIn ? "Ran in and changed" : "Ran in"}</span>
                  <RepoChip repo={ranShown ?? ranIn} host={hostOf.get(ranShown ?? ranIn)} />
                </>
              )}
              {changedElse.length > 0 && (
                <>
                  <span>{!ranIn ? "Changed" : changedRanIn ? "also changed" : "changed"}</span>
                  {changedElse.map((r) => (
                    <RepoChip key={r} repo={r} host={hostOf.get(r)} />
                  ))}
                </>
              )}
              {branches.length > 0 && (
                <span>
                  · pushed{" "}
                  {branches.map((b, i) => (
                    <span key={`${b.repo}:${b.branch}`}>
                      {i > 0 && ", "}
                      <span className="mono tr-branch" title={`${b.repo}: ${b.branch}`}>
                        {b.branch}
                      </span>
                    </span>
                  ))}
                </span>
              )}
            </div>
          )}
          {prs.length > 0 ? (
            <PrRows prs={prs} withRepo={prRepos.length > 1} />
          ) : (
            ranIn &&
            c.kind !== "answer" && (
              <p className="tr-muted tr-small tr-none">No PRs found in its transcript.</p>
            )
          )}
        </section>
      )}

      {chain && <ChainCard chain={chain} thread={c.session?.thread ?? ""} onOpen={onOpen} />}

      <section className="tr-card" aria-labelledby="tr-conv-h">
        <div className="tr-card-head">
          <h2 id="tr-conv-h">
            Conversation
            {asked > 0 && !whole && (
              <span className="tr-h-n">
                <b> · </b>
                {plural(asked, "turn")}
              </span>
            )}
          </h2>
          <span className="tr-conv-acts">
            {everyLo.length > 1 && !whole && (
              <button
                type="button"
                className="tr-link"
                onClick={() => setTurnOpen(new Map(everyLo.map((lo) => [lo, !allOpen])))}
              >
                {allOpen ? "Collapse all" : "Expand all"}
              </button>
            )}
            {c.session?.thread && (!savedPage || savedPage.has("transcript", id)) && (
              <button type="button" className="tr-link" onClick={() => setWholeOf(whole ? null : id)}>
                {whole ? "Back to the short record" : chain ? "Read it across its agents" : "Read the full transcript"}
              </button>
            )}
          </span>
        </div>
        {lost && !whole && (
          <p className="tr-lost" role="note">
            <b>The agent&rsquo;s replies were left out of this record.</b> The session was too long for it, so it kept
            the messages{!toolCalls ? "" : keptCalls ? ` and ${keptCalls.toLocaleString()} of ${plural(toolCalls, "tool call")}` : ` and none of its ${plural(toolCalls, "tool call")}`}.
            {c.session?.thread ? " The full transcript has them, if one was kept." : ""}
          </p>
        )}
        {!whole && convs.some((x) => x.transcript_cut) && (
          <p className="tr-muted tr-small">Its beginning is cut: the last 200,000 characters.</p>
        )}
        {whole && chain ? (
          <ChainTranscript key={id} chain={chain} sel={sel} id={id} person={person} at={c.asked_at} />
        ) : whole ? (
          <WholeTranscript key={id} sel={sel} id={id} person={person} at={c.asked_at} />
        ) : many
          ? segments.map((g, k) => (
              <div key={g.part.id} className="tr-part">
                <div className="tr-part-head">
                  <b>
                    Part {k + 1} of {segments.length}
                  </b>
                  <span className="tr-muted tr-small">{when(g.part.asked_at)}</span>
                  {g.part.id === id ? (
                    <span className="tr-muted tr-small">this session</span>
                  ) : (
                    <button className="tr-link" onClick={() => onOpen(g.part.id)}>
                      Open this session
                    </button>
                  )}
                </div>
                {partOf(g)}
                {outcomeOf(k)}
              </div>
            ))
          : segments[0] && (
              <>
                {partOf(segments[0])}
                {outcomeOf(0)}
              </>
            )}
        {loadingParts && many && !whole && (
          <p className="tr-muted tr-small">Reading the conversation's other parts…</p>
        )}
        {c.kind === "answer" && c.answer && <Reply text={c.answer} />}
      </section>

      {spend ? (
        <SpendPanel s={spend} merged={merged} />
      ) : (
        !loadingParts &&
        c.kind === "session" && (
          <p className="tr-muted tr-small tr-nousage">
            {noUsageNote({
              endedBy: lastSeg?.c?.session?.ended_by,
              running: stillOpen,
              automated: c.session?.harness?.endsWith(":sdk"),
              harness: c.session?.harness,
            })}
          </p>
        )
      )}

      <section className="tr-card tr-more" ref={detailsRef} data-total={`${lookups} lookup${lookups === 1 ? "" : "s"}`} aria-labelledby="tr-more-h">
        <div className="tr-card-head">
          <h2 id="tr-more-h">Details</h2>
        </div>
        <div className="tr-cost">
          <button className="tr-fold tr-more-fold" aria-expanded={details} onClick={() => setDetails(!details)}>
            <span className="tr-cost-said">
              {[
                plural(all.length, "step"),
                c.session?.arm ? `arm ${c.session.arm}` : null,
                c.reward != null ? `reward ${c.reward}` : null,
                `${c.episodes.length} episode${c.episodes.length === 1 ? "" : "s"}`,
              ]
                .filter(Boolean)
                .join(" · ")}
            </span>
            <span className="tr-more-show">
              {details ? "Hide" : "Show"} <span aria-hidden="true">{details ? "▴" : "▾"}</span>
            </span>
          </button>
          {details && (
            <div className="tr-details">
              <dl className="tr-keyed">
                <div className="tr-keyed-i">
                  <dt>Steps</dt>
                  <dd>
                    <span className="tr-keyed-n">{all.length}</span>
                  </dd>
                </div>
                {c.session?.arm && (
                  <div className="tr-keyed-i">
                    <dt>Arm</dt>
                    <dd>
                      <span className="tr-keyed-n">{c.session.arm}</span>
                    </dd>
                  </div>
                )}
                {c.reward != null && (
                  <div className="tr-keyed-i">
                    <dt>Reward</dt>
                    <dd>
                      <span className="tr-keyed-n">{c.reward}</span>
                      <span className="tr-keyed-s">from −1 to 1</span>
                    </dd>
                  </div>
                )}
                {c.session?.ended_by && (
                  <div className="tr-keyed-i">
                    <dt>Ended by</dt>
                    <dd>
                      <span className="tr-keyed-n">{c.session.ended_by}</span>
                      {c.session.ended_at && <span className="tr-keyed-s">{when(c.session.ended_at)}</span>}
                    </dd>
                  </div>
                )}
              </dl>
              <div className="tr-more-rows">
                <div>
                  <h3>Session</h3>
                  <p className="mono">{c.id}</p>
                </div>
                {(c.session?.fires?.length ?? 0) > 0 && (
                  <div>
                    <h3>Ops fired</h3>
                    <p className="mono">{c.session!.fires!.join(", ")}</p>
                  </div>
                )}
                {c.kind === "session" && (
                  <div>
                    <h3>Advice lookups</h3>
                    <LookupList lookups={c.session?.lookups ?? []} compact />
                  </div>
                )}
                <div>
                  <h3>Episodes</h3>
                  {c.episodes.length === 0 ? (
                    <p className="tr-muted">None.</p>
                  ) : (
                    <p className="st-chips">
                      {c.episodes.map((e) => (
                        <button key={e} className="st-chip mono" disabled={!onEpisode} onClick={() => onEpisode?.(e)}>
                          {e.slice(0, 12)}
                        </button>
                      ))}
                    </p>
                  )}
                </div>
              </div>
            </div>
          )}
        </div>
      </section>
    </article>
  );
}
