// Review's To decide: only skills and advice wait for a person here. The skill revisions the learning model proposed,
// the dream's edits to advice (a step a team rule forbids taken out of a task note, a person's notes that repeat merged
// into one), the team notes people voted against and said why, the team notes served to everyone that no person has
// ratified yet, and what the dream applied to advice on
// its own in the last 7 days. Each row opens its review over this page, so deciding never leaves Review.
import { useState } from "react";
import { ApiError, call } from "./api";
import { ago, humanize, when } from "./format";
import { Modal } from "./modal";
import { SkillRevisionModal } from "./repoSkills";
import { review, type DreamDecision, type DreamStatus, type DreamView } from "./review-api";
import { skillsWaiting, useRead, type Read, type SkillsWaiting, type SkillWaiting } from "./reviewRead";
import type { Focus, Selection } from "./types";
import { ErrorState, Icon, Skeleton } from "./ui";
import { REASONS, type Because } from "./vote";
import { useCanWrite } from "./writes";
import { Overview, needsReview, type Lesson, type Lessons } from "../studio/Learned";
import { personLabel } from "../studio/sessionTable";
import "./learn.css";
import "./decide.css";

/** The days a team note's sessions are counted over, as Home counts the advice waiting to be ratified. */
const NOTE_DAYS = 7;
/** How long what the dream applied on its own stays on To decide (µs). */
const APPLIED_US = 7 * 86_400_000_000;
const PAGE = 50;

type Decisions = { ds: DreamDecision[]; total: number };

/** The dream's decisions about advice in `status`, newest first: about people's own notes as `view` says whose, and,
 * in an admin's Everyone (`org`), about the team's task notes too. Mine holds only the reader's own notes. A kind the
 * reader may not ask for is none. */
function adviceDecisions(
  sel: Selection,
  admin: boolean,
  view: DreamView,
  status: DreamStatus,
  since?: number,
): Promise<Decisions> {
  const one = (kind: "own" | "task") =>
    (kind === "task" && !(admin && view === "org")
      ? Promise.resolve({ decisions: [], total: 0 })
      : review.dream(sel, { view, status, kind, since, limit: PAGE })
    ).then(
      (r) => ({ ds: r.decisions, total: r.total ?? r.decisions.length }),
      // Not the reader's to read (a member's view): none. Any other refusal, such as a request a proxy doesn't
      // accept, is an error to show, never an empty list.
      (e: unknown) => {
        if (e instanceof ApiError && (e.status === 403 || e.status === 404)) return { ds: [], total: 0 };
        throw e;
      },
    );
  return Promise.all([one("own"), one("task")]).then(([a, b]) => ({
    ds: [...a.ds, ...b.ds].sort((x, y) => y.at - x.at),
    total: a.total + b.total,
  }));
}

/** The team notes waiting for an admin to ratify, as Advice's Needs review lists them over the same days. */
async function notesToRatify(sel: Selection): Promise<Lesson[]> {
  const ask = (after?: string) =>
    call<Lessons>(sel, "lessons", {
      show: "team",
      trail: 1,
      light: true,
      as_usage: true,
      days: NOTE_DAYS,
      ...(after ? { after } : {}),
    });
  let r = await ask();
  const all = [...r.lessons];
  while (r.next) {
    r = await ask(r.next);
    all.push(...r.lessons);
  }
  return all.filter(needsReview).sort((a, b) => (b.wrote?.at ?? b.learned_at) - (a.wrote?.at ?? a.learned_at));
}

/** A team note people voted against and said why: how many, and what they said, newest first. Never who. */
type Disputed = { key: string; count: number; at: number; reasons: { because?: Because; reason?: string }[] };

/** The disputed team notes no admin has decided, newest first. None from an engine before them, which knows no such op. */
const disputedNotes = (sel: Selection): Promise<Disputed[]> =>
  call<{ disputed: Disputed[] }>({ org: sel.org, team: sel.team }, "admin", { op: "disputed_advice" }).then(
    (r) => r.disputed,
    (e: unknown) => {
      if (e instanceof ApiError && e.status === 400) return [];
      throw e;
    },
  );

/** What To decide lists, read once for the tab's count and its sections. An admin's Everyone is the whole org's; Mine,
 * and a member's only view, what rests on the reader's own memory (an admin reviews every skill and team note either
 * way: they are the admins'). */
