// What the usage pages draw with (TeamUsage.tsx): a panel, a menu, the days, ranked bars, the spider chart and the
// flow from people through models to repositories.
import { createContext, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import { InfoTip } from "../memory/InfoTip";
import { count, money } from "./traceStats";
import { amount, RATE_MIN, sideOf, sum, useOf, type Book, type Filter, type Person, type Side, type Unit } from "./usageData";

export const usd = (v: number) => (v === 0 ? "$0" : money(v));
export const show = (u: Unit) => (u === "spend" ? usd : count);
export const pc = (v: number) => (v > 0 && v < 0.005 ? "<1%" : `${Math.round(v * 100)}%`);
export const pc1 = (v: number) => `${(v * 100).toFixed(1)}%`;
export const dayName = (b: Book, i: number) =>
  new Date(b.first + i * 86_400_000).toLocaleDateString("en-US", { month: "short", day: "numeric", timeZone: "UTC" });

/** The colours there are; what ranks after them is one grey "Other". */
const COLOURS = 7;
const OTHER = "var(--tu-other)";
export const colour = (i: number) => (i < COLOURS ? `var(--tu-${i + 1})` : OTHER);

export function Panel({
  title,
  tip,
  end,
  cls = "",
  id,
  children,
}: {
  title?: string;
  tip?: React.ReactNode;
  end?: React.ReactNode;
  cls?: string;
  id?: string;
  children: React.ReactNode;
}) {
  return (
    <section id={id} className={`tu-panel ${cls}`} aria-label={title}>
      {(title || end) && (
        <header className="tu-panel-h">
          <h2>
            {title}
            {tip && <InfoTip label={`About ${title}`}>{tip}</InfoTip>}
          </h2>
          {end}
        </header>
      )}
      {children}
    </section>
  );
}

export const Face = ({ p, side }: { p: Person; side?: "a" | "b" }) => (
  <span className={`tu-face${side ? ` tu-face-${side}` : ""}`} aria-hidden>
    {p.initials}
  </span>
);

/** A menu under a button: Escape or a click elsewhere closes it, and closing it from inside hands focus back to the
 * button. */
export function Menu({
  label,
  cls = "tu-btn",
  wide,
  children,
}: {
  label: React.ReactNode;
  cls?: string;
  wide?: boolean;
  children: (close: () => void) => React.ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const btn = useRef<HTMLButtonElement>(null);
  const pop = useRef<HTMLDivElement>(null);
  // Under the button's right edge, or its left one where that would run off the page.
  const [left, setLeft] = useState(false);
  useLayoutEffect(() => {
    if (!open || !btn.current || !pop.current) return setLeft(false);
    const page = btn.current.closest(".studio")?.getBoundingClientRect().left ?? 0;
    setLeft(btn.current.getBoundingClientRect().right - pop.current.offsetWidth < page);
  }, [open]);
  const close = () => {
    setOpen(false);
    btn.current?.focus();
  };
  useEffect(() => {
    if (!open) return;
    const away = (e: PointerEvent) => !ref.current?.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && close();
    document.addEventListener("pointerdown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("pointerdown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);
  return (
    <div className="tu-menu" ref={ref}>
      <button ref={btn} type="button" className={cls} aria-expanded={open} onClick={() => setOpen(!open)}>
        {label}
        <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden>
          <path d="M2 3.5l3 3 3-3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
        </svg>
      </button>
      {open && <div ref={pop} className={`tu-pop${wide ? " tu-wide" : ""}${left ? " tu-from-left" : ""}`}>{children(close)}</div>}
    </div>
  );
}
export const Choice = ({ on, go, children }: { on?: boolean; go: () => void; children: React.ReactNode }) => (
  <button type="button" className="tu-choice" aria-pressed={!!on} onClick={go}>
    {children}
    {on && (
      <span className="tu-tick" aria-hidden>
        ✓
      </span>
    )}
  </button>
);

/* ---------- The days ---------- */

/** One part of each day's stack. */
export type Series = { name: string; colour: string; days: number[] };
export type By = "model" | "repo" | "harness" | "person";

/** The days split by `by`, a part for each name that has a colour and the rest as one "Other". */
export function seriesOf(ps: Person[], by: By, f: Filter, unit: Unit, b: Book): Series[] {
  const names = by === "person" ? b.people.map((p) => p.name) : b.names[by];
  const all = names.map((name, i) => ({ name, colour: colour(i), days: new Array<number>(b.days).fill(0) }));
  for (const p of ps) for (const c of useOf(p, f)) all[by === "person" ? p.i : c[by]]!.days[c.day]! += amount(c, unit);
  const used = (s: Series) => s.days.some((v) => v > 0);
  // One name past the colours is drawn by its own name, in the grey.
  const rest = all.slice(COLOURS).filter(used);
  if (rest.length < 2) return [...all.slice(0, COLOURS).filter(used), ...rest];
  const other = { name: `${rest.length} others`, colour: OTHER, days: all[0]!.days.map((_, k) => sum(rest, (s) => s.days[k]!)) };
  return [...all.slice(0, COLOURS).filter(used), other];
}

/**
 * Days, each a stack. A day is read by hovering it, tapping it, or moving to it with the arrow keys (the days are one
 * tab stop); its detail lists every part, the smallest folded into "Other". `cap` is the least the scale reaches, so
 * two charts can share one.
 */
export function DayChart({ b, series, unit, cap = 0 }: { b: Book; series: Series[]; unit: Unit; cap?: number }) {
  const n = b.days;
  const [hot, setHot] = useState<number | null>(null);
  const [cur, setCur] = useState(0);
  const [pick, setPick] = useState<string | null>(null);
  const plot = useRef<HTMLDivElement>(null);
  // A day or a legend pick kept from another period or grouping is not this chart's: it is read as none.
  const at = hot != null && hot < n ? hot : null;
  const only = series.length > 1 && series.some((s) => s.name === pick) ? pick : null;
  useEffect(() => {
    if (at == null) return;
    const away = (e: PointerEvent) => !plot.current?.contains(e.target as Node) && setHot(null);
    document.addEventListener("pointerdown", away);
    return () => document.removeEventListener("pointerdown", away);
  }, [at]);
  const drawn = series.filter((s) => only == null || s.name === only);
  const sums = Array.from({ length: n }, (_, k) => sum(drawn, (s) => s.days[k] ?? 0));
  const max = Math.max(...sums, cap);
  if (!max) return <p className="tu-none">Nothing in this view.</p>;
  const mag = 10 ** Math.floor(Math.log10(max));
  const top = [1, 1.5, 2, 3, 4, 5, 8, 10].map((k) => k * mag).find((k) => k >= max) ?? max;
  const say = show(unit);
  const parts =
    at == null || series.length < 2
      ? []
      : drawn.map((s) => ({ ...s, v: s.days[at]! })).filter((x) => x.v > 0).sort((x, y) => y.v - x.v);
  const listed = parts.length > 6 ? parts.slice(0, 5) : parts;
  const rest = sum(parts.slice(listed.length), (x) => x.v);
  const move = (e: React.KeyboardEvent<HTMLButtonElement>, k: number) => {
    const to = { ArrowLeft: k - 1, ArrowRight: k + 1, Home: 0, End: n - 1 }[e.key] ?? -1;
    if (to < 0 || to >= n) return;
    e.preventDefault();
    (e.currentTarget.parentElement?.children[to] as HTMLElement | undefined)?.focus();
  };
  const left = at != null && at > n / 2;
  return (
    <div className="tu-days">
      <div className="tu-plot" ref={plot} onPointerLeave={(e) => e.pointerType === "mouse" && setHot(null)}>
        {[1, 0.5].map((g) => (
          <span key={g} className="tu-grid-line" style={{ bottom: `${g * 100}%` }}>
            <i>{say(top * g)}</i>
          </span>
        ))}
        <div className="tu-cols" role="group" aria-label="Days. The arrow keys move between them.">
          {sums.map((v, k) => (
            <button
              key={k}
              type="button"
              tabIndex={k === Math.min(cur, n - 1) ? 0 : -1}
              className={`tu-col${at === k ? " tu-on" : ""}`}
              aria-label={`${dayName(b, k)}: ${say(v)}`}
              onPointerEnter={(e) => e.pointerType === "mouse" && setHot(k)}
              onClick={() => setHot(k)}
              onFocus={() => {
                setHot(k);
                setCur(k);
              }}
              onBlur={() => setHot(null)}
              onKeyDown={(e) => move(e, k)}
            >
              <span className="tu-stack" style={{ height: `${(100 * v) / top}%` }}>
                {drawn.map(
                  (s) => s.days[k]! / top > 0.002 && <i key={s.name} style={{ flexGrow: s.days[k]! / top, background: s.colour }} />,
                )}
              </span>
            </button>
          ))}
        </div>
        {at != null && (
          <div
            className={`tu-tip ${left ? "tu-tip-l" : "tu-tip-r"}`}
            style={left ? { right: `calc(${100 - (100 * at) / n}% + 8px)` } : { left: `calc(${(100 * (at + 1)) / n}% + 8px)` }}
          >
            <b>{dayName(b, at)}</b>
            <span className="tu-tip-t">{say(sums[at]!)}</span>
            {listed.map((x) => (
              <span key={x.name} className="tu-tip-row">
                <i style={{ background: x.colour }} />
                {x.name}
                <em>{say(x.v)}</em>
              </span>
            ))}
            {rest > 0 && (
              <span className="tu-tip-row">
                <i style={{ background: OTHER }} />
                Other
                <em>{say(rest)}</em>
              </span>
            )}
          </div>
        )}
      </div>
      <div className="tu-x">
        <span>{dayName(b, 0)}</span>
        <span>{dayName(b, Math.floor(n / 2))}</span>
        <span>{dayName(b, n - 1)}</span>
      </div>
      {series.length > 1 && (
        <div className="tu-key">
          {series.map((s) => (
            <button
              key={s.name}
              type="button"
              title={only === s.name ? "Show all" : `Show only ${s.name}`}
              aria-pressed={only === s.name}
              className={only != null && only !== s.name ? "tu-off" : ""}
              onClick={() => setPick(only === s.name ? null : s.name)}
            >
              <i style={{ background: s.colour }} />
              {s.name}
              <em>{say(sum(s.days, (v) => v))}</em>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

/* ---------- Ranked bars ---------- */

/** `w` is the person compared with; null where their figure isn't known. */
export type Bar = { name: string; v: number | null; w?: number | null; colour?: string; title?: string };
/** Ranked bars, two people's side by side when there is one to compare with. */
export function Ranked({ rows, say, two, most = 6 }: { rows: Bar[]; say: (v: number) => string; two?: boolean; most?: number }) {
  const of = (r: Bar) => (r.v ?? 0) + (r.w ?? 0);
  const xs = rows.filter((r) => of(r) > 0).sort((p, q) => of(q) - of(p));
  if (!xs.length) return <p className="tu-none">Nothing in this view.</p>;
  const top = Math.max(...xs.flatMap((r) => [r.v ?? 0, r.w ?? 0]));
  const bar = (v: number | null | undefined, background: string) => (
    <i style={{ width: `${(100 * (v ?? 0)) / top}%`, minWidth: v ? 2 : 0, background }} />
  );
  const told = (v: number | null | undefined) => (v == null ? "—" : say(v));
  return (
    <ul className="tu-ranked">
      {xs.slice(0, most).map((r) => (
        <li key={r.name} title={r.title}>
          <span className="tu-ranked-n">{r.name}</span>
          <span className="tu-ranked-v">
            {told(r.v)}
            {two && <em>{told(r.w)}</em>}
          </span>
          <span className="tu-ranked-bar">
            {bar(r.v, two ? "var(--tu-a)" : (r.colour ?? "var(--ink-2)"))}
            {two && bar(r.w, "var(--tu-b)")}
          </span>
        </li>
      ))}
      {xs.length > most && <li className="tu-more">and {xs.length - most} more</li>}
    </ul>
  );
}

/* ---------- The spider chart ---------- */

export type Axis = {
  id: "well" | "kept" | "green" | "rounds" | "perPr" | "errors" | "stepped" | "again";
  name: string;
  say: (v: number) => string;
  /** The figure at the centre, and at the rim. */
  lo: number;
  hi: number;
};
/** Every axis reads outward as better, on fixed scales, so a shape never moves because a teammate did. */
export const ALL_AXES: Axis[] = [
  { id: "well", name: "Goes well", say: pc, lo: 0.4, hi: 1 },
  { id: "kept", name: "Work that lands", say: pc, lo: 0.3, hi: 1 },
  { id: "green", name: "Right first time", say: pc, lo: 0.2, hi: 1 },
  { id: "rounds", name: "Easy to review", say: (v) => `${v.toFixed(1)} rounds`, lo: 3.2, hi: 0 },
  { id: "perPr", name: "Good value", say: (v) => `${usd(v)} a PR`, lo: 230, hi: 10 },
  { id: "errors", name: "Clean runs", say: (v) => `${pc1(v)} fail`, lo: 0.115, hi: 0 },
  { id: "stepped", name: "Runs unaided", say: (v) => `${v.toFixed(2)} fixes`, lo: 4, hi: 0 },
  { id: "again", name: "Remembers", say: (v) => `${pc(v)} repeated`, lo: 0.25, hi: 0 },
];
export const n0 = (v: number) => Math.round(v).toLocaleString();
/** What each figure means, how it is worked out, and what it counts ("31 of 32 sessions"). */
export const HOW: Record<Axis["id"], { what: string; how: string; of: (n: number, all: number) => string }> = {
  well: {
    what: "How often a session's work went well.",
    how: "Sessions that went well, out of those with an outcome. Its pull requests decide: merged is good, undone later is bad. With none, the person's rating decides, then whether they accepted at least as many of its requests as they corrected.",
    of: (n, all) => `${n0(n)} of ${n0(all)} sessions`,
  },
  kept: {
    what: "How much finished work was merged and stayed.",
    how: "Pull requests merged and not undone, out of those merged or closed. One that was reverted, or that broke something a later one fixed, counts as undone. Open ones are left out.",
    of: (n, all) => `${n0(n)} of ${n0(all)} PRs`,
  },
  green: {
    what: "How often a change passed its checks the first time.",
    how: "Merged pull requests whose CI passed on the first push, out of those GitHub reported CI for.",
    of: (n, all) => `${n0(n)} of ${n0(all)} PRs`,
  },
  rounds: {
    what: "How much back and forth a pull request took.",
    how: "Reviews by people that asked for changes, divided by the merged pull requests GitHub reported reviews for.",
    of: (n, all) => `${n0(n)} reviews over ${n0(all)} PRs`,
  },
  perPr: {
    what: "What the tokens behind each merged pull request would cost at public prices.",
    how: "The list price of all tokens in the period, divided by the pull requests merged. Work that led to no pull request is in it. It isn't a bill.",
    of: (n, all) => `${usd(n)} over ${n0(all)} PRs`,
  },
  errors: {
    what: "How often a tool the agent called failed, such as a command that ended in an error.",
    how: "Failed calls, out of all calls in the sessions that report failures.",
    of: (n, all) => `${n0(n)} of ${n0(all)} calls`,
  },
  stepped: {
    what: "How often the person had to step in on the agent.",
    how: "Requests they corrected, times they stopped it and messages sent while it was working, divided by the sessions that record these.",
    of: (n, all) => `${n0(n)} times over ${n0(all)} sessions`,
  },
  again: {
    what: "How often the agent looked up something it had already looked up.",
    how: "File reads and searches made with exactly the same input earlier in the same session, out of all of them.",
    of: (n, all) => `${n0(n)} of ${n0(all)} lookups`,
  },
};
/** A figure's info button: what it means, how it is worked out, and the counts behind each side's. */
export function HowTip({ id, name, sides = [], median }: { id: Axis["id"]; name: string; sides?: Side[]; median?: boolean }) {
  const { axes } = useContext(CornersOf);
  const h = HOW[id];
  const corner = axes.find((x) => x.id === id);
  const told = sides.filter((s) => s[id] != null && s.from[id]);
  return (
    <InfoTip label={`About ${name}`}>
      <span className="tu-how">
        <b>{h.what}</b>
        <span>{h.how}</span>
        {told.map((s) => (
          <span key={s.name} className="tu-how-n">
            {s.name}: {h.of(...s.from[id]!)}
          </span>
        ))}
        {median && <span>The team median is the middle one of everyone&apos;s own figures.</span>}
        {corner && <span>On the chart: {corner.name}</span>}
      </span>
    </InfoTip>
  );
}
/** The fewest sessions behind a shape. */
const SHAPE_MIN = 10;
/** The most corners a shape has. */
const CORNERS = 6;
/** The axes a team can be read on: those at least half its people with enough sessions have a figure for, and that
 * tell two of them apart. One left out says nothing of anyone: a figure most people lack makes theirs look empty,
 * and one everyone has alike makes everyone look good. One person alone is read on what they have. */
export function cornersOf(b: Book): Corners {
  const sides = b.people.map((p) => sideOf(p.name, [p], {}, b)).filter((s) => s.sessions >= RATE_MIN);
  const of = (x: Axis) => sides.flatMap((s) => s[x.id] ?? []);
  const telling = ALL_AXES.filter((x) => of(x).length > 0 && (of(x).length === 1 || of(x).some((n) => n !== of(x)[0])));
  const told = telling.filter((x) => of(x).length >= sides.length / 2);
  // Too many: how a session went is said beside the shape anyway, then what it looked up again.
  const axes = (["well", "again"] as const).reduce((xs, id) => (xs.length > CORNERS ? xs.filter((x) => x.id !== id) : xs), told);
  return { axes, telling };
}
/** The shape's axes, and every figure that tells anyone apart. */
export type Corners = { axes: Axis[]; telling: Axis[] };
export const CornersOf = createContext<Corners>({ axes: [], telling: [] });
/** Where a side is on an axis, from the centre (a sliver out, so it is seen) to the rim. */
export const along = (a: Axis, s: Side) => {
  const v = s[a.id];
  return v == null ? null : Math.max(0.06, Math.min(1, (v - a.lo) / (a.hi - a.lo)));
};
/** Why a side has no figure on an axis. */
const missing = (a: Axis, s: Side) => (a.id === "perPr" && s.noPrice ? "Cost not known" : "Too few yet");
const point = (of: number, i: number, r: number, R: number, cx: number, cy: number) => {
  const t = (Math.PI * 2 * i) / of - Math.PI / 2;
  return [cx + Math.cos(t) * r * R, cy + Math.sin(t) * r * R] as const;
};
/** A side has a shape once most of its axes have a figure: under that, an outline would say more than is known. */
export const shaped = (s: Side, axes: Axis[]) =>
  axes.length >= 3 && s.sessions >= SHAPE_MIN && axes.filter((x) => s[x.id] != null).length >= Math.max(3, Math.ceil((axes.length * 2) / 3));
/** The outline through the axes a side has a figure for. One it lacks is left out, never drawn at the centre as a
 * weakness. */
const outline = (axes: Axis[], s: Side, R: number, cx: number, cy: number) =>
  axes.map((a, i) => ({ v: along(a, s), i }))
    .filter((x) => x.v != null)
    .map((x) => point(axes.length, x.i, x.v!, R, cx, cy).map((v) => v.toFixed(1)).join(","))
    .join(" ");
const ring = (axes: Axis[], r: number, R: number, cx: number, cy: number) =>
  axes.map((_, i) => point(axes.length, i, r, R, cx, cy).join(",")).join(" ");

/** A side's shape alone, in a row. */
export const Mini = ({ s }: { s: Side }) => {
  const { axes } = useContext(CornersOf);
  if (!shaped(s, axes)) return null;
  return (
  <svg className="tu-mini" width="38" height="38" viewBox="0 0 38 38" aria-hidden>
    <polygon points={ring(axes, 1, 17, 19, 19)} className="tu-ring" />
    <polygon points={outline(axes, s, 17, 19, 19)} className="tu-mini-s" />
  </svg>
  );
};

export function Spider({
  a,
  b,
  ghost,
  on,
  setOn,
}: {
  a: Side;
  /** The person compared with. */
  b?: Side;
  /** With no one compared, the team's shape behind. */
  ghost?: Side;
  on: string | null;
  setOn: (id: string | null) => void;
}) {
  const { axes } = useContext(CornersOf);
  const ref = useRef<SVGSVGElement>(null);
  const [slim, setSlim] = useState(false);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setSlim(el.clientWidth < 430));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  // Narrow, the chart is drawn smaller in a smaller box, so its labels stay a readable size and inside it.
  const [W, H, R, cx, cy] = slim ? [400, 322, 78, 200, 158] : [520, 372, 132, 260, 186];
  const sides = [a, b ?? ghost].filter((s) => !!s);
  const told = (x: Axis, s: Side) => (s[x.id] == null ? missing(x, s) : x.say(s[x.id]!));
  const label = axes.map((x) => `${x.name}: ${sides.map((s) => `${s.name} ${told(x, s)}`).join(", ")}`).join(". ");
  return (
    <svg ref={ref} className={`tu-spider${slim ? " tu-slim" : ""}`} viewBox={`0 0 ${W} ${H}`} role="img" aria-label={label}>
      {[0.25, 0.5, 0.75, 1].map((r) => (
        <polygon key={r} points={ring(axes, r, R, cx, cy)} className="tu-ring" />
      ))}
      {axes.map((x, i) => {
        const [px, py] = point(axes.length, i, 1, R, cx, cy);
        return <line key={x.id} x1={cx} y1={cy} x2={px} y2={py} className={`tu-ring${on === x.id ? " tu-on" : ""}`} />;
      })}
      {ghost && shaped(ghost, axes) && <polygon points={outline(axes, ghost, R, cx, cy)} className="tu-shape-ghost" />}
      {b && shaped(b, axes) && <polygon points={outline(axes, b, R, cx, cy)} className="tu-shape-b" />}
      {shaped(a, axes) && <polygon points={outline(axes, a, R, cx, cy)} className="tu-shape-a" />}
      {([[b, "b"], [a, "a"]] as const).map(
        ([s, k]) =>
          s &&
          shaped(s, axes) &&
          axes.map((x, i) => {
            const v = along(x, s);
            if (v == null) return null;
            const [px, py] = point(axes.length, i, v, R, cx, cy);
            return <circle key={k + x.id} cx={px} cy={py} r={on === x.id ? 6 : 4} className={`tu-dot-${k}`} />;
          }),
      )}
      {axes.map((x, i) => {
        const [px, py] = point(axes.length, i, slim ? 1.16 : 1.13, R, cx, cy);
        const anchor = Math.abs(px - cx) < 8 ? "middle" : px > cx ? "start" : "end";
        const up = i === 0 ? -14 : py > cy + R * 0.6 ? 10 : -3;
        const [v, w] = [a[x.id], b?.[x.id]];
        const short = (n: number) => x.say(n).split(" ")[0];
        return (
          <g key={x.id} className={`tu-axis${on === x.id ? " tu-on" : ""}`} onMouseEnter={() => setOn(x.id)} onMouseLeave={() => setOn(null)}>
            <title>{HOW[x.id].what}</title>
            <text x={px} y={py + up} textAnchor={anchor} className="tu-axis-n">
              {x.name}
            </text>
            <text x={px} y={py + up + 17} textAnchor={anchor} className="tu-axis-v">
              {v == null ? missing(x, a) : w == null ? x.say(v) : `${slim ? short(v) : x.say(v)} vs ${short(w)}`}
            </text>
          </g>
        );
      })}
    </svg>
  );
}

/* ---------- Where it goes: people → model → repository ---------- */

type Stop = { col: number; id: string; name: string; colour: string; go?: () => void; v: number; y: number; h: number };
const cut = (s: string, n: number) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);
/** How many of each column are drawn by name; the rest are one "others". */
const FLOW = { p: 9, m: COLOURS, r: 9 };

export function Flow({
  people,
  b,
  f,
  unit,
  onPerson,
  onModel,
  onRepo,
}: {
  people: Person[];
  b: Book;
  f: Filter;
  unit: Unit;
  onPerson: (p: Person) => void;
  onModel: (name: string) => void;
  onRepo: (name: string) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const [W, setW] = useState(1000);
  const [hot, setHot] = useState<string | null>(null);
  const say = show(unit);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setW(Math.max(300, el.clientWidth)));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const cells = people.flatMap((p) => useOf(p, f).map((c) => ({ p: p.i, m: c.model, r: c.repo, v: amount(c, unit) }))).filter((x) => x.v > 0);
  const T = sum(cells, (x) => x.v);

  const GAP = 9;
  const SLOT = 17;
  const names = { p: b.people.map((p) => p.name), m: b.names.model, r: b.names.repo };
  const go = {
    p: (i: number) => onPerson(b.people[i]!),
    m: (i: number) => onModel(names.m[i]!),
    r: (i: number) => onRepo(names.r[i]!),
  };
  /** One column, most first, laid down the page, and where each of its names is in it. */
  const column = (col: number, k: "p" | "m" | "r") => {
    const by = new Map<number, number>();
    for (const c of cells) by.set(c[k], (by.get(c[k]) ?? 0) + c.v);
    const all = [...by].sort((x, y) => y[1] - x[1]);
    // Models are named by their colour's place, so a grey one is grey here too; one left over keeps its name.
    const named = k === "m" ? all.filter(([i]) => i < FLOW.m) : all.slice(0, FLOW[k]);
    const rest = all.filter((x) => !named.includes(x));
    const stops: Stop[] = (rest.length === 1 ? all : named).map(([i, v]) => ({
      col,
      id: `${k}${i}`,
      name: names[k][i]!,
      colour: k === "m" ? colour(i) : "var(--ink-2)",
      go: () => go[k](i),
      v,
      y: 0,
      h: 0,
    }));
    const at = new Map(stops.map((s) => [Number(s.id.slice(1)), s]));
    if (rest.length > 1) {
      const other: Stop = { col, id: `${k}-`, name: `${rest.length} others`, colour: OTHER, v: sum(rest, (x) => x[1]), y: 0, h: 0 };
      stops.push(other);
      for (const [i] of rest) at.set(i, other);
    }
    let y = 0;
    for (const s of stops) {
      s.h = Math.max(2, (s.v / T) * 270);
      const slot = Math.max(s.h, SLOT);
      s.y = y + (slot - s.h) / 2;
      y += slot + GAP;
    }
    return { stops, at, height: y - GAP };
  };
  const slim = W < 620;
  const cols = T ? [column(0, "p"), column(1, "m"), column(2, "r")] : [];
  // Each side is as wide as its longest label, up to a third of the chart; a name past that is cut, its amount never.
  const LETTER = 7.9;
  const DIGIT = 8.6;
  const amountOf = (s: Stop) => (slim ? 0 : 7 + say(s.v).length * DIGIT);
  const side = (c: 0 | 2) =>
    slim ? 78 : Math.min(W / 3, Math.max(90, ...(cols[c]?.stops ?? []).map((s) => 20 + s.name.length * LETTER + amountOf(s))));
  const [L, R] = [side(0), side(2)];
  const fits = (s: Stop) => (slim ? 8 : s.col === 1 ? 18 : Math.max(4, Math.floor(((s.col === 0 ? L : R) - 20 - amountOf(s)) / LETTER + 0.5)));
  const X = [L, L + (W - L - R - 10) / 2, W - R - 10];
  const H = Math.max(0, ...cols.map((c) => c.height));
  for (const c of cols) for (const s of c.stops) s.y += (H - c.height) / 2;

  /** The ribbons between two columns, coloured by their model. */
  const ribbons = (c0: 0 | 1) => {
    const [from, to] = [cols[c0]!, cols[c0 + 1]!];
    const [k0, k1] = c0 === 0 ? (["p", "m"] as const) : (["m", "r"] as const);
    const v = new Map<string, { v: number; lit: number }>();
    for (const c of cells) {
      const on = [cols[0]!.at.get(c.p)!, cols[1]!.at.get(c.m)!, cols[2]!.at.get(c.r)!];
      const id = `${from.at.get(c[k0])!.id}>${to.at.get(c[k1])!.id}`;
      const e = v.get(id) ?? { v: 0, lit: 0 };
      e.v += c.v;
      if (hot && on.some((s) => s.id === hot)) e.lit += c.v;
      v.set(id, e);
    }
    const down = new Map<string, number>();
    const step = (s: Stop, h: number) => {
      const y = down.get(s.id) ?? 0;
      down.set(s.id, y + h);
      return s.y + y + h / 2;
    };
    return from.stops.flatMap((a) =>
      to.stops.flatMap((z) => {
        const e = v.get(`${a.id}>${z.id}`);
        if (!e) return [];
        const y0 = step(a, (e.v / a.v) * a.h);
        const y1 = step(z, (e.v / z.v) * z.h);
        const h = (e.v / a.v) * a.h;
        const [x0, x1] = [X[c0]! + 10, X[c0 + 1]!];
        const mid = (x0 + x1) / 2;
        return [
          {
            id: `${a.id}>${z.id}`,
            d: `M${x0},${y0}C${mid},${y0} ${mid},${y1} ${x1},${y1}`,
            h,
            lit: (e.lit / e.v) * h,
            colour: (c0 === 0 ? z : a).colour,
            say: `${a.name} → ${z.name}: ${say(e.v)}`,
          },
        ];
      }),
    );
  };
  return (
    <div className="tu-flow" ref={ref}>
      {!T ? (
        <p className="tu-none">Nothing in this view.</p>
      ) : (
        <svg
          className={slim ? "tu-slim" : undefined}
          width={W}
          height={H + 4}
          role="group"
          aria-label="Flow from people through models to repositories"
        >
          {[...ribbons(0), ...ribbons(1)].map((l) => (
            <g key={l.id}>
              <path d={l.d} strokeWidth={Math.max(1, l.h)} stroke={l.colour} className={hot ? "tu-dim" : ""}>
                <title>{l.say}</title>
              </path>
              {l.lit > 0 && <path d={l.d} strokeWidth={Math.max(1, l.lit)} stroke={l.colour} className="tu-lit" />}
            </g>
          ))}
          {cols.flatMap((c) => c.stops).map((s) => (
            <g
              key={s.id}
              className={s.go ? "tu-stop" : undefined}
              role={s.go ? "button" : undefined}
              tabIndex={s.go ? 0 : undefined}
              aria-label={`${s.name}, ${say(s.v)}`}
              onMouseEnter={() => setHot(s.id)}
              onMouseLeave={() => setHot(null)}
              onFocus={() => setHot(s.id)}
              onBlur={() => setHot(null)}
              onClick={s.go}
              onKeyDown={(e) => {
                if (e.key !== "Enter" && e.key !== " ") return;
                e.preventDefault();
                s.go?.();
              }}
            >
              <rect x={X[s.col]} y={s.y} width={10} height={s.h} rx={2} fill={s.colour} />
              <rect x={s.col === 0 ? 0 : X[s.col]! - 4} y={s.y - 4} width={(s.col === 0 ? L : s.col === 2 ? R : 128) + 12} height={Math.max(s.h + 8, 18)} fill="transparent" />
              <text
                x={s.col === 0 ? L - 10 : X[s.col]! + 18}
                y={s.y + s.h / 2}
                dominantBaseline="central"
                textAnchor={s.col === 0 ? "end" : "start"}
              >
                <tspan className="tu-stop-n">{cut(s.name, fits(s))}</tspan>
                {!slim && (
                  <tspan className="tu-stop-v" dx="7">
                    {say(s.v)}
                  </tspan>
                )}
              </text>
            </g>
          ))}
        </svg>
      )}
    </div>
  );
}
