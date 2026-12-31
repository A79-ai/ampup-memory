// What the team's agents use and how that goes: Team usage (`#/team-usage`, an admin's), a person's page and two
// people compared (`#/usage/<person>?vs=<person>`), and Your usage (`#/usage`, anyone's own). All three are read from
// `/browse {op: "team_usage"}` (usageData.ts), which answers everyone's to an org's admin while the org shows its
// people's activity, and the reader's own alone to anyone else.
import { useContext, useEffect, useMemo, useRef, useState } from "react";
import { browse } from "../memory/api";
import { ago, when } from "../memory/format";
import { useOption } from "../memory/hashOptions";
import { InfoTip } from "../memory/InfoTip";
import type { Selection } from "../memory/types";
import { EmptyState, ErrorState, Skeleton } from "../memory/ui";
import { Seg } from "./listKit";
import {
  askAbout,
  AskFigure,
  cornersOf,
  CornersOf,
  Choice,
  DayChart,
  Face,
  Flow,
  HowTip,
  Menu,
  Mini,
  Panel,
  Ranked,
  Spider,
  along,
  metric,
  say as sayOf,
  sayUnit,
  colour,
  dayName,
  n0,
  pc,
  seriesOf,
  shaped,
  show,
  usd,
  type Bar as Row,
  type By,
} from "./usageCharts";
import {
  RATE_MIN,
  beforeOf,
  filterOf,
  comparable,
  FOLDERS,
  counting,
  prsUnsplit,
  medianOf,
  short,
  namesOf,
  sideOf,
  splitBy,
  sum,
  total,
  unpriced,
  usageLink,
  useOf,
  useUsage,
  whoseLink,
  type Whose,
  useView,
  type Book,
  type Dim,
  type Filter,
  type Loaded,
  type Narrowed,
  type Person,
  type Plan,
  type Side,
  type Unit,
  type View,
} from "./usageData";
import { MemoryWork, TaughtBy, helpShares, isFigure, useContributors, type Contrib } from "./usageMemory";
import { METRICS, type Metric } from "./usageMetrics";
import { isWork, LookList, MERGED_GITHUB, WorkDetail, type Look } from "./usageWork";
import { count } from "./traceStats";
import "./learned.css";
import "./usage.css";

const TIPS = {
  spend: "What the tokens would cost at the models' public prices. It isn't a bill: most seats are on a plan. A model with no list price is left out.",
  tools: "How often agents called each tool, from each person's 12 most called. What an app calls to run itself, such as its task list, is left out.",
  work: "Worked out on each person's machine from what each turn did. It can be narrowed to one agent, not to a model or repo.",
  skills: "How many turns loaded each skill, worked out on each person's machine. It can be narrowed to one agent, not to a model or repo.",
  plan: "How much of each plan's longest limit is used (a week's, for most), as the agent last wrote it down. Codex does. Claude Code doesn't tell other programs, so only its plan's name is shown.",
  kinds: "What the sessions were about, in groups, from each person's 5 most frequent tasks. Hover over a group to see the tasks in it.",
  models: "Which models answered, by the tokens each used or what they cost at list price.",
  repos: "Which git repository the work was in, by tokens or their list price. A repository is named only once a session of theirs with the plugin was in it.",
  agents: "Which coding agent the work was done in, by tokens or their list price.",
  tokens: "Everything the models read and wrote: input, output, and what was read from or written to the cache. Rereading a long conversation from the cache is most of it.",
  average: "The period's total divided by its days, days with no use among them.",
  busiest: "The day with the highest total.",
  active: "People with a session, or any tokens used, in the period.",
  sessions: "Conversations with an agent. One picked up again later is the same session.",
  merged: "Pull requests merged that an agent session opened or pushed to. One that several sessions touched counts once.",
  looks: "Figures well outside the rest of the team's, with enough work behind them to mean something. A place to ask, not a verdict.",
  advice: "Of all the help advice gave teammates' sessions, how much came of this person's sessions. Advice several people taught is split between them, and their own sessions don't count. It is over all their sessions, whatever the page is narrowed to.",
  last: "When they last took a step in an agent session.",
  undone: "Pull requests an agent session opened or pushed to that were reverted, or that broke something a later one fixed. The newest first; select one to open its session.",
};
const LEAST = "At least this: some of their sessions haven't said what they used, and their machine hasn't sent its own count yet";
const same = (a: string | undefined, b: string | undefined) => (a ?? "").toLowerCase() === (b ?? "").toLowerCase();
const goTo = (link: string) => {
  location.hash = link;
};
/** Names in a sentence: "a", "a and b", "a, b and 2 more". */
const listed = (xs: string[], most = 3) => {
  const head = xs.length > most ? [...xs.slice(0, most - 1), `${xs.length - most + 1} more`] : xs;
  return head.length < 2 ? (head[0] ?? "") : `${head.slice(0, -1).join(", ")} and ${head[head.length - 1]}`;
};
/** A connector's tool as it reads: `mcp__tracker__get_issue` is "tracker: get_issue". A plugin's server is named once
 * (`plugin_tracker_tracker`), and one known only by an id is "A connector". */
const toolName = (t: string) => {
  const m = /^mcp__(.+?)__(.+)$/.exec(t);
  if (!m) return t;
  const server = m[1]!.replace(/^plugin_(.+)_\1$/, "$1").replace(/^plugin_/, "").replace(/^claude_ai_/, "").replace(/_/g, " ");
  return `${/^[0-9a-f]{8}-[0-9a-f-]{27}$/i.test(server) ? "A connector" : server}: ${m[2]}`;
};
const narrowedBy = (on: Narrowed) => Object.keys(on).length > 0;

/* ---------- The header the pages share ---------- */

/** Whose usage the page shows: the reader's own, everyone's (an org admin's), or a team's people's (its admins', and
 * the org's). Nothing for a member, who has only their own. */
function WhoseSwitch({ may, on }: { may: Book["may"]; on: Whose }) {
  const all: [string, string, Whose][] = [
    ["you", "You", "you"],
    ...(may.everyone ? [["everyone", "Everyone", "everyone"] as [string, string, Whose]] : []),
    ...may.teams.map((t): [string, string, Whose] => [`team:${t}`, t, { team: t }]),
  ];
  if (all.length < 2) return null;
  const at = typeof on === "object" ? `team:${on.team}` : on;
  const go = (id: string) => id !== at && goTo(whoseLink(all.find(([x]) => x === id)![2]));
  if (all.length < 4) return <Seg label="Whose" items={all.map(([id, name]) => [id, name])} on={at} set={go} />;
  return (
    <Menu label={all.find(([id]) => id === at)?.[1] ?? "Whose"}>
      {(close) =>
        all.map(([id, name]) => (
          <Choice
            key={id}
            on={id === at}
            go={() => {
              close();
              go(id);
            }}
          >
            {name}
          </Choice>
        ))
      }
    </Menu>
  );
}

/** `whose`: whose usage it is, for whoever may switch. */
function Top({ b, v, unit, whose, act, children }: { b?: Book; v: View; unit: Unit; whose?: Whose; act?: React.ReactNode; children: React.ReactNode }) {
  const agents = b?.names.harness ?? [];
  const chips = (["model", "repo"] as const).flatMap((d) => (v.on[d] ? [[d, v.on[d]] as const] : []));
  return (
    <header className="tu-top">
      <div className="tu-title">{children}</div>
      <div className="tu-filters">
        {act}
        {chips.map(([d, name]) => (
          <button key={d} type="button" className="tu-chip" onClick={() => v.narrow(d)} aria-label={`Remove ${name}`}>
            {name} <span aria-hidden>×</span>
          </button>
        ))}
        {(agents.length > 1 || v.on.harness) && (
          <Menu label={v.on.harness ?? "All agents"}>
            {(close) => (
              <>
                <Choice
                  on={!v.on.harness}
                  go={() => {
                    v.narrow("harness");
                    close();
                  }}
                >
                  All agents
                </Choice>
                {agents.map((n) => (
                  <Choice
                    key={n}
                    on={v.on.harness === n}
                    go={() => {
                      if (v.on.harness !== n) v.narrow("harness", n);
                      close();
                    }}
                  >
                    {n}
                  </Choice>
                ))}
              </>
            )}
          </Menu>
        )}
        {whose && b && <WhoseSwitch may={b.may} on={whose} />}
        <Seg
          label="Period"
          items={[
            ["7", "7 days"],
            ["30", "30 days"],
          ]}
          on={String(v.days)}
          set={(d) => v.setDays(d === "7" ? 7 : 30)}
        />
        <Seg
          label="Unit"
          items={[
            ["spend", "List price"],
            ["tokens", "Tokens"],
          ]}
          on={unit}
          set={v.setUnit}
        />
      </div>
    </header>
  );
}