export function useDecide(sel: Selection, admin: boolean, everyone: boolean) {
  const key = JSON.stringify([sel.org, sel.team]);
  const view: DreamView = admin && everyone ? "org" : "mine";
  const skills = useRead(() => (admin ? skillsWaiting(sel) : Promise.resolve(null)), [key, admin], "skills");
  const edits = useRead(() => adviceDecisions(sel, admin, view, "waiting"), [key, admin, view], "advice-edits");
  const applied = useRead(
    () => adviceDecisions(sel, admin, view, "applied", Date.now() * 1000 - APPLIED_US),
    [key, admin, view],
    "advice-applied",
  );
  const notes = useRead(() => (admin ? notesToRatify(sel) : Promise.resolve(null)), [key, admin], "ratify");
  const disputed = useRead(() => (admin ? disputedNotes(sel) : Promise.resolve(null)), [key, admin], "disputed");
  const n =
    (skills.data?.total ?? 0) + (edits.data?.total ?? 0) + (disputed.data?.length ?? 0) + (notes.data?.length ?? 0);
  const reload = () => {
    skills.reload();
    edits.reload();
    applied.reload();
    disputed.reload();
    notes.reload();
  };
  const loading = skills.loading || edits.loading || applied.loading || disputed.loading || notes.loading;
  return { skills, edits, applied, disputed, notes, n, view, reload, loading };
}
export type Decide = ReturnType<typeof useDecide>;

/* ---------- what a row says ---------- */

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const clip = (s: string, n = 110) => (s.length > n ? `${s.slice(0, n - 1).trimEnd()}…` : s);
/** "17 Dec": a row's date. */
const day = (us?: number | null) =>
  us ? new Date(us / 1000).toLocaleDateString(undefined, { day: "numeric", month: "short" }) : "";

/** A task note's name from its key (`pull-request-authoring/open-a-pull-request`): its last part, in words. */
const noteName = (key?: string | null) => {
  const last = (key ?? "").split("/").pop() ?? "";
  const words = humanize(last.replace(/-/g, " "));
  return words ? words[0]!.toUpperCase() + words.slice(1) : "";
};

/** The person a decision about someone's own notes is for: "You", else their name from its audience. A list of the
 * reader's own (`mine`) holds only theirs. */
function personOf(d: DreamDecision, me?: string, mine?: boolean): string {
  if (mine) return "You";
  const who = d.audience.replace(/^(user|person|member):/, "");
  if (!who || who === d.audience && /^(org|team|group)/.test(who)) return "Admins";
  return me && who.toLowerCase() === me.toLowerCase() ? "You" : personLabel(who);
}

/** A decision about advice as a row: its title and what it does, in a line. */
function editSaid(d: DreamDecision, done: boolean): { title: string; line: string } {
  const x = d.detail;
  if (d.kind === "task") {
    const n = x?.items?.length ?? 0;
    return {
      title: noteName(x?.key) || clip(d.summary),
      line: n ? `${done ? "Took out" : "Take out"} ${plural(n, "step")}` : clip(d.summary, 90),
    };
  }
  const texts = x?.texts ?? [];
  const title = clip(x?.text || texts[0] || d.summary, 90);
  const line =
    x?.change === "merge"
      ? `${done ? "Merged" : "Merges"} ${plural(texts.length || 2, "note")} into one`
      : x?.change === "rewrite"
        ? done
          ? "Rewrote a note"
          : "Rewrites a note"
        : done
          ? "Ended an older note"
          : "Ends an older note";
  return { title, line };
}

/* ---------- the page ---------- */

type Open =
  | { t: "skill"; key: string }
  | { t: "edit"; d: DreamDecision }
  | { t: "disputed"; x: Disputed }
  | { t: "note"; l: Lesson };

type SectionId = "skills" | "edits" | "disputed" | "notes" | "applied";

