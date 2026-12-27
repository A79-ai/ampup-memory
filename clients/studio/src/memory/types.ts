// What memstore's /browse, /me and /search answer (see README, "Browsing memory as a tree").

export type Kind = "folder" | "episode" | "entity" | "skill" | "skill_index" | "advice";

export type Child = {
  name: string;
  kind: Kind;
  path: string[];
  count?: number;
  latest?: number | null;
  episode_id?: string;
  occurred_at?: number;
  entity?: string;
  /** A compiled skill's line in its goal's routing index: when it applies. */
  when?: string | null;
  /** In `entities/<type>`, `sessions/` and `advice/`: what to show for the name (an entity's name or a note's first
   * line, a session's first request, a piece of advice's situation). */
  title?: string;
  /** A piece of advice's standing: `served`, `needs backing`, `held` or `merged`. */
  status?: string;
  runs?: number;
  learned_at?: number | null;
  /** In `skills/` grouped by where each comes from: the skill's key in Skills' list, which opens its page. */
  skill?: string;
};

/** `advice/<space>/<category>/<situation>`: one piece of advice, as `/browse` lists it with its note. */
export type AdviceView = {
  path: string[];
  advice: {
    space: string;
    key: string;
    category: string;
    situation: string;
    when?: string | null;
    text?: string;
    runs?: number;
    wrong?: number;
    learned_at?: number | null;
    note_id?: string | null;
    ratified?: boolean;
    needs_backing?: string | null;
    merged_into?: string | null;
  };
  /** Every version of its note the reader may read, newest first (the first is the one above). */
  history?: DocVersion[];
};

/** One version of an engine document (a note, a compiled skill): read in full with the `episode` op. */
export type DocVersion = { episode_id: string; occurred_at: number; title: string };

export type Listing = {
  path: string[];
  children: Child[];
  next: string | null;
  /** What the listed folder is called, where the console names it (a Slack channel's `#name` for its id). */
  title?: string;
};

export type Fact = {
  fact_id: string;
  entity: string;
  predicate: string;
  value: string;
  valid_from: number;
  valid_to: number | null;
  source_episodes: string[];
  quote: string | null;
  score?: number;
  /** The search's mark on a hit that is not a close match; absent when it is one (or from a server before it). */
  weak?: boolean;
  /**
   * With the graph ranking, on a hit of a search that names an entity: 0 for that entity's facts, 1 for those of
   * what is one link from it; `score`, its merged score before the groups were set apart. Absent on the rest.
   */
  graph?: { distance: number; score?: number };
};

export type EntityView = { path: string[]; entity: string; facts: Fact[] };

/** One step of an AIP step graph (v0.3). */
export type AipStep = {
  name: string;
  description?: string;
  inputs?: { name: string }[];
  outputs?: { name: string }[];
};

export type Aip = {
  aip?: string;
  name?: string;
  purpose?: string;
  trigger_when?: string[];
  do_not_use_when?: string[];
  steps?: AipStep[];
  source_ids?: string[];
};

/** `skills/<name>`: a compiled skill (with its AIP graph, null before it has one) or a routing index. */
export type SkillView = {
  path: string[];
  name: string;
  kind: "skill" | "skill_index";
  markdown: string;
  episode_id?: string;
  occurred_at?: number;
  aip?: Aip | string | null;
  /** The episodes the skill was compiled from that the reader may read, and how many more they may not. */
  sources?: { episode_id: string; name: string }[];
  sources_hidden?: number;
  /** Every version of the skill the reader may read, newest first (the first is the one shown). */
  history?: DocVersion[];
};

/** A branch of the scope, with how many compiled skills the reader may read on it. */
export type Branch = { name: string; skills: number | null };

export type EpisodeView = {
  episode_id: string;
  source: string;
  path: string[];
  occurred_at: number;
  /** What its type says it is called (a call's recorder title), when it says. */
  title?: string | null;
  about: string[];
  body: string;
  truncated: boolean;
  facts: Fact[];
  /** When it reached memory (µs); absent from a server before it said so. */
  recorded_at?: number;
  /** Who may read it, as its ACL names them (`user:…`, `group:…`, `*`); absent from a server before it said so. */
  readers?: string[];
};

/** What a record's text says of it, where it says (the server's `arrivals::Says`). */
export type EpisodeSays = {
  title?: string;
  /** Who wrote it or took part, its author first; `name` is empty where only their id is known. */
  people?: { id?: string; name: string }[];
  /** A pull request's or ticket's state, a CRM record's stage. */
  state?: string;
  priority?: string;
  /** The company a ticket reports for. */
  customer?: string;
  minutes?: number;
  amount?: number;
};

/** A source record as the Episodes page lists it (`/browse {op: "episodes"}`). */
export type EpisodeRow = {
  episode_id: string;
  source: string;
  /** What its source starts with (`slack`, `github`). */
  kind: string;
  /** What it is called: its type's title (a call's), else its first line. */
  title?: string | null;
  /** Its first line, where its title is its type's own and says something else. */
  line?: string | null;
  occurred_at: number;
  recorded_at: number;
  about: string[];
  /** The facts citing it that the reader may read. */
  facts: number;
  says?: EpisodeSays | null;
  /** The ids of a pull request's reviews and review threads, oldest first. */
  parts?: string[] | null;
};