/** The unit picked; with none picked, list price, or tokens where nothing used has a price. */
const unitOf = (v: View, b?: Book): Unit =>
  v.unit ?? (b && total(b.people, {}, "tokens") > 0 && total(b.people, {}, "spend") === 0 ? "tokens" : "spend");

const BY: [By, string][] = [
  ["model", "model"],
  ["person", "person"],
  ["repo", "repo"],
  ["harness", "agent"],
];
const ByMenu = ({ by, set, solo }: { by: By; set: (d: By) => void; solo?: boolean }) => (
  <Menu label={`By ${BY.find((x) => x[0] === by)![1]}`} cls="tu-link">
    {(close) =>
      BY.filter((x) => !solo || x[0] !== "person").map(([d, n]) => (
        <Choice
          key={d}
          on={by === d}
          go={() => {
            set(d);
            close();
          }}
        >
          By {n}
        </Choice>
      ))
    }
  </Menu>
);
const byOf = (raw: string, solo?: boolean): By => BY.find(([d]) => d === raw && !(solo && d === "person"))?.[0] ?? "model";

/** What a page shows until its answer is in, or where there is none. */
function Waiting({ got, children }: { got: Loaded; children?: React.ReactNode }) {
  if (got.error && !got.book) return <ErrorState title="Usage couldn't be read" message={got.error.message} onRetry={got.retry} />;
  if (!got.book)
    return (
      <div aria-busy="true">
        <p className="tu-none">Adding up the sessions…</p>
        <Skeleton rows={8} />
      </div>
    );
  return <>{children}</>;
}

/** What the figures leave out, where they leave something out. */
function LeftOut({ b, ps, f, unit, error }: { error?: Error; b: Book; ps: Person[]; f: Filter; unit: Unit }) {
  const at = counting(b, ps, {}) ?? { sessions: sum(ps, (p) => p.sessions), known: sum(ps, (p) => p.withUsage) };
  const [all, told] = [at.sessions, at.known];
  const share = unit === "spend" ? unpriced(ps, f) : 0;
  const models = share
    ? b.names.model.filter((_, i) => ps.some((p) => useOf(p, { ...f, model: f.model ?? i }).some((u) => u.model === i && u.cost == null)))
    : [];
  // An answer kept from before says when it is from: its window ended then.
  const old = Date.now() - b.at / 1000 > 3_600_000;
  const says = [
    (old || error) && `These figures are from ${ago(b.at)}${error ? ", and couldn't be read again" : ""}.`,
    share > 0 && `The list price leaves out ${listed(models)}, ${pc(share)} of the tokens: no list price is known for ${models.length === 1 ? "it" : "them"}.`,
    b.prsFrom === "reading" && "Still counting pull requests on GitHub: these are the ones the sessions saw.",
    !b.prsFrom && ps.some((p) => p.prs.length) && "Pull requests are the ones the sessions saw merged or closed: there may be more.",
    prsUnsplit(ps, f) && "GitHub doesn't say which agent wrote a pull request, so they aren't counted for one agent.",
    told < all && `Tokens are known for ${n0(told)} of ${n0(all)} sessions, so totals are at least this: the rest ran before the plugin counted them, or haven't ended.`,
    b.scripts > 0 && ps.length === b.people.length && `${n0(b.scripts)} ${b.scripts === 1 ? "session" : "sessions"} opened by scripts and test runs ${b.scripts === 1 ? "isn't" : "aren't"} counted.`,
  ].filter((x): x is string => typeof x === "string");
  return says.length ? <p className="tu-note">{says.join(" ")}</p> : null;
}

/** One dimension's rows for some people, and another person's beside them. */
function rowsOf(d: Dim, ps: Person[], f: Filter, unit: Unit, b: Book, vs?: Person): Row[] {
  const v = splitBy(ps, d, f, unit, b);
  const w = vs && splitBy([vs], d, f, unit, b);
  return b.names[d].map((name, i) => ({ name, title: d === "repo" && name === FOLDERS ? b.folders.join(", ") : undefined, v: v[i]!, w: w?.[i], colour: d === "model" ? colour(i) : undefined }));
}
/** The most called tools. A person's list holds 12: one of theirs missing from a full list isn't known to be none. */
function toolRows(ps: Person[], vs?: Person): Row[] {
  const calls = (xs: Person[]) => {
    const by = new Map<string, { v: number; ids: Set<string> }>();
    for (const p of xs)
      for (const t of p.tools) {
        const e = by.get(toolName(t.name)) ?? { v: 0, ids: new Set<string>() };
        e.v += t.calls;
        e.ids.add(t.name);
        by.set(toolName(t.name), e);
      }
    return by;
  };
  const [mine, theirs] = [calls(ps), calls(vs ? [vs] : [])];
  const unsaid = (p: Person | undefined) => (p && p.allTools >= 12 ? null : 0);
  return [...new Set([...mine.keys(), ...theirs.keys()])].map((name) => ({
    name,
    title: [...new Set([...(mine.get(name)?.ids ?? []), ...(theirs.get(name)?.ids ?? [])])].join(", "),
    v: mine.get(name)?.v ?? (ps.length === 1 ? unsaid(ps[0]) : 0),
    w: vs && (theirs.get(name)?.v ?? unsaid(vs)),
  }));
}
function kindRows(ps: Person[]): Row[] {
  // By group, whose names are short; the tasks in each, most first, on hover.
  const by = new Map<string, { v: number; tasks: Map<string, number> }>();
  for (const p of ps)
    for (const k of p.kinds) {
      const name = k.category || k.situation || k.key;
      const e = by.get(name) ?? { v: 0, tasks: new Map<string, number>() };
      e.v += k.sessions;
      if (k.situation && k.situation !== name) e.tasks.set(k.situation, (e.tasks.get(k.situation) ?? 0) + k.sessions);
      by.set(name, e);
    }
  return [...by].map(([name, e]) => ({
    name,
    v: e.v,
    title: [...e.tasks].sort((a, b) => b[1] - a[1]).map(([t, n]) => `${t} (${n0(n)})`).join("\n") || undefined,
  }));
}
/** What people's machines sent, by type of work or skill. */
function sentRows(ps: Person[], k: "work" | "skills", vs?: Person): Row[] {
  const add = (xs: Person[]) => {
    const by = new Map<string, number>();
    for (const p of xs)
      for (const r of p[k]) by.set(r.name, (by.get(r.name) ?? 0) + ("tokens" in r ? (r.tokens as number) : r.turns));
    return by;
  };
  const [mine, theirs] = [add(ps), add(vs ? [vs] : [])];
  return [...new Set([...mine.keys(), ...theirs.keys()])].map((name) => ({
    name,
    v: mine.get(name) ?? (mine.size ? 0 : null),
    // Nothing sent at all isn't none.
    w: vs && (theirs.get(name) ?? (theirs.size ? 0 : null)),
  }));
}
/** The plan a person's week is read from: the one with most of it used, of those that say. */
const planOf = (p: Person, agent?: string) =>
  p.plans.filter((x) => x.used != null && (!agent || x.agent === agent)).sort((x, y) => y.used! - x.used!)[0];
const HOT = 90;

/** Why a plan has no figure: its limit started over since the agent wrote it down, or the agent never says. */
const unsaid = (s: Plan) => (s.per ? "Limit started over since it last said" : "Doesn't say how much is used");

