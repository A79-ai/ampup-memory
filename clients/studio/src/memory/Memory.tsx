import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { createPortal } from "react-dom";
import { ApiError, browse, me as loadMe } from "./api";
import { displayName } from "./format";
import { Agent } from "./agent";
import { Inspector } from "./inspector";
import { UniversalSearch } from "./universal";
import { SchemaView, useOrgSchema } from "./schema";
import { ContextView } from "./context";
import { Tools } from "./tools";
import { Tree } from "./tree";
import type { Focus, Me, Selection } from "./types";
import { Icon } from "./ui";
import { ReviewSection } from "./review";
import { GraphSection } from "./graph";
import { Held, useHeld } from "./held";
import { OrgLabel } from "./orgLabel";
import { Home, type HomeSummary } from "./home";
import { AddToMemory, AddToMemoryDialog } from "./addToMemory";
import { ImportActivity } from "./importActivity";
import { RepoSkills, SkillReviewCard } from "./repoSkills";
import { NotAnswered, Owners } from "../studio/Admin";
import { SCOPE_OPTIONS } from "../studio/adviceScope";
import { Learned } from "../studio/Learned";
import { AboutYouPage } from "./about";
import { FactsPage } from "../studio/FactsPage";
import { EpisodesPage } from "../studio/EpisodesPage";
import { Trace } from "../studio/Trace";
import { OtelTrace } from "../studio/OtelTrace";
import { isOtel, isOtelSession } from "../studio/otelSteps";
import { OtelSession } from "../studio/OtelSession";
import { OtelCompare } from "../studio/OtelCompare";
import { isOtelCompare } from "../studio/traceCompare";
import { Traces, type Whose } from "../studio/Traces";
import { Telemetry } from "../studio/Telemetry";
import { OpenTraces } from "../studio/OpenTraces";
import { Feed } from "../studio/Feed";
import { PersonUsage, TeamUsage } from "../studio/TeamUsage";
import {
  NAVIGATE,
  optionsOf,
  setOptions,
  subscribe,
  viewOf,
} from "./hashOptions";
import {
  given,
  probe,
  setTransport,
  type Resolved,
  type Transport,
} from "../transport";
import { CanWrite } from "./writes";
import "../base.css";
import "./memory.css";
import "../theme.css";

// The focus lives in the address bar's hash, named for the page it opens, so a view can be linked to, read at a
// glance and survives a reload:
//   #/home                      Home (what changed, what it answered, what needs you)
//   #/about                     About you (what the reader's agents should know of them, handed first)
//   #/usage?days=&unit=         Your usage (what the reader's agents used, and how it went)
//   #/team-usage                Team usage (everyone's)  #/usage/<person>?vs=<person>  a person's, beside another's
//                               (both the org's admins'). Narrowed on the link: `model`, `repo`, `agent`
//   #/import                    Import (add files or text to the memory: Add to memory as a page)
//   #/repo-skills[/<key>]       Repo skills (a connected repository's SKILL.md files, graded; one, and its proposal)
//   #/explorer/sources/slack/C09  a folder    #/entity/entities/deal/42  an entity
//   #/sessions/…                the reader's sessions     #/skills/<goal>/<slug>  compiled skills (a folder)
//   #/episode/<episode id>      an episode, read beside Episodes' list    #/search/<text>  a search (Search › Facts)
//   #/episodes                  Episodes (every source record the reader may read, newest first)
//   #/skill/skills/<goal>/<slug>  a compiled skill read as a note (or its goal's index)
//   #/tools/<tool>              the Tools, a tool picked
//   #/schema/<type>             the Schema, a type picked
//   #/goals                     the Goals
//   #/lookup/<parts>/<question> Search › Look up: a question, and which of facts (f), advice (a), episodes (e) it uses
//   #/ask                       Ask: an agent answers on arms (its conversation isn't in the link). Its links from
//                               before were `#/playground`, and Look up's `#/ask/<parts>/<question>`: both still open.
//   #/handover                  Handover
//   #/sessions?show=&user=      Traces: the reader's own (`mine`), everyone's (`all`) or the team's (`team`), a person
//                               picked; `#/sessions/<agent>` the reader's own with one agent. An admin's opens on `all`.
//   #/advice                    Advice's trail  #/branches  Branches  #/owners  Owners
//   #/learned/<lesson>          Learned (what it learned, a lesson picked: studio/Learned.tsx's `lessonId`)
//   #/serving                   Serving (when advice is served, and why not)
//   #/telemetry?tab=            OpenTelemetry (its dashboard, prompts, review queues, test sets, alerts, connection)
//   #/not-answered              Not answered  #/conversation/<entry>/<view>  a conversation's trace, its filter
//   #/review/<proposal>         Review (owner review: the inbox, or one proposal)
//   #/graph/<entity>            Graph (the entities and their links, one picked)
//   #/facts/<type>/<key>        Facts (every entity with how many facts it holds, one picked)
//   #/held                      Waiting (what paired apps asked a local memory to remember, held for approval)
//   #/open-traces/<id>         Traces in an org that opens its members' traces to each other: one member's, read
//   #/feed                      Feed (the memory's open agent sessions right now, while the org's live feed is on)
//                               (People onwards: the org's admins')
// After the view, its options as a query (`#/not-answered?days=7&open=<entry>`: hashOptions.ts): its window, the
// tab, the row opened, the filters, so every one of them can be linked to.
// Each segment is URI-encoded, so one may hold `/`. The org is the host's (`org`); `?team=` picks one of its
// teams' memory and `?branch=` the branch read (main by default).
// Links from before the names (`#/v/`, `#/f/sessions`, …: one letter each) still open the same page.
const LETTERS: Record<string, string> = {
  w: "home",
  f: "explorer",
  e: "entity",
  s: "skill",
  x: "episode",
  q: "search",
  t: "tools",
  m: "schema",
  g: "goals",
  h: "handover",
  v: "advice",
  k: "learned",
  l: "serving",
  b: "branches",
  o: "owners",
  u: "not-answered",
  c: "conversation",
  a: "ask",
  n: "playground",
  r: "review",
  d: "graph",
};

/** A skill's name from its key in Skills' list: a repository's SKILL.md by its folder, a compiled one by its slug. */
const skillName = (key: string) => {
  const parts = key.split("/").filter((p) => p && p !== "SKILL.md");
  return parts[parts.length - 1] ?? key;
};

/** `#/<name>`, and `/<rest>` after it when there's more to say. */
const at = (name: string, rest = "") => `#/${name}${rest ? `/${rest}` : ""}`;

function toHash(f: Focus | null): string {
  if (!f) return "";
  const enc = (p: string[]) => p.map(encodeURIComponent).join("/");
  switch (f.kind) {
    case "home":
      return at("home");
    case "import":
      return at("import");
    case "about":
      return at("about");
    case "team-usage":
      return at("team-usage");
    case "usage":
      return at("usage", encodeURIComponent(f.person ?? ""));
    case "repo-skills":
    case "skill-proposals":
      return at(f.kind, f.skill ? encodeURIComponent(f.skill) : "");
    case "folder":
      // Sessions and Skills are pages of their own: their folders are linked by their names.
      if (f.path[0] === "sessions" || f.path[0] === "skills")
        return at(f.path[0], enc(f.path.slice(1)));
      return at("explorer", enc(f.path));
    case "entity":
      return at("entity", enc(f.path));
    case "skill":
      return at("skill", enc(f.path));
    case "episode":
      return at("episode", encodeURIComponent(f.id));
    case "search":
      return at("search", encodeURIComponent(f.query));
    case "tools":
      return at("tools", encodeURIComponent(f.tool ?? ""));
    case "schema":
      return at("schema", encodeURIComponent(f.type ?? ""));
    case "goals":
      return at("goals");
    case "context":
      return at("context");
    case "handover":
      return at("handover");
    case "advice":
      return at("advice");
    case "learned":
      return at("learned", encodeURIComponent(f.lesson ?? ""));
    case "serving":
      return at("serving");
    case "telemetry":
      return at("telemetry");
    case "branches":
      return at("branches");
    case "owners":
      return at("owners");
    case "gaps":
      return at("not-answered");
    case "conversation":
      return at("conversation", encodeURIComponent(f.id));
    case "ask":
      return at(
        "lookup",
        `${encodeURIComponent(f.parts ?? "fae")}/${encodeURIComponent(f.question)}`,
      );
    case "agent":
      return at("ask");
    case "review":
      return at("review", encodeURIComponent(f.proposal ?? ""));
    case "graph":
      return at("graph", encodeURIComponent(f.entity ?? ""));
    case "facts":
      return at("facts", f.entity ? enc(f.entity) : "");
    case "episodes":
      return at("episodes");
    case "held":
      return at("held");
    case "open-traces":
      return at("open-traces", f.trace ? encodeURIComponent(f.trace) : "");
    case "feed":
      return at("feed");
  }
}

