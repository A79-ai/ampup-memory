import "./advice-helps.css";
import { useEffect, useMemo, useState } from "react";
import { errorText } from "../transport";
import { call } from "../memory/api";
import { day } from "../memory/format";
import { Markdown } from "../memory/markdown";
import { useOption } from "../memory/hashOptions";
import { lessonId } from "./Learned";
import { EVERYONE, RANGES, useAdviceScope } from "./adviceScope";
import type { Selection } from "../memory/types";

// Studio's Advice page: one page answering "is this advice helping?". The list ranks every note the reader may read
// by the sessions it helped in, as the session judge read each one (`helped`: it supplied what the agent wouldn't
// have done on its own), with one line of proof; below it the notes given often that rarely help, and the rest
// folded away. A note picked (`#/advice?note=<lesson id>`) opens on how it went in every session it was given in,
// the steps that made the difference, and those sessions. Its history and edits stay on the lesson's own page
// (`#/learned/<lesson id>`). Everything is read from `/lessons`, over the window and whose notes the link names
// (adviceScope.tsx).

/** How the judge read a note in one session it was given in. */
type Verdict = "helped" | "redundant" | "not_applied" | "unjudged";

interface Served {
  id: string;
  user: string;
  question: string;
  at: number;
  applied: boolean | null;
  helped: boolean | null;
  /** The judge's sentence on what the note did there (an engine that sends it). */
  why?: string | null;
}

interface Lesson {
  key: string;
  owner: string | null;
  title: string;
  situation: string;
  category: string;
  lesson: string;
  status: string;
  ratified?: boolean;
  held?: boolean;
  served_in: {
    sessions: number;
    people: number;
    helped: number;
    /** Applied, but the agent would have done the same without it (an engine that counts it). */
    redundant?: number;
    /** Never applied: its situation wasn't the session's (an engine that counts it). */
    not_applied?: number;
    /** Of the sessions it helped, how many credited each item, by the id its text marks it with. */
    items_helped?: Record<string, number>;
    /** The newest session it helped, with the judge's sentence. */
    example?: { id: string; why: string } | null;
    trail: Served[];
    more: number;
    hidden: number;
  };
}

interface Lessons {
  reader: { user: string; everyone: boolean };
  lessons: Lesson[];
  next?: string | null;
}

const verdictOf = (s: Served): Verdict =>
  s.helped === true
    ? "helped"
    : s.applied === false
      ? "not_applied"
      : s.applied === true && s.helped === false
        ? "redundant"
        : "unjudged";

const LABEL: Record<Verdict, string> = {
  helped: "Helped",
  redundant: "Agent already did it",
  not_applied: "Didn't fit the task",
  unjudged: "Not judged yet",
};

/** A note's sessions split by verdict: the engine's counts, else counted from its trail when that lists them all. */
function split(l: Lesson): Record<Verdict, number> | null {
  const s = l.served_in;
  if (s.redundant !== undefined && s.not_applied !== undefined) {
    const known = s.helped + s.redundant + s.not_applied;
    return {
      helped: s.helped,
      redundant: s.redundant,
      not_applied: s.not_applied,
      unjudged: Math.max(0, s.sessions - known),
    };
  }
  if (s.more || s.hidden || s.trail.length !== s.sessions) return null;
  const c: Record<Verdict, number> = { helped: 0, redundant: 0, not_applied: 0, unjudged: 0 };
  for (const x of s.trail) c[verdictOf(x)]++;
  return c;
}

/** The items a note's text marks (`<!--i:<id>-->`), by id, as plain text. */
function items(text: string): Map<string, string> {
  const out = new Map<string, string>();
  for (const line of text.split("\n")) {
    const m = /<!--i:([0-9a-f]+)-->/.exec(line);
    if (!m?.[1]) continue;
    const t = line
      .replace(/<!--i:[0-9a-f]+-->/g, "")
      .replace(/^\s*(?:\d+[.)]|[-*])\s+/, "")
      .replace(/^\[[a-z-]+[^\]]*\]\s*/i, "")
      .replace(/\s*\(runs:[^)]*\)\s*\.?$/i, "")
      .trim();
    if (t) out.set(m[1], t);
  }
  return out;
}

const plural = (n: number, one: string, many = `${one}s`) =>
  `${n.toLocaleString()} ${n === 1 ? one : many}`;
