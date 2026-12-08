import "./studio.css";
import "./trace-page.css";
import { useEffect, useMemo, useState } from "react";
import { call } from "../memory/api";
import { errorText } from "../transport";
import { when } from "../memory/format";
import { Markdown } from "../memory/markdown";
import type { Selection } from "../memory/types";
import {
  HARNESS,
  mentions,
  openingNote,
  openingOnly,
  readView,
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
import { PrList, type SessionPr } from "./prs";
import { TraceTimeline } from "./traceTimeline";
import { isSearch, searchArgs, Why } from "../memory/why";

// One session from the answer log (`admin {op: "conversation"}`), read to answer one question first: what did
// memory do here? It opens on the advice the session was given, each note with the judge's verdict (helped, the
// agent already did it, didn't fit the task, not judged yet) and its sentence why; then how the session went, by
// whose word; then the conversation as turns, each person's message with Claude's replies beneath it and every tool
// call between them folded into one line that opens them. A harness that ends a session at a compaction or when idle
// opens the next for the same conversation: those sessions are its parts, read so the conversation is whole. The
// lookups, arm, reward and episodes are under Details. A step linked to (`#/conversation/<entry>/step=<n>`) opens
// the fold holding it.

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
    verdicts?: {
      outcome?: string;
      reason?: string;
      notes?: Record<string, { helped?: boolean | null; applied?: boolean | null; why?: string }>;
    };
  };
  transcript_text?: string;
  transcript_cut?: boolean;
  /** The sessions of the same conversation (its harness's own session), this one among them, oldest first:
   * absent from older engines and for a session that names none. */
  thread_sessions?: Part[];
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