function fromHash(hash: string): Focus | null {
  const h = viewOf(hash);
  const m = /^#\/([a-z][a-z-]*)(?:\/(.*))?$/.exec(h);
  if (!m) return null;
  const name = LETTERS[m[1]!] ?? m[1]!;
  const rest = m[2] ?? "";
  const segs = rest ? rest.split("/").map(decodeURIComponent) : [];
  switch (name) {
    case "home":
      return { kind: "home" };
    case "about":
      return { kind: "about" };
    case "team-usage":
      return { kind: "team-usage" };
    case "usage":
      return { kind: "usage", person: decodeURIComponent(rest) || undefined };
    case "explorer":
      return { kind: "folder", path: segs };
    case "sessions":
    case "skills":
      return { kind: "folder", path: [name, ...segs] };
    case "entity":
      return { kind: "entity", path: segs };
    case "skill":
      return { kind: "skill", path: segs };
    case "episode":
      return { kind: "episode", id: decodeURIComponent(rest) };
    case "tools":
      return { kind: "tools", tool: decodeURIComponent(rest) || undefined };
    case "schema":
      return { kind: "schema", type: decodeURIComponent(rest) || undefined };
    case "goals":
      return { kind: "goals" };
    case "context":
      return { kind: "context" };
    case "handover":
      return { kind: "handover" };
    case "advice":
      return { kind: "advice" };
    case "learned":
      return { kind: "learned", lesson: decodeURIComponent(rest) || undefined };
    case "serving":
      return { kind: "serving" };
    case "telemetry":
      return { kind: "telemetry" };
    case "branches":
      return { kind: "branches" };
    case "import":
      return { kind: "import" };
    case "repo-skills":
    case "skill-proposals":
      return { kind: name, skill: rest ? decodeURIComponent(rest) : undefined };
    case "owners":
      return { kind: "owners" };
    case "not-answered":
      return { kind: "gaps" };
    case "conversation":
      // What follows the entry is the trace's filter, which Trace keeps in the link itself.
      return { kind: "conversation", id: segs[0] ?? "" };
    case "playground":
      return { kind: "agent" };
    case "review":
      return {
        kind: "review",
        proposal: decodeURIComponent(rest) || undefined,
      };
    case "graph":
      return { kind: "graph", entity: decodeURIComponent(rest) || undefined };
    case "facts":
      return { kind: "facts", entity: segs.length ? segs : undefined };
    case "episodes":
      return { kind: "episodes" };
    case "held":
      return { kind: "held" };
    case "open-traces":
      return { kind: "open-traces", trace: decodeURIComponent(rest) || undefined };
    case "feed":
      return { kind: "feed" };
    case "ask":
    case "lookup": {
      // `#/ask` is the Ask page, as the sidebar names it. With a question after it, or `#/lookup/<parts>/<question>`,
      // a link to Search's Look up from before: Search has no Look up now (an agent's view of the memory is what
      // its MCP tools return), so the link searches for its question.
      if (name === "ask" && !rest) return { kind: "agent" };
      const i = rest.indexOf("/");
      return {
        kind: "search",
        query: i < 0 ? "" : decodeURIComponent(rest.slice(i + 1)),
      };
    }
    case "search":
      return { kind: "search", query: decodeURIComponent(rest) };
    default:
      return null;
  }
}

/** Whose sessions Traces lists: as the link says (`show`), else everyone's for an admin, the reader's own for anyone
 * else or where the link names one of their agents (`#/sessions/<agent>`). Only an admin reads another's. */
function tracesWhoseOf(hash: string, admin: boolean, agent: boolean): Whose {
  if (!admin) return "mine";
  const show = optionsOf(hash).get("show");
  if (show === "mine" || show === "all" || show === "team" || show === "overview") return show;
  return agent ? "mine" : "all";
}

// The URL is the state: subscribe to it, and change it to move. The host's own `popstate` (its navigation)
// reaches here too.
function navigate(url: string) {
  history.pushState(history.state, "", url);
  dispatchEvent(new Event(NAVIGATE));
}

/**
 * The sections of the sidebar. A focus belongs to one: a skill to Skills, a search or a look-up to Search, a
 * conversation's trace to Sessions.
 */
type Section =
  | "home"
  | "about"
  | "usage"
  | "team-usage"
  | "person-usage"
  | "held"
  | "feed"
  | "import"
  | "handover"
  | "advice"
  | "learned"
  | "serving"
  | "telemetry"
  | "branches"
  | "owners"
  | "gaps"
  | "review"
  | "explorer"
  | "graph"
  | "facts"
  | "episodes"
  | "search"
  | "ask"
  | "sessions"
  | "schema"
  | "skills"
  | "repo-skills"
  | "skill-proposals"
  | "tools"
  | "goals"
  | "context";
/** The pages under Home's Usage tab. */
const USAGE: Section[] = ["usage", "team-usage", "person-usage"];
/** The sections only the org's admins see. Advice is everyone's: a member sees the counts and their own sessions. */
const ADMIN: Section[] = ["gaps", "branches", "owners"];
/**
 * The sections that show the org's schema (its types, on an entity or a proposal), so open only there: anywhere else it
 * is read only for the Studio's own sidebar's count beside Schema, which a host drawing the sections doesn't show.
 */
const SHOWS_SCHEMA: ReadonlySet<Section> = new Set([
  "explorer",
  "facts",
  "episodes",
  "search",
  "review",
  "schema",
  "skills",
  "sessions",
]);