export function ToDecide({
  sel,
  me,
  admin,
  everyone,
  data,
  onEveryone,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  admin: boolean;
  everyone: boolean;
  data: Decide;
  /** Shows everyone's (an admin's, from an empty Mine). */
  onEveryone: () => void;
  onFocus: (f: Focus) => void;
}) {
  const [open, setOpen] = useState<Open | null>(null);
  const [shut, setShut] = useState<Record<SectionId, boolean>>({
    skills: true,
    edits: true,
    disputed: true,
    notes: true,
    applied: true,
  });
  const toggle = (id: SectionId) => setShut((s) => ({ ...s, [id]: !s[id] }));
  const jump = (id: SectionId) => {
    setShut((s) => ({ ...s, [id]: false }));
    setTimeout(() => document.getElementById(`dc-${id}`)?.scrollIntoView({ behavior: "smooth", block: "start" }), 50);
  };
  const { skills, edits, applied, disputed, notes } = data;
  const nSkills = skills.data?.total ?? 0;
  const nEdits = edits.data?.total ?? 0;
  const nDisputed = disputed.data?.length ?? 0;
  const nNotes = notes.data?.length ?? 0;
  const first = [skills, edits, disputed, notes].some((r) => r.data === undefined && !r.error);
  const allDone = !first && nSkills + nEdits + nDisputed + nNotes === 0;
  const closed = (decided: boolean) => {
    setOpen(null);
    if (decided) data.reload();
  };
  const empty = (none: string) =>
    admin && !everyone ? `${none} Everyone's may have more.` : none;

  return (
    <div className="dc">
      {allDone ? (
        <section className="dc-card dc-done" aria-label="All done">
          <span className="dc-done-mark" aria-hidden>
            <Icon name="check" size={20} />
          </span>
          <h2>All done</h2>
          <p>
            {admin && !everyone
              ? "Nothing is waiting on you. New skill revisions and advice land here as the learning model and the dream propose them, so check back in a while."
              : "Nothing is waiting for review. New skill revisions and advice land here as the learning model and the dream propose them, so check back in a while."}
          </p>
          {admin && !everyone && (
            <button type="button" className="btn" onClick={onEveryone}>
              See everyone’s
            </button>
          )}
        </section>
      ) : (
        <section className="dc-tiles" aria-label="What is waiting">
          {admin && (
            <Tile n={skills.data ? nSkills : undefined} label="Skill revisions" sub="repo skills; approving opens a pull request" onClick={() => jump("skills")} />
          )}
          <Tile n={edits.data ? nEdits : undefined} label="Advice edits" sub="cuts and merges the dream proposes" onClick={() => jump("edits")} />
          {admin && (
            <Tile n={disputed.data ? nDisputed : undefined} label="Disputed advice" sub="someone said it didn’t help, and why" onClick={() => jump("disputed")} />
          )}
          {admin && (
            <Tile n={notes.data ? nNotes : undefined} label="Advice to ratify" sub="served to everyone, not yet approved" onClick={() => jump("notes")} />
          )}
        </section>
      )}

      {!allDone && admin && (
        <Section
          id="skills"
          icon="skill"
          title="Skill revisions"
          count={plural(nSkills, "revision")}
          sum="The learning model proposes changes to skills from how the sessions that used them went. Approving a repository's opens a pull request in the repo."
          shut={shut.skills}
          onToggle={() => toggle("skills")}
          cols={["Skill", "Owner", "Source", "Proposed"]}
          read={skills}
          empty={empty("No skill revision waits.")}
          rows={(skills.data?.skills ?? []).map((x) => (
            <SkillRow key={x.key} x={x} me={me} onOpen={() => setOpen({ t: "skill", key: x.key })} />
          ))}
          more={nSkills > (skills.data?.skills.length ?? 0) && (
            <button type="button" className="link" onClick={() => onFocus({ kind: "skill-proposals" })}>
              {plural(nSkills - (skills.data?.skills.length ?? 0), "more revision")} on the Skills page
            </button>
          )}
        />
      )}

      {!allDone && (
        <Section
          id="edits"
          icon="edit"
          title="Advice edits"
          count={plural(nEdits, "change")}
          sum="The dream proposes cutting steps that clash with a team rule, and merging notes that repeat. Nothing changes until someone applies them."
          shut={shut.edits}
          onToggle={() => toggle("edits")}
          cols={["Edit", "Owner", "Source", "Proposed"]}
          read={edits}
          empty={empty("No advice edit waits.")}
          rows={(edits.data?.ds ?? []).map((d) => (
            <EditRow key={d.id} d={d} me={me} mine={data.view === "mine"} done={false} onOpen={() => setOpen({ t: "edit", d })} />
          ))}
          more={nEdits > (edits.data?.ds.length ?? 0) && (
            <span className="muted">Showing the newest {plural(edits.data?.ds.length ?? 0, "edit")} of {nEdits.toLocaleString()}.</span>
          )}
        />
      )}

      {!allDone && admin && (
        <Section
          id="disputed"
          icon="notes"
          title="Disputed advice"
          count={plural(nDisputed, "note")}
          sum="People said these team notes didn’t help them, and why. Each is hidden from them alone; everyone else is still served it. Keep a note as it is, edit it, or hold it to stop serving it."
          shut={shut.disputed}
          onToggle={() => toggle("disputed")}
          cols={["Advice note", "Owner", "Source", "Last said"]}
          read={disputed}
          empty="No team note is disputed."
          rows={(disputed.data ?? []).map((x) => (
            <DisputedRow key={x.key} x={x} onOpen={() => setOpen({ t: "disputed", x })} />
          ))}
        />
      )}

      {!allDone && admin && (
        <Section
          id="notes"
          icon="notes"
          title="Advice to ratify"
          count={plural(nNotes, "note")}
          sum="Team notes are served to everyone, but no person has approved them yet. Ratify to stand behind one, or hold it to stop serving it."
          shut={shut.notes}
          onToggle={() => toggle("notes")}
          cols={["Advice note", "Owner", "Source", "Last rewritten"]}
          read={notes}
          empty="No team note waits to be ratified."
          rows={(notes.data ?? []).map((l) => (
            <NoteRow key={l.key} l={l} onOpen={() => setOpen({ t: "note", l })} />
          ))}
        />
      )}

      {(!allDone || (applied.data?.ds.length ?? 0) > 0) && (
        <Section
          id="applied"
          icon="check"
          title="Applied on its own"
          count={plural(applied.data?.total ?? 0, "change")}
          sum="Advice edits the dream applied in the last 7 days, with no approval needed. Open one to undo it; after 7 days it leaves this list."
          shut={shut.applied}
          onToggle={() => toggle("applied")}
          cols={["Edit", "Owner", "Source", "Applied"]}
          read={applied}
          empty="Nothing applied on its own this week."
          rows={(applied.data?.ds ?? []).map((d) => (
            <EditRow key={d.id} d={d} me={me} mine={data.view === "mine"} done onOpen={() => setOpen({ t: "edit", d })} />
          ))}
        />
      )}

      {open?.t === "skill" && (
        <SkillRevisionModal
          sel={sel}
          skill={open.key}
          onClose={closed}
          onTrace={(id) => onFocus({ kind: "conversation", id })}
        />
      )}
      {open?.t === "edit" && <EditModal sel={sel} d={open.d} me={me} mine={data.view === "mine"} onClose={closed} />}
      {open?.t === "disputed" && <DisputedModal sel={sel} x={open.x} onClose={closed} />}
      {open?.t === "note" && <NoteModal sel={sel} l={open.l} onClose={closed} />}
    </div>
  );
}