/** A page of source records, with what the filters take in all. */
export type EpisodeList = {
  episodes: EpisodeRow[];
  count: number;
  /** Those of the last seven days. */
  week: number;
  /** When the newest happened (µs). */
  latest: number | null;
  /** How many of each kind, before `kind` narrows them. */
  kinds: { kind: string; count: number; latest: number }[];
  /** The sources holding the most of them, each a source without its last segment. */
  groups: { source: string; count: number }[];
  cursor: string | null;
  /** The accounts most of the last seven days' records are about, most first. */
  busiest?: { about: string[] } | null;
  /** Asked for with `people: true`: whom these records are about, most first. An older server leaves it out. */
  people?: Named[] | null;
};

/** A person or company to list records by: `id` is what `about` takes, a name where a record's text gives no id. */
export type Named = { id: string; name?: string; company?: boolean; count: number; latest: number };

export type Me = {
  user: string;
  groups: string[];
  scope: string | null;
  refused: string | null;
  memberships: Record<string, { teams?: string[] } | unknown>;
};

/** Which memory is read: the org's own or one of its teams', on a branch. */
export type Selection = { org: string; team?: string; branch?: string };

/** What the page shows: the Explorer's focus, a search, the Tools, the schema or the goals. */
export type Focus =
  /** Home: what changed in the memory, what it answered, what needs the reader. */
  | { kind: "home" }
  /** Import: add files (text, PDF, Word, recordings) or pasted text to the memory. */
  | { kind: "import" }
  /** About you: what the reader's agents should know of them (about.tsx). */
  | { kind: "about" }
  /** Team usage: what everyone's agents use and how it goes, for the org's admins (studio/TeamUsage.tsx). */
  | { kind: "team-usage" }
  /** Your usage: the reader's own, or, for an admin, one person's (`person`, their id). */
  | { kind: "usage"; person?: string }
  /** Repo skills: a connected repository's own skills, how they did, and the revisions proposed for them. */
  | { kind: "repo-skills"; skill?: string }
  /** Revisions proposed: every skill whose newest review proposes a change. */
  | { kind: "skill-proposals"; skill?: string }
  | { kind: "folder"; path: string[] }
  | { kind: "entity"; path: string[] }
  | { kind: "skill"; path: string[] }
  | { kind: "episode"; id: string }
  /** Episodes: every source record the reader may read, newest first; one is `episode` above, read beside the list. */
  | { kind: "episodes" }
  | { kind: "search"; query: string }
  | { kind: "tools"; tool?: string }
  | { kind: "schema"; type?: string }
  | { kind: "goals" }
  /** Context: who the org and the selected team are, in markdown, read first by extraction, learning and judging. */
  | { kind: "context" }
  | { kind: "handover" }
  | { kind: "advice" }
  /** What it learned, a lesson picked (`lessonId` in studio/Learned.tsx). */
  | { kind: "learned"; lesson?: string }
  | { kind: "serving" }
  /** OpenTelemetry: the model-call traces' dashboard, prompts, review queues, test sets, alerts and connection. */
  | { kind: "telemetry" }
  | { kind: "branches" }
  | { kind: "owners" }
  | { kind: "gaps" }
  | { kind: "conversation"; id: string }
  | { kind: "ask"; question: string; parts?: string }
  | { kind: "agent" }
  | { kind: "review"; proposal?: string }
  | { kind: "graph"; entity?: string }
  /** Facts: every entity the reader may read, rolled up with how many facts it holds, one picked (`entities/<type>/<key>`). */
  | { kind: "facts"; entity?: string[] }
  /** Waiting: what paired apps asked a local memory to remember, held for the person's approval. */
  | { kind: "held" }
  /** Traces, one member's read by its id: in an org that opens its members' traces to each other (`open_traces`). */
  | { kind: "open-traces"; trace?: string }
  /** Feed: the memory's open agent sessions right now, while the org's live feed is on (studio/Feed.tsx). */
  | { kind: "feed" };

/** A predicate as a schema declares it: its value type, cardinality, allowed values or the types it refers to. */
export type Predicate = {
  type: string;
  card?: "one" | "many";
  values?: string[];
  to?: string[];
  unit?: string;
  description?: string;
};
export type TypeDef = { description?: string; predicates?: Record<string, Predicate> };
export type Schema = {
  name?: string;
  version?: number;
  description?: string;
  mode?: "strict" | "open";
  types?: Record<string, TypeDef>;
  /** What the memory extracts with it: which episodes, by their source prefixes. */
  extract?: { sources?: { prefixes?: string[] } };
};

/** A predicate in the org's schema, and where it comes from: the base schema, or the goal whose slice adds it. */
export type OrgPredicate = Predicate & { from: string };
export type OrgType = { description?: string; from: string; predicates: Map<string, OrgPredicate> };