/** The sections that need more of the transport than reading the memory: each hidden where it lacks it. */
const NEEDS: Partial<Record<Section, keyof Resolved>> = {
  gaps: "admin",
  branches: "admin",
  owners: "admin",
  review: "review",
  graph: "review",
  ask: "agent",
  learned: "lessons",
  "repo-skills": "repoSkills",
  about: "about",
  context: "context",
  "skill-proposals": "repoSkills",
  // A local server's own caller's, on its local port (never a keyed port's, nor a console's).
  held: "held",
  // While the org's live feed is on (`/me`'s `live_feed`).
  feed: "live",
};
function sectionOf(f: Focus | null, start: Section): Section {
  if (!f) return start;
  switch (f.kind) {
    case "home":
      return "home";
    case "held":
      return "held";
    case "feed":
      return "feed";
    case "import":
      return "import";
    case "about":
      return "about";
    case "team-usage":
      return "team-usage";
    case "usage":
      return f.person ? "person-usage" : "usage";
    case "repo-skills":
    case "skill-proposals":
      return f.kind;
    case "tools":
      return "tools";
    case "search":
    case "ask":
      return "search";
    case "schema":
      return "schema";
    case "goals":
      return "goals";
    case "context":
      return "context";
    case "serving":
      // Serving's lookup tables sit under the Advice page's diagnostics.
      return "advice";
    case "telemetry":
      return "telemetry";
    case "handover":
    case "advice":
    case "learned":
    case "branches":
    case "owners":
    case "gaps":
      return f.kind;
    case "open-traces":
    case "conversation":
      // A trace is an answer's, read by the org's admins (Memory below sends anyone else elsewhere).
      return "sessions";
    case "agent":
      return "ask";
    case "review":
    case "graph":
    case "facts":
    case "episodes":
      return f.kind;
    case "episode":
      // An episode is read beside Episodes' list, wherever its link was followed from.
      return "episodes";
    case "skill":
      // A skill under `skills/` is the Skills page's; one elsewhere (a piece of advice under `advice/`), or one
      // opened from the tree's folder of its source (`skills/<source>/<key>`), is read in the Explorer, beside the
      // tree.
      return f.path[0] === "skills" && f.path.length < 3
        ? "skills"
        : "explorer";
    case "folder":
      return f.path[0] === "skills"
        ? "skills"
        : f.path[0] === "sessions"
          ? "sessions"
          : "explorer";
    default:
      return "explorer";
  }
}
/** `hide`: a page that still answers at its link but isn't listed (the Graph is a tab of the Explorer). */
type Item = {
  id: Section;
  label: string;
  icon: string;
  to: Focus;
  reads: boolean;
  hide?: boolean;
};
// The sidebar follows a builder's journey: feed the memory and see what it learned (Memory), fix it (Review),
// see it used (Answers), know it pays off (Impact), and shape what it learns (Build). Home sums them up.
const SECTIONS: { group: string; items: Item[] }[] = [
  {
    group: "",
    items: [
      {
        id: "home",
        label: "Home",
        icon: "home",
        to: { kind: "home" },
        reads: true,
      },
      // What the reader's agents should know of them, handed first at every session's start: theirs alone.
      {
        id: "about",
        label: "About you",
        icon: "user",
        to: { kind: "about" },
        reads: true,
      },
      // What the reader's own agents used, and how it went: Home's Usage tab, lit as Home.
      {
        id: "usage",
        label: "Your usage",
        icon: "pulse",
        to: { kind: "usage" },
        reads: true,
        hide: true,
      },
      // What paired apps asked to remember, waiting for the person's approval: a local memory's.
      {
        id: "held",
        label: "Waiting",
        icon: "clock",
        to: { kind: "held" },
        reads: true,
      },
    ],
  },
  {
    group: "Memory",
    items: [
      // Feeding it comes first: files and text added by hand, before (or beside) a connected source.
      {
        id: "import",
        label: "Import",
        icon: "upload",
        to: { kind: "import" },
        reads: true,
      },
      {
        id: "explorer",
        label: "Explorer",
        icon: "explorer",
        to: { kind: "folder", path: [] },
        reads: true,
      },
      // The Graph is the Explorer's second tab: lit as the Explorer.
      {
        id: "graph",
        label: "Graph",
        icon: "entity",
        to: { kind: "graph" },
        reads: true,
        hide: true,
      },
      // What the memory knows, rolled up by the entity it is about: each with how many facts it holds, one read.
      {
        id: "facts",
        label: "Facts",
        icon: "entity",
        to: { kind: "facts" },
        reads: true,
      },
      // The source records the memory was given, newest first: each read whole beside the list.
      {
        id: "episodes",
        label: "Episodes",
        icon: "doc",
        to: { kind: "episodes" },
        reads: true,
      },
      // Facts (a search) and Look up (a question through the agent tools): one page, two modes.
      {
        id: "search",
        label: "Search",
        icon: "search",
        to: { kind: "search", query: "" },
        reads: true,
      },
      {
        id: "ask",
        label: "Ask",
        icon: "chat",
        to: { kind: "agent" },
        reads: true,
      },
      // What the memory answered: Traces opens on the reader's own sessions (the list, Traces.tsx); for the org's
      // admins it opens on everyone's, and their own and the team's person by person are tabs of the same section.
      {
        id: "sessions",
        label: "Traces",
        icon: "notes",
        to: { kind: "folder", path: ["sessions"] },
        reads: true,
      },
      // What the memory's agents are doing right now, beside what they did (Traces): listed while the org's live feed
      // is on.
      {
        id: "feed",
        label: "Feed",
        icon: "pulse",
        to: { kind: "feed" },
        reads: true,
      },
      // OpenTelemetry: the model-call traces' dashboard, prompts, review queues, test sets and alerts, off Traces' list.
      // Not listed: a host links to it from its own pages (a console's Sources).
      {
        id: "telemetry",
        label: "OpenTelemetry",
        icon: "notes",
        to: { kind: "telemetry" },
        reads: true,
        hide: true,
      },
    ],
  },
  // Who decides what reaches main: the proposals and conflicts waiting, and who owns what.
  {
    group: "Review",
    items: [
      {
        id: "review",
        label: "Review",
        icon: "check",
        to: { kind: "review" },
        reads: true,
      },
      {
        id: "owners",
        label: "Owners",
        icon: "lock",
        to: { kind: "owners" },
        reads: true,
      },
    ],
  },
  // Whether it pays off: the advice served and how it went, what it learned, what it couldn't answer, who uses it.
  {
    group: "Impact",
    items: [
      // What everyone's agents use and how it goes, person by person, and one person's page: an org or team admin's
      // Usage tab on Home, lit as Home.
      {
        id: "team-usage",
        label: "Team usage",
        icon: "pulse",
        to: { kind: "team-usage" },
        reads: true,
        hide: true,
      },
      {
        id: "person-usage",
        label: "Usage",
        icon: "pulse",
        to: { kind: "usage" },
        reads: true,
        hide: true,
      },
      // Advice: every note as a list (`#/advice`, studio/Learned.tsx).
      {
        id: "advice",
        label: "Advice",
        icon: "skill",
        to: { kind: "advice" },
        reads: true,
      },
      // What it learned: every lesson the person may read (their own and the team's; an admin's, everyone's). The
      // first tab of Advice, lit as it.
      {
        id: "learned",
        label: "Learned",
        icon: "history",
        to: { kind: "learned" },
        reads: true,
        hide: true,
      },
      {
        id: "gaps",
        label: "Not answered",
        icon: "quote",
        to: { kind: "gaps" },
        reads: true,
      },
      {
        id: "handover",
        label: "Handover",
        icon: "alert",
        to: { kind: "handover" },
        reads: false,
      },
    ],
  },
  // What shapes what it learns: the types, the goals, the compiled skills, the tools agents call.
  {
    group: "Build",
    items: [
      {
        id: "schema",
        label: "Schema",
        icon: "schema",
        to: { kind: "schema" },
        reads: true,
      },
      {
        id: "goals",
        label: "Goals",
        icon: "goal",
        to: { kind: "goals" },
        reads: false,
      },
      // Who the org and the selected team are, read first by extraction, learning and judging: everyone reads it,
      // its admins edit it and decide what the reviews of people's corrections propose.
      {
        id: "context",
        label: "Context",
        icon: "doc",
        to: { kind: "context" },
        reads: true,
      },
      {
        id: "skills",
        label: "Skills",
        icon: "skill",
        to: { kind: "folder", path: ["skills"] },
        reads: true,
      },
      // A connected repository's own skills, graded and reviewed: Skills' second tab, lit as Skills.
      {
        id: "repo-skills",
        label: "Repo skills",
        icon: "code",
        to: { kind: "repo-skills" },
        reads: true,
        hide: true,
      },
      // Every skill whose newest review proposes a change: Skills' third tab, lit as Skills.
      {
        id: "skill-proposals",
        label: "Revisions proposed",
        icon: "refresh",
        to: { kind: "skill-proposals" },
        reads: true,
        hide: true,
      },
      // The memory's tools, called one at a time: not listed, as the Playground runs them for a question.
      {
        id: "tools",
        label: "Tools",
        icon: "tools",
        to: { kind: "tools" },
        reads: true,
        hide: true,
      },
    ],
  },
];