function Tile({ n, label, sub, onClick }: { n?: number; label: string; sub: string; onClick: () => void }) {
  return (
    <button type="button" className="dc-tile" onClick={onClick}>
      <span className="dc-tile-n">{n === undefined ? "–" : n.toLocaleString()}</span>
      <span className="dc-tile-label">{label}</span>
      <span className="dc-tile-sub">{sub}</span>
    </button>
  );
}

/** One list, folded to what it is for until opened. */
function Section({
  id,
  icon,
  title,
  count,
  sum,
  shut,
  onToggle,
  cols,
  read,
  empty,
  rows,
  more,
}: {
  id: SectionId;
  icon: string;
  title: string;
  count: string;
  sum: string;
  shut: boolean;
  onToggle: () => void;
  cols: [string, string, string, string];
  read: Read<unknown>;
  empty: string;
  rows: React.ReactNode[];
  more?: React.ReactNode;
}) {
  const body = `dc-${id}-body`;
  return (
    <section id={`dc-${id}`} className="dc-card" aria-labelledby={`dc-${id}-h`}>
      <h2 id={`dc-${id}-h`} className={`dc-head${shut ? "" : " is-open"}`}>
        <button type="button" aria-expanded={!shut} aria-controls={body} onClick={onToggle}>
          <Icon name={icon} size={17} />
          <span className="dc-head-title">{title}</span>
          <span className="dc-head-n">{read.data === undefined ? (read.error ? "Couldn’t read" : "") : rows.length ? count : "All done"}</span>
          <span className={`dc-chev${shut ? " is-shut" : ""}`} aria-hidden>
            <Icon name="down" size={15} />
          </span>
        </button>
      </h2>
      {shut ? (
        <p className="dc-sum" onClick={onToggle}>
          {read.data !== undefined && !rows.length ? empty : sum}
        </p>
      ) : (
        <div id={body}>
          {read.error && read.data === undefined ? (
            <div className="dc-pad">
              <ErrorState message={read.error} onRetry={read.reload} />
            </div>
          ) : read.data === undefined ? (
            <div className="dc-pad">
              <Skeleton rows={3} title={false} />
            </div>
          ) : rows.length === 0 ? (
            <p className="dc-empty">
              <Icon name="check" size={12} /> {empty}
            </p>
          ) : (
            <>
              <div className="dc-cols" aria-hidden>
                <span>{cols[0]}</span>
                <span className="dc-c-owner">{cols[1]}</span>
                <span className="dc-c-src">{cols[2]}</span>
                <span className="dc-c-date">{cols[3]}</span>
              </div>
              {rows}
              {more && <div className="dc-more">{more}</div>}
            </>
          )}
        </div>
      )}
    </section>
  );
}