const pct = (n: number, of: number) => (of ? Math.round((n / of) * 100) : 0);
const nameOf = (l: Lesson) => l.situation || l.title || l.key;

/** A note given at least this often that helped in at most `RARELY` of its sessions is one to review. */
const OFTEN = 10;
const RARELY = 0.1;
/** Helping notes shown before "Show more". */
const SHOWN = 8;

/** `c` null: only how many it helped is known (an engine before the verdict counts), the rest shown as one. */
function Bar({ helped, c, total }: { helped: number; c: Record<Verdict, number> | null; total: number }) {
  if (!c) {
    return (
      <>
        <div className="ah-bar" role="img" aria-label={`Helped ${helped} of ${total}`}>
          <span className="ah-helped" style={{ width: `${(helped / (total || 1)) * 100}%` }} />
        </div>
        <div className="ah-legend">
          <span>
            <i className="ah-helped" />
            {LABEL.helped} {helped.toLocaleString()}
          </span>
          <span>
            <i className="ah-unjudged" />
            Didn&apos;t help, or not judged yet {(total - helped).toLocaleString()}
          </span>
        </div>
      </>
    );
  }
  const order: Verdict[] = ["helped", "redundant", "not_applied", "unjudged"];
  return (
    <>
      <div className="ah-bar" role="img" aria-label={order.map((v) => `${LABEL[v]} ${c[v]}`).join(", ")}>
        {order.map((v) => (
          <span key={v} className={`ah-${v}`} style={{ width: `${(c[v] / (total || 1)) * 100}%` }} />
        ))}
      </div>
      <div className="ah-legend">
        {order.map((v) => (
          <span key={v}>
            <i className={`ah-${v}`} />
            {LABEL[v]} {c[v].toLocaleString()}
          </span>
        ))}
      </div>
    </>
  );
}

function Controls({
  scope,
  everyone,
}: {
  scope: ReturnType<typeof useAdviceScope>;
  everyone: boolean;
}) {
  return (
    <div className="ah-controls">
      {everyone && (
        <select
          aria-label="Whose own advice"
          value={scope.person === EVERYONE ? "all" : "mine"}
          onChange={(e) => scope.setPerson(e.target.value === "all" ? EVERYONE : null)}
        >
          <option value="all">Everyone&apos;s</option>
          <option value="mine">Team and yours</option>
        </select>
      )}
      <select
        aria-label="Time range"
        value={scope.range}
        onChange={(e) => scope.setRange(e.target.value as typeof scope.range)}
      >
        {RANGES.map((r) => (
          <option key={r.id} value={r.id}>
            {r.id === "all" ? "All time" : `Last ${r.label}`}
          </option>
        ))}
      </select>
    </div>
  );
}

const scoped = (days: number | null, person: string) => ({
  as_usage: true,
  ...(days ? { days } : {}),
  ...(person ? { person } : {}),
});

export function AdviceHelps({
  sel,
  admin,
  everyone = false,
  onTrace,
  onLearned,
}: {
  sel: Selection;
  admin: boolean;
  everyone?: boolean;
  onTrace: (id: string) => void;
  onLearned: (lesson: string) => void;
}) {
  const scope = useAdviceScope(admin, everyone);
  const [note, setNote] = useOption("note");
  const { days, person } = scope;
  const view = JSON.stringify([sel.org, sel.team, sel.branch, days, person]);
  const [got, setGot] = useState<{ view: string; data?: Lessons; error?: unknown } | null>(null);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    let live = true;
    (async () => {
      try {
        const ask = (after?: string) =>
          call<Lessons>(sel, "lessons", {
            page: 100,
            trail: 1,
            ...(after ? { after } : {}),
            ...scoped(days, person),
          });
        let data = await ask();
        if (!live) return;
        setGot({ view, data });
        while (live && data.next) {
          const page = await ask(data.next);
          data = { ...data, lessons: [...data.lessons, ...page.lessons], next: page.next };
          if (live) setGot({ view, data });
        }
      } catch (error) {
        if (live) setGot({ view, error });
      }
    })();
    return () => {
      live = false;
    };
  }, [view, retry]);
  const cur = got?.view === view ? got : null;
  const all = useMemo(() => cur?.data?.lessons ?? [], [cur]);
  const picked = note ? all.find((l) => lessonId(l) === note) : undefined;

  if (note) {
    return (
      <NotePage
        sel={sel}
        id={note}
        listed={picked}
        days={days}
        person={person}
        admin={admin}
        controls={<Controls scope={scope} everyone={everyone} />}
        onBack={() => setNote(null)}
        onTrace={onTrace}
        onLearned={onLearned}
      />
    );
  }
  return (
    <article className="ah">
      <header className="ah-top">
        <div>
          <h1>Advice</h1>
          <p className="ah-muted">What agents learned from past sessions, and where it changed what they did</p>
        </div>
        <Controls scope={scope} everyone={everyone} />
      </header>
      {cur?.error ? (
        <p className="ah-error" role="alert">
          {errorText(cur.error)}{" "}
          <button onClick={() => setRetry((x) => x + 1)}>Try again</button>
        </p>
      ) : !cur?.data ? (
        <p className="ah-muted">Reading advice…</p>
      ) : (
        <AdviceList lessons={all} onPick={(l) => setNote(lessonId(l))} />
      )}
    </article>
  );
}