/** What `MemoryStudio` takes. */
export interface MemoryStudioProps {
  /** How the pages reach the memory, and what else the host keeps (saved arms, area owners, members). */
  transport: Transport;
  /** The org whose memory is read, as the pages name it (the local server serves one, named as it likes). */
  org: string;
  /**
   * What the pages call the org to people (Home's title, the memory picker's "All of …"): a host's display name
   * for it. Never used to reach the memory, which is always `org`. The org's name unless given.
   */
  orgLabel?: string;
  /** Who may read the memory: false shows only the sections that don't (Goals, Handover). */
  canBrowse?: boolean;
  /** The section a link without a view opens on: Home unless given. */
  start?: "home" | "explorer" | "goals" | "handover";
  /** The host's Goals section (slot `goals`), drawn in its own styles beside the sidebar. */
  goals?: React.ReactNode;
  /** The host's Handover section (slot `handover`), for the org's admins: the first section when given. */
  handover?: React.ReactNode;
  /** The host's part of OpenTelemetry's page (slot `telemetry`): where traces are sent and the keys that send them. */
  telemetry?: React.ReactNode;
  /**
   * The org's admin (a member who may read people's activity, advice trails and branches). Unset, whoever the
   * transport's `admin` capability allows (the local caller, once their server lets them).
   */
  admin?: boolean;
  /** Light, dark, or the system's (`system`). The system's unless given. */
  theme?: "light" | "dark" | "system";
  /**
   * Where the host connects a source and an agent to the memory (a console's Sources and setup pages), for Home's
   * actions and a new memory's guide. Without them, Home says how instead.
   */
  connect?: { sources?: string; agents?: string };
  /**
   * Who draws the sections' sidebar: the pages (`sidebar`, the default), or the host (`host`), which is then told
   * the sections through `onNavigation` and draws them in its own navigation. With `host` the pages keep the memory
   * and branch pickers in a bar above the section, and leave ⌘K to the host (`/` still opens Search).
   */
  navigation?: "sidebar" | "host";
  /** The sections this person has, and the one open, each time they change (for a host that draws them). */
  onNavigation?: (nav: StudioNavigation) => void;
  /**
   * With `host` navigation, an element of the host's (its sidebar's foot, say) where the memory and branch pickers
   * are drawn instead of in a bar above the section.
   */
  pickersIn?: HTMLElement | null;
}

/** A section the host may draw: its link is the hash to set on the page that shows the studio. */
export interface StudioNavItem {
  id: string;
  label: string;
  /** The view's hash (`#/…`), to put after the host page's path. */
  hash: string;
  /** The section open now. */
  current: boolean;
  /** A count to show beside it (the Schema's types), when there is one. */
  count?: number;
}
export interface StudioNavGroup {
  /** The group's heading ("" for the first, ungrouped one). */
  group: string;
  items: StudioNavItem[];
}
export interface StudioNavigation {
  groups: StudioNavGroup[];
  /** The section open, listed or not (`telemetry`, OpenTelemetry's page, isn't: a host lights its own link to it). */
  open?: string;
}

/** The pages' outer box, telling every page below whether the reader may change the memory (`CanWrite`). */
function Frame({
  root,
  write,
  label,
  children,
}: {
  root: React.HTMLAttributes<HTMLDivElement> & Record<string, unknown>;
  write: boolean;
  /** What the pages call the org to people (see `OrgLabel`). */
  label?: string;
  children: React.ReactNode;
}) {
  return (
    <CanWrite.Provider value={write}>
      <OrgLabel.Provider value={label}>
        <div {...root}>{children}</div>
      </OrgLabel.Provider>
    </CanWrite.Provider>
  );
}

/**
 * An org's memory, laid out like OpenViking Studio. A sidebar of sections (Home, then the memory, its review, what
 * it answered, its impact and what builds it, as the transport and the host allow) beside the one picked. The
 * memory is read as the caller, the schema too; who can't read it sees only the host's sections (`goals`,
 * `handover`), drawn in the host's own styles beside this.
 */