/** A row: the whole of it opens its review. */
function Row({
  label,
  title,
  line,
  owner,
  source,
  date,
  dateTitle,
  onOpen,
}: {
  label: string;
  title: string;
  line: string;
  owner: string;
  source: React.ReactNode;
  date: string;
  dateTitle?: string;
  onOpen: () => void;
}) {
  return (
    <button type="button" className="dc-row" aria-label={label} onClick={onOpen}>
      <span className="dc-main">
        <span className="dc-title">{title}</span>
        <span className="dc-line">{line}</span>
      </span>
      <span className="dc-c-owner dc-owner">
        <span className="dc-ini" aria-hidden>
          {owner === "Admins" ? "AD" : owner === "You" ? "YO" : owner.slice(0, 2).toUpperCase()}
        </span>
        <span className="dc-owner-name">{owner}</span>
      </span>
      <span className="dc-c-src">
        <span className="dc-src">{source}</span>
      </span>
      <span className="dc-c-date dc-date" title={dateTitle}>
        {date}
      </span>
    </button>
  );
}

function SkillRow({ x, me, onOpen }: { x: SkillWaiting; me?: string; onOpen: () => void }) {
  const n = x.proposal?.changes ?? 0;
  const owner = x.owner ? (me && x.owner.toLowerCase() === me.toLowerCase() ? "You" : personLabel(x.owner)) : "Admins";
  const at = x.proposal?.proposed_at;
  return (
    <Row
      label={`Review ${x.name}`}
      title={x.name}
      line={n ? `${plural(n, "change")} proposed` : "A revision proposed"}
      owner={owner}
      source={
        x.origin === "repo" ? (
          <>
            <Icon name="branch" size={12} /> {(x.repo ?? "Repository").split("/").pop()}
          </>
        ) : x.origin === "imported" ? (
          <>
            <Icon name="upload" size={12} /> Imported
          </>
        ) : (
          "Compiled"
        )
      }
      date={day(at)}
      dateTitle={at ? when(at) : undefined}
      onOpen={onOpen}
    />
  );
}

function EditRow({
  d,
  me,
  mine,
  done,
  onOpen,
}: {
  d: DreamDecision;
  me?: string;
  mine: boolean;
  done: boolean;
  onOpen: () => void;
}) {
  const { title, line } = editSaid(d, done);
  const at = done ? (d.reviewed?.at ?? d.at) : d.at;
  return (
    <Row
      label={`Review ${title}`}
      title={title}
      line={line}
      owner={d.kind === "own" ? personOf(d, me, mine) : "Admins"}
      source={d.kind === "own" ? "Personal notes" : "Team advice"}
      date={day(at)}
      dateTitle={when(at)}
      onOpen={onOpen}
    />
  );
}

/** What one of its readers said of a disputed note: the reason they picked, and what they added. */
const objection = (r: Disputed["reasons"][number]) => {
  const said = REASONS.find((x) => x.id === r.because)?.said;
  return said && r.reason ? `${said}: ${r.reason}` : (said ?? r.reason ?? "");
};

function DisputedRow({ x, onOpen }: { x: Disputed; onOpen: () => void }) {
  const title = noteName(x.key) || x.key;
  return (
    <Row
      label={`Review ${title}`}
      title={title}
      line={`${plural(x.count, "person", "people")} · ${clip(objection(x.reasons[0] ?? {}), 90)}`}
      owner="Admins"
      source="Team advice"
      date={day(x.at)}
      dateTitle={when(x.at)}
      onOpen={onOpen}
    />
  );
}

function NoteRow({ l, onOpen }: { l: Lesson; onOpen: () => void }) {
  const s = l.served_in;
  const at = l.wrote?.at ?? l.learned_at;
  return (
    <Row
      label={`Review ${l.title}`}
      title={l.title}
      line={`${s.good.toLocaleString()} of ${plural(s.sessions, "session")} succeeded`}
      owner="Admins"
      source="Team advice"
      date={day(at)}
      dateTitle={when(at)}
      onOpen={onOpen}
    />
  );
}

/* ---------- the reviews ---------- */

