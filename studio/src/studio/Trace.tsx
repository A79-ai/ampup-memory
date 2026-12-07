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
import { LookupList, type Lookup } from "./lookups";
import { PrList, type SessionPr } from "./prs";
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
}

const conversationOf = (sel: Selection, id: string) =>
  call<Conversation>({ org: sel.org, team: sel.team }, "admin", { op: "conversation", id });

/** A note's key as people read it: `code-review/review-a-pull-request` as "Review a pull request". */
function noteName(key: string): string {
  const last = key.replace(/^mine:/, "").split("/").pop() ?? key;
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
      segments.push({ part, c: conv, error: others[part.id]?.error, from, to: all.length });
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
  const pieces = (t: Turn): ({ reply: number } | { run: number[] })[] => {
    const out: ({ reply: number } | { run: number[] })[] = [];
    for (const i of t.steps) {
      const s = all[i]!;
      if (s.kind === "assistant" && !s.tool) out.push({ reply: i });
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
  // Where each served note shows in the transcript, so a turn can say advice came into it.
  const named = new Map<number, string[]>();
  for (const k of served)
    for (const i of mentions(all, k)) named.set(i, [...(named.get(i) ?? []), k]);
  const lessonOf = (k: string) => (k.startsWith("mine:") ? `${k}@${c.user}` : k);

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
          const lo = t.ask ?? t.steps[0]!;
          const ask = t.ask != null ? all[t.ask]! : null;
          const notes = [...new Set([lo, ...t.steps].flatMap((i) => named.get(i) ?? []))];
          return (
            <li key={lo} className="tr-turn">
              {ask ? (
                <>
                  <button
                    className="tr-who"
                    id={`st-step-${t.ask! + 1}`}
                    onClick={() => linkStep(t.ask! + 1)}
                    title="Link to this message"
                  >
                    {ask.label === "User" || !ask.label ? c.user.split("@")[0] : ask.label}
                  </button>
                  <div className="tr-ask">{ask.text}</div>
                </>
              ) : (
                <div className="tr-muted tr-small">
                  {many && g.from > 0
                    ? "Carried on from the part before, with no new message"
                    : "Before the first message"}
                </div>
              )}
              {notes.length > 0 && (
                <div className="tr-marker">
                  ● Advice given: {notes.map((k) => noteName(k)).join(", ")}
                </div>
              )}
              {pieces(t).map((p) =>
                "reply" in p ? (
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
        <h2>Conversation</h2>
        {c.transcript_cut && (
          <p className="tr-muted tr-small">Its beginning is cut: the last 200,000 characters.</p>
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
                {turnsOf(g)}
              </div>
            ))
          : segments[0] && turnsOf(segments[0])}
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