export function MemoryStudio({
  transport,
  org,
  orgLabel,
  canBrowse = true,
  start = "home",
  goals,
  handover,
  telemetry,
  admin: isAdmin,
  theme = "system",
  connect,
  navigation = "sidebar",
  onNavigation,
  pickersIn,
}: MemoryStudioProps) {
  const hostNav = navigation === "host";
  // Every call the pages make below goes through it.
  setTransport(transport);
  // What the transport reaches: what it says it does at once, what it probes once the server answers.
  const [caps, setCaps] = useState<{
    of: Transport;
    org: string;
    caps: Resolved;
  } | null>(null);
  useEffect(() => {
    let live = true;
    void probe(transport, { org }).then(
      (c) => live && setCaps({ of: transport, org, caps: c }),
    );
    return () => {
      live = false;
    };
  }, [transport, org]);
  const can: Resolved =
    caps?.of === transport && caps.org === org ? caps.caps : given(transport);
  const admin = (isAdmin ?? true) && can.admin;
  // Adding to the memory: where the transport can, and not for a viewer, who only reads.
  const learns = transport.capabilities.learn === true && can.write;
  const root = {
    className: "memory-studio",
    "data-studio-theme": theme,
    "data-navigation": hostNav ? "host" : undefined,
  };
  const hash = useSyncExternalStore(subscribe, () => location.hash);
  const search = useSyncExternalStore(subscribe, () => location.search);
  // A view's options (`?…` after it) are read by the view itself: changing one doesn't move the focus.
  const view = viewOf(hash);
  const focus = useMemo(() => fromHash(view), [view]);
  // Skills is every skill where the host grades them: the compiled folder's old link (`#/skills`) opens that list.
  const toSkills =
    can.repoSkills &&
    focus?.kind === "folder" &&
    focus.path.length === 1 &&
    focus.path[0] === "skills";
  useEffect(() => {
    if (toSkills)
      location.replace(
        `${location.pathname}${location.search}${toHash({ kind: "repo-skills" })}`,
      );
  }, [toSkills]);
  // A trace opens as a page of Traces: a member reads their own, an admin anyone's (memstore refuses the rest).
  const wanted = sectionOf(
    focus,
    canBrowse || start === "handover" ? start : "goals",
  );
  const visible = SECTIONS.map((g) => ({
    ...g,
    items: g.items
      // Skills opens on every skill, a repository's and the compiled ones, where the host grades them.
      .map((i) =>
        i.id === "skills" && can.repoSkills
          ? { ...i, to: { kind: "repo-skills" } as Focus }
          : i,
      )
      .filter(
        (i) =>
          (canBrowse || !i.reads) &&
          (i.id !== "goals" || goals) &&
          (i.id !== "handover" || handover) &&
          (i.id !== "import" || learns) &&
          (!ADMIN.includes(i.id) || admin) &&
          (!NEEDS[i.id] || can[NEEDS[i.id]!]),
      ),
  })).filter((g) => g.items.length);
  const section = visible.some((g) => g.items.some((i) => i.id === wanted))
    ? wanted
    : (visible[0]?.items[0]?.id ?? "schema");
  // The sections the sidebar lists (and the host is told of); `lit`: the one shown as open.
  const listed = visible
    .map((g) => ({ ...g, items: g.items.filter((i) => !i.hide) }))
    .filter((g) => g.items.length);
  const lit =
    section === "graph"
      ? "explorer"
      : section === "learned"
          ? "advice"
          : USAGE.includes(section)
            ? "home"
          : section === "repo-skills" || section === "skill-proposals"
            ? "skills"
            : section;
  const sel = useMemo<Selection>(() => {
    const q = new URLSearchParams(search);
    // Studio reads main only: it names no branch, and a link's `branch` is not followed.
    return { org, team: q.get("team") ?? undefined };
  }, [org, search]);
  // What paired apps wrote, waiting for approval (a local server's own caller's): its count beside Waiting and on Home.
  const held = useHeld(sel, canBrowse && can.held);
  const waiting = held.items?.length;
  const [who, setWho] = useState<{
    key: string;
    me?: Me;
    error?: ApiError | Error;
  } | null>(null);
  const [query, setQuery] = useState("");
  // Bumped when Import adds something, so its Processing panel reads again at once.
  const [imported, setImported] = useState(0);
  const memoryKey = JSON.stringify([sel.org, sel.team]);
  const selKey = JSON.stringify([sel.org, sel.team, sel.branch]);
  // On Home, its Home read counts the schema's types: it isn't read here while that is out, nor after it answered. undefined: not answered yet; null: a server with no such read.
  const [homeSaid, setHomeSaid] = useState<{
    key: string;
    h: HomeSummary | null;
  } | null>(null);
  const onHome = section === "home";
  const said = homeSaid?.key === selKey ? homeSaid.h : undefined;
  // Read where the page shows it, or for the Studio's own sidebar's count; a host drawing the sections isn't told
  // the count unless the page read it anyway.
  const [schema, retrySchema] = useOrgSchema(
    sel,
    canBrowse &&
      (SHOWS_SCHEMA.has(section) || !hostNav) &&
      !(onHome && said !== null),
  );
  const onSummary = useCallback(
    (h: HomeSummary | null) => setHomeSaid({ key: selKey, h }),
    [selKey],
  );

  useEffect(() => {
    if (!canBrowse) return;
    let live = true;
    loadMe<Me>(sel).then(
      (me) => live && setWho({ key: selKey, me }),
      (e: Error) => live && setWho({ key: selKey, error: e }),
    );
    return () => {
      live = false;
    };
  }, [selKey, canBrowse]);

  // The search box shows the search being read, also when it was opened from a link.
  const searched = focus?.kind === "search" ? focus.query : null;
  const [shown, setShown] = useState<string | null>(null);
  if (searched !== shown) {
    setShown(searched);
    if (searched != null) setQuery(searched);
  }

  // Below 900px the tree is a drawer over the page, closed at first and on every move. Wider, it is a column beside
  // the page (hosted, shown by the "Folders" button), open at first and while the user moves through it.
  const [drawer, setDrawer] = useState(
    () =>
      typeof matchMedia === "function" &&
      matchMedia("(min-width: 901px)").matches,
  );
  // Whether the tree is on screen: always when wide, unless the host draws the sections (then the "Folders" button
  // shows it); narrow, only while its drawer is open. Hidden, it reads nothing.
  const wide = useMedia("(min-width: 901px)");
  const searchRef = useRef<HTMLInputElement>(null);
  const go = useCallback(
    (f: Focus) => {
      if (!wide) setDrawer(false);
      const h = toHash(f);
      if (h !== location.hash)
        navigate(`${location.pathname}${location.search}${h}`);
    },
    [wide],
  );
  /** Moves within a page, whose options stay on the link. */
  const goIn = (f: Focus) => {
    const o = optionsOf(location.hash);
    navigate(`${location.pathname}${location.search}${toHash(f)}${o.size ? `?${o}` : ""}`);
  };
  // Traces' Whose, in its Filter (an admin's): every session the answer log holds, the reader's own, or the
  // team's person by person.
  const tracesWhose = (w: Whose) => toTraces({ show: w });
  // Traces with its options: whose (an admin's; theirs opens on everyone's), a person picked, the window.
  const toTraces = (o: { show?: Whose; user?: string; days?: string | null }) => {
    if (!wide) setDrawer(false);
    const p = new URLSearchParams();
    if (o.show) p.set("show", o.show);
    if (o.user) p.set("user", o.user);
    if (o.days) p.set("days", o.days);
    p.sort();
    navigate(`${location.pathname}${location.search}#/sessions${p.size ? `?${p}` : ""}`);
  };
  // ⌘K (or Ctrl+K, or /) opens Search with its box focused, from anywhere but a text field.
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      const typing =
        e.target instanceof HTMLElement &&
        /^(INPUT|TEXTAREA|SELECT)$/.test(e.target.tagName);
      if (
        canBrowse &&
        ((!hostNav && (e.metaKey || e.ctrlKey) && e.key === "k") ||
          (e.key === "/" && !typing))
      ) {
        e.preventDefault();
        if (fromHash(location.hash)?.kind !== "search")
          go({ kind: "search", query: "" });
        requestAnimationFrame(() => {
          searchRef.current?.focus();
          searchRef.current?.select();
        });
      } else if (e.key === "Escape") setDrawer(false);
    };
    addEventListener("keydown", on);
    return () => removeEventListener("keydown", on);
  }, [canBrowse, go, hostNav]);

  const choose = (s: { team?: string; branch?: string }) => {
    const q = new URLSearchParams();
    if (s.team) q.set("team", s.team);
    if (s.branch && s.branch !== "main") q.set("branch", s.branch);
    navigate(`${location.pathname}${q.size ? `?${q}` : ""}${location.hash}`);
  };

  const current = who?.key === selKey ? who : null;
  const me = current?.me;
  const teams = useMemo(() => {
    const m = (me?.memberships ?? {}) as Record<
      string,
      { teams?: string[] } | undefined
    >;
    return m[org]?.teams ?? [];
  }, [me, org]);
  const reveal =
    focus &&
    (focus.kind === "folder" ||
      focus.kind === "entity" ||
      focus.kind === "skill")
      ? focus.path
      : null;

  const pickers = canBrowse && (
    <div className="studio-pickers">
      {can.teams && (teams.length > 0 || sel.team) ? (
        <select
          className="field"
          aria-label="Memory"
          title="The memory you are reading: the org's own, or one of its teams'"
          value={sel.team ?? ""}
          onChange={(e) =>
            choose({ team: e.target.value || undefined, branch: sel.branch })
          }
        >
          <option value="">All of {orgLabel || org}</option>
          {sel.team && !teams.includes(sel.team) && (
            <option value={sel.team}>{sel.team}</option>
          )}
          {teams.map((t) => (
            <option key={t} value={t}>
              Team: {t}
            </option>
          ))}
        </select>
      ) : hostNav ? null : (
        // A host names the org itself: the label says nothing more there.
        <div className="context-label mono" title="The memory you are reading">
          {me?.scope ?? `org:${org}`}
        </div>
      )}
    </div>
  );

  // For a host that draws the sections: tell it what they are whenever that changes.
  const typeCount =
    schema?.types?.size ?? (onHome && said ? said.schema?.types : undefined);
  const navigationKey = JSON.stringify([
    listed.map((g) => [g.group, g.items.map((i) => [i.id, toHash(i.to)])]),
    lit,
    section,
    typeCount,
    waiting,
  ]);
  useEffect(() => {
    if (!onNavigation) return;
    onNavigation({
      groups: listed.map((g) => ({
        group: g.group,
        items: g.items.map((i) => ({
          id: i.id,
          label: i.label,
          hash: toHash(i.to),
          current: lit === i.id,
          count:
            i.id === "schema" && typeCount
              ? typeCount
              : i.id === "held" && waiting
                ? waiting
                : undefined,
        })),
      })),
      open: USAGE.includes(section) ? section : lit,
    });
    // `visible` is rebuilt every render: its key says when it changed.
  }, [navigationKey, onNavigation]);

  // Home's two tabs. Usage opens on the reader's own; an org admin's on everyone's, or on the team picked. It is the
  // whole org's to answer, whichever team is picked (`usageSel`).
  const usageSel = useMemo<Selection>(() => ({ org: sel.org }), [sel.org]);
  const usageAt: Focus = { kind: admin ? "team-usage" : "usage" };
  const has = (id: Section) => visible.some((g) => g.items.some((i) => i.id === id));
  const homeTabs = has("home") && has("usage") && (
    <nav className="hm-tabs" aria-label="Overview">
      {(
        [
          ["Overview", { kind: "home" }, section === "home"],
          ["Usage", usageAt, USAGE.includes(section)],
        ] as [string, Focus, boolean][]
      ).map(([label, to, on]) => (
        <a key={label} href={`${toHash(to)}${to.kind === "team-usage" && sel.team ? `?of=${encodeURIComponent(sel.team)}` : ""}`} aria-current={on ? "page" : undefined}>
          {label}
        </a>
      ))}
    </nav>
  );

  const nav = hostNav ? (
    pickersIn ? (
      pickers ? (
        createPortal(
          <div
            className="memory-studio studio-pickers-root"
            data-studio-theme={theme}
          >
            <div
              className="memory studio-pickers-host"
              aria-label="Memory being read"
            >
              {pickers}
            </div>
          </div>,
          pickersIn,
        )
      ) : null
    ) : pickers ? (
      <div className="memory studio-bar" aria-label="Memory being read">
        {pickers}
      </div>
    ) : null
  ) : (
    <aside className="memory studio-nav" aria-label="Memory sections">
      {pickers}
      {listed.map((g) => (
        <div key={g.group} className="studio-group">
          {g.group && <div className="side-section">{g.group}</div>}
          {g.items.map((i) => (
            <button
              key={i.id}
              className={`studio-item ${lit === i.id ? "on" : ""}`}
              aria-current={lit === i.id ? "page" : undefined}
              onClick={() => go(i.to)}
            >
              <Icon name={i.icon} size={16} />
              <span>{i.label}</span>
              {i.id === "schema" && typeCount !== undefined && (
                <span className="studio-count">{typeCount}</span>
              )}
              {i.id === "held" && !!waiting && (
                <span
                  className="studio-count studio-count-due"
                  aria-label={`${waiting} waiting for your approval`}
                >
                  {waiting}
                </span>
              )}
            </button>
          ))}
        </div>
      ))}
    </aside>
  );

  if (section === "telemetry") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          <Telemetry
            key={memoryKey}
            sel={sel}
            onTrace={(id) => go({ kind: "conversation", id })}
            onTraces={() => go({ kind: "folder", path: ["sessions"] })}
            connection={telemetry}
          />
        </section>
      </Frame>
    );
  }

  if (section === "handover") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">{handover}</section>
      </Frame>
    );
  }

  // Facts: every entity the reader may read, with how many facts it holds, one picked and read beside the list.
  if (section === "facts") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          <FactsPage
            key={memoryKey}
            sel={sel}
            admin={admin}
            me={me?.user}
            schema={schema?.types}
            entity={focus?.kind === "facts" ? focus.entity : undefined}
            onPick={(entity) => go({ kind: "facts", entity })}
            onClose={() => go({ kind: "facts" })}
            onFocus={go}
          />
        </section>
      </Frame>
    );
  }

  // Episodes: every source record the reader may read, one picked and read beside the list.
  if (section === "episodes") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          <EpisodesPage
            key={memoryKey}
            sel={sel}
            admin={admin}
            me={me?.user}
            schema={schema?.types}
            episode={focus?.kind === "episode" ? focus.id : undefined}
            canImport={learns}
            // The list beside it keeps its tab and filters, in the link (`#/episodes?tab=…`).
            onPick={(id) => goIn({ kind: "episode", id })}
            onClose={() => goIn({ kind: "episodes" })}
            onFocus={go}
          />
        </section>
      </Frame>
    );
  }

  // Owner review and the graph: any member's, read as them (memstore decides who may decide).
  if (section === "review" || section === "graph") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="memory studio-goals rv-shell">
          {section === "review" ? (
            <ReviewSection
              key={memoryKey}
              sel={sel}
              me={me?.user}
              admin={admin}
              proposal={focus?.kind === "review" ? focus.proposal : undefined}
              schema={schema?.types}
              onFocus={go}
            />
          ) : (
            <>
              <ExplorerTabs on="graph" go={go} />
              <GraphSection
                key={memoryKey}
                sel={sel}
                me={me?.user}
                focus={focus?.kind === "graph" ? focus.entity : undefined}
                onFocus={go}
              />
            </>
          )}
        </section>
      </Frame>
    );
  }

  if (
    (section === "sessions" && focus?.kind === "conversation") ||
    section === "advice" ||
    section === "learned" ||
    section === "serving" ||
    section === "owners" ||
    section === "gaps"
  ) {
    // A person's activity opens over the same window as the list it was picked from.
    const toPerson = (user: string | undefined) =>
      toTraces({ show: "all", user, days: optionsOf(location.hash).get("days") });
    // Within Advice, a move to another tab or note keeps what every total is counted over: the window and whose
    // own notes (adviceScope.tsx), plus any of `keep`.
    const inAdvice = (f: Focus, keep: Record<string, string | null> = {}) => {
      const now = optionsOf(location.hash);
      const scope = Object.fromEntries(
        SCOPE_OPTIONS.map((k) => [k, now.get(k)]),
      );
      go(f);
      setOptions({ ...scope, ...keep });
    };
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          {focus?.kind === "conversation" && isOtelCompare(focus.id) ? (
            // Two OpenTelemetry traces side by side (`otel-compare:<trace id>,<trace id>`).
            <OtelCompare
              key={focus.id}
              sel={sel}
              id={focus.id}
              onOpen={(id) => go({ kind: "conversation", id })}
              onTraces={() => go({ kind: "folder", path: ["sessions"] })}
            />
          ) : focus?.kind === "conversation" && isOtelSession(focus.id) ? (
            // A session of OpenTelemetry traces (`otel-session:<id>`): every trace that names it, in order.
            <OtelSession
              key={focus.id}
              sel={sel}
              id={focus.id}
              onOpen={(id) => go({ kind: "conversation", id })}
              onTraces={() => go({ kind: "folder", path: ["sessions"] })}
            />
          ) : focus?.kind === "conversation" && isOtel(focus.id) ? (
            // An OpenTelemetry trace an application sent (`otel:<trace id>`): its spans, not a session's.
            <OtelTrace
              key={focus.id}
              sel={sel}
              id={focus.id}
              onOpen={(id) => go({ kind: "conversation", id })}
              onTraces={() => go({ kind: "folder", path: ["sessions"] })}
            />
          ) : focus?.kind === "conversation" ? (
            <Trace
              // Another conversation opens with its own turns shut and its details folded.
              key={focus.id}
              sel={sel}
              id={focus.id}
              onUser={toPerson}
              onEpisode={(id) => go({ kind: "episode", id })}
              onOpen={(id) => go({ kind: "conversation", id })}
              onAdvice={(lesson) => inAdvice({ kind: "learned", lesson })}
              onTraces={() => go({ kind: "folder", path: ["sessions"] })}
            />
          ) : section === "advice" || section === "serving" || section === "learned" ? (
            // Advice (studio/Learned.tsx): every note as a list, none opened (`#/advice`); a note picked opens beside
            // it (`#/learned/<note>`). `#/serving` was a tab of it and opens it still.
            <Learned
              key={memoryKey}
              sel={sel}
              admin={admin}
              lesson={focus?.kind === "learned" ? focus.lesson : undefined}
              onLesson={(lesson) => {
                // Picking a lesson keeps whose lessons are shown, and the list's filter.
                const now = optionsOf(location.hash);
                inAdvice({ kind: "learned", lesson }, { show: now.get("show"), filter: now.get("filter") });
              }}
              onClose={() => {
                const now = optionsOf(location.hash);
                inAdvice({ kind: "advice" }, { show: now.get("show"), filter: now.get("filter") });
              }}
              onTrace={(id) => go({ kind: "conversation", id })}
            />
          ) : section === "gaps" ? (
            <NotAnswered
              sel={sel}
              onUser={toPerson}
              onEpisode={(id) => go({ kind: "episode", id })}
              onTrace={(id) => go({ kind: "conversation", id })}
            />
          ) : (
            <Owners sel={sel} />
          )}
        </section>
      </Frame>
    );
  }

  // Traces where the org opens its members' traces to each other: everyone's, in place of the reader's own sessions. A
  // link that names a person, an agent or an admin's view, and a team's memory, open the list as anywhere else.
  const openList =
    focus?.kind === "folder" &&
    focus.path.length === 1 &&
    !optionsOf(hash).get("user") &&
    [null, "mine"].includes(optionsOf(hash).get("show"));
  if (section === "sessions" && can.openTraces && !sel.team && (focus?.kind === "open-traces" || openList)) {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          <OpenTraces
            key={org}
            sel={sel}
            trace={focus?.kind === "open-traces" ? focus.trace : undefined}
            onPick={(trace) => go({ kind: "open-traces", trace })}
            onClose={() => go({ kind: "folder", path: ["sessions"] })}
          />
        </section>
      </Frame>
    );
  }

  if (section === "feed") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          <Feed sel={sel} />
        </section>
      </Frame>
    );
  }

  if (section === "held") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="studio-goals">
          <Held
            sel={sel}
            items={held.items}
            days={held.days}
            auto={held.auto}
            apps={held.apps}
            hours={held.hours}
            error={held.error}
            reload={held.reload}
          />
        </section>
      </Frame>
    );
  }

  if (section === "goals") {
    return (
      <Frame root={root} write={can.write} label={orgLabel}>
        {nav}
        <section className="panel studio-goals">{goals}</section>
      </Frame>
    );
  }

  const error = current?.error;
  const refused = me && (me as Me & { refused?: string | null }).refused;
  const banners = (
    <div className="banners">
      {(error || refused) && (
        <div className="banner banner-error" role="alert">
          <Icon name="alert" size={14} /> {error?.message ?? refused}
        </div>
      )}
    </div>
  );
  // A skill opened from the tree's folder of its source: `skills/<source>/<key>`.
  const treeSkill =
    focus?.kind === "skill" &&
    focus.path[0] === "skills" &&
    focus.path.length === 3;
  // Traces: the sessions folder, or one agent's (not the ended days), is a page of its own, with no crumbs.
  const tracesPath = focus?.kind === "folder" ? focus.path : ["sessions"];
  const tracesView =
    section === "sessions" &&
    tracesPath[0] === "sessions" &&
    (tracesPath.length === 1 ||
      (tracesPath.length === 2 && tracesPath[1] !== "ended"));
  const crumbs = !tracesView && reveal && reveal.length > 0 && (
    <nav className="crumbs" aria-label="Location">
      <button onClick={() => go({ kind: "folder", path: [] })}>Memory</button>
      {reveal.map((seg, i) => (
        <span key={i} style={{ display: "contents" }}>
          <Icon name="chevron" size={12} />
          <button
            className={i === reveal.length - 1 ? "crumb-on" : ""}
            onClick={() =>
              go(
                (focus?.kind === "entity" || focus?.kind === "skill") &&
                  i === reveal.length - 1
                  ? focus
                  : // A source's folder under `skills/` is the tree's own: its crumb opens Skills, as `skills/`'s does.
                    treeSkill && i > 0
                    ? { kind: "repo-skills" }
                    : { kind: "folder", path: reveal.slice(0, i + 1) },
              )
            }
          >
            {focus?.kind === "entity" &&
            i === reveal.length - 1 &&
            focus.path.length === 3
              ? displayName(
                  focus.path[1] === "_" ? seg : `${focus.path[1]}:${seg}`,
                )
              : treeSkill && i === 2
                ? skillName(seg)
                : seg || "∅"}
          </button>
        </span>
      ))}
    </nav>
  );
  const types = schema?.types;

  let body: React.ReactNode;
  if (section === "explorer") {
    // The folders' drawer: a toggle before the views (hosted: "Show/Hide folder view", pressed while the tree shows,
    // at the start of the line).
    const folderToggle = hostNav ? (
      <button
        className={`folder-view-btn ${drawer ? "on" : ""}`}
        aria-expanded={drawer}
        onClick={() => setDrawer((d) => !d)}
      >
        <Icon name={drawer ? "close" : "folder"} size={15} />
        {drawer ? "Hide folder view" : "Show folder view"}
      </button>
    ) : (
      <button
        className="icon-btn menu-btn"
        aria-label={drawer ? "Hide the folders" : "Show the folders"}
        aria-expanded={drawer}
        onClick={() => setDrawer((d) => !d)}
      >
        <Icon name={drawer ? "close" : "menu"} size={16} />
      </button>
    );
    body = (
      <div
        className={`app ${hostNav ? "hosted" : ""} ${drawer ? "drawer-open" : ""}`}
      >
        {/* One line: where you are (the crumbs), then the search, the folders' toggle and the two views. Hosted,
            the toggle leads the line in the crumbs' place, and the memory's root needs no "Memory" crumb. */}
        <header className="bar explorer-bar">
          {hostNav && folderToggle}
          <div className="bar-title">
            {crumbs ||
              (!hostNav && (
                <nav className="crumbs" aria-label="Location">
                  <button
                    className="crumb-on"
                    onClick={() => go({ kind: "folder", path: [] })}
                  >
                    Memory
                  </button>
                </nav>
              ))}
          </div>
          <button
            className="search-box search-open"
            hidden={hostNav}
            onClick={() => {
              go({ kind: "search", query: "" });
              requestAnimationFrame(() => searchRef.current?.focus());
            }}
          >
            <Icon name="search" size={15} />
            <span>Search facts</span>
            <span className="kbd">⌘K</span>
          </button>
          {!hostNav && folderToggle}
          <ExplorerTabs on="tree" go={go} />
        </header>
        {banners}
        <main className="main">
          <aside className="side" aria-label="Memory">
            <div className="side-scroll">
              <div className="side-section">Memory</div>
              <Tree
                key={selKey}
                sel={sel}
                focus={focus}
                onFocus={go}
                reveal={reveal}
                shown={drawer || (wide && !hostNav)}
                groupSkills={can.repoSkills}
              />
            </div>
          </aside>
          <div className="scrim" onClick={() => setDrawer(false)} />
          <section className="pane">
            <div className="pane-inner">
              <Inspector
                focus={focus}
                sel={sel}
                onFocus={go}
                schema={types}
                admin={admin}
                me={me?.user}
              />
            </div>
          </section>
        </main>
      </div>
    );
  } else if (section === "tools") {
    body = (
      <div className={`app app-page app-tools ${hostNav ? "hosted" : ""}`}>
        {banners}
        <main className="main">
          <Tools
            key={selKey}
            sel={sel}
            tool={focus?.kind === "tools" ? focus.tool : undefined}
            onFocus={go}
          />
        </main>
      </div>
    );
  } else {
    body = (
      <div className="app app-page">
        {banners}
        <section className="pane">
          {/* The playground fills the pane: its conversation scrolls inside, under a composer that stays. */}
          <div
            className={`pane-inner ${section === "ask" ? "pane-fill" : section === "import" ? "pane-hold" : ""}`}
          >
            {section === "repo-skills" || section === "skill-proposals" ? (
              <>
                <RepoSkills
                  key={`${selKey}:${section}`}
                  sel={sel}
                  skill={focus?.kind === section ? focus.skill : undefined}
                  proposed={section === "skill-proposals"}
                  onOpen={go}
                />
              </>
            ) : section === "about" ? (
              <AboutYouPage key={selKey} sel={sel} />
            ) : section === "team-usage" ? (
              <>
                {homeTabs}
                <TeamUsage key={selKey} sel={usageSel} />
              </>
            ) : section === "usage" || section === "person-usage" ? (
              <>
                {homeTabs}
                <PersonUsage
                  key={selKey}
                  sel={usageSel}
                  person={focus?.kind === "usage" ? focus.person : undefined}
                  me={me?.user}
                />
              </>
            ) : section === "import" ? (
              <div className="import-page">
                <h2>Import</h2>
                <p className="muted">
                  What a document says is learned as facts, and the procedures
                  it describes are compiled into skills where this memory
                  compiles them.
                </p>
                <div className="import-grid">
                  <AddToMemory
                    key={selKey}
                    sel={sel}
                    onOpen={go}
                    onAdded={() => setImported((n) => n + 1)}
                    title="Add files, pages or text"
                  />
                  <ImportActivity sel={sel} bump={imported} onOpen={go} />
                </div>
              </div>
            ) : section === "home" ? (
              <Home
                key={selKey}
                tabs={homeTabs}
                sel={sel}
                scope={sel.team ? `Team ${sel.team}` : orgLabel || org}
                me={me?.user}
                admin={admin}
                can={can}
                href={(f, options) => {
                  const o = new URLSearchParams(options);
                  return `${toHash(f)}${o.size ? `?${o}` : ""}`;
                }}
                connect={connect}
                onSummary={onSummary}
                waiting={waiting}
                // The "Add to memory" control, where the transport can learn and the reader may write. The dream's
                // summary is Home's own read (an admin's).
                addToMemory={
                  learns ? <AddToMemoryDialog sel={sel} /> : undefined
                }
              />
            ) : section === "ask" ? (
              <Agent
                sel={sel}
                onFocus={go}
                teams={can.teams ? teams : []}
                onScope={(team, then) => {
                  choose({ team, branch: sel.branch });
                  if (then) go(then);
                }}
                connect={connect}
                addToMemory={
                  learns ? <AddToMemoryDialog sel={sel} /> : undefined
                }
              />
            ) : section === "search" ? (
              <>
                <form
                  className="retrieval"
                  role="search"
                  onSubmit={(e) => {
                    e.preventDefault();
                    if (!query.trim()) return;
                    // A new query keeps the search's filters (dates, person), not its tab.
                    const o = optionsOf(location.hash);
                    const keep = new URLSearchParams(
                      [...o].filter(([k]) => ["from", "to", "person"].includes(k)),
                    );
                    const h = `${toHash({ kind: "search", query: query.trim() })}${keep.size ? `?${keep}` : ""}`;
                    if (h !== location.hash) {
                      if (!wide) setDrawer(false);
                      navigate(`${location.pathname}${location.search}${h}`);
                    }
                  }}
                >
                  <div className="search-box retrieval-box">
                    <Icon name="search" size={16} />
                    <input
                      ref={searchRef}
                      type="search"
                      placeholder="Search PRs, people, customers, decisions"
                      value={query}
                      onChange={(e) => setQuery(e.target.value)}
                      aria-label="Search memory"
                    />
                    <span className="kbd">⌘K</span>
                  </div>
                  <button
                    className="btn btn-primary"
                    type="submit"
                    disabled={!query.trim()}
                  >
                    Search
                  </button>
                </form>
                {focus?.kind === "search" && focus.query ? (
                  <UniversalSearch
                    key={`${selKey}:${focus.query}`}
                    query={focus.query}
                    sel={sel}
                    onFocus={go}
                    admin={admin}
                  />
                ) : (
                  <div className="retrieval-start">
                    <div className="eyebrow">Search</div>
                    <h1 className="title">
                      Search everything your team knows
                    </h1>
                    <p className="muted">
                      PRs, decisions, Slack threads, tickets, advice, skills
                      and Claude Code sessions, in one search. What you name
                      comes first. Searches read as you, so they find what
                      you can read.
                    </p>
                  </div>
                )}
              </>
            ) : section === "context" ? (
              <ContextView key={selKey} sel={sel} />
            ) : section === "schema" ? (
              <SchemaView
                schema={schema}
                retry={retrySchema}
                sel={sel}
                type={focus?.kind === "schema" ? focus.type : undefined}
                canBrowse={canBrowse}
                onFocus={go}
              />
            ) : (
              // Skills and Sessions: the Explorer's own folder, on a page of its own.
              <>
                {section === "skills" && can.repoSkills && (
                  <button
                    type="button"
                    className="rs-crumb"
                    onClick={() => go({ kind: "repo-skills" })}
                  >
                    ← All skills
                  </button>
                )}
                {crumbs}
                {focus?.kind === "skill" &&
                  can.repoSkills &&
                  focus.path[0] === "skills" && (
                    <SkillReviewCard
                      key={`${selKey}:${focus.path.join("/")}`}
                      sel={sel}
                      skillKey={focus.path.join("/")}
                      onOpen={go}
                    />
                  )}
                {(() => {
                  const folder = (
                    <Inspector
                      focus={
                        focus?.kind === "skill" || focus?.kind === "folder"
                          ? focus
                          : {
                              kind: "folder",
                              path: [
                                section === "sessions" ? "sessions" : "skills",
                              ],
                            }
                      }
                      sel={sel}
                      onFocus={go}
                      schema={types}
                    />
                  );
                  // Traces (`sessions`, or one agent's, `sessions/<agent>`; not the ended days): the reader's sessions
                  // as a list, each with the advice it was given, the one picked traced beside it.
                  return tracesView ? (
                    <Traces
                      key={selKey}
                      sel={sel}
                      whose={tracesWhoseOf(hash, admin, !!tracesPath[1])}
                      user={optionsOf(hash).get("user") ?? undefined}
                      agent={tracesPath[1]}
                      onTrace={(id) => go({ kind: "conversation", id })}
                      onEpisode={(id) => go({ kind: "episode", id })}
                      // A person picked narrows the view open (All or Team), keeping its Whose and window.
                      onUser={(user) => {
                        const now = optionsOf(location.hash);
                        const show = now.get("show") === "team" ? "team" : "all";
                        toTraces({ show, user, days: now.get("days") });
                      }}
                      onAgent={(a) =>
                        go({ kind: "folder", path: ["sessions", a] })
                      }
                      onWhose={admin ? tracesWhose : undefined}
                      onAdvice={(lesson) => go({ kind: "learned", lesson })}
                    />
                  ) : (
                    folder
                  );
                })()}
              </>
            )}
          </div>
        </section>
      </div>
    );
  }

  return (
    <Frame root={root} write={can.write} label={orgLabel}>
      {nav}
      <div className="memory">{body}</div>
    </Frame>
  );
}

