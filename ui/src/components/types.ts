// What memstore's /browse, /me and /search answer (see README, "Browsing memory as a tree").

export type Kind = "folder" | "episode" | "entity";

export type Child = {
  name: string;
  kind: Kind;
  path: string[];
  count?: number;
  latest?: number | null;
  episode_id?: string;
  occurred_at?: number;
  entity?: string;
};

export type Listing = { path: string[]; children: Child[]; next: string | null };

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
};

export type EntityView = { path: string[]; entity: string; facts: Fact[] };

export type EpisodeView = {
  episode_id: string;
  source: string;
  path: string[];
  occurred_at: number;
  about: string[];
  body: string;
  truncated: boolean;
  facts: Fact[];
};

export type Me = {
  user: string;
  groups: string[];
  scope: string | null;
  refused: string | null;
  memberships: Record<string, { teams?: string[] } | unknown>;
};

/** Which memstore (a `memstore-*` namespace on GKE) and, within it, which org or team. */
export type Selection = { ns?: string; scope?: string; org?: string; team?: string };

export type Namespace = { namespace: string; serving: boolean };

/** What the inspector shows. */
export type Focus =
  | { kind: "folder"; path: string[] }
  | { kind: "entity"; path: string[] }
  | { kind: "episode"; id: string }
  | { kind: "search"; query: string }
  | { kind: "tools"; tool?: string };