function StepView({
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
  onLink: (n: number) => void;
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
      id={`st-step-${n}`}
    >
      <button
        className="st-step-n st-fig"
        title={`Link to step ${n}`}
        aria-label={`Link to step ${n}`}
        onClick={() => onLink(n)}
      >
        {n}
      </button>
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

/** How the session went, by whose word: the person's rating, else the judge's (a reward stands beside both). */
function wentOf(c: Conversation): { label: string; tone: "ok" | "bad" | "quiet"; by: string } {
  if (c.rating === "helpful") return { label: "Went well", tone: "ok", by: "rated by the person" };
  if (c.rating === "not_helpful") return { label: "Went wrong", tone: "bad", by: "rated by the person" };
  const o = c.session?.verdicts?.outcome;
  if (o === "succeeded") return { label: "Went well", tone: "ok", by: "by the judge" };
  if (o === "failed") return { label: "Went wrong", tone: "bad", by: "by the judge" };
  return { label: "Not confirmed", tone: "quiet", by: o ? "the judge couldn't tell" : "not judged yet" };
}

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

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
function Reply({ text }: { text: string }) {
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
function Steps({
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

export function Trace({
  sel,
  id,
  onUser,
  onEpisode,
  onOpen,
  onAdvice,
}: {
  sel: Selection;
  id: string;
  onUser: (u: string) => void;
  onEpisode: (id: string) => void;
  /** Opens another session of the same conversation as the one traced. */
  onOpen: (id: string) => void;
  /** Opens a note on the Advice page, by its lesson id (`key`, or `key@owner` for a person's own). */
  onAdvice?: (note: string) => void;
}) {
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

  const { all, segments } = useMemo(() => {
    const all: Step[] = [];
    const segments: Segment[] = [];
    const list: Part[] = parts.length
      ? parts
      : c
        ? [{ id, asked_at: c.asked_at, question: c.question }]
        : [];
    for (const part of list) {
      const conv = part.id === id ? c : others[part.id]?.c;
      const from = all.length;
      if (conv?.transcript_text) all.push(...steps(conv.transcript_text));
      segments.push({
        part,
        c: conv,
        error: others[part.id]?.error,
        from,
        to: all.length,
        opening: openingOnly(conv?.transcript_text),
      });
    }
    return { all, segments };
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
  const [opened, setOpened] = useState<Set<number>>(new Set());
  // Turns opened or shut by hand, by their first step, against what they open as; and every turn opened at once.
  const [flipped, setFlipped] = useState<Set<number>>(new Set());
  const [everyTurn, setEveryTurn] = useState(false);
  const flip = (k: number) =>
    setFlipped((o) => {
      const n = new Set(o);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const [details, setDetails] = useState(false);
  const [jump, setJump] = useState<number | null>(null);
  const toggle = (k: number) =>
    setOpened((o) => {
      const n = new Set(o);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });

  /** A turn's steps after its ask: each reply on its own, each run of other steps as one fold (keyed by its first). */
  type Piece = { reply: number } | { asked: number } | { handed: number } | { run: number[] };
  const pieces = (t: Turn): Piece[] => {
    const out: Piece[] = [];
    for (const i of t.steps) {
      const s = all[i]!;
      if (s.kind === "assistant" && !s.tool) out.push({ reply: i });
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

  // A link to a step opens the fold holding it, once the steps it counts are read.
  const linked = view.step;
  const [landed, setLanded] = useState<string | null>(null);
  const landKey = `${id}:${linked}`;
  if (linked && !loadingParts && all.length >= linked && landed !== landKey) {
    setLanded(landKey);
    const i = linked - 1;
    setEveryTurn(true);
    for (const g of segments)
      for (const t of turns(all, g.from, g.to))
        for (const p of pieces(t))
          if ("run" in p && p.run.includes(i)) setOpened((o) => new Set(o).add(p.run[0]!));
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

  if (got?.error)
    return (
      <div className="tr">
        <p className="tr-bad" role="alert">
          {errorText(got.error)}
        </p>
      </div>
    );
  if (!c)
    return (
      <div className="tr">
        <p className="tr-muted">Reading the session…</p>
      </div>
    );

  const many = segments.length > 1;
  const served = c.session?.served ?? [];
  const verdicts = c.session?.verdicts;
  const said = served.map((k) => ({ k, v: verdictOf(verdicts?.notes?.[k]) }));
  const helped = said.filter((x) => x.v === "helped").length;
  const judged = said.filter((x) => x.v !== "unjudged").length;
  const went = wentOf(c);
  const minutes =
    c.session?.ended_at && c.session.ended_at > c.asked_at
      ? Math.max(1, Math.round((c.session.ended_at - c.asked_at) / 60_000_000))
      : null;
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
  const firstOf = (t: Turn) => t.ask ?? t.steps[0]!;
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
  const lastTurn = (() => {
    const g = segments[segments.length - 1];
    const ts = g ? turns(all, g.from, g.to) : [];
    return ts.length ? firstOf(ts[ts.length - 1]!) : undefined;
  })();
  // A turn opens where advice was given; with none given anywhere, the last turn (how it ended) opens.
  const opensAs = (lo: number) => (givenIn.size ? givenIn.has(lo) : lo === lastTurn);
  const isOpen = (lo: number) => everyTurn || opensAs(lo) !== flipped.has(lo);
  let turnCount = 0;
  let openCount = 0;
  for (const g of segments)
    for (const t of turns(all, g.from, g.to)) {
      turnCount++;
      if (isOpen(firstOf(t))) openCount++;
    }
  const lessonOf = (k: string) => (k.startsWith("mine:") ? `${k}@${c.user}` : k);
  // A step picked on the timeline: its turn and its fold open, the link names it, and the page goes to it.
  const pick = (i: number) => {
    for (const g of segments)
      for (const t of turns(all, g.from, g.to)) {
        const lo = firstOf(t);
        if (i < lo || i > (t.steps[t.steps.length - 1] ?? lo)) continue;
        if (!isOpen(lo)) flip(lo);
        for (const p of pieces(t))
          if ("run" in p && p.run.includes(i)) setOpened((o) => new Set(o).add(p.run[0]!));
      }
    setLanded(`${id}:${i + 1}`);
    setView((old) => ({ ...old, step: i + 1 }));
    setJump(i);
  };

  // A part whose first message alone reached the memory says so over that message.
  const partOf = (g: Segment) => (
    <>
      {g.opening && <p className="tr-muted">{openingNote(g.c?.session?.harness?.endsWith(":sdk"))}</p>}
      {turnsOf(g)}
    </>
  );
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
          const who = ask
            ? ask.label === "User" || !ask.label
              ? c.user.split("@")[0]
              : ask.label
            : null;
          if (!isOpen(lo)) {
            const replies = t.steps.filter((i) => all[i]!.kind === "assistant" && !all[i]!.tool).length;
            const rest = t.steps.length - replies;
            return (
              <li key={lo} className="tr-turn tr-turn-shut">
                <button className="tr-turn-line" aria-expanded={false} onClick={() => flip(lo)}>
                  <span className="tr-turn-text">
                    {who && <span className="tr-muted">{who}: </span>}
                    {ask ? ask.text : <span className="tr-muted">Before the first message</span>}
                  </span>
                  <span className="tr-muted tr-small tr-nowrap">
                    {[replies && plural(replies, "reply", "replies"), rest && plural(rest, "step")]
                      .filter(Boolean)
                      .join(" · ")}{" "}
                    ▾
                  </span>
                </button>
              </li>
            );
          }
          return (
            <li key={lo} className={`tr-turn ${notes.length ? "tr-turn-advice" : ""}`}>
              {ask ? (
                <div className="tr-turn-head">
                  <button
                    className="tr-who"
                    id={`st-step-${t.ask! + 1}`}
                    onClick={() => linkStep(t.ask! + 1)}
                    title="Link to this message"
                  >
                    {who}
                  </button>
                  {!everyTurn && (
                    <button className="tr-link tr-quiet tr-small" onClick={() => flip(lo)}>
                      Collapse ▴
                    </button>
                  )}
                </div>
              ) : (
                <div className="tr-muted tr-small">
                  {many && g.from > 0
                    ? "Carried on from the part before, with no new message"
                    : "Before the first message"}
                </div>
              )}
              {ask && <div className="tr-ask">{ask.text}</div>}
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
                          · {k.startsWith("mine:") ? `${c.user.split("@")[0]}'s own` : "team advice"}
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
            </li>
          );
        })}
      </ol>
    );
  };

  return (
    <article className="tr">
      <header>
        <h1 className="tr-title">
          {c.goal ?? (c.question || (c.kind === "run" ? "Run" : "Session"))}
        </h1>
        <p className="tr-muted tr-meta">
          <button className="tr-link" onClick={() => onUser(c.user)}>
            {c.user}
          </button>
          {" · "}
          {when(c.asked_at)}
          {c.session?.harness ? ` · ${c.session.harness}` : ""}
          {minutes ? ` · ${plural(minutes, "minute")}` : ""}
          {many ? ` · part ${segments.findIndex((g) => g.part.id === id) + 1} of ${segments.length}` : ""}
        </p>
      </header>

      {c.kind !== "answer" && (
        <section className="tr-card">
          <h2>What memory did</h2>
          {served.length === 0 ? (
            <p className="tr-lead">
              No advice was given in this session.
              {c.session?.arm === "holdout" && (
                <span className="tr-muted">
                  {" "}
                  It was held out to compare: advice was found for it, and withheld on purpose.
                </span>
              )}
            </p>
          ) : (
            <p className="tr-lead">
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
          )}
          {said.length > 0 && (
            <ul className="tr-notes">
              {said.map(({ k, v }) => {
                const why = verdicts?.notes?.[k]?.why;
                const version = c.session?.served_versions?.[k];
                return (
                  <li key={k}>
                    <span className={`tr-pill tr-pill-${v}`}>{VERDICT[v]}</span>
                    <div className="tr-note">
                      <div>
                        <b>{noteName(k)}</b>
                        <span className="tr-muted">
                          {" · "}
                          {k.startsWith("mine:") ? `${c.user.split("@")[0]}'s own` : "team advice"}
                        </span>
                      </div>
                      {why && <div className="tr-why">{why}</div>}
                      <div className="tr-acts">
                        {onAdvice && (
                          <button className="tr-link" onClick={() => onAdvice(lessonOf(k))}>
                            Open advice →
                          </button>
                        )}
                        {version && (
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
          )}
          {(c.session?.withheld?.length ?? 0) > 0 && (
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
          <p className="tr-muted tr-small tr-foot">
            {c.cited.length
              ? `${plural(c.cited.length, "fact")} from memory cited.`
              : "No facts from memory were cited."}
          </p>
        </section>
      )}

      {(verdicts?.outcome || c.rating || c.reward != null || (c.session?.prs?.length ?? 0) > 0) && (
        <section className="tr-card">
          <h2>
            How it went <span className={`tr-pill tr-pill-${went.tone}`}>{went.label}</span>{" "}
            <span className="tr-muted tr-small">{went.by}</span>
          </h2>
          {verdicts?.reason && <p className="tr-text">{verdicts.reason}</p>}
          {c.reward_reason && <p className="tr-text tr-muted">{c.reward_reason}</p>}
          {(c.session?.prs?.length ?? 0) > 0 && <PrList prs={c.session!.prs!} />}
        </section>
      )}

      <section className="tr-card">
        <div className="tr-conv-head">
          <h2>Conversation</h2>
          {turnCount > 1 && (
            <span className="tr-muted tr-small">
              {everyTurn || openCount === turnCount
                ? `All ${turnCount} turns`
                : givenIn.size
                  ? `${plural(openCount, "turn")} where advice was given, of ${turnCount}`
                  : `No advice was given: the last of ${plural(turnCount, "turn")}`}
              {" · "}
              <button
                className="tr-link tr-small"
                onClick={() => {
                  setEveryTurn(!everyTurn);
                  setFlipped(new Set());
                }}
              >
                {everyTurn ? "Collapse the rest" : "Show all"}
              </button>
            </span>
          )}
        </div>
        {c.transcript_cut && (
          <p className="tr-muted tr-small">Its beginning is cut: the last 200,000 characters.</p>
        )}
        {/* A conversation of first messages alone has no steps to line up: its parts say so instead. */}
        {segments.some((g) => g.c?.transcript_text && !g.opening) && (
          <TraceTimeline
          all={all}
          breaks={segments.slice(1).map((g) => g.from)}
          given={new Map([...givenIn].map(([lo, ks]) => [lo, ks.map(noteName)]))}
          linked={linked ?? undefined}
          onPick={pick}
          />
        )}
        {many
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
              </div>
            ))
          : segments[0] && partOf(segments[0])}
        {loadingParts && many && (
          <p className="tr-muted tr-small">Reading the conversation's other parts…</p>
        )}
        {c.kind === "answer" && c.answer && <Reply text={c.answer} />}
      </section>

      <section className="tr-card">
        <button className="tr-fold" aria-expanded={details} onClick={() => setDetails(!details)}>
          <span>
            Details: advice lookups ({c.session?.lookups?.length ?? 0}), arm, reward, episodes
          </span>
          <span aria-hidden="true">{details ? "▴" : "▾"}</span>
        </button>
        {details && (
          <div className="tr-details">
            <dl className="st-kv st-small">
              <dt>Session</dt>
              <dd className="mono">{c.id}</dd>
              <dt>Steps</dt>
              <dd>{all.length}</dd>
              {c.session?.arm && (
                <>
                  <dt>Arm</dt>
                  <dd>{c.session.arm}</dd>
                </>
              )}
              {c.reward != null && (
                <>
                  <dt>Reward</dt>
                  <dd>{c.reward} (−1 … 1)</dd>
                </>
              )}
              {c.session?.ended_by && (
                <>
                  <dt>Ended by</dt>
                  <dd>
                    {c.session.ended_by}
                    {c.session.ended_at ? `, ${when(c.session.ended_at)}` : ""}
                  </dd>
                </>
              )}
              {(c.session?.fires?.length ?? 0) > 0 && (
                <>
                  <dt>Ops fired</dt>
                  <dd className="mono">{c.session!.fires!.join(", ")}</dd>
                </>
              )}
            </dl>
            {c.kind === "session" && (
              <>
                <h3>Advice lookups</h3>
                <LookupList lookups={c.session?.lookups ?? []} compact />
              </>
            )}
            <h3>Episodes</h3>
            {c.episodes.length === 0 ? (
              <p className="tr-muted">None.</p>
            ) : (
              <p className="st-chips">
                {c.episodes.map((e) => (
                  <button key={e} className="st-chip mono" onClick={() => onEpisode(e)}>
                    {e.slice(0, 12)}
                  </button>
                ))}
              </p>
            )}
          </div>
        )}
      </section>
    </article>
  );
}