export interface MemoryPlaygroundProps {
  /** How it reaches the memory, as `MemoryStudio`'s. */
  transport: Transport;
  /** The org whose memory is asked. */
  org: string;
  /** What it calls the org to people; the org's name unless given. */
  orgLabel?: string;
  /** Light, dark, or the system's (`system`). */
  theme?: "light" | "dark" | "system";
  /** Where the host connects a source and an agent, for an empty memory's first step. */
  connect?: { sources?: string; agents?: string };
  /** The page that shows the whole Studio: what an answer cites opens there, at its own view. */
  studio?: string;
  /** Its own "Playground" title and line, off where the host's page names it already. */
  heading?: boolean;
  /** Whether the settings rail starts open, where this reader hasn't opened or closed it before. */
  settings?: boolean;
  /** Told each time a question is answered. */
  onAnswer?: () => void;
  /**
   * Under the latest answer, an offer to ask the same question without memory, side by side: for a first run, where
   * the difference memory makes is the point. Off by default; the composer's compare toggle is always there.
   */
  offerWithoutMemory?: boolean;
}

/**
 * The Playground on its own, for a host's page that is not the Studio (a first run's "Ask a question"): the same
 * conversation, settings, comparison and cited answers as the Studio's Ask, without its sections. What an answer
 * cites opens in the Studio at `studio`.
 */