/** Everyone's plans: how much is used as columns, most first, then the plans that don't say, counted by name. */
function Plans({ b, agent }: { b: Book; agent?: string }) {
  const all = b.people.flatMap((p) => p.plans.map((s) => ({ p, s }))).filter((x) => !agent || x.s.agent === agent);
  const told = all.filter((x) => x.s.used != null).sort((x, y) => y.s.used! - x.s.used!);
  const rest = new Map<string, { plan: string; why: string; who: string[] }>();
  for (const { p, s } of all.filter((x) => x.s.used == null)) {
    const plan = [s.agent, s.plan].filter(Boolean).join(" ");
    const row = rest.get(plan + unsaid(s)) ?? { plan, why: unsaid(s), who: [] };
    row.who.push(p.name);
    rest.set(plan + unsaid(s), row);
  }
  return (
    <div className="tu-cell">
      <h2>
        {told.length ? "Plan used" : "Plans"}
        <InfoTip label="About plans">{TIPS.plan}</InfoTip>
      </h2>
      {told.length > 0 && (
        <>
          <div className="tu-two">
            <div>
              <b className="tu-big">{Math.round(sum(told, (x) => x.s.used!) / told.length)}%</b>
              <span>
                {told.length === 1 ? "the one plan that says" : `average of the ${told.length} plans that say`}, from {new Set(told.map((x) => x.p)).size} of {b.people.length} people
              </span>
            </div>
          </div>
          <div className="tu-seats">
            {told.slice(0, 14).map(({ p, s }) => (
              <a
                key={p.user + s.agent}
                href={usageLink(p.user)}
                title={`${p.name}, ${s.agent}${s.plan ? ` ${s.plan}` : ""}: ${s.used}%`}
                className={s.used! >= HOT ? "tu-hot" : ""}
              >
                <span>
                  <i style={{ height: `${Math.min(100, s.used!)}%` }} />
                </span>
                {p.initials}
              </a>
            ))}
          </div>
          {told.length > 14 && <p className="tu-small">and {told.length - 14} more, in the team below</p>}
        </>
      )}
      {rest.size > 0 && (
        <ul className="tu-plan-rest">
          {[...rest.values()].map((x) => (
            <li key={x.plan + x.why} title={x.who.join(", ")}>
              <b>{x.plan}</b> {x.who.length} {x.who.length === 1 ? "person" : "people"}
              <small>{x.why}</small>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/** A person's plans, each with a bar where the agent says how much is used. */
const PlanRows = ({ p, named }: { p: Person; named?: boolean }) => (
  <>
    {p.plans.map((s) => (
      <div key={s.agent} className="tu-plan">
        <span>
          <b>{s.agent}</b> {s.plan}
          {named && `, ${p.name}`}
        </span>
        {s.used != null && (
          <>
            <span>{`${s.used}%${s.per ? ` of the ${s.per} limit` : ""}`}</span>
            <span className={`tu-plan-bar${s.used >= HOT ? " tu-hot" : ""}`}>
              <i style={{ width: `${Math.min(100, s.used)}%` }} />
            </span>
          </>
        )}
        <small>
          {s.used == null
            ? `${unsaid(s)}.`
            : s.resets
              ? `Starts over ${new Date(s.resets / 1000).toLocaleDateString("en-US", { weekday: "long", month: "short", day: "numeric" })}.`
              : `As of ${ago(s.at)}.`}
        </small>
      </div>
    ))}
  </>
);

/** Tools and kinds of task are counted over all of a person's sessions, whatever the page is narrowed to. */
const Whole = ({ v }: { v: View }) => (narrowedBy(v.on) ? <span className="tu-aside">All sessions, {v.days} days</span> : null);

/** Type of work and skills, where a machine sent them. */
function Sent({ ps: who, vs: rival, f }: { ps: Person[]; vs?: Person; f: Filter }) {
  const every = rival ? [...who, rival] : who;
  // One agent's alone, once a machine has said which agent each was in; until then, every agent's.
  const split = (p: Person) => [...p.work, ...p.skills].some((r) => r.harness != null);
  const one = f.harness != null && every.some(split);
  const of = (p: Person): Person =>
    one ? { ...p, work: p.work.filter((r) => r.harness === f.harness), skills: p.skills.filter((r) => r.harness === f.harness) } : p;
  const [ps, vs] = [who.map(of), rival && of(rival)];
  const wide = [
    f.harness != null && !one && "agents",
    f.model != null && "models",
    f.repo != null && "repos",
  ].filter((x) => !!x) as string[];
  const all = vs ? [...ps, vs] : ps;
  // Said beside the title where it isn't everyone's: these come from people's machines, a few at first.
  const from = every.filter((p) => (one ? split(p) : p.work.length || p.skills.length));
  const some = from.length < every.length ? `From ${every.length > 2 ? `${from.length} of ${every.length} people` : `${from[0]?.name} alone`}` : "";
  const has = (["work", "skills"] as const).filter((k) => all.some((p) => p[k].length));
  return (
    <>
      {has.map((k) => (
        <Panel
          key={k}
          title={k === "work" ? "Type of work" : "Skills"}
          tip={TIPS[k]}
          cls={has.length > 1 ? "tu-w6" : "tu-w12"}
          end={<span className="tu-aside">{[wide.length > 0 && `All ${listed(wide)}`, some, k === "work" && "In tokens"].filter(Boolean).join(" · ")}</span>}
        >
          <Ranked
            rows={sentRows(ps, k, vs)}
            two={!!vs}
            say={(x) => (k === "work" || vs ? count(x) : `${n0(x)} ${x === 1 ? "turn" : "turns"}`)}
          />
        </Panel>
      ))}
    </>
  );
}

/** The figures the whole team can be read on, whatever the page is narrowed to. */
const useCorners = (b?: Book) => useMemo(() => (b ? cornersOf(b) : { axes: [], telling: [] }), [b]);

/* ---------- Team usage ---------- */

function Meter({ s, id, was, onOpen, ask }: { s: Side; id: string; was?: Side; onOpen?: () => void; ask?: (m: Metric) => string }) {
  const m = metric(id);
  const say = (v: number) => sayOf(m, v);
  const [v, v0] = [s.figures[id], was?.figures[id]];
  const up = m.best > m.worst;
  const moved = v != null && v0 != null && say(v) !== say(v0);
  return (
    <div className={`tu-meter${onOpen ? " tu-opens" : ""}`}>
      <span className="tu-named">
        {onOpen ? (
          <button type="button" className="tu-open" onClick={onOpen}>
            {m.name}
          </button>
        ) : (
          m.name
        )}
        <HowTip m={m} sides={[{ ...s, name: "Here" }]} />
      </span>
      <b>{v == null ? "—" : ask ? <AskFigure q={ask(m)}>{say(v)}</AskFigure> : say(v)}</b>
      {moved && <em className={v > v0 === up ? "tu-up" : "tu-down"}>was {say(v0)}</em>}
      <span className="tu-meter-bar">
        <i style={{ width: `${Math.min(1, v ?? 0) * 100}%` }} />
      </span>
    </div>
  );
}

const DAY = 86_400_000_000;
/** The fewest pull requests before someone's are worth calling out by name: more than a rate needs to show. */
const LOOK_PRS = 10;
/** The fewest sessions before how often someone steps in is worth saying, and how far past the team's middle. */
const LOOK_SESSIONS = 20;
const LOOK_STEPPED = 2;
const stepsInMore = (s: Side, mid: Side) =>
  s.figures.stepped != null &&
  mid.figures.stepped != null &&
  (s.facts?.sessions_heard ?? 0) >= LOOK_SESSIONS &&
  s.figures.stepped > 1 &&
  s.figures.stepped > mid.figures.stepped * LOOK_STEPPED;
/** What stands out over the whole period, at most three, each about someone else. */
function looksOf(b: Book, sides: { p: Person; s: Side }[], roster: () => void): Look[] {
  const open = (p: Person, vs?: Person) => () => goTo(usageLink(p.user, vs?.user, true));
  const worst = (k: "green" | "kept" | "errors" | "stepped" | "again", past: number, low: boolean) =>
    sides
      .filter((x) => (k !== "green" && k !== "kept") || x.p.prs.filter((r) => r.state !== "open").length >= LOOK_PRS)
      .filter((x) => x.s.figures[k] != null && (low ? x.s.figures[k]! < past : x.s.figures[k]! > past))
      .sort((x, y) => (low ? 1 : -1) * (x.s.figures[k]! - y.s.figures[k]!));
  const out: (Look & { who: Person[] })[] = [];
  const add = (l: Look & { who: Person[] }) => {
    if (!out.some((o) => o.who.some((p) => l.who.includes(p)))) out.push(l);
  };
  for (const { p, s } of worst("green", 0.5, true).slice(0, 1)) {
    const mine = namesOf(p, "repo", b);
    const [peer] = sides
      .filter((x) => x.p !== p && (x.s.figures.green ?? 0) > s.figures.green! + 0.2 && namesOf(x.p, "repo", b).some((r) => mine.includes(r)))
      .sort((x, y) => y.s.figures.green! - x.s.figures.green!);
    add({
      tone: "warn",
      big: pc(s.figures.green!),
      title: `${p.name}'s PRs rarely pass CI first time`,
      text: peer ? `${peer.p.name} works in the same repo and passes ${pc(peer.s.figures.green!)}.` : "Running the tests before the PR opens would save a round.",
      of: "merged",
      act: peer ? "Compare the two" : `Open ${p.name}`,
      go: open(p, peer?.p),
      who: [p],
    });
  }
  for (const { p, s } of worst("kept", 0.6, true).slice(0, 2))
    add({
      tone: "bad",
      big: pc(1 - s.figures.kept!),
      title: `Much of ${p.name}'s work doesn't land`,
      text: "The share of their finished PRs that were closed unmerged, or undone after merging.",
      of: "merged",
      act: `Open ${p.name}`,
      go: open(p),
      who: [p],
    });
  const quiet =
    b.days >= 30 ? b.people.filter((p) => b.at - p.lastAt > 7 * DAY && !out.some((o) => o.who.includes(p))) : [];
  if (quiet.length)
    add({
      tone: "warn",
      big: String(quiet.length),
      title: `${listed(quiet.map((p) => p.name))} ${quiet.length === 1 ? "hasn't" : "haven't"} used an agent this week`,
      text: "They did earlier this month. Ask what got in the way.",
      of: "sessions",
      act: "See the team",
      go: roster,
      who: quiet,
    });
  for (const { p, s } of worst("errors", 0.1, false).slice(0, 2))
    add({
      tone: "warn",
      big: pc(s.figures.errors!),
      title: `Many of ${p.name}'s tool calls fail`,
      text: "Often a missing setup step or permission that the agent works around each time.",
      act: `Open ${p.name}`,
      go: open(p),
      who: [p],
    });
  const mid = medianOf(sides.map((x) => x.s));
  for (const { p, s } of worst("stepped", 1, false).filter((x) => stepsInMore(x.s, mid)).slice(0, 2))
    add({
      tone: "warn",
      big: s.figures.stepped!.toFixed(1),
      title: `${p.name} steps in more than most`,
      text: `Corrections and interruptions a session, where the team's middle is ${mid.figures.stepped!.toFixed(1)}. A clearer first request, or a plan agreed first, usually brings it down.`,
      act: `Open ${p.name}`,
      go: open(p),
      who: [p],
    });
  return out.slice(0, 3);
}

const COLS: { id: string; name: string; tip?: string; how?: string; num?: boolean }[] = [
  { id: "name", name: "Person" },
  { id: "spend", name: "List price", num: true, tip: TIPS.spend },
  { id: "each", name: "Per person", num: true, tip: "The team's total divided by its people with a session, or any tokens used, in the period. It compares teams of different sizes." },
  { id: "sessions", name: "Sessions", num: true, tip: TIPS.sessions },
  { id: "merged", name: "PRs merged", num: true, tip: TIPS.merged },
  { id: "kept", name: metric("kept").name, num: true, how: "kept" },
  { id: "green", name: "CI first time", num: true, how: "green" },
  { id: "stepped", name: metric("stepped").name, num: true, how: "stepped" },
  { id: "advice", name: "Advice share", num: true, tip: TIPS.advice },
  { id: "plan", name: "Plan", num: true, tip: TIPS.plan },
  { id: "last", name: "Last used", num: true, tip: TIPS.last },
];

/** The people the table shows at first, and how many more each ask adds. */
const ROSTER = 8;
const ROSTER_MORE = 25;
/** The people past which the table opens by team, where there are teams. */
const BY_TEAM = 100;
/** A row: one person, or a team's people together. */
type Line = { key: string; name: string; under: string; title?: string; link?: string; ps: Person[] };

function Roster({ b, f, unit, v: view, contrib }: { b: Book; f: Filter; unit: Unit; v: View; contrib: Contrib }) {
  const [most, setMost] = useState(ROSTER);
  const [q, setQ] = useState("");
  const helps = useMemo(() => helpShares(contrib), [contrib.data]);
  const helpOf = (l: Line) => {
    const each = l.ps.flatMap((p) => helps?.get(p.user.toLowerCase()) ?? []);
    return each.length ? { share: sum(each, (h) => h.share), taught: sum(each, (h) => h.taught) } : undefined;
  };
  const [listRaw, setList] = useOption("list");
  const teamed = b.teams.length > 1;
  const teams = teamed && (listRaw === "teams" || (listRaw !== "people" && b.people.length > BY_TEAM));
  const lines = useMemo((): Line[] => {
    if (!teams)
      return b.people.map((p) => ({ key: p.user, name: p.name, under: listed(namesOf(p, "repo", b)), title: p.user, link: usageLink(p.user), ps: [p] }));
    const on = new Set(b.teams.flatMap((t) => t.people));
    const none = b.people.filter((p) => !on.has(p));
    const size = (ps: Person[]) => `${n0(ps.length)} ${ps.length === 1 ? "person" : "people"}`;
    return [
      ...b.teams.map((t) => ({ key: `team:${t.name}`, name: t.name, under: size(t.people), link: whoseLink({ team: t.name }), ps: t.people })),
      ...(none.length ? [{ key: "none", name: "On no team", under: size(none), ps: none }] : []),
    ];
  }, [b, teams]);
  const mid = useMemo(() => medianOf(b.people.map((p) => sideOf(p.name, [p], f, b))), [b, f]);
  // `-spend` sorts down, `spend` up.
  const [sort, setSort] = useOption("sort", "-spend");
  // A column of dashes says nothing: plans show once someone's machine sent one.
  const { axes } = useContext(CornersOf);
  const cols = COLS.filter(
    (c) => (c.id !== "each" || teams) && (c.id !== "plan" || (!teams && b.people.some((p) => p.plans.length))) && (c.id !== "green" || axes.some((x) => x.id === "green")) && (c.id !== "advice" || !!helps),
  );
  const by = cols.find((c) => c.id === sort.replace(/^-/, ""))?.id ?? "spend";
  const down = sort.startsWith("-");
  const asked = q.trim().toLowerCase();
  // A team is found by its people too, as someone looks for whose team a person is on.
  const found = asked
    ? lines.filter((l) => `${l.name} ${l.ps.map((p) => `${p.name} ${p.user} ${teams ? "" : namesOf(p, "repo", b).join(" ")}`).join(" ")}`.toLowerCase().includes(asked))
    : lines;
  const rows = found.map((l) => {
    const each = seriesOf(l.ps, "person", f, unit, b);
    return {
      l,
      s: sideOf(l.name, l.ps, f, b),
      v: total(l.ps, f, unit),
      tokens: sum(l.ps, (p) => sum(useOf(p, f), (c) => c.tokens)),
      days: Array.from({ length: b.days }, (_, k) => sum(each, (x) => x.days[k] ?? 0)),
      last: Math.max(...l.ps.map((p) => p.lastAt)),
    };
  });
  const key = ({ l, s, v, last }: (typeof rows)[number]): number | string | null =>
    by === "name" ? l.name.toLowerCase() : by === "spend" ? v : by === "each" ? v / l.ps.length : by === "plan" ? (planOf(l.ps[0]!, view.on.harness)?.used ?? null) : by === "last" ? last : by === "advice" ? (helpOf(l)?.share ?? 0) : by === "sessions" || by === "merged" ? s[by] : (s.figures[by] ?? null);
  // Someone with no figure comes last, whichever way it is sorted.
  const sorted = [...rows].sort((x, y) => {
    const [a, z] = [key(x), key(y)];
    if (a == null || z == null) return a === z ? 0 : a == null ? 1 : -1;
    return (a < z ? -1 : a > z ? 1 : 0) * (down ? -1 : 1);
  });
  const shown = sorted.length <= most + 1 ? sorted : sorted.slice(0, most);
  const left = sorted.length - shown.length;
  const rate = (x: number | null | undefined, say: (v: number) => string, weak: boolean) => (
    <td className={`tu-n${x != null && weak ? " tu-weak" : ""}`}>{x == null ? <i className="tu-few">too few</i> : say(x)}</td>
  );
  return (
    <Panel
      id="tu-roster"
      title={teams ? "Teams" : "The team"}
      cls="tu-w12 tu-roster"
      tip={`${teams ? "Each team's people together, wherever they worked. Someone on two teams counts in both, so teams can add up to more than the whole." : "Everyone with a session in the period."} A rate shows once there are at least ${RATE_MIN} sessions or PRs behind it. The shape is each ${teams ? "team" : "person"}'s spider chart: bigger is better. A + is at least that much: not all their sessions are counted yet.`}
      end={
        <span className="tu-aside tu-roster-end">
          {b.people.length > ROSTER + 1 ? (
            <input
              className="tu-q tu-find"
              type="search"
              placeholder={teams ? "Find a team or person" : `Find one of ${n0(b.people.length)} people, or a repo`}
              aria-label={teams ? "Find a team" : "Find a person or repo"}
              value={q}
              onChange={(e) => setQ(e.target.value)}
            />
          ) : (
            `Select ${teams ? "a team to see its people" : "someone to open their profile"}`
          )}
          {teamed && (
            <Seg
              label="Rows"
              items={[
                ["teams", "Teams"],
                ["people", "People"],
              ]}
              on={teams ? "teams" : "people"}
              set={(x) => {
                setList(x);
                setQ("");
                setMost(ROSTER);
              }}
            />
          )}
        </span>
      }
    >
      <div className="tu-scroll">
        <table>
          <thead>
            <tr>
              {cols.flatMap((c) => {
                const on = by === c.id;
                const th = (
                  <th key={c.id} className={c.id === "plan" ? "tu-n tu-c-plan" : c.num ? "tu-n" : undefined} aria-sort={on ? (down ? "descending" : "ascending") : undefined}>
                    <button type="button" className={on ? "tu-on" : ""} onClick={() => setSort(on ? (down ? c.id : `-${c.id}`) : c.id === "name" ? c.id : `-${c.id}`)}>
                      {c.id === "spend" && unit === "tokens" ? "Tokens" : c.id === "name" && teams ? "Team" : c.name}
                      {on && (down ? " ↓" : " ↑")}
                    </button>
                    {c.how ? (
                      <HowTip m={metric(c.how)} name={c.name} />
                    ) : (
                      c.tip && <InfoTip label={`About ${c.name}`}>{c.id === "spend" && unit === "tokens" ? TIPS.tokens : c.id === "merged" && b.prsFrom === "github" ? MERGED_GITHUB : c.tip}</InfoTip>
                    )}
                  </th>
                );
                if (c.id === "name") return [th, <th key="shape" className="tu-c-shape" aria-label="Shape" />];
                if (c.id === "spend")
                  return [
                    th,
                    <th key="spark" className="tu-n tu-c-spark">
                      Last {view.days} days
                    </th>,
                  ];
                return [th];
              })}
            </tr>
          </thead>
          <tbody>
            {shown.map(({ l, s, v: amt, tokens, days, last }) => {
              const max = Math.max(...days, 0);
              const link = l.link;
              const least = short(b, l.ps, f);
              const help = helpOf(l);
              const who = (
                <>
                  {!teams && <Face p={l.ps[0]!} />}
                  <span>
                    <b>{l.name}</b>
                    <small>{l.under}</small>
                  </span>
                </>
              );
              return (
                <tr
                  key={l.key}
                  className={[!(s.sessions || tokens) && "tu-idle", !link && "tu-still"].filter(Boolean).join(" ") || undefined}
                  onClick={(e) => {
                    if (link && !(e.target as Element).closest("a")) goTo(link);
                  }}
                >
                  <td>
                    {link ? (
                      <a className="tu-who" href={link} title={l.title}>
                        {who}
                      </a>
                    ) : (
                      <span className="tu-who">{who}</span>
                    )}
                  </td>
                  <td className="tu-c-shape">
                    <Mini s={s} />
                  </td>
                  <td className="tu-n tu-strong" title={least ? LEAST : undefined}>
                    {amt || !tokens ? show(unit)(amt) : <i className="tu-few">no price</i>}
                    {least && amt > 0 && <span className="tu-least">+</span>}
                  </td>
                  <td className="tu-n tu-c-spark">
                    <span className="tu-spark" aria-hidden>
                      {max > 0 && days.map((d, i) => <i key={i} style={{ height: `${Math.max(4, (100 * d) / max)}%` }} />)}
                    </span>
                  </td>
                  {teams && <td className="tu-n">{show(unit)(amt / l.ps.length)}</td>}
                  <td className="tu-n">{n0(s.sessions)}</td>
                  <td className="tu-n">{n0(s.merged)}</td>
                  {rate(s.figures.kept, pc, (s.figures.kept ?? 1) < 0.6)}
                  {cols.some((c) => c.id === "green") && rate(s.figures.green, pc, (s.figures.green ?? 1) < 0.5)}
                  {rate(s.figures.stepped, (x) => x.toFixed(2), stepsInMore(s, mid))}
                  {helps && (
                    <td className="tu-n" title={!teams && help ? `${n0(help.taught)} ${help.taught === 1 ? "note" : "notes"} taught` : undefined}>
                      {!help?.share ? "—" : help.share < 0.01 ? "<1%" : pc(help.share)}
                    </td>
                  )}
                  {cols.some((c) => c.id === "plan") && (
                    <td className="tu-n tu-c-plan">
                      {l.ps[0]!.plans
                        .filter((x) => !view.on.harness || x.agent === view.on.harness)
                        .map((x) => (
                          <span key={x.agent} title={`${x.agent}${x.per && x.used != null ? `: ${x.used}% of the ${x.per} limit` : ""}`}>
                            {x.agent.replace(/ Code$/, "")} {x.plan}
                            {x.used != null && <b className={x.used >= HOT ? "tu-weak" : undefined}> {x.used}%</b>}
                          </span>
                        ))}
                      {!l.ps[0]!.plans.length && "—"}
                    </td>
                  )}
                  <td className="tu-n" title={when(last)}>{ago(last).replace(/ hours? ago$/, "h ago").replace(/ days? ago$/, "d ago").replace(/ min(ute)?s? ago$/, "m ago")}</td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      {!sorted.length && <p className="tu-none tu-roster-none">No one matches.</p>}
      {(left > 0 || shown.length > ROSTER + 1) && (
        <div className="tu-more-row">
          {left > 0 && (
            <button type="button" onClick={() => setMost(most + ROSTER_MORE)}>
              Show {Math.min(left, ROSTER_MORE)} more
            </button>
          )}
          <span>
            {n0(shown.length)} of {n0(sorted.length)}
          </span>
          {shown.length > ROSTER + 1 && (
            <button type="button" onClick={() => setMost(ROSTER)}>
              Show fewer
            </button>
          )}
        </div>
      )}
    </Panel>
  );
}

function Team({ sel, b, before, v, unit }: { sel: Selection; b: Book; before?: Book; v: View; unit: Unit }) {
  const [byRaw, setBy] = useOption("by", "model");
  const by = byOf(byRaw);
  const [, setSort] = useOption("sort", "-spend");
  const f = useMemo(() => filterOf(b, v.on), [b, v.on]);
  const say = show(unit);
  const T = total(b.people, f, unit);
  const t = sideOf("Team", b.people, f, b);
  const perDay = useMemo(() => {
    const d = new Array<number>(b.days).fill(0);
    for (const s of seriesOf(b.people, "model", f, unit, b)) s.days.forEach((x, k) => (d[k]! += x));
    return d;
  }, [b, f, unit]);
  const peak = perDay.indexOf(Math.max(...perDay));
  const active = b.people.filter((p) => (useOf(p, f).length || (f.model == null && sideOf("", [p], f, b).sessions))).length;
  // The period before, read by the same names in its own answer.
  // From about the same time, or its "before" would overlap the page's window or miss some of it.
  const window = before && Math.abs(before.at - b.at) < DAY / 2 ? beforeOf(before, v.days) : undefined;
  const was = before && window ? { ...filterOf(before, v.on), ...window } : undefined;
  const T0 = was ? total(before!.people, was, unit) : 0;
  const t0 = was && sideOf("Before", before!.people, was, before!);
  // A change is said only where both periods were counted alike: else it is mostly in the counting.
  const alike = !!was && comparable(counting(b, b.people, f), counting(before!, before!.people, was));
  const change = T0 > 0 && alike ? T / T0 - 1 : null;
  const contrib = useContributors(sel, v.days, b.of === "everyone");
  const roster = () => {
    setSort("last");
    document.getElementById("tu-roster")?.scrollIntoView({ behavior: "smooth", block: "start" });
  };
  const looks = useMemo(() => looksOf(b, b.people.map((p) => ({ p, s: sideOf(p.name, [p], {}, b) })), roster), [b]);
  const kinds = kindRows(b.people);
  // Where anyone's plan is known it stands in place of How it ran, which counts the sessions.
  const plans = b.people.some((p) => p.plans.length);
  // The figure open in the side panel, if any, by its id: how the work went (`isWork`), or one of the memory's.
  const [detail, setDetail] = useOption("detail");
  // A figure of the team's opens Ask with a question about it.
  const askTeam = (m: Metric) => askAbout(m, t, b.team ? `the ${b.team} team's` : "the team's", v.days, v.on);
  return (
    <div className="tu-grid">
      {isWork(detail) && (
        <WorkDetail id={detail} sel={sel} b={b} before={before} f={f} v={v} now={t} was={t0} looks={looks} kinds={kinds} onOpen={setDetail} />
      )}
      <Panel cls="tu-hero">
        <div className="tu-cell tu-cell-big">
          <h2>
            {unit === "spend" ? "Usage at list price" : "Tokens"}, last {v.days} days
            <InfoTip label={unit === "spend" ? "About list price" : "About tokens"}>{unit === "spend" ? TIPS.spend : TIPS.tokens}</InfoTip>
          </h2>
          <b className="tu-huge">{say(T)}</b>
          <p>
            {change != null && (
              <>
                {Math.abs(change) < 0.005 ? (
                  "About the same as"
                ) : (
                  <>
                    <em className="tu-flat">
                      {change > 0 ? "▲" : "▼"} {pc(Math.abs(change))}
                    </em>{" "}
                    on
                  </>
                )}{" "}
                the {v.days} days before ·{" "}
              </>
            )}
            {unit === "spend" ? `${count(total(b.people, f, "tokens"))} tokens` : `${usd(total(b.people, f, "spend"))} at list price`}
          </p>
          <dl className="tu-facts">
            <div>
              <dt className="tu-named">Average a day<InfoTip label="About the average">{TIPS.average}</InfoTip></dt>
              <dd>{say(T / b.days)}</dd>
            </div>
            <div>
              <dt className="tu-named">Busiest day<InfoTip label="About the busiest day">{TIPS.busiest}</InfoTip></dt>
              <dd>
                {T ? say(perDay[peak]!) : "—"} {T > 0 && <small>{dayName(b, peak)}</small>}
              </dd>
            </div>
            <div>
              <dt className="tu-named">Active<InfoTip label="About active people">{TIPS.active}</InfoTip></dt>
              <dd>
                {active} <small>{active === 1 ? "person" : "people"}</small>
              </dd>
            </div>
          </dl>
        </div>
        <div className="tu-cell">
          {plans && (
            <div className="tu-opens tu-ran">
              <h2>
                <button type="button" className="tu-open" onClick={() => setDetail("sessions")}>
                  Agent sessions, last {v.days} days
                </button>
                <InfoTip label="About agent sessions">{TIPS.sessions}</InfoTip>
              </h2>
              <b className="tu-huge">{n0(t.sessions)}</b>
            </div>
          )}
          <h2>Did the work land?</h2>
          <div className="tu-two">
            <div className="tu-opens">
              <b className="tu-big">{n0(t.merged)}</b>
              <span className="tu-named">
                <button type="button" className="tu-open" onClick={() => setDetail("merged")}>
                  {t.merged === 1 ? "PR merged" : "PRs merged"}
                </button>
                <InfoTip label="About PRs merged">{b.prsFrom === "github" ? MERGED_GITHUB : TIPS.merged}</InfoTip>
              </span>
            </div>
            <div>
              <b className="tu-big">{t.figures.perPr == null ? "—" : <AskFigure q={askTeam(metric("perPr"))}>{usd(t.figures.perPr)}</AskFigure>}</b>
              <span className="tu-named">
                {t.noPrice ? "cost not fully known" : t.costed < active ? `each at list price, for the ${t.costed} people fully counted` : "each, at list price"}
                <HowTip m={metric("perPr")} sides={[{ ...t, name: "Here" }]} />
              </span>
            </div>
          </div>
          <Meter s={t} id="well" was={t0} onOpen={() => setDetail("well")} ask={askTeam} />
          {t.figures.green != null && <Meter s={t} id="green" was={t0} onOpen={() => setDetail("merged")} ask={askTeam} />}
        </div>
        {plans ? (
          <Plans b={b} agent={v.on.harness} />
        ) : (
        <div className="tu-cell">
          <h2>How it ran</h2>
          <div className="tu-two">
            <div className="tu-opens">
              <b className="tu-big">{n0(t.sessions)}</b>
              <span className="tu-named">
                <button type="button" className="tu-open" onClick={() => setDetail("sessions")}>
                  {t.sessions === 1 ? "session" : "sessions"}
                </button>
                <InfoTip label="About sessions">{TIPS.sessions}</InfoTip>
              </span>
            </div>
            <div>
              <b className="tu-big">{t.figures.stepped == null ? "—" : <AskFigure q={askTeam(metric("stepped"))}>{t.figures.stepped.toFixed(2)}</AskFigure>}</b>
              <span className="tu-named">
                times stepped in, each
                <HowTip m={metric("stepped")} sides={[{ ...t, name: "Here" }]} />
              </span>
            </div>
          </div>
          <Meter s={t} id="errors" was={t0} ask={askTeam} />
          <Meter s={t} id="again" was={t0} ask={askTeam} />
          {f.model != null && <p className="tu-small">A session can use several models, so how it went isn&apos;t split by one.</p>}
        </div>
        )}
      </Panel>
      <Panel
        title={unit === "spend" ? "List price by day" : "Tokens by day"}
        tip={unit === "spend" ? TIPS.spend : TIPS.tokens}
        cls={looks.length ? "tu-w8" : "tu-w12"}
        end={<ByMenu by={by} set={setBy} />}
      >
        <DayChart b={b} series={seriesOf(b.people, by, f, unit, b)} unit={unit} />
      </Panel>
      {looks.length > 0 && (
        <Panel title="Worth a look" tip={TIPS.looks} cls="tu-w4 tu-mid12" end={narrowedBy(v.on) ? <span className="tu-aside">All sessions, {v.days} days</span> : undefined}>
          <LookList looks={looks} />
        </Panel>
      )}
      <Roster b={b} f={f} unit={unit} v={v} contrib={contrib} />
      {b.of === "everyone" && (
        <>
          <header className="tu-part">
            <h2>What the memory did</h2>
            <span className="tu-aside">{narrowedBy(v.on) ? `All sessions, ${v.days} days` : `Last ${v.days} days`}</span>
          </header>
          <MemoryWork
            sel={sel}
            b={b}
            days={v.days}
            contrib={contrib}
            open={isFigure(detail) ? detail : null}
            onOpen={setDetail}
          />
        </>
      )}
      <header className="tu-part">
        <h2>Where it goes</h2>
      </header>
      <Panel
        title="People, models and repos"
        cls="tu-w12"
        tip="From each person, through the model that answered, to the repo it worked in. Select a model or repo to narrow the whole page, or a person to open them."
        end={
          <span className="tu-aside tu-flow-h">
            <span>People</span>
            <span>Models</span>
            <span>Repos</span>
          </span>
        }
      >
        <Flow
          people={b.people}
          b={b}
          f={f}
          unit={unit}
          onPerson={(p) => goTo(usageLink(p.user))}
          onModel={(m) => v.narrow("model", m)}
          onRepo={(r) => v.narrow("repo", r)}
        />
      </Panel>
      <Panel title="Repos" tip={TIPS.repos} cls={kinds.length ? "tu-w4" : "tu-w6"}>
        <Ranked rows={rowsOf("repo", b.people, f, unit, b)} say={say} />
      </Panel>
      <Panel title="Tools" cls={kinds.length ? "tu-w4" : "tu-w6"} tip={TIPS.tools} end={<Whole v={v} />}>
        <Ranked rows={toolRows(b.people)} say={(x) => `${count(x)} ${x === 1 ? "call" : "calls"}`} />
      </Panel>
      {kinds.length > 0 && (
        <Panel title="Kinds of task" cls="tu-w4" tip={TIPS.kinds} end={<Whole v={v} />}>
          <Ranked rows={kinds} say={(x) => `${n0(x)} ${x === 1 ? "session" : "sessions"}`} />
        </Panel>
      )}
      <Sent ps={b.people} f={f} />
      <Undone sel={sel} b={b} v={v} />
    </div>
  );
}

type Undone = { repo: string; number: number | null; branch?: string | null; kind: "reverted" | "regression"; at: number; by: number | null; user: string; session: string };

/** The newest reverts and regressions, each opening the session behind it: an org admin's, read only where the page
 * already counts some. */
function Undone({ sel, b, v }: { sel: Selection; b: Book; v: View }) {
  const some = b.of === "everyone" && b.people.some((p) => p.prs.some((r) => r.state === "reverted" || r.state === "regression"));
  const [got, setGot] = useState<{ days: number; rows: Undone[] } | null>(null);
  useEffect(() => {
    if (!some) return;
    let live = true;
    browse<{ prs?: { reverts?: Undone[] } | null }>({ op: "agent_sessions", whose: "all", days: v.days, limit: 1, automated: false }, sel).then(
      (a) => live && setGot({ days: v.days, rows: a.prs?.reverts ?? [] }),
      () => live && setGot(null),
    );
    return () => {
      live = false;
    };
  }, [some, v.days, sel]);
  if (!some || got?.days !== v.days || !got.rows.length) return null;
  return (
    <Panel title="Reverts and regressions" tip={TIPS.undone} cls="tu-w12" end={<span className="tu-aside">{narrowedBy(v.on) ? `All sessions, ${v.days} days` : "From agent sessions"}</span>}>
      <ul className="tu-undone">
        {got.rows.map((r) => (
          <li key={`${r.repo}${r.number ?? r.branch}${r.kind}`}>
            <a href={`#/sessions?${new URLSearchParams({ show: "all", open: r.session })}`}>
              <b>{r.number != null ? `${r.repo}#${r.number}` : `${r.repo} (${r.branch ?? "branch"})`}</b>
              <span>{r.kind === "reverted" ? `Reverted${r.by != null ? ` by #${r.by}` : ""}` : `Broke something${r.by != null ? `, fixed by #${r.by}` : ""}`}</span>
              <span>{b.people.find((p) => same(p.user, r.user))?.name ?? r.user}</span>
              <time title={when(r.at)}>{ago(r.at)}</time>
            </a>
          </li>
        ))}
      </ul>
    </Panel>
  );
}

/** Everyone's usage, for the org's admins, or one team's people's (`?of=<team>`), for that team's admins too. */
export function TeamUsage({ sel }: { sel: Selection }) {
  const v = useView();
  const got = useUsage(sel, v.days, v.of);
  const b = got.book;
  // The period before, in an answer twice as long, read once the page's own is in: it adds the changes alone.
  const corners = useCorners(b);
  const { book: before } = useUsage(sel, v.days * 2, v.of, !!b && b.of !== "you");
  const unit = unitOf(v, b);
  const f = useMemo(() => (b ? filterOf(b, v.on) : {}), [b, v.on]);
  const mineOnly = b?.of === "you";
  return (
    <div className="studio tu">
      <Top b={mineOnly ? undefined : b} v={v} unit={unit} whose={mineOnly ? undefined : v.of ? { team: v.of } : "everyone"}>
        <h1>Usage</h1>
        <p>What your team&apos;s agents use, and how it goes</p>
      </Top>
      <Waiting got={got}>
        {!b ? null : mineOnly ? (
          <EmptyState title="Only your own usage is shown to you">
            <p>
              The org&apos;s admins see everyone&apos;s, and a team&apos;s admins its people&apos;s, while the org&apos;s activity setting is on.{" "}
              <a href="#/usage">See your own</a>
            </p>
          </EmptyState>
        ) : !b.people.length ? (
          <EmptyState title={`No agent sessions in the last ${v.days} days`}>
            <p>{b.team ? `None of the people in ${b.team} used one with the AmpUp Memory plugin.` : <>Usage appears here once your team&apos;s coding agents have the AmpUp Memory plugin.</>}</p>
          </EmptyState>
        ) : (
          <>
            <LeftOut b={b} ps={b.people} f={f} unit={unit} error={got.error} />
            <CornersOf.Provider value={corners}>
              <Team sel={sel} b={b} before={before} v={v} unit={unit} />
            </CornersOf.Provider>
          </>
        )}
      </Waiting>
    </div>
  );
}

/* ---------- A person ---------- */

/** How long a figure's bar is: longer is better, on the spider chart's scale. */
const barOf = (m: Metric, s: Side) => along(m, s) ?? 0;

/** A person's figures beside another's, or the team's middle; alone where there is neither. */
function Figures({ a, other, you, vs, on, setOn, ask }: { a: Side; other?: Side; you: string; vs: boolean; on: string | null; setOn: (id: string | null) => void; ask: (m: Metric, s: Side) => string }) {
  // One nobody here has, or that everyone has alike, says nothing.
  const { telling } = useContext(CornersOf);
  const rows = METRICS.filter((m) => telling.includes(m) && (a.figures[m.id] != null || other?.figures[m.id] != null));
  return (
    <div className={`tu-hh${other ? "" : " tu-hh-solo"}`} role="table" aria-label={vs ? "Head to head" : other ? "Against the team median" : "Your figures"}>
      <div className="tu-hh-h" role="row">
        <span role="columnheader">{you}</span>
        <span role="columnheader" className="tu-hh-c">
          A longer bar is better
        </span>
        {other && <span role="columnheader">{other.name}</span>}
      </div>
      {rows.map((m) => {
        const x = a.figures[m.id] ?? null;
        const y = other?.figures[m.id] ?? null;
        const win = x == null || y == null || sayOf(m, x) === sayOf(m, y) ? 0 : x > y === m.best > m.worst ? 1 : 2;
        return (
          <div key={m.id} role="row" className={`tu-hh-r${on === m.id ? " tu-on" : ""}`} onMouseEnter={() => setOn(m.id)} onMouseLeave={() => setOn(null)}>
            <span role="cell" className={win === 1 ? "tu-win" : ""}>
              {x == null ? "—" : <AskFigure q={ask(m, a)}>{sayOf(m, x)}</AskFigure>}
            </span>
            <span role="cell" className="tu-hh-m">
              <span className="tu-named">
                {m.name}
                <HowTip m={m} sides={other && vs ? [a, other] : [a]} median={!!other && !vs} />
              </span>
              <span className="tu-hh-b">
                <span>
                  <i style={{ width: `${barOf(m, a) * 100}%` }} />
                </span>
                {other && (
                  <span>
                    <i className={vs ? "" : "tu-grey"} style={{ width: `${barOf(m, other) * 100}%` }} />
                  </span>
                )}
              </span>
            </span>
            {other && (
              <span role="cell" className={win === 2 ? "tu-win" : ""}>
                {/* The team median is no one's work: it isn't asked about. */}
                {y == null ? "—" : other.facts ? <AskFigure q={ask(m, other)}>{sayOf(m, y)}</AskFigure> : sayOf(m, y)}
              </span>
            )}
          </div>
        );
      })}
    </div>
  );
}

/** How far apart two figures are, of their scale, before one is said to be ahead: 84% beside 87% isn't. */
const GAP = 0.1;
function Summary({ a, mid, own, v }: { a: Side; mid?: Side; own?: boolean; v: View }) {
  const { axes } = useContext(CornersOf);
  if (!shaped(a, axes))
    return (
      <p className="tu-sum">
        {v.days === 7 || narrowedBy(v.on) ? (
          <>
            Too little in this view to draw a shape. <button type="button" className="tu-link tu-under" onClick={v.widen}>
              Show all 30 days
            </button>
          </>
        ) : (
          "Not enough finished work yet to draw a shape."
        )}
      </p>
    );
  if (!mid) return <p className="tu-sum">Each corner reads outward as better.</p>;
  const gaps = axes.flatMap((x) => {
    const [mine, theirs] = [along(x, a), along(x, mid)];
    return mine == null || theirs == null ? [] : [{ x, gap: mine - theirs }];
  }).sort((p, q) => q.gap - p.gap);
  const [best, worst] = [gaps[0], gaps[gaps.length - 1]];
  const against = (x: Metric) => `(${sayUnit(x, a.figures[x.id]!)}, team ${sayUnit(x, mid.figures[x.id]!)})`;
  if (!best || !worst) return <p className="tu-sum">Too few teammates have enough work for a team median.</p>;
  return (
    <p className="tu-sum">
      {best.gap > GAP ? (
        <>
          {own ? "You're" : `${a.name} is`} furthest ahead of the team median on <b>{best.x.name}</b> {against(best.x)}.
        </>
      ) : (
        <>{own ? "You're" : `${a.name} is`} not clearly ahead of the team median on anything.</>
      )}{" "}
      {worst.gap < -GAP ? (
        <>
          Furthest behind on <b>{worst.x.name}</b> {against(worst.x)}.
        </>
      ) : (
        "Nowhere clearly behind it."
      )}
    </p>
  );
}

function Compare({ b, p, vs }: { b: Book; p: Person; vs?: Person }) {
  const [q, setQ] = useState("");
  const mine = namesOf(p, "repo", b);
  const both = (x: Person) => namesOf(x, "repo", b).filter((r) => mine.includes(r));
  const merged = (x: Person) => x.prs.filter((r) => r.merged).length;
  const rivals = b.people.filter((x) => x !== p).sort((x, y) => both(y).length - both(x).length || merged(y) - merged(x) || y.sessions - x.sessions);
  const found = rivals.filter((x) => `${x.name} ${x.user}`.toLowerCase().includes(q.trim().toLowerCase()));
  if (!rivals.length) return null;
  return (
    <div className="tu-acts">
      <Menu wide label={vs ? "Change" : "Compare with"}>
        {(close) => {
          const pick = (x: Person) => {
            goTo(usageLink(p.user, x.user));
            setQ("");
            close();
          };
          return (
            <>
              <input
                className="tu-q"
                autoFocus
                placeholder="Find a teammate"
                aria-label="Find a teammate"
                value={q}
                onChange={(e) => setQ(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && found[0]) pick(found[0]);
                }}
              />
              {found.map((x) => (
                <Choice key={x.user} on={x === vs} go={() => pick(x)}>
                  <Face p={x} />
                  <span className="tu-rival">
                    {x.name}
                    <small>{both(x).length ? `Also in ${listed(both(x))}` : "No repos in common"}</small>
                  </span>
                </Choice>
              ))}
              {!found.length && <p className="tu-none">No one matches.</p>}
            </>
          );
        }}
      </Menu>
      {vs && (
        <>
          <a className="tu-btn" href={usageLink(vs.user, p.user)}>
            Swap
          </a>
          <a className="tu-btn" href={usageLink(p.user)}>
            Stop comparing
          </a>
        </>
      )}
    </div>
  );
}

function Profile({ sel, b, p, vs, own, v, unit }: { sel: Selection; b: Book; p: Person; vs?: Person; own?: boolean; v: View; unit: Unit }) {
  const [on, setOn] = useState<string | null>(null);
  const { axes } = useContext(CornersOf);
  const [byRaw, setBy] = useOption("by", "model");
  const by = byOf(byRaw, true);
  const f = useMemo(() => filterOf(b, v.on), [b, v.on]);
  const say = show(unit);
  const a = sideOf(own ? "You" : p.name, [p], f, b);
  const other = vs && sideOf(vs.name, [vs], f, b);
  // Only an admin is answered with others to be measured against.
  const mid = useMemo(() => (b.of !== "you" ? medianOf(b.people.map((x) => sideOf(x.name, [x], f, b))) : undefined), [b, f]);
  const known = mid && METRICS.some((m) => mid.figures[m.id] != null) ? mid : undefined;
  const whole = (x: Person): number[] => {
    const d = new Array<number>(b.days).fill(0);
    for (const s of seriesOf([x], "person", f, unit, b)) s.days.forEach((n, k) => (d[k]! += n));
    return d;
  };
  const cap = vs ? Math.max(...whole(p), ...whole(vs)) : 0;
  const kinds = vs ? [] : kindRows([p]);
  const of = (d: Dim) => rowsOf(d, [p], f, unit, b, vs);
  const Models = <Ranked rows={of("model")} two={!!vs} say={say} />;
  return (
    <div className="tu-grid">
      <Panel cls="tu-w12 tu-card">
        <div className="tu-card-s">
          <Spider a={a} b={other} ghost={vs ? undefined : known} on={on} setOn={setOn} />
          <div className="tu-key">
            <span>
              <i style={{ background: "var(--tu-a)" }} />
              {a.name}
            </span>
            {other ? (
              <span>
                <i style={{ background: "var(--tu-b)" }} />
                {other.name}
              </span>
            ) : (
              known &&
              shaped(known, axes) && (
                <span>
                  <i className="tu-dash" />
                  Team median
                </span>
              )
            )}
          </div>
          {other &&
            [a, other]
              .filter((x) => !shaped(x, axes))
              .map((x) => (
                <p key={x.name} className="tu-small tu-mid">
                  {x.name} has too little finished work in this view for a shape.
                </p>
              ))}
        </div>
        <div>
          <div className="tu-card-h">
            {vs ? <h2>Head to head</h2> : <Summary a={a} mid={known} own={own} v={v} />}
            {vs && <Compare b={b} p={p} vs={vs} />}
          </div>
          <Figures
            a={a}
            other={other ?? known}
            you={a.name}
            vs={!!vs}
            on={on}
            setOn={setOn}
            ask={(m, s) => askAbout(m, s, s === a ? (own ? "my" : `${p.name}'s`) : `${s.name}'s`, v.days, v.on)}
          />
          {f.model != null && <p className="tu-small">A session can use several models, so these aren&apos;t split by one.</p>}
        </div>
      </Panel>
      {vs ? (
        ([[p, "a"], [vs, "b"]] as const).map(([x, side]) => (
          <Panel key={side} title={`${x.name}, by day`} tip={unit === "spend" ? TIPS.spend : TIPS.tokens} cls="tu-w6" end={<b>{say(total([x], f, unit))}</b>}>
            <DayChart b={b} series={[{ name: x.name, colour: `var(--tu-${side})`, days: whole(x) }]} unit={unit} cap={cap} />
          </Panel>
        ))
      ) : (
        <>
          <Panel
            title={unit === "spend" ? "List price by day" : "Tokens by day"}
            tip={unit === "spend" ? TIPS.spend : TIPS.tokens}
            cls="tu-w8"
            end={
              <span className="tu-aside">
                <b>{say(total([p], f, unit))}</b> <ByMenu by={by} set={setBy} solo />
              </span>
            }
          >
            <DayChart b={b} series={seriesOf([p], by, f, unit, b)} unit={unit} />
          </Panel>
          <div className="tu-w4 tu-column">
            {p.plans.length > 0 && (
              <Panel title="Plan limits" tip={TIPS.plan}>
                <PlanRows p={p} />
              </Panel>
            )}
            <Panel title="Models" tip={TIPS.models} cls="tu-fill">
              {Models}
            </Panel>
          </div>
        </>
      )}
      {vs && p.plans.length + vs.plans.length > 0 && (
        <Panel title="Plan limits" tip={TIPS.plan} cls="tu-w12">
          <div className="tu-plans">
            <PlanRows p={p} named />
            <PlanRows p={vs} named />
          </div>
        </Panel>
      )}
      <Panel title="Tools" tip={TIPS.tools} cls="tu-w4" end={<Whole v={v} />}>
        <Ranked rows={toolRows([p], vs)} two={!!vs} say={(x) => (vs ? count(x) : `${count(x)} ${x === 1 ? "call" : "calls"}`)} />
      </Panel>
      <Panel title="Repos" tip={TIPS.repos} cls="tu-w4">
        <Ranked rows={of("repo")} two={!!vs} say={say} />
      </Panel>
      {vs || !kinds.length ? (
        <div className="tu-w4 tu-column">
          {vs && <Panel title="Models" tip={TIPS.models}>{Models}</Panel>}
          <Panel title="Agents" tip={TIPS.agents}>
            <Ranked rows={of("harness")} two={!!vs} say={say} />
          </Panel>
        </div>
      ) : (
        <Panel title="Kinds of task" cls="tu-w4" tip={TIPS.kinds} end={<Whole v={v} />}>
          <Ranked rows={kinds} say={(x) => `${n0(x)} ${x === 1 ? "session" : "sessions"}`} />
        </Panel>
      )}
      <Sent ps={[p]} vs={vs} f={f} />
      <TaughtBy
        key={`${p.user} ${vs?.user ?? ""}`}
        sel={sel}
        days={v.days}
        own={own}
        a={{ user: own ? undefined : p.user, name: p.name }}
        b={vs && { user: vs.user, name: vs.name }}
      />
    </div>
  );
}

const PersonHead = ({ b, p, title, side, sub }: { b: Book; p: Person; title: string; side: "a" | "b"; sub?: string }) => (
  <div className="tu-person" title={p.user}>
    <Face p={p} side={side} />
    <div>
      <h1>{title}</h1>
      <p>{sub ?? [listed(namesOf(p, "repo", b)), listed(namesOf(p, "harness", b))].filter(Boolean).join(" · ")}</p>
    </div>
  </div>
);

/**
 * One person's usage: `person`'s, for the org's admins, beside another's where the link names one (`vs`); with no
 * `person`, the reader's own.
 */
export function PersonUsage({ sel, person, me }: { sel: Selection; person?: string; me?: string }) {
  const v = useView();
  const own = !person;
  const got = useUsage(sel, v.days, own ? undefined : v.of);
  const b = got.book;
  const [vsId] = useOption("vs");
  const corners = useCorners(b);
  // A member is answered with themselves alone, however their id is spelled.
  const p = b?.people.find((x) => same(x.user, person ?? me)) ?? (own && b?.of === "you" ? b.people[0] : undefined);
  const vs = own ? undefined : b?.people.find((x) => x !== p && same(x.user, vsId));
  const unit = unitOf(v, b);
  const f = useMemo(() => (b ? filterOf(b, v.on) : {}), [b, v.on]);
  const shared = b && p && vs ? namesOf(vs, "repo", b).filter((r) => namesOf(p, "repo", b).includes(r)) : [];
  // Another person's page opens at its top; the same one's compare leaves the page where it is.
  const top = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (top.current && top.current.getBoundingClientRect().top < 0) top.current.scrollIntoView({ block: "start" });
  }, [person]);
  return (
    <div className="studio tu" ref={top}>
      {!own && (
        <nav className="tu-crumb">
          <a href={usageLink()}>← {v.of ?? "Everyone"}</a>
          {b?.may.everyone && <a href={`#/sessions?${new URLSearchParams({ show: "all", user: person })}`}>Sessions →</a>}
        </nav>
      )}
      <Top b={b} v={v} unit={unit} whose={own ? "you" : undefined} act={!own && b && p && !vs && <Compare b={b} p={p} />}>
        {b && p ? (
          <div className="tu-heads">
            <PersonHead b={b} p={p} title={own ? "Your usage" : p.name} side="a" />
            {vs && (
              <>
                <span className="tu-vs">vs</span>
                <PersonHead
                  b={b}
                  p={vs}
                  title={vs.name}
                  side="b"
                  sub={shared.length ? `Both work in ${listed(shared)}` : "No repos known in common, so read gaps with care"}
                />
              </>
            )}
          </div>
        ) : (
          <h1>{own ? "Your usage" : person}</h1>
        )}
      </Top>
      {own && <p className="tu-note">Your org&apos;s admins, and the admins of your teams, can see this too while the org shows them its people&apos;s activity. Prompts and code are not part of it.</p>}
      <Waiting got={got}>
        {!b ? null : !p ? (
          <EmptyState title={own ? `No agent sessions in the last ${v.days} days` : `No sessions of theirs in the last ${v.days} days`}>
            <p>{own ? "Your usage appears here once your coding agent runs with the AmpUp Memory plugin." : b.of === "you" ? "You're shown your own usage alone here." : "Try a longer period."}</p>
          </EmptyState>
        ) : (
          <>
            <LeftOut b={b} ps={vs ? [p, vs] : [p]} f={f} unit={unit} error={got.error} />
            <CornersOf.Provider value={corners}>
              <Profile sel={sel} b={b} p={p} vs={vs} own={own} v={v} unit={unit} />
            </CornersOf.Provider>
          </>
        )}
      </Waiting>
    </div>
  );
}