function AdviceList({ lessons, onPick }: { lessons: Lesson[]; onPick: (l: Lesson) => void }) {
  const [more, setMore] = useState(false);
  const [rest, setRest] = useState(false);
  const served = lessons.filter((l) => l.served_in.sessions > 0);
  const given = served.reduce((n, l) => n + l.served_in.sessions, 0);
  const helped = served.reduce((n, l) => n + l.served_in.helped, 0);
  const counted = served.every((l) => l.served_in.redundant !== undefined);
  const c: Record<Verdict, number> | null = counted
    ? served.reduce(
        (a, l) => {
          const s = split(l)!;
          return {
            helped: a.helped + s.helped,
            redundant: a.redundant + s.redundant,
            not_applied: a.not_applied + s.not_applied,
            unjudged: a.unjudged + s.unjudged,
          };
        },
        { helped: 0, redundant: 0, not_applied: 0, unjudged: 0 },
      )
    : null;
  const rare = (l: Lesson) =>
    l.served_in.sessions >= OFTEN && l.served_in.helped / l.served_in.sessions <= RARELY;
  const helping = served
    .filter((l) => l.served_in.helped > 0 && !rare(l))
    .sort(
      (a, b) =>
        b.served_in.helped - a.served_in.helped ||
        b.served_in.helped / b.served_in.sessions - a.served_in.helped / a.served_in.sessions,
    );
  const rarely = served
    .filter(rare)
    .sort((a, b) => b.served_in.sessions - a.served_in.sessions);
  const listed = new Set([...helping, ...rarely]);
  const waiting = served.filter((l) => !listed.has(l));
  const never = lessons.filter((l) => l.served_in.sessions === 0);

  if (!served.length) {
    return (
      <p className="ah-muted ah-empty">
        No advice was given in this range. Advice is learned from sessions that went wrong for enough people, then
        given to agents when a similar request comes up.
      </p>
    );
  }
  return (
    <>
      <section className="ah-card">
        <p className="ah-lead">
          Advice was given {plural(given, "time")}. It changed what the agent did{" "}
          <b className="ah-good">{plural(helped, "time")}</b>
          {given ? ` (${pct(helped, given)}%)` : ""}.
        </p>
        <Bar helped={helped} c={c} total={given} />
      </section>

      <section className="ah-card">
        <h2>
          Helping <span className="ah-muted">· {plural(helping.length, "note")}</span>
        </h2>
        {helping.length === 0 && (
          <p className="ah-muted">No note has helped a session in this range yet.</p>
        )}
        <ul className="ah-rows">
          {(more ? helping : helping.slice(0, SHOWN)).map((l) => (
            <NoteRow key={lessonId(l)} l={l} onPick={onPick} />
          ))}
        </ul>
        {helping.length > SHOWN && (
          <button className="ah-link" onClick={() => setMore((m) => !m)}>
            {more ? "Show fewer" : `Show ${helping.length - SHOWN} more`}
          </button>
        )}
      </section>

      {rarely.length > 0 && (
        <section className="ah-card">
          <h2>
            Given often, rarely helps <span className="ah-muted">· review these</span>
          </h2>
          <ul className="ah-rows">
            {rarely.map((l) => (
              <NoteRow key={lessonId(l)} l={l} onPick={onPick} quiet />
            ))}
          </ul>
        </section>
      )}

      <section className="ah-card">
        <button className="ah-fold" aria-expanded={rest} onClick={() => setRest((r) => !r)}>
          <span>
            {plural(waiting.length, "more note")} given but not shown to help yet · {never.length.toLocaleString()}{" "}
            never given
          </span>
          <span aria-hidden="true">{rest ? "▴" : "▾"}</span>
        </button>
        {rest && (
          <ul className="ah-rows">
            {[...waiting, ...never].map((l) => (
              <NoteRow key={lessonId(l)} l={l} onPick={onPick} quiet />
            ))}
          </ul>
        )}
      </section>
    </>
  );
}