export function MemoryPlayground({
  transport,
  org,
  orgLabel,
  theme = "system",
  connect,
  studio,
  heading = true,
  settings = true,
  onAnswer,
  offerWithoutMemory = false,
}: MemoryPlaygroundProps) {
  setTransport(transport);
  const [caps, setCaps] = useState<{
    of: Transport;
    org: string;
    caps: Resolved;
  } | null>(null);
  useEffect(() => {
    let live = true;
    void probe(transport, { org }).then(
      (c) => live && setCaps({ of: transport, org, caps: c }),
    );
    return () => {
      live = false;
    };
  }, [transport, org]);
  const can: Resolved =
    caps?.of === transport && caps.org === org ? caps.caps : given(transport);
  const sel = useMemo<Selection>(() => ({ org }), [org]);
  const root = {
    className: "memory-studio memory-playground",
    "data-studio-theme": theme,
  };
  return (
    <Frame root={root} write={can.write} label={orgLabel}>
      <div className="memory">
        <div className="pane">
          <div className="pane-inner pane-fill">
            <Agent
              sel={sel}
              heading={heading}
              settings={settings}
              onAnswer={onAnswer}
              offerWithoutMemory={offerWithoutMemory}
              connect={connect}
              onFocus={(f) => {
                if (studio) location.assign(`${studio}${toHash(f)}`);
              }}
            />
          </div>
        </div>
      </div>
    </Frame>
  );
}

/** Whether a media query matches, kept up to date as the window changes. */
function useMedia(query: string): boolean {
  return useSyncExternalStore(
    (on) => {
      if (typeof matchMedia !== "function") return () => {};
      const m = matchMedia(query);
      m.addEventListener("change", on);
      return () => m.removeEventListener("change", on);
    },
    () => typeof matchMedia !== "function" || matchMedia(query).matches,
  );
}

/** The Explorer's two views: the context tree and the graph of the same memory. */
function ExplorerTabs({
  on,
  go,
}: {
  on: "tree" | "graph";
  go: (f: Focus) => void;
}) {
  const tab = (
    id: "tree" | "graph",
    label: string,
    icon: string,
    to: Focus,
  ) => (
    <button
      role="tab"
      aria-selected={on === id}
      className={`explorer-tab ${on === id ? "on" : ""}`}
      onClick={() => on !== id && go(to)}
    >
      <Icon name={icon} size={14} /> {label}
    </button>
  );
  return (
    <div className="explorer-tabs" role="tablist" aria-label="Explorer">
      {tab("tree", "Context tree", "explorer", { kind: "folder", path: [] })}
      {tab("graph", "Graph", "entity", { kind: "graph" })}
    </div>
  );
}