/** A decision about advice, over the page: what it takes out or merges and why, and Apply, Dismiss or Undo. */
function EditModal({
  sel,
  d: given,
  me,
  mine,
  onClose,
}: {
  sel: Selection;
  d: DreamDecision;
  me?: string;
  mine: boolean;
  onClose: (decided: boolean) => void;
}) {
  const [d, setD] = useState(given);
  const [busy, setBusy] = useState<"apply" | "dismiss" | "undo" | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();
  const decided = d.status !== given.status;
  const act = (what: "apply" | "dismiss" | "undo") => {
    setBusy(what);
    setErr(null);
    const run = what === "apply" ? review.applyDream : what === "dismiss" ? review.dismissDream : review.undoDream;
    run(sel, d.id).then(
      (r) => {
        setD((was) => ({ ...was, ...r }));
        setBusy(null);
      },
      (e: unknown) => {
        setErr(e instanceof Error ? e.message : String(e));
        setBusy(null);
      },
    );
  };
  const x = d.detail;
  const waiting = d.status === "waiting";
  const { title } = editSaid(d, !waiting);
  const merge = d.kind === "own";
  const kicker = merge
    ? x?.change === "merge"
      ? `Merge ${plural(x.texts?.length ?? 2, "note")}`
      : x?.change === "rewrite"
        ? "Rewrite a note"
        : "End an older note"
    : "Advice edit · team advice";
  const status = waiting
    ? null
    : d.status === "applied"
      ? !decided && (d.reviewed?.auto || !d.reviewed)
        ? "Applied on its own"
        : "Applied"
      : d.status === "dismissed"
        ? "Dismissed"
        : d.status === "undone"
          ? "Undone"
          : "Let go";
  const note = d.kind === "task" && x?.key ? `#/learned/${encodeURIComponent(x.key)}` : null;
  return (
    <Modal
      title={
        <>
          <span className="rs-kicker">{kicker}</span>
          {title}
          {status && (
            <>
              {" "}
              <span className="rs-badge is-keep">{status}</span>
            </>
          )}
        </>
      }
      sub={
        <>
          {d.kind === "own" ? `${personOf(d, me, mine) === "You" ? "Your" : `${personOf(d, me, mine)}’s`} notes` : "Team advice"} ·{" "}
          {waiting ? "Proposed" : "Decided"} {when(d.at)}
          {d.reviewed && !waiting && ` · ${d.reviewed.auto ? "applied on its own" : `by ${personLabel(d.reviewed.by)}`} ${ago(d.reviewed.at)}`}
        </>
      }
      onClose={() => onClose(decided)}
      actions={
        note && (
          <a className="btn" href={note} target="_blank" rel="noreferrer">
            View advice <Icon name="external" size={13} />
          </a>
        )
      }
      footer={
        <>
          <span className={`${err ? "rs-error" : "muted"} rs-small rs-grow`} role={err ? "alert" : undefined}>
            {err ??
              (waiting
                ? "Nothing changes until you apply it. Dismissed, the dream won't suggest it again."
                : d.can_undo
                  ? "Undo puts the advice back as it was, and the dream won't make this change again."
                  : "")}
          </span>
          {writes && waiting && d.can_dismiss && (
            <button type="button" className="btn" disabled={!!busy} onClick={() => act("dismiss")}>
              {busy === "dismiss" ? "Dismissing…" : "Keep as is"}
            </button>
          )}
          {writes && waiting && d.can_apply && (
            <button type="button" className="btn btn-primary" disabled={!!busy} onClick={() => act("apply")}>
              <Icon name="check" size={13} /> {busy === "apply" ? "Applying…" : "Accept changes"}
            </button>
          )}
          {writes && !waiting && d.can_undo && (
            <button type="button" className="btn" disabled={!!busy} onClick={() => act("undo")}>
              <Icon name="history" size={13} /> {busy === "undo" ? "Undoing…" : "Undo"}
            </button>
          )}
        </>
      }
    >
      {d.why && <p className="rs-review-summary">{d.why}</p>}
      {d.kind === "task" && x?.items?.length ? (
        <div className="dc-blocks">
          {x.items.map((it, i) => (
            <div key={i} className="dc-pair">
              <div className="dc-block is-cut">
                <span className="dc-block-label">{waiting ? "Take this step out" : "Taken out"}</span>
                <span className="dc-block-text">{it.text}</span>
              </div>
              {it.with && (
                <div className="dc-block">
                  <span className="dc-block-label">
                    {it.kind === "rule"
                      ? "Because this team rule says otherwise"
                      : it.kind === "clash"
                        ? "Because it clashes with"
                        : "Because the note already says"}
                  </span>
                  <span className="dc-block-text">{it.with}</span>
                </div>
              )}
            </div>
          ))}
        </div>
      ) : merge && x && (x.texts?.length || x.text) ? (
        <div className="dc-merge">
          <div className="dc-merge-from">
            <span className="dc-block-label">
              {x.change === "merge" ? `${personOf(d, me, mine) === "You" ? "Your" : "The"} ${plural(x.texts?.length ?? 0, "note")}` : "The note"}
            </span>
            {(x.texts ?? []).map((t, i) => (
              <div key={i} className="dc-merge-note">
                <span className="dc-merge-no">{i + 1}</span>
                <span>{t}</span>
              </div>
            ))}
          </div>
          <div className="dc-merge-arrow" aria-hidden>
            <Icon name="arrow" size={20} />
          </div>
          <div className="dc-merge-to">
            <span className="dc-block-label">{x.change === "merge" ? "Becomes one note" : x.change === "rewrite" ? "Becomes" : "Your newer note"}</span>
            <div className="dc-merge-result">{x.text || x.by_text}</div>
            {x.change === "merge" && (
              <span className="muted rs-small">The old notes stop being handed out but are kept; Undo brings them back.</span>
            )}
          </div>
        </div>
      ) : (
        <p>{d.summary}</p>
      )}
    </Modal>
  );
}