function NoteRow({ l, onPick, quiet }: { l: Lesson; onPick: (l: Lesson) => void; quiet?: boolean }) {
  const s = l.served_in;
  const why = s.example?.why ?? s.trail.find((x) => x.helped && x.why)?.why;
  return (
    <li>
      <button className="ah-row" onClick={() => onPick(l)}>
        <span className="ah-row-main">
          <span className="ah-title">
            {nameOf(l)}
            {l.owner && <span className="ah-muted ah-whose"> · {l.owner}&apos;s own</span>}
          </span>
          {!quiet && why && <span className="ah-why">&ldquo;{why}&rdquo;</span>}
        </span>
        <span className="ah-count">
          {s.sessions === 0 ? (
            <span className="ah-muted">never given</span>
          ) : (
            <>
              <b className={s.helped ? "ah-good" : ""}>{s.helped}</b>
              <span className="ah-muted"> of {s.sessions}</span>
            </>
          )}
        </span>
      </button>
    </li>
  );
}

function NotePage({
  sel,
  id,
  listed,
  days,
  person,
  admin,
  controls,
  onBack,
  onTrace,
  onLearned,
}: {
  sel: Selection;
  id: string;
  listed?: Lesson;
  days: number | null;
  person: string;
  admin: boolean;
  controls: React.ReactNode;
  onBack: () => void;
  onTrace: (id: string) => void;
  onLearned: (lesson: string) => void;
}) {
  const key = id.includes("@") ? id.slice(0, id.lastIndexOf("@")) : id;
  const owner = id.includes("@") ? id.slice(id.lastIndexOf("@") + 1) : null;
  const [whole, setWhole] = useState<{ id: string; l?: Lesson; error?: unknown } | null>(null);
  useEffect(() => {
    let live = true;
    call<Lessons>(sel, "lessons", { key, limit: 200, ...scoped(days, person) }).then(
      (w) =>
        live &&
        setWhole({
          id,
          // An older link names a person's own note by its key alone: the team's first, else the first person's.
          l:
            w.lessons.find((x) => x.key === key && (x.owner ?? null) === owner) ??
            (owner === null ? w.lessons.find((x) => x.key === key) : undefined),
        }),
      (error) => live && setWhole({ id, error }),
    );
    return () => {
      live = false;
    };
  }, [id, days, person]);
  const l = (whole?.id === id && whole.l) || listed;
  const [show, setShow] = useState<Verdict>("helped");
  const [text, setText] = useState(false);
  const why = useWhys(sel, admin, l, show);

  if (!l) {
    return (
      <article className="ah">
        <button className="ah-link ah-back" onClick={onBack}>
          ← Advice
        </button>
        <p className={whole?.error ? "ah-error" : "ah-muted"}>
          {whole?.error
            ? errorText(whole.error)
            : whole?.id === id
              ? "This advice isn't in the range picked, or it's not yours to read."
              : "Reading this advice…"}
        </p>
      </article>
    );
  }
  const s = l.served_in;
  const c = split(l);
  const steps = items(l.lesson);
  const credited = Object.entries(s.items_helped ?? {})
    .filter(([i]) => steps.has(i))
    .sort((a, b) => b[1] - a[1]);
  const rows = s.trail.filter((x) => verdictOf(x) === show);
  return (
    <article className="ah">
      <header className="ah-top">
        <button className="ah-link ah-back" onClick={onBack}>
          ← Advice
        </button>
        {controls}
      </header>
      <section className="ah-card">
        <div className="ah-note-head">
          <h1>
            {nameOf(l)}{" "}
            {l.ratified && <span className="ah-badge">Ratified</span>}
            {l.held && <span className="ah-badge ah-badge-quiet">Held back</span>}
            {l.owner && <span className="ah-badge ah-badge-quiet">{l.owner}&apos;s own</span>}
          </h1>
          <button className="ah-btn" onClick={() => onLearned(lessonId(l))}>
            History and edits
          </button>
        </div>
        {s.sessions === 0 ? (
          <p className="ah-lead ah-muted">Not given to any session in this range yet.</p>
        ) : (
          <>
            <p className="ah-lead">
              Helped in{" "}
              <b className="ah-good">
                {s.helped} of {s.sessions}
              </b>{" "}
              sessions it was given in, across {plural(s.people, "person", "people")}.
            </p>
            <Bar helped={s.helped} c={c} total={s.sessions} />
          </>
        )}

        {credited.length > 0 && (
          <>
            <h2>What made the difference</h2>
            <ul className="ah-rows">
              {credited.map(([i, n]) => (
                <li key={i} className="ah-row ah-static">
                  <span className="ah-row-main">{steps.get(i)}</span>
                  <span className="ah-count ah-muted">
                    {n} of {s.helped}
                  </span>
                </li>
              ))}
            </ul>
          </>
        )}

        {s.sessions > 0 && (
          <>
            <h2>Sessions</h2>
            <div className="ah-chips" role="group" aria-label="Show sessions">
              {(["helped", "redundant", "not_applied", "unjudged"] as const).map((v) => (
                <button
                  key={v}
                  aria-pressed={show === v}
                  className={show === v ? `on ah-chip-${v}` : ""}
                  onClick={() => setShow(v)}
                >
                  {LABEL[v]} {c ? c[v] : v === "helped" ? s.helped : ""}
                </button>
              ))}
            </div>
            {rows.length === 0 ? (
              <p className="ah-muted">None you can read.</p>
            ) : (
              <ul className="ah-rows">
                {rows.map((x) => {
                  const w = x.why ?? why[x.id];
                  return (
                    <li key={x.id}>
                      <button className="ah-row" onClick={() => onTrace(x.id)}>
                        <span className="ah-row-main">
                          <span className="ah-q">&ldquo;{x.question || "(no request recorded)"}&rdquo;</span>
                          {w && <span className="ah-why">{w}</span>}
                        </span>
                        <span className="ah-count ah-muted">
                          {x.user.split("@")[0]} · {day(x.at)}
                        </span>
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}
            {s.more + s.hidden > 0 && (
              <p className="ah-muted ah-small">
                {s.hidden ? `${plural(s.hidden, "session")} by others aren't listed. ` : ""}
                {s.more ? `${plural(s.more, "older session")} not shown.` : ""}
              </p>
            )}
          </>
        )}

        <button className="ah-fold" aria-expanded={text} onClick={() => setText((t) => !t)}>
          <span>
            <b>The advice</b>
            {steps.size > 0 && <span className="ah-muted"> · {plural(steps.size, "item")}</span>}
          </span>
          <span aria-hidden="true">{text ? "▴" : "▾"}</span>
        </button>
        {text && (
          <div className="ah-text">
            <Markdown text={l.lesson.replace(/ ?<!--i:[0-9a-f]+-->/g, "")} />
          </div>
        )}
      </section>
    </article>
  );
}

/**
 * The judge's sentence for sessions an older engine lists without one, read from each session (`/admin
 * {op: "conversation"}`, the org's admins only): the rows shown, at most `WHYS` of them.
 */
const WHYS = 20;
function useWhys(sel: Selection, admin: boolean, l: Lesson | undefined, show: Verdict) {
  const [whys, setWhys] = useState<Record<string, string>>({});
  useEffect(() => {
    if (!admin || !l) return;
    const want = l.served_in.trail
      .filter((x) => verdictOf(x) === show && x.why === undefined && !(x.id in whys))
      .slice(0, WHYS);
    if (!want.length) return;
    let live = true;
    Promise.all(
      want.map((x) =>
        call<{ session?: { verdicts?: { notes?: Record<string, { why?: string }> } } }>(sel, "admin", {
          op: "conversation",
          id: x.id,
        }).then(
          (c) => [x.id, c.session?.verdicts?.notes?.[l.key]?.why ?? ""] as const,
          () => [x.id, ""] as const,
        ),
      ),
    ).then((got) => live && setWhys((w) => ({ ...w, ...Object.fromEntries(got) })));
    return () => {
      live = false;
    };
  }, [l, show, admin]);
  return whys;
}