/** A disputed team note, over the page: what people said, the note as served, and Keep, Edit or Hold. */
function DisputedModal({ sel, x, onClose }: { sel: Selection; x: Disputed; onClose: (decided: boolean) => void }) {
  const whole = useRead(
    () =>
      call<Lessons>(sel, "lessons", { key: x.key, limit: 1 }).then(
        (r) => r.lessons.find((l) => l.key === x.key && !l.owner) ?? null,
      ),
    [sel.org, sel.team, x.key],
  );
  const [busy, setBusy] = useState<"keep" | "hold" | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();
  const act = (what: "keep" | "hold") => {
    setBusy(what);
    setErr(null);
    call(
      { org: sel.org, team: sel.team },
      "admin",
      what === "keep" ? { op: "keep_advice", keys: [x.key] } : { op: "hold_advice", keys: [x.key], hold: true },
    ).then(
      () => {
        setDone(what === "keep" ? "Kept: still hidden from those who voted against it" : "Held: no longer served to the team");
        setBusy(null);
      },
      (e: unknown) => {
        setErr(e instanceof Error ? e.message : String(e));
        setBusy(null);
      },
    );
  };
  const l = whole.data;
  const s = l?.served_in;
  return (
    <Modal
      title={
        <>
          <span className="rs-kicker">Disputed advice</span>
          {l?.title || noteName(x.key)}
          {done && (
            <>
              {" "}
              <span className="rs-badge is-keep">{done.split(":")[0]}</span>
            </>
          )}
        </>
      }
      sub={<>Team advice · {plural(x.count, "person", "people")} said it didn’t help them</>}
      // An edit is made on the note's own page: closing this reads the list again, in case there was one.
      onClose={() => onClose(true)}
      footer={
        <>
          <span className={`${err ? "rs-error" : "muted"} rs-small rs-grow`} role={err ? "alert" : undefined}>
            {err ?? done ?? "Hold stops serving it to everyone."}
          </span>
          {writes && !done && (
            <>
              <button type="button" className="btn" disabled={!!busy} onClick={() => act("hold")}>
                {busy === "hold" ? "Holding…" : "Hold from everyone"}
              </button>
              <a className="btn" href={`#/learned/${encodeURIComponent(x.key)}`} target="_blank" rel="noreferrer">
                Edit <Icon name="external" size={13} />
              </a>
              <button type="button" className="btn btn-primary" disabled={!!busy} onClick={() => act("keep")}>
                <Icon name="check" size={13} /> {busy === "keep" ? "Keeping…" : "Keep as is"}
              </button>
            </>
          )}
        </>
      }
    >
      {s && s.sessions > 0 && (
        <div className="dc-stats">
          <div>
            <span className="dc-stat-n">
              {s.good.toLocaleString()} of {s.sessions.toLocaleString()}
            </span>
            <span className="dc-stat-l">sessions it was served in succeeded</span>
          </div>
        </div>
      )}
      <div className="dc-why">
        <span className="dc-block-label">What they said</span>
        {x.reasons.map((r, i) => (
          <span key={i}>{objection(r)}</span>
        ))}
      </div>
      <div className="rs-tabs">
        <span className="rs-tab is-on">The note</span>
      </div>
      {whole.error && !l ? (
        <p className="rs-error">{whole.error}</p>
      ) : l?.lesson ? (
        <div className="dc-note">
          <Overview l={l} />
        </div>
      ) : l === undefined ? (
        <Skeleton rows={4} title={false} />
      ) : (
        <p className="muted">Its text isn't readable here.</p>
      )}
    </Modal>
  );
}

/** A team note to ratify, over the page: how the sessions it was served in went, the note as served, and Ratify or
 * Hold. */
function NoteModal({ sel, l, onClose }: { sel: Selection; l: Lesson; onClose: (decided: boolean) => void }) {
  const key = JSON.stringify([sel.org, sel.team, l.key]);
  const whole = useRead(
    () =>
      call<Lessons>(sel, "lessons", { key: l.key, limit: 12, as_usage: true, days: NOTE_DAYS }).then(
        (r) => r.lessons.find((x) => x.key === l.key && !x.owner) ?? null,
      ),
    [key],
  );
  const [busy, setBusy] = useState<"ratify" | "hold" | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();
  const act = (what: "ratify" | "hold") => {
    setBusy(what);
    setErr(null);
    call<{ queued?: string }>(
      { org: sel.org, team: sel.team },
      "admin",
      what === "ratify"
        ? { op: "ratify_advice", keys: [l.key], ratify: true }
        : { op: "hold_advice", keys: [l.key], hold: true },
    ).then(
      () => {
        setDone(what === "ratify" ? "Ratified for the team" : "Held: no longer served to the team");
        setBusy(null);
      },
      (e: unknown) => {
        setErr(e instanceof Error ? e.message : String(e));
        setBusy(null);
      },
    );
  };
  const s = l.served_in;
  const e = l.evidence;
  const people = l.learned_from.people;
  const text = whole.data?.lesson;
  return (
    <Modal
      title={
        <>
          <span className="rs-kicker">Advice to ratify</span>
          {l.title}
          {done && (
            <>
              {" "}
              <span className="rs-badge is-keep">{done.split(":")[0]}</span>
            </>
          )}
        </>
      }
      sub={<>Team advice · last rewritten {when(l.wrote?.at ?? l.learned_at)}</>}
      onClose={() => onClose(!!done)}
      actions={
        <a className="btn" href={`#/learned/${encodeURIComponent(l.key)}`} target="_blank" rel="noreferrer">
          View advice <Icon name="external" size={13} />
        </a>
      }
      footer={
        <>
          <span className={`${err ? "rs-error" : "muted"} rs-small rs-grow`} role={err ? "alert" : undefined}>
            {err ?? done ?? "Hold stops serving it to everyone."}
          </span>
          {writes && !done && (
            <>
              <button type="button" className="btn" disabled={!!busy} onClick={() => act("hold")}>
                {busy === "hold" ? "Holding…" : "Hold from everyone"}
              </button>
              <button type="button" className="btn btn-primary" disabled={!!busy} onClick={() => act("ratify")}>
                <Icon name="check" size={13} /> {busy === "ratify" ? "Ratifying…" : "Ratify"}
              </button>
            </>
          )}
        </>
      }
    >
      <div className="dc-stats">
        <div>
          <span className="dc-stat-n">
            {s.good.toLocaleString()} of {s.sessions.toLocaleString()}
          </span>
          <span className="dc-stat-l">sessions it was served in succeeded</span>
        </div>
        <div>
          <span className="dc-stat-n">
            {s.helped.toLocaleString()} of {s.sessions.toLocaleString()}
          </span>
          <span className="dc-stat-l">said it helped</span>
        </div>
        <div>
          <span className="dc-stat-n">{people.toLocaleString()}</span>
          <span className="dc-stat-l">{people === 1 ? "person" : "people"} it was learned from</span>
        </div>
        {e && e.withheld > 0 && (
          <div>
            <span className="dc-stat-n">
              {e.withheld_succeeded.toLocaleString()} of {e.withheld.toLocaleString()}
            </span>
            <span className="dc-stat-l">succeeded where it was withheld</span>
          </div>
        )}
      </div>
      {l.needs_backing && (
        <div className="dc-why">
          <span className="dc-block-label">Why it isn’t ratified on its own</span>
          <span>It ratifies on its own once its runs back it; for now {l.needs_backing}. Ratify it now to stand behind it sooner.</span>
        </div>
      )}
      <div className="rs-tabs">
        <span className="rs-tab is-on">The note</span>
      </div>
      {whole.error && !whole.data ? (
        <p className="rs-error">{whole.error}</p>
      ) : text ? (
        <div className="dc-note">
          <Overview l={{ ...l, lesson: text }} />
        </div>
      ) : whole.data === undefined ? (
        <Skeleton rows={4} title={false} />
      ) : (
        <p className="muted">Its text isn't readable here.</p>
      )}
    </Modal>
  );
}

export type { SkillsWaiting };
