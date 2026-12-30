// Review: one inbox for everything that changes the memory without a person typing it. "Needs you" (changes
// waiting for your approval, the dream's decisions it wasn't sure of, facts that disagree), "Done automatically"
// (what the dream and the team share did on their own, each with why and Undo), "History" (what was taken back
// or decided). Then the owners' review: one proposal (each row as before → after, the evidence you may read, who else must approve,
// your decision), the owned entities (an admin assigns, the owner hands on), the facts that disagree
// (the owner or an admin keeps one or writes the right value), and the owner panel an entity's page
// shows. Modelled on an approvals inbox: requests, not rows; completed ones stay as the record.
import { useCallback, useEffect, useMemo, useState } from "react";
import { ApiError, call, keep, keptAs, refused } from "./api";
import { setOptions, useChoice, useFlag } from "./hashOptions";
import { usePoll } from "./poll";
import { ago, entityName, humanize, when } from "./format";
import {
  entityFocus,
  needsMe,
  review,
  STATUS_BADGE,
  STATUS_WORD,
  titleOf,
  type Change,
  type Conflict,
  type ConflictCheck,
  type ConflictRow,
  type ConflictRowPage,
  type ConflictSide,
  type DreamDecision,
  type DreamKind,
  type DreamList,
  type DreamPass,
  type DreamStatus,
  type DreamView,
  type EvidenceRef,
  type Owner,
  type ProposalStatus,
  type ProposalSummary,
  type Resolution,
  type Settled,
  type Review as ReviewView,
} from "./review-api";
import { closedValues, ValueField } from "./schema";
import type { Focus, OrgType, Selection } from "./types";
import { CopyId, EmptyState, ErrorState, Icon, Skeleton } from "./ui";
import { useCanWrite } from "./writes";
import { READS_ONLY } from "../transport";
import "./review.css";

const errorOf = (e: unknown) =>
  e instanceof ApiError && e.status === 404
    ? "It isn't here, or you can't read it."
    : e instanceof Error
      ? e.message
      : String(e);

/**
 * A read, done again on `reload`; `data` stays while a fresh read replaces it. With a `name`, what this page last read
 * under it (and `deps`) shows until then, when it is opened again.
 */
function useRead<T>(load: () => Promise<T>, deps: unknown[], name?: string) {
  const as = name && `review:${name}:${JSON.stringify(deps)}`;
  const [s, setS] = useState<{ data?: T; error?: string; loading: boolean }>(() => ({
    data: as ? keptAs<T>(as) : undefined,
    loading: true,
  }));
  const [n, setN] = useState(0);
  useEffect(() => {
    let live = true;
    setS((x) => ({ ...x, loading: true }));
    (as ? keep(as, load) : load()).then(
      (data) => live && setS({ data, loading: false }),
      (e: unknown) => live && setS((x) => ({ data: refused(e) ? undefined : x.data, error: errorOf(e), loading: false })),
    );
    return () => {
      live = false;
    };
  }, [...deps, n]);
  return { ...s, reload: useCallback(() => setN((x) => x + 1), []) };
}

/* ---------- small pieces ---------- */

/** A skill whose newest revision (the dream's, or one an admin asked for) nobody has acted on: the Skills page's
 * Needs attention. */
type SkillWaiting = {
  key: string;
  name: string;
  origin: "repo" | "imported" | "compiled";
  repo?: string | null;
  proposal?: { verdict?: string; stale?: boolean; pr?: { state?: string } | null } | null;
};
type SkillsWaiting = { skills: SkillWaiting[]; total: number };
const SKILLS_SHOWN = 20;
const waits = (p: SkillWaiting["proposal"]) =>
  !!p && p.verdict === "revise" && !p.stale && p.pr?.state !== "merged";
/** The skills waiting, the newest page of them, and how many in all. An engine before the list's paging answers
 * every skill and no count: those it would list are kept. */
const skillsWaiting = (sel: Selection): Promise<SkillsWaiting> =>
  call<{ skills: SkillWaiting[]; attention_total?: number }>(sel, "skills", {
    op: "list",
    attention: true,
    limit: SKILLS_SHOWN,
  }).then((r) => {
    const skills = typeof r.attention_total === "number" ? r.skills : r.skills.filter((x) => waits(x.proposal));
    return { skills: skills.slice(0, SKILLS_SHOWN), total: r.attention_total ?? skills.length };
  });
const revisionsSaid = (n: number) => `${n.toLocaleString()} skill ${n === 1 ? "revision" : "revisions"} waiting`;

function StatusBadge({ status }: { status: ProposalStatus }) {
  return (
    <span className={`badge ${STATUS_BADGE[status] ?? ""}`}>{STATUS_WORD[status] ?? status}</span>
  );
}

/** A person: "you", or their address. */
function Who({ user, me }: { user: string; me?: string }) {
  return user === me ? <b>you</b> : <span>{user}</span>;
}

/** Who wrote the draft: a person, or an actor such as an extractor (mono: it is an id). */
function Author({ by, me }: { by: string; me?: string }) {
  if (/^[^@\s:/]+@[^@\s/]+$/.test(by)) return <Who user={by} me={me} />;
  const model = /^extract:([^@/]+)/.exec(by)?.[1];
  return (
    <span className="mono" title={by}>
      {model ? `extract:${model}…` : by}
    </span>
  );
}

/** Who records a decision the org's decisions model made (memstore's own reviewer, not a person). */
const AUTO_REVIEWER = "memstore:auto-review";

/** Who decided a proposal: a person, or the automatic review in words. */
function Decider({ user, me }: { user: string; me?: string }) {
  return user === AUTO_REVIEWER ? <span>The automatic review</span> : <Who user={user} me={me} />;
}

/** A decision's note as a reader takes it: the automatic review's record ("decided by <model>, 90% sure") says how
 * sure it was, the model on hover; a person's note as they wrote it. */
function DecisionNote({ d }: { d: { user: string; note?: string } }) {
  if (!d.note) return null;
  const auto = d.user === AUTO_REVIEWER ? /^decided by (.+), (\d+)% sure$/.exec(d.note) : null;
  if (auto) return <span title={`Decided by the model ${auto[1]}`}> ({auto[2]}% sure)</span>;
  return <>: “{d.note}”</>;
}

/** A proposal's draft branch in words. The engine names the branches it opens itself (resolving a conflict, an
 * admin's fact, what extraction held for the owners); a person's branch keeps its name. */
function BranchLabel({ branch }: { branch: string }) {
  const said = branch.startsWith("resolve-")
    ? "From resolving a conflict"
    : branch.startsWith("fact-")
      ? "A fact an admin added"
      : branch.startsWith("held-")
        ? "Held from extraction for its owners"
        : null;
  return <span>{said ?? "A proposed change"}</span>;
}

const STALE_TEXT: Record<string, string> = {
  draft_changed: "The draft changed after the review opened.",
  base_changed: "The memory under this draft changed on main.",
  ownership_changed: "The owners of what it changes were changed.",
};

/* ---------- the section ---------- */

export function ReviewSection({
  sel,
  me,
  admin,
  proposal,
  schema,
  onFocus,
}: {
  sel: Selection;
  /** The signed-in person as memstore names them; undefined while unknown. */
  me?: string;
  admin: boolean;
  /** The proposal open, or none for the inbox. */
  proposal?: string;
  /** The org's schema: the right value of an attribute it closes is picked from its values. */
  schema?: Map<string, OrgType>;
  onFocus: (f: Focus) => void;
}) {
  // Keyed by proposal (and org/team): a decision's result, a half-written note and the last read belong to the
  // proposal they were made on. Without the key, following a link from one proposal to another kept showing the
  // first one, decided, under the second one's address.
  if (proposal)
    return (
      <ProposalPane
        key={JSON.stringify([sel.org, sel.team, proposal])}
        sel={sel}
        id={proposal}
        me={me}
        admin={admin}
        onFocus={onFocus}
      />
    );
  return <Inbox sel={sel} me={me} admin={admin} schema={schema} onFocus={onFocus} />;
}

type Filter = "mine" | "others" | "published" | "rejected" | "stale" | "all";
const FILTERS: [Filter, string][] = [
  ["mine", "Needs you"],
  ["others", "Waiting on others"],
  ["published", "Published"],
  ["rejected", "Rejected"],
  ["stale", "Stale"],
  ["all", "All"],
];

function Inbox({
  sel,
  me,
  admin,
  schema,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  admin: boolean;
  schema?: Map<string, OrgType>;
  onFocus: (f: Focus) => void;
}) {
  const key = JSON.stringify([sel.org, sel.team]);
  const ps = useRead(() => review.proposals(sel), [key], "proposals");
  // Every conflict the reader may see, for the tab: only how many.
  const cs = useRead(() => review.conflictsSeen(sel), [key], "conflicts");
  // The conflicts on what the reader owns: Needs you lists a page of them as rows and counts them all, as Home does.
  const own = useRead(() => review.conflictRows(sel, { mine: true, limit: CONFLICT_PAGE }), [key], "own");
  // The dream's decisions are its builders' (an org admin's), who review the whole org's: counts and the last pass,
  // for the tabs and banner, and the first page of those waiting (Org review reads the rest a page at a time).
  const ds = useRead(
    () =>
      admin
        ? review.dream(sel, { status: "waiting", limit: WAITING_PAGE })
        : Promise.resolve(null),
    [key, admin],
    "dream",
  );
  // The reader's own of them, for Your review: an admin's, those resting only on what they read as a member; a
  // member's, those over their own memory (null where the server refuses them: a viewer, or a server from before it).
  const dsMine = useRead(
    () =>
      review.dream(sel, { view: "mine", status: "waiting", limit: WAITING_PAGE }).catch((e: unknown) => {
        if (!admin && refused(e)) return null;
        throw e;
      }),
    [key, admin],
    "mine",
  );
  // The skills the dream revised that wait on an admin, for Org review: a revision is the whole skill's, so it is
  // reviewed on the Skills page, with its changes and its diff; here, what waits and a way there.
  const sk = useRead(
    () => (admin ? skillsWaiting(sel) : Promise.resolve(null)),
    [key, admin],
    "skills",
  );
  const [view, setView] = useChoice(
    "tab",
    ["needs", "org", "done", "history", "proposals", "conflicts"] as const,
    "needs",
  );
  const [filter, setFilter] = useChoice(
    "filter",
    FILTERS.map(([k]) => k),
    "mine",
  );
  const buckets = useMemo(() => {
    const all = [...(ps.data ?? [])].sort((a, b) => (b.updated_at ?? 0) - (a.updated_at ?? 0));
    const mine = needsMe(all, me);
    const mineIds = new Set(mine.map((p) => p.id));
    return {
      mine,
      others: all.filter(
        (p) => (p.status === "pending_review" || p.status === "approved") && !mineIds.has(p.id),
      ),
      published: all.filter((p) => p.status === "published"),
      rejected: all.filter((p) => p.status === "rejected"),
      stale: all.filter((p) => p.status === "stale"),
      all,
    };
  }, [ps.data, me]);
  // Land on what needs the reader; when nothing does, on everything.
  useEffect(() => {
    if (ps.data && me && buckets.mine.length === 0 && filter === "mine") setFilter("all");
  }, [ps.data, me, buckets.mine.length, filter]);

  // What needs the reader: the proposals waiting on them, the dream's decisions waiting on what they read (an admin's
  // own), and every conflict on what they own. Each in all, not the page read. The whole org's dream decisions are
  // Org review's, as Home counts them.
  const needsN = buckets.mine.length + (dsMine.data?.counts.waiting ?? 0) + (own.data?.total ?? 0);
  const orgN = (ds.data?.counts.waiting ?? 0) + (sk.data?.total ?? 0);
  const tab = (id: typeof view, label: string, n?: number, nTitle?: string) => (
    <button
      role="tab"
      aria-selected={view === id}
      className={view === id ? "rv-view-on" : ""}
      onClick={() => setView(id)}
    >
      {label}
      {n ? (
        <span className="rv-n" title={nTitle}>
          {n.toLocaleString()}
        </span>
      ) : null}
    </button>
  );
  // Whose decisions Done automatically and History list: the org's for an admin, a member's own.
  const done = admin ? ds : dsMine;
  const reloadAll = () => {
    ps.reload();
    cs.reload();
    own.reload();
    ds.reload();
    dsMine.reload();
    sk.reload();
  };
  // Refresh also reads the dream's lists afresh (a card acted on otherwise stays put, showing its new state).
  const [fresh, setFresh] = useState(0);
  const views = (
    <div className="rv-views" role="tablist" aria-label="Review">
      {tab("needs", admin ? "Your review" : "Needs you", needsN)}
      {admin && tab("org", "Org review", orgN)}
      {tab(
        "done",
        "Done automatically",
        done.data?.counts.applied,
        done.data ? `Applied on its own: ${appliedSaid(dreamState(done.data))}` : undefined,
      )}
      {tab("history", "History")}
      <span className="rv-views-gap" aria-hidden />
      <button
        role="tab"
        aria-selected={view === "proposals"}
        className={view === "proposals" ? "rv-view-on" : ""}
        onClick={() => setView("proposals")}
      >
        Proposals
        {buckets.mine.length > 0 && (
          <span className="rv-n">{buckets.mine.length.toLocaleString()}</span>
        )}
      </button>
      {/* Where no model reads the memory for facts, the tab is there only while something is to settle. */}
      {(view === "conflicts" || !cs.data || cs.data.extracting || cs.data.total > 0) && (
        <button
          role="tab"
          aria-selected={view === "conflicts"}
          className={view === "conflicts" ? "rv-view-on" : ""}
          onClick={() => setView("conflicts")}
        >
          Conflicts
          {cs.data?.total ? <span className="rv-n">{cs.data.total.toLocaleString()}</span> : null}
        </button>
      )}
    </div>
  );
  const banner = admin && (
    <DreamBanner
      sel={sel}
      list={ds.data ?? undefined}
      skills={sk.data?.total}
      onChanged={reloadAll}
    />
  );
  if (view === "needs" || view === "org" || view === "done" || view === "history")
    return (
      <section className="rv">
        <Head
          title={
            view === "needs"
              ? "What needs you"
              : view === "org"
                ? "What waits for the org's review"
                : view === "done"
                ? "What the memory did on its own"
                : "What was decided"
          }
          tools={
            <button className="btn" onClick={() => {
                reloadAll();
                setFresh((x) => x + 1);
              }} disabled={ps.loading || cs.loading || own.loading}>
              <Icon name="refresh" size={14} /> Refresh
            </button>
          }
        />
        <p className="lede">
          {view === "needs"
            ? `Changes waiting for your approval, decisions the dream wasn't sure of about ${admin ? "what you read yourself" : "your own memory"}, and facts that disagree. Everything else the memory did on its own is under Done automatically, each with Undo.`
            : view === "org"
              ? "Every decision the dream wasn't sure of across the org, whoever's memory it rests on, private notes included. As an org admin you may apply or dismiss any of them."
              : view === "done"
              ? !admin
                ? "What the dream did to your own memory, which only you read: it ends facts a newer one replaced, links facts that say the same thing and learns the other names things go by. Each change says why; Undo takes back that one, and the dream won't make it again."
                : "The dream tidies the memory as facts arrive: it ends facts a newer one replaced, links facts that say the same thing and learns the other names things go by. When several people say the same thing, it's shared with the team. Each change says why; Undo takes back that one, and the dream won't make it again."
              : "Decisions taken back or let go, and proposals decided. Apply brings one back."}
        </p>
        {views}
        {banner}
        {view === "org" && admin && sk.data && (
          <SkillRevisions data={sk.data} onFocus={onFocus} />
        )}
        {view === "needs" || (view === "org" && admin) ? (
          <NeedsYou
            key={view}
            sel={sel}
            me={me}
            admin={admin}
            dreamView={view === "org" ? "org" : "mine"}
            mine={view === "org" ? [] : buckets.mine}
            proposalsLoading={view === "org" ? false : !ps.data}
            dream={view === "org" ? ds : dsMine}
            conflicts={own}
            allConflicts={cs.data?.total}
            schema={schema}
            onSeeConflicts={(mine) => {
              setView("conflicts");
              setOptions({ mine: mine ? "1" : null });
            }}
            onChanged={reloadAll}
            onFocus={onFocus}
          />
        ) : !admin && dsMine.data === undefined && !dsMine.error ? (
          <Skeleton rows={3} title={false} />
        ) : !admin && !dsMine.data ? (
          <EmptyState icon="lock" title="Only the org's admins see this">
            What the dream did, and Undo, are for the people who set up and look after this
            memory.
          </EmptyState>
        ) : view === "done" ? (
          <DreamList
            key={`done:${key}:${fresh}`}
            sel={sel}
            me={me}
            view={admin ? "org" : "mine"}
            status="applied"
            onChanged={reloadAll}
            onFocus={onFocus}
          />
        ) : (
          <>
            <DreamList
              key={`history:${key}:${fresh}`}
              sel={sel}
              me={me}
              view={admin ? "org" : "mine"}
              status={["undone", "dismissed", "released"]}
              onChanged={reloadAll}
              onFocus={onFocus}
            />
            <div className="h-section rv-tight">Proposals decided</div>
            {!ps.data ? (
              <Skeleton rows={2} title={false} />
            ) : buckets.published.length + buckets.rejected.length === 0 ? (
              <p className="muted rv-small">No proposal has been decided yet.</p>
            ) : (
              <div className="card rv-rows">
                {[...buckets.published, ...buckets.rejected]
                  .sort((a, b) => (b.updated_at ?? 0) - (a.updated_at ?? 0))
                  .slice(0, 20)
                  .map((p) => (
                    <ProposalRow key={p.id} p={p} me={me} onFocus={onFocus} />
                  ))}
              </div>
            )}
          </>
        )}
      </section>
    );
  if (view === "conflicts")
    return (
      <section className="rv">
        <Head
          title="Facts that disagree"
          tools={
            <button className="btn" onClick={cs.reload} disabled={cs.loading}>
              <Icon name="refresh" size={14} /> Refresh
            </button>
          }
        />
        <p className="lede">
          Two sources say different things about one attribute that holds a single value. The
          entity's owner, or an org admin, keeps one or writes the right value; the other ends and
          stays as history. Where your org allows it, so may someone whose own note is one of them.
        </p>
        {views}
        <Conflicts
          sel={sel}
          me={me}
          admin={admin}
          count={cs}
          schema={schema}
          onFocus={onFocus}
        />
      </section>
    );
  if (ps.error && !ps.data) {
    const old = /unknown op|not supported|unexpected op/i.test(ps.error);
    return (
      <section>
        <Head />
        {old ? (
          <EmptyState icon="lock" title="Owner review isn't on this server yet">
            It arrives with the next engine release; until then nothing is held back for review.
          </EmptyState>
        ) : (
          <ErrorState message={ps.error} onRetry={ps.reload} />
        )}
      </section>
    );
  }
  const shown = buckets[filter];
  return (
    <section className="rv">
      <Head
        tools={
          <button className="btn" onClick={ps.reload} disabled={ps.loading}>
            <Icon name="refresh" size={14} /> Refresh
          </button>
        }
      />
      <p className="lede">
        A change to an owned entity waits here until each of its owners approves that exact
        revision. Until then main is unchanged and agents keep answering from what was approved.
      </p>
      {views}
      <div className="rv-layout">
        <div className="rv-main">
          <div className="rv-filters" role="tablist" aria-label="Filter proposals">
            {FILTERS.map(([k, label]) => (
              <button
                key={k}
                role="tab"
                aria-selected={filter === k}
                className={`chip ${filter === k ? "chip-on" : ""}`}
                onClick={() => setFilter(k)}
              >
                {label}
                {buckets[k].length > 0 && (
                  <span className="rv-n">{buckets[k].length.toLocaleString()}</span>
                )}
              </button>
            ))}
          </div>
          {!ps.data ? (
            <Skeleton rows={3} title={false} />
          ) : shown.length === 0 ? (
            <EmptyState
              icon="check"
              title={
                filter === "mine"
                  ? "Nothing waits on you"
                  : filter === "all"
                    ? "No proposals yet"
                    : `Nothing ${FILTERS.find(([k]) => k === filter)?.[1].toLowerCase()}`
              }
            >
              {filter === "all" && "The first change to an owned entity opens one."}
            </EmptyState>
          ) : (
            <div className="card rv-rows">
              {shown.map((p) => (
                <ProposalRow key={p.id} p={p} me={me} onFocus={onFocus} />
              ))}
            </div>
          )}
        </div>
        <aside className="rv-rail" aria-label="Owned entities">
          <OwnersCard sel={sel} me={me} admin={admin} proposals={ps.data} onFocus={onFocus} />
          <div className="card card-pad rv-how">
            <div className="h-section">What approval means</div>
            <ul>
              <li>
                <Icon name="lock" size={13} /> An owner approves one exact revision. If the draft,
                the memory under it or the owners change, the approval is void and a new review
                opens.
              </li>
              <li>
                <Icon name="user" size={13} /> Approving doesn't widen access: a reviewer sees only
                the evidence they could already read.
              </li>
            </ul>
          </div>
        </aside>
      </div>
    </section>
  );
}

/* ---------- by entity ---------- */

/** One thing an entity's card lists: a proposal, a conflict over one attribute, or a dream decision with those that
 * do exactly the same ([`sameSuggestions`]). */
type Pending =
  | { t: "proposal"; p: ProposalSummary }
  | { t: "conflict"; row: ConflictRow }
  | { t: "dream"; d: DreamDecision; same: DreamDecision[] };
type DreamItem = Extract<Pending, { t: "dream" }>;

/** The card of what changes no one thing: a schema, or the memory's passages (a share, a prune). */
const NO_ENTITY = "";

/** The thing a pending change is about: a proposal's first entity, a conflict's, a decision's (the kept or ended
 * fact's, where it rests on facts about two). */
function entityOf(x: Pending): string {
  if (x.t === "proposal") return x.p.entities[0] ?? NO_ENTITY;
  if (x.t === "conflict") return x.row.entity;
  const lead = ["keep", "old", "name", "alias", "copy"];
  const f = x.d.facts.find((f) => lead.includes(f.role)) ?? x.d.facts[0];
  return f?.entity ?? NO_ENTITY;
}

/** Pending changes by the thing they change, each thing where its first change comes. */
export function byEntity<T extends Pending>(items: T[]): [string, T[]][] {
  const m = new Map<string, T[]>();
  for (const x of items) {
    const e = entityOf(x);
    const l = m.get(e);
    if (l) l.push(x);
    else m.set(e, [x]);
  }
  return [...m];
}

/** Decisions as rows: those doing the same as one. */
const dreamItems = (ds: DreamDecision[]): DreamItem[] =>
  sameSuggestions(ds).map(([d, ...same]) => ({ t: "dream", d, same }));

/** Applies, dismisses or undoes a row's decision; while it waited, the others doing the same are dismissed with it
 * (applied, they would only repeat it). Each as it stands after goes to `onDone`. */
async function decideDream(
  sel: Selection,
  x: DreamItem,
  what: "apply" | "dismiss" | "undo",
  onDone: (d: DreamDecision) => void,
) {
  const call =
    what === "undo" ? review.undoDream : what === "apply" ? review.applyDream : review.dismissDream;
  const waited = x.d.status === "waiting";
  onDone({ ...x.d, ...(await call(sel, x.d.id)) });
  if (waited)
    for (const s of x.same.filter((s) => s.status === "waiting" && s.can_dismiss))
      onDone({ ...s, ...(await review.dismissDream(sel, s.id)) });
}

/** What a row's change is, in a word, and its mark. */
function dreamVerb(d: DreamDecision): { icon: string; label: string } {
  switch (d.kind) {
    case "end":
      return { icon: "history", label: "Replaced" };
    case "link":
      return { icon: "copy", label: "Duplicate" };
    case "name":
      return d.facts.some((f) => f.role === "name")
        ? { icon: "entity", label: "Name" }
        : { icon: "entity", label: "Also called" };
    case "share":
      return { icon: "user", label: "Shared" };
    case "merge":
      return { icon: "branch", label: "Merged" };
    case "prune":
      return { icon: "close", label: "Pruned" };
    case "own":
      return { icon: "user", label: "Your notes" };
    case "task":
      return { icon: "branch", label: "Task note" };
  }
}

const clip = (s: string, n = 90) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);

/**
 * Everything waiting on (or done to) one thing: its name, and a row per change with that change's own actions. A
 * waiting dream decision's row has Apply and Dismiss, and the card both for all of them; a proposal opens its review;
 * a conflict opens to be settled.
 */
function EntityCard({
  sel,
  entity,
  items,
  me,
  schema,
  onChanged,
  onDone,
  onFocus,
}: {
  sel: Selection;
  entity: string;
  items: Pending[];
  me?: string;
  schema?: Map<string, OrgType>;
  onChanged: () => void;
  onDone: (d: DreamDecision) => void;
  onFocus: (f: Focus) => void;
}) {
  const [bulk, setBulk] = useState<"apply" | "dismiss" | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();
  const waiting = items.filter((x): x is DreamItem => x.t === "dream" && x.d.status === "waiting");
  const canApply = waiting.filter((x) => x.d.can_apply);
  const canDismiss = waiting.filter((x) => x.d.can_dismiss);
  const all = async (what: "apply" | "dismiss") => {
    setBulk(what);
    setErr(null);
    try {
      for (const x of what === "apply" ? canApply : canDismiss) await decideDream(sel, x, what, onDone);
      onChanged();
    } catch (e) {
      setErr(errorOf(e));
    } finally {
      setBulk(null);
    }
  };
  const { type, name } = entityName(entity);
  const schemaOnly = entity === NO_ENTITY && items.every((x) => x.t === "proposal");
  return (
    <div className="card rv-ent">
      <div className="rv-ent-head">
        <Icon name={entity ? "entity" : schemaOnly ? "schema" : "database"} size={16} />
        <div className="rv-ent-name">
          {entity ? (
            <>
              <button className="link rv-ent-title" onClick={() => onFocus(entityFocus(entity))} title={entity}>
                {name}
              </button>
              <span className="muted rv-small mono">
                {type && `${humanize(type)} · `}
                {entity}
              </span>
            </>
          ) : (
            <span className="rv-ent-title">{schemaOnly ? "Schema" : "The memory as a whole"}</span>
          )}
        </div>
        <span className="muted rv-small rv-ent-n">
          {items.length} {items.length === 1 ? "change" : "changes"}
        </span>
        {writes && waiting.length > 1 && (
          <span className="rv-ent-all">
            {canDismiss.length > 0 && (
              <button className="btn" disabled={bulk !== null} onClick={() => all("dismiss")}>
                {bulk === "dismiss" ? "Dismissing…" : "Dismiss all"}
              </button>
            )}
            {canApply.length > 0 && (
              <button className="btn" disabled={bulk !== null} onClick={() => all("apply")}>
                {bulk === "apply" ? "Applying…" : "Apply all"}
              </button>
            )}
          </span>
        )}
      </div>
      <div className="rv-ent-rows">
        {items.map((x) =>
          x.t === "proposal" ? (
            <ProposalRow key={`p:${x.p.id}`} p={x.p} me={me} onFocus={onFocus} />
          ) : x.t === "conflict" ? (
            <ConflictRowView
              key={`c:${x.row.predicate}`}
              sel={sel}
              row={x.row}
              me={me}
              schema={schema}
              inEntity
              onFocus={onFocus}
            />
          ) : (
            <DreamRow
              key={`d:${x.d.id}`}
              sel={sel}
              x={x}
              entity={entity}
              me={me}
              busy={bulk !== null}
              onChanged={onChanged}
              onDone={onDone}
              onFocus={onFocus}
            />
          ),
        )}
      </div>
      {err && (
        <p className="error-text rv-small rv-ent-err" role="alert">
          {err}
        </p>
      )}
    </div>
  );
}

/** One dream decision in its thing's card: what it changes, one line of where it comes from and why, and its own
 * Apply / Dismiss (or Undo, or Apply again once taken back). */
function DreamRow({
  sel,
  x,
  entity,
  me,
  busy: cardBusy,
  onChanged,
  onDone,
  onFocus,
}: {
  sel: Selection;
  x: DreamItem;
  entity: string;
  me?: string;
  busy: boolean;
  onChanged: () => void;
  onDone: (d: DreamDecision) => void;
  onFocus: (f: Focus) => void;
}) {
  const { d } = x;
  const [busy, setBusy] = useState<"undo" | "apply" | "dismiss" | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();
  const act = async (what: "undo" | "apply" | "dismiss") => {
    setBusy(what);
    setErr(null);
    try {
      await decideDream(sel, x, what, onDone);
      onChanged();
    } catch (e) {
      setErr(errorOf(e));
    } finally {
      setBusy(null);
    }
  };
  const fact = (...roles: string[]) => d.facts.find((f) => roles.includes(f.role));
  const old = fact("old");
  const by = fact("by");
  const keep = fact("keep");
  const dup = fact("dup");
  const named = fact("name", "alias");
  const moved = fact("moved");
  const copy = fact("copy");
  const twice = d.status === "waiting" ? x.same.filter((s) => s.status === "waiting").length : 0;
  // A fact about another thing than the card's (a link across two things): named, so the row says where.
  const elsewhere = d.facts.find((f) => entity && f.entity !== entity);
  const meta: React.ReactNode[] = [];
  let body: React.ReactNode;
  if (d.kind === "end" && old && by) {
    body = (
      <>
        <div className="rv-er-old">{old.value}</div>
        <div>{by.value}</div>
      </>
    );
    meta.push(`${humanize(old.predicate)} · ${when(old.valid_from)} → ${when(by.valid_from)}`);
  } else if (d.kind === "link" && keep && dup) {
    body = <div>{keep.value}</div>;
    meta.push(`${humanize(keep.predicate)} · same as “${clip(dup.value)}”`);
  } else if (d.kind === "name" && named) {
    body = <div>{named.value}</div>;
    meta.push(
      x.same.some((s) => s.facts.some((f) => f.role !== named.role)) || named.role === "name"
        ? "its display name, and found by it"
        : "another name it goes by",
    );
  } else if (d.kind === "merge" && moved && copy) {
    // On the card of the id kept: the id merged into it, which `elsewhere` links to.
    body = <div className="mono">{moved.entity}</div>;
    meta.push(`another id for the same thing, read as ${copy.entity}`);
  } else {
    body = <div>{d.summary}</div>;
  }
  if (elsewhere)
    meta.push(
      <button key="elsewhere" className="link mono" onClick={() => onFocus(entityFocus(elsewhere.entity))}>
        {elsewhere.entity}
      </button>,
    );
  if (twice > 0) meta.push(`suggested ${twice + 1} times`);
  if (d.why) meta.push(`Why: ${d.why}`);
  const v = dreamVerb(d);
  const [statusWord] = DREAM_STATUS[d.status];
  return (
    <div className={`rv-er rv-er-${d.status}`}>
      <div className="rv-er-kind">
        <Icon name={v.icon} size={13} /> {v.label}
      </div>
      <div className="rv-er-main">
        <div className="rv-er-body">{body}</div>
        <div className="muted rv-small rv-er-meta">
          {meta.map((m, i) => (
            <span key={i}>
              {i > 0 && " · "}
              {m}
            </span>
          ))}
        </div>
        {d.status !== "waiting" && (
          <div className="muted rv-small rv-er-meta">
            {d.reviewed ? (
              <ReviewedBy r={d.reviewed} me={me} />
            ) : d.status === "released" ? (
              "Let go: what it rested on was forgotten or no longer stands"
            ) : (
              <>
                {statusWord.charAt(0).toUpperCase() + statusWord.slice(1)} by{" "}
                {d.kind === "share" ? "the memory" : "the dream"} {ago(d.at)}
                {d.kind === "prune" && d.undo_until && d.can_undo
                  ? ` · can be undone until ${when(d.undo_until)}`
                  : ""}
              </>
            )}
          </div>
        )}
        {err && (
          <p className="error-text rv-small" role="alert">
            {err}
          </p>
        )}
      </div>
      {writes && (
        <div className="rv-er-actions">
          {d.status === "waiting" ? (
            <>
              {d.can_dismiss && (
                <button
                  className="icon-btn rv-er-btn"
                  aria-label="Dismiss"
                  title="Dismiss: the dream won't suggest it again"
                  disabled={busy !== null || cardBusy}
                  onClick={() => act("dismiss")}
                >
                  <Icon name="close" size={14} />
                </button>
              )}
              {d.can_apply && (
                <button
                  className="icon-btn rv-er-btn rv-er-apply"
                  aria-label="Apply"
                  title={twice > 0 ? "Apply (once; the repeats are dismissed)" : "Apply"}
                  disabled={busy !== null || cardBusy}
                  onClick={() => act("apply")}
                >
                  <Icon name="check" size={14} />
                </button>
              )}
            </>
          ) : d.can_undo ? (
            <button className="btn" disabled={busy !== null} onClick={() => act("undo")}>
              <Icon name="history" size={13} /> {busy === "undo" ? "Undoing…" : "Undo"}
            </button>
          ) : d.can_apply ? (
            <button className="btn" disabled={busy !== null} onClick={() => act("apply")}>
              <Icon name="check" size={13} /> {busy === "apply" ? "Applying…" : "Apply"}
            </button>
          ) : null}
        </div>
      )}
    </div>
  );
}

/* ---------- needs you ---------- */

function NeedsYou({
  sel,
  me,
  admin,
  dreamView,
  mine,
  proposalsLoading,
  dream,
  conflicts,
  allConflicts,
  schema,
  onSeeConflicts,
  onChanged,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  admin: boolean;
  /** Whose of the dream's decisions: the reader's own (Your review, beside their proposals and conflicts) or the
   * whole org's (Org review, an admin's, those alone). */
  dreamView: DreamView;
  mine: ProposalSummary[];
  proposalsLoading: boolean;
  dream: Read<DreamList | null>;
  /** A page of the conflicts on what the reader owns, as rows, with how many there are in all. */
  conflicts: Read<ConflictRowPage>;
  /** How many conflicts the reader may see in all, theirs or not. */
  allConflicts?: number;
  schema?: Map<string, OrgType>;
  /** Opens Conflicts: those on what the reader owns, or all of them. */
  onSeeConflicts: (mine: boolean) => void;
  onChanged: () => void;
  onFocus: (f: Focus) => void;
}) {
  // What you decided here stays in view, as decided, until you leave: the list read again holds only what waits.
  const [decided, setDecided] = useState<DreamDecision[]>([]);
  // The pages read after the first (Show more), and where the next starts; a first page read again starts over.
  const [more, setMore] = useState<{ pages: DreamDecision[]; next: string | null; loading: boolean }>({
    pages: [],
    next: null,
    loading: false,
  });
  useEffect(
    () => setMore({ pages: [], next: dream.data?.next_page ?? null, loading: false }),
    [dream.data],
  );
  const first = dream.data?.decisions ?? [];
  const fresh = [...first, ...more.pages.filter((d) => !first.some((w) => w.id === d.id))];
  const waiting = [...fresh, ...decided.filter((d) => !fresh.some((w) => w.id === d.id))];
  const waitingN = Math.max(dream.data?.counts.waiting ?? 0, fresh.length);
  const showMore = () => {
    if (!more.next) return;
    setMore((m) => ({ ...m, loading: true }));
    review.dream(sel, { view: dreamView, status: "waiting", limit: WAITING_PAGE, after: more.next }).then(
      (r) =>
        setMore((m) => ({ pages: [...m.pages, ...r.decisions], next: r.next_page, loading: false })),
      () => setMore((m) => ({ ...m, loading: false })),
    );
  };
  // Org review is the dream's decisions alone: proposals and conflicts are the reader's own, under Your review.
  const org = dreamView === "org";
  const mineToSettle = org ? [] : (conflicts.data?.rows ?? []);
  const ownN = org ? 0 : (conflicts.data?.total ?? 0);
  // The conflicts on things others own (or no one does): not the reader's to do, though an admin may settle them.
  const othersN = org ? 0 : Math.max(0, (allConflicts ?? 0) - ownN);
  const loading = proposalsLoading || (dream.data === undefined && !dream.error) || (!org && !conflicts.data);
  const others =
    othersN > 0 ? (
      <p className="muted rv-small">
        {othersN.toLocaleString()} more {othersN === 1 ? "conflict is" : "conflicts are"} on things
        you don't own{admin ? "; as an org admin you may settle them too" : ""}.{" "}
        <button className="link" onClick={() => onSeeConflicts(false)}>
          See all conflicts
        </button>
      </p>
    ) : null;
  if (!loading && mine.length + waiting.length + mineToSettle.length === 0)
    return (
      <EmptyState icon="check" title={org ? "Nothing waits for the org's review" : "Nothing needs you"}>
        {org && dream.data?.extracting === false
          ? "Fact extraction is off for this memory, so the dream leaves its facts as they are."
          : org
            ? "When the dream isn't sure of something anywhere in the org, it waits here for an admin."
            : othersN > 0
              ? others
              : "When a change waits for your approval, the dream isn't sure of something, or two sources disagree about what you own, it shows here."}
      </EmptyState>
    );
  // Everything waiting, by the thing it changes: what waits on the reader as an owner first, then what disagrees about
  // what they own, then what the dream wasn't sure of.
  const groups = byEntity<Pending>([
    ...mine.map((p): Pending => ({ t: "proposal", p })),
    ...mineToSettle.map((row): Pending => ({ t: "conflict", row })),
    ...dreamItems(waiting),
  ]);
  const changesN = mine.length + ownN + waitingN;
  return (
    <div className="rv-needs">
      {dream.error && !dream.data && (
        <ErrorState message={dream.error} onRetry={dream.reload} />
      )}
      {loading && groups.length === 0 ? (
        <Skeleton rows={3} title={false} />
      ) : (
        <>
          <p className="muted rv-small rv-group-lede">
            {changesN.toLocaleString()} {changesN === 1 ? "change" : "changes"}, by the thing each changes.
            Apply or dismiss each on its own, or all of a thing's at once; a dismissed suggestion isn't made
            again.
            {waitingN > fresh.length &&
              ` Showing the newest ${fresh.length.toLocaleString()} of the dream's ${waitingN.toLocaleString()}.`}
          </p>
          <div className="rv-ents">
            {groups.map(([e, items]) => (
              <EntityCard
                key={e || "-"}
                sel={sel}
                entity={e}
                items={items}
                me={me}
                schema={schema}
                onChanged={onChanged}
                onDone={(x) => setDecided((ds) => [...ds.filter((y) => y.id !== x.id), x])}
                onFocus={onFocus}
              />
            ))}
            {more.next && (
              <button className="btn rv-more" disabled={more.loading} onClick={showMore}>
                {more.loading ? "Loading…" : "Show more"}
              </button>
            )}
          </div>
          {ownN > mineToSettle.length && (
            <p className="muted rv-small">
              {ownN.toLocaleString()} conflicts on what you own; this shows the first{" "}
              {mineToSettle.length}.{" "}
              <button className="link" onClick={() => onSeeConflicts(true)}>
                See them all
              </button>
            </p>
          )}
        </>
      )}
      {!loading && others}
    </div>
  );
}

/* ---------- the dream ---------- */

/** How long one pass lasts at most, for a last run whose records name no pass: is it the one that last changed
 * something? */
const PASS_US = 3_600_000_000;

/** What the dream did over this memory, as Home and Review both say it, from one read of its decisions. */
export interface DreamState {
  /** When a pass last ran, a change or not; null when none has. */
  ran: number | null;
  /** What that last run did, where known. */
  did: DreamPass | null;
  /** The newest pass that changed something, when it ran before the last run. */
  changed: DreamPass | null;
  /** The memory it ran over, in words ("org acme", "team acme/eng"). */
  scope: string | null;
  /** Decisions applied on their own: in the last seven days (a server before it counts none), and in all. */
  week: number | undefined;
  applied: number;
}

const NOTHING = { ended: 0, linked: 0, named: 0, merged: 0, waiting: 0 };

/**
 * When the dream last ran and what it did. The last run is the newest of the dreamer's last commit (`last_run`, the
 * same whichever process ran it), this server's last pass and the newest pass that decided something. What it did:
 * this server's count when that is the last run; else the deciding pass's when it is the last run, and nothing when
 * the last run is another pass (it decided nothing, or it would be the deciding one).
 */
export function dreamState(list: DreamList): DreamState {
  const last = list.dreaming.last;
  const here: DreamPass | null = last
    ? {
        at: last.at,
        ended: Number(last.counts.ended ?? 0),
        linked: Number(last.counts.linked ?? 0),
        named: Number(last.counts.aliased ?? 0),
        merged: Number(last.counts.merged ?? 0),
        waiting: Number(last.counts.waiting ?? 0),
      }
    : null;
  const deciding = list.last_pass;
  const run = list.last_run ?? null;
  const times = [run?.at, here?.at, deciding?.at].filter(
    (t): t is number => typeof t === "number" && t > 0,
  );
  const ran = times.length ? Math.max(...times) : null;
  let did: DreamPass | null = null;
  if (ran === null) did = null;
  else if (here && here.at >= ran) did = here;
  else if (deciding && (run?.pass != null ? run.pass === deciding.at : ran - deciding.at < PASS_US))
    did = deciding;
  else if (run?.pass != null) did = { at: ran, ...NOTHING };
  return {
    ran,
    did: did && ran !== null ? { ...did, at: ran } : null,
    // Shown only when the last run changed nothing, or what it did isn't known.
    changed:
      deciding && (did === null || changes(did) === 0)
        ? deciding
        : null,
    scope: list.scope ? list.scope.replace(":", " ") : null,
    week: list.counts.applied_week,
    applied: list.counts.applied,
  };
}

/** What a pass changed, or left waiting, in all. */
const changes = (p: DreamPass) => p.ended + p.linked + p.named + (p.merged ?? 0) + p.waiting;

/** "ended 2, linked 1, named 1, 1 new waiting for you" (that pass's, not all that wait), or that nothing needed
 * changing. */
export function dreamDid(p: DreamPass): string {
  return changes(p) === 0
    ? "nothing needed changing."
    : [
        `ended ${p.ended}`,
        `linked ${p.linked}`,
        `named ${p.named}`,
        p.merged ? `merged ${p.merged}` : null,
        p.waiting ? `${p.waiting} new waiting for you` : null,
      ]
        .filter(Boolean)
        .join(", ") + ".";
}

/**
 * "Dreamt 3 hours ago (Nov 16, 05:29) over org acme: nothing needed changing.", and, when the last run changed
 * nothing, when the dream last did: one sentence for Home and Review alike. "Hasn't run yet" only when no pass has.
 */
export function DreamSaid({ st, whenClass }: { st: DreamState; whenClass?: string }) {
  if (st.ran === null)
    return <span className={whenClass}>The dream hasn't run over this memory yet.</span>;
  return (
    <>
      <b>Dreamt {ago(st.ran)}</b>
      <span className={whenClass}> ({when(st.ran)})</span> over {st.scope ?? "this memory"}
      {st.did ? `: ${dreamDid(st.did)}` : "."}
      {st.changed && (
        <span className={whenClass}>
          {" "}
          Last changed something {ago(st.changed.at)}: {dreamDid(st.changed)}
        </span>
      )}
    </>
  );
}

/** "50 this week, 983 in all": what the dream applied on its own (the week where the server counts it). */
export function appliedSaid(st: DreamState): string {
  const all = `${st.applied.toLocaleString()} in all`;
  return st.week === undefined ? all : `${st.week.toLocaleString()} this week, ${all}`;
}

/** Org review's card of the skills the dream revised that wait on an admin, each opening its revision (its changes
 * and diff) on the Skills page. */
function SkillRevisions({ data, onFocus }: { data: SkillsWaiting; onFocus: (f: Focus) => void }) {
  if (data.total === 0) return null;
  const more = data.total - data.skills.length;
  return (
    <div className="card rv-ent rv-skills">
      <div className="rv-ent-head">
        <Icon name="skill" size={16} />
        <div className="rv-ent-name">
          <button className="link rv-ent-title" onClick={() => onFocus({ kind: "skill-proposals" })}>
            Skills
          </button>
          <span className="muted rv-small">Revisions proposed from the sessions that used them</span>
        </div>
        <span className="muted rv-small rv-ent-n">
          {data.total.toLocaleString()} {data.total === 1 ? "revision" : "revisions"}
        </span>
      </div>
      <div className="rv-ent-rows">
        {data.skills.map((x) => (
          <div key={x.key} className="rv-er rv-er-waiting">
            <div className="rv-er-kind">
              <Icon name="skill" size={13} /> Revised
            </div>
            <div className="rv-er-main">
              <div className="rv-er-body">{x.name}</div>
              <div className="muted rv-small rv-er-meta">
                {x.origin === "repo"
                  ? `${x.repo ? `${x.repo} · ` : ""}a pull request once approved`
                  : x.origin === "imported"
                    ? "Imported skill"
                    : "Compiled skill"}
              </div>
            </div>
            <div className="rv-er-actions">
              <button className="btn" onClick={() => onFocus({ kind: "skill-proposals", skill: x.key })}>
                Review changes
              </button>
            </div>
          </div>
        ))}
        {more > 0 && (
          <div className="rv-er">
            <button className="link rv-small" onClick={() => onFocus({ kind: "skill-proposals" })}>
              {more.toLocaleString()} more on the Skills page
            </button>
          </div>
        )}
      </div>
    </div>
  );
}

/** "Dreamt 14:02: ended 2, linked 1, named 1, 1 new waiting for you", and Dream now. */
function DreamBanner({
  sel,
  list,
  skills,
  onChanged,
}: {
  sel: Selection;
  list?: DreamList;
  /** How many of the skills it revised wait on an admin. */
  skills?: number;
  onChanged: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const live = running || !!list?.dreaming.running;
  // While a pass runs, look again every few seconds (one look at a time, none while the page is hidden, less
  // often while the server fails); when it ends, read everything again.
  usePoll(
    live,
    3000,
    async () => {
      const r = await review.dream(sel, { limit: 1 });
      if (r.dreaming.running) return;
      setRunning(false);
      onChanged();
    },
    [sel.org, sel.team],
  );
  if (!list) return null;
  // Where extraction is off the dream leaves facts alone: only the skills it revised have anything to say here.
  const off = list.extracting === false;
  if (off && !live && !skills) return null;
  const st = dreamState(list);
  const start = () => {
    setBusy(true);
    setErr(null);
    review.dreamNow(sel).then(
      () => {
        setBusy(false);
        setRunning(true);
      },
      (e: unknown) => {
        setErr(errorOf(e));
        setBusy(false);
      },
    );
  };
  return (
    <div className={`rv-dreambar ${live ? "rv-dreambar-live" : ""}`} role="status">
      <span className="rv-dreambar-icon" aria-hidden>
        <Icon name={live ? "refresh" : "moon"} size={16} />
      </span>
      <div className="rv-dreambar-text">
        {live ? (
          <b>Dreaming over this memory…</b>
        ) : (
          !off && <DreamSaid st={st} whenClass="muted" />
        )}
        {!live && !!skills && <span> {revisionsSaid(skills)}.</span>}
        {!live && !off && st.applied > 0 && (
          <span className="muted"> Applied on its own: {appliedSaid(st)}.</span>
        )}
        {list.dreaming.failed && !live && !off && (
          <span className="error-text rv-small"> The last pass failed: {list.dreaming.failed.error}</span>
        )}
        {err && (
          <span className="error-text rv-small" role="alert">
            {" "}
            {err}
          </span>
        )}
      </div>
      {list.dreaming.available && (
        <button className="btn" onClick={start} disabled={busy || live}>
          <Icon name="play" size={13} /> {live ? "Dreaming…" : busy ? "Starting…" : "Dream now"}
        </button>
      )}
    </div>
  );
}

const KIND_FILTERS: [DreamKind | "all", string][] = [
  ["all", "All"],
  ["end", "Ended"],
  ["link", "Linked"],
  ["name", "Named"],
  ["merge", "Merged"],
  ["share", "Shared with team"],
  ["prune", "Pruned"],
  ["own", "Your notes"],
  ["task", "Task notes"],
];

/** A page at a time of the dream's decisions in some status, with a filter by kind: the org's, or the reader's own
 * (never a share or a prune, which are no one person's). */
function DreamList({
  sel,
  me,
  view,
  status,
  onChanged,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  view: DreamView;
  status: DreamStatus | DreamStatus[];
  onChanged: () => void;
  onFocus: (f: Focus) => void;
}) {
  const [kind, setKind] = useState<DreamKind | "all">("all");
  const [pages, setPages] = useState<DreamDecision[][]>([]);
  const [next, setNext] = useState<string | null>(null);
  const [state, setState] = useState<{ loading: boolean; error?: string }>({ loading: true });
  const load = (after?: string) => {
    setState({ loading: true });
    review
      .dream(sel, { view, status, kind: kind === "all" ? undefined : kind, limit: 30, after })
      .then(
        (r) => {
          setPages((p) => (after ? [...p, r.decisions] : [r.decisions]));
          setNext(r.next_page);
          setState({ loading: false });
        },
        (e: unknown) => setState({ loading: false, error: errorOf(e) }),
      );
  };
  useEffect(() => load(), [kind]);
  const all = pages.flat();
  // A card acted on stays where it is, showing what it is now; the list reads afresh when it is opened again.
  const done = (x: DreamDecision) =>
    setPages((ps) => ps.map((p) => p.map((y) => (y.id === x.id ? x : y))));
  return (
    <div className="rv-dreamlist">
      <div className="rv-filters" role="tablist" aria-label="Filter by what it did">
        {KIND_FILTERS.filter(([k]) => view === "org" || (k !== "share" && k !== "prune" && k !== "task")).map(([k, label]) => (
          <button
            key={k}
            role="tab"
            aria-selected={kind === k}
            className={`chip ${kind === k ? "chip-on" : ""}`}
            onClick={() => setKind(k)}
          >
            {label}
          </button>
        ))}
      </div>
      {state.error && all.length === 0 ? (
        <ErrorState message={state.error} onRetry={() => load()} />
      ) : state.loading && all.length === 0 ? (
        <Skeleton rows={3} title={false} />
      ) : all.length === 0 ? (
        <EmptyState icon="check" title={Array.isArray(status) ? "Nothing taken back" : "Nothing yet"}>
          {Array.isArray(status)
            ? "Decisions you undo or dismiss, and those the dream lets go when what they rest on is forgotten, show here."
            : "Once enough new facts arrive, the dream tidies the memory and what it did shows here."}
        </EmptyState>
      ) : (
        <div className="rv-ents">
          {byEntity(dreamItems(all)).map(([e, items]) => (
            <EntityCard
              key={e || "-"}
              sel={sel}
              entity={e}
              items={items}
              me={me}
              onChanged={onChanged}
              onDone={done}
              onFocus={onFocus}
            />
          ))}
          {next && (
            <button className="btn rv-more" disabled={state.loading} onClick={() => load(next)}>
              {state.loading ? "Loading…" : "Show more"}
            </button>
          )}
        </div>
      )}
    </div>
  );
}

const DREAM_KIND: Record<DreamKind, { label: string; icon: string }> = {
  end: { label: "Ended", icon: "history" },
  link: { label: "Linked", icon: "copy" },
  name: { label: "Named", icon: "entity" },
  merge: { label: "Merged", icon: "branch" },
  share: { label: "Shared with team", icon: "user" },
  prune: { label: "Pruned", icon: "close" },
  own: { label: "Your notes", icon: "user" },
  task: { label: "Task notes", icon: "branch" },
};

const DREAM_STATUS: Record<DreamStatus, [string, string]> = {
  applied: ["applied", "badge-ok"],
  waiting: ["waiting for you", "rv-badge-warn"],
  undone: ["undone", ""],
  dismissed: ["dismissed", ""],
  released: ["let go", ""],
};

const ROLE: Record<string, string> = {
  old: "Was",
  by: "Replaced by",
  keep: "Kept",
  dup: "Same thing",
  alias: "Also called",
  name: "Named",
};

const REVIEWED: Record<string, string> = { apply: "Applied", undo: "Undone", dismiss: "Dismissed" };

/** Who last reviewed a decision, and when: a person, or the engine applying one that waited too long for review. */
function ReviewedBy({ r, me }: { r: NonNullable<DreamDecision["reviewed"]>; me?: string }) {
  if (r.auto) {
    const days = r.waited_days ?? 0;
    return (
      <span title={new Date(r.at / 1000).toLocaleString()}>
        Applied automatically {ago(r.at)}: no one reviewed it in {days} {days === 1 ? "day" : "days"}
      </span>
    );
  }
  return (
    <>
      {REVIEWED[r.action] ?? r.action} by <Who user={r.by} me={me} /> {ago(r.at)}
    </>
  );
}

/**
 * Decisions as rows, in order: those that would do exactly the same (the same kind, on the same things, with the same
 * values, as two notes each giving a thing one alias make) share the first one's row, and stay on it once the row
 * decided them all. A name given a thing as its display name and as another name it goes by does the same either way
 * (a search for it finds the thing): one row, the display name leading.
 */
export function sameSuggestions(ds: DreamDecision[]): [DreamDecision, ...DreamDecision[]][] {
  const cards: [DreamDecision, ...DreamDecision[]][] = [];
  const byKey = new Map<string, DreamDecision[]>();
  const squash = (v: string) => v.trim().toLowerCase().replace(/[\s_-]+/g, " ");
  const role = (d: DreamDecision, r: string) => (d.kind === "name" && r === "alias" ? "name" : r);
  for (const d of ds) {
    const key =
      d.facts.length > 0
        ? [d.kind, ...d.facts.map((f) => `${role(d, f.role)}\n${f.entity}\n${squash(f.value)}`).sort()].join(
            "\n\n",
          )
        : null;
    const card = key === null ? undefined : byKey.get(key);
    if (card) card.push(d);
    else {
      const fresh: [DreamDecision, ...DreamDecision[]] = [d];
      cards.push(fresh);
      if (key !== null) byKey.set(key, fresh);
    }
  }
  return cards.map((c) => {
    const i = c.findIndex((d) => d.facts.some((f) => f.role === "name"));
    return i > 0 ? [c[i]!, ...c.filter((_, j) => j !== i)] : c;
  });
}

/**
 * One decision: what it did and why, the facts it rests on, and Undo (or Apply / Dismiss while it waits). Review's
 * lists and an entity's page (the decisions touching it) both show it.
 */
export function DreamCard({
  sel,
  d: given,
  same = [],
  me,
  onChanged,
  onDone,
  onFocus,
}: {
  sel: Selection;
  d: DreamDecision;
  /** Waiting decisions that would do exactly what `d` does, from other facts saying the same ([`sameSuggestions`]):
   * the card shows each fact; Apply applies `d` and dismisses them, Dismiss dismisses all. */
  same?: DreamDecision[];
  me?: string;
  onChanged: () => void;
  /** The decision as it stands after this card applied, undid or dismissed it. */
  onDone?: (d: DreamDecision) => void;
  onFocus: (f: Focus) => void;
}) {
  const [d, setD] = useState(given);
  const [busy, setBusy] = useState<"undo" | "apply" | "dismiss" | null>(null);
  const [err, setErr] = useState<string | null>(null);
  useEffect(() => setD(given), [given]);
  // The others only while this one waits: once it is acted on, they were too.
  const rest = d.status === "waiting" ? same.filter((s) => s.can_dismiss) : [];
  const act = async (what: "undo" | "apply" | "dismiss") => {
    setBusy(what);
    setErr(null);
    const call =
      what === "undo" ? review.undoDream : what === "apply" ? review.applyDream : review.dismissDream;
    try {
      const next = { ...d, ...(await call(sel, d.id)) };
      setD(next);
      onDone?.(next);
      // Once this one is decided the others are one too many: applied, they would only repeat it; dismissed, they
      // go with it.
      for (const s of rest) onDone?.({ ...s, ...(await review.dismissDream(sel, s.id)) });
      onChanged();
    } catch (e) {
      setErr(errorOf(e));
    } finally {
      setBusy(null);
    }
  };
  const facts = [...d.facts, ...rest.flatMap((s) => s.facts)];
  const k = DREAM_KIND[d.kind];
  const [statusWord, statusClass] = DREAM_STATUS[d.status];
  return (
    <div className={`card rv-dream rv-dream-${d.status}`}>
      <div className="rv-dream-head">
        <span className={`rv-dream-kind rv-dk-${d.kind}`} title={k.label}>
          <Icon name={k.icon} size={13} />
          {k.label}
        </span>
        <span className={`badge ${statusClass}`}>{statusWord}</span>
        <span className="muted rv-small rv-dream-when" title={when(d.at)}>
          {ago(d.at)}
        </span>
      </div>
      <div className="rv-dream-summary">{d.summary}</div>
      {d.why && (
        <div className="rv-why">
          <span className="rv-why-label">Why</span> {d.why}
        </div>
      )}
      {rest.length > 0 && (
        <p className="muted rv-small rv-dream-same">
          The dream suggested this {rest.length + 1} times, once for each fact below that says it.{" "}
          {d.can_apply ? "Apply keeps one; " : ""}Dismiss drops them all.
        </p>
      )}
      {facts.length > 0 && (
        <div className={`rv-dream-facts rv-df-${d.kind}`}>
          {facts.map((f) => (
            <div key={`${f.role}:${f.id}`} className={`rv-dfact rv-dfact-${f.role}`}>
              <span className="rv-dfact-role">{ROLE[f.role] ?? f.role}</span>
              <span className="rv-dfact-value">{f.value}</span>
              <span className="rv-dfact-meta muted rv-small">
                <button
                  className="link mono"
                  onClick={() => onFocus(entityFocus(f.entity))}
                  title={f.entity}
                >
                  {f.entity}
                </button>{" "}
                · {humanize(f.predicate)} · {when(f.valid_from)}
              </span>
            </div>
          ))}
        </div>
      )}
      <div className="rv-dream-foot">
        <span className="muted rv-small">
          {d.reviewed ? (
            <ReviewedBy r={d.reviewed} me={me} />
          ) : d.status === "released" ? (
            "Let go by the dream: what it rested on was forgotten or no longer stands."
          ) : d.kind === "prune" && d.undo_until ? (
            <span title={d.by}>
              By the dream ·{" "}
              {d.can_undo
                ? `can be undone until ${when(d.undo_until)}`
                : "it can no longer be undone"}
            </span>
          ) : (
            <span title={d.by}>{d.kind === "share" ? "By the memory" : "By the dream"}</span>
          )}
        </span>
        <span className="rv-dream-actions">
          {d.can_dismiss && (
            <button className="btn" disabled={busy !== null} onClick={() => act("dismiss")}>
              <Icon name="close" size={13} /> {busy === "dismiss" ? "Dismissing…" : "Dismiss"}
            </button>
          )}
          {d.can_apply && (
            <button
              className={`btn ${d.status === "waiting" ? "btn-primary" : ""}`}
              disabled={busy !== null}
              onClick={() => act("apply")}
            >
              <Icon name="check" size={13} /> {busy === "apply" ? "Applying…" : "Apply"}
            </button>
          )}
          {d.can_undo && (
            <button className="btn" disabled={busy !== null} onClick={() => act("undo")}>
              <Icon name="history" size={13} /> {busy === "undo" ? "Undoing…" : "Undo"}
            </button>
          )}
        </span>
      </div>
      {err && (
        <p className="error-text rv-small" role="alert">
          {err}
        </p>
      )}
    </div>
  );
}

function Head({
  tools,
  title = "Changes waiting for their owners",
}: {
  tools?: React.ReactNode;
  title?: string;
}) {
  return (
    <div className="head">
      <span className="kind k-entity">
        <Icon name="lock" size={22} />
      </span>
      <div className="head-text">
        <div className="eyebrow">Review</div>
        <h1 className="title">{title}</h1>
      </div>
      {tools}
    </div>
  );
}

export function ProposalRow({
  p,
  me,
  onFocus,
}: {
  p: ProposalSummary;
  me?: string;
  onFocus: (f: Focus) => void;
}) {
  const waiting = p.required_owners.filter((o) => !p.approvals.includes(o));
  return (
    <button
      className={`list-row rv-row rv-${p.status}`}
      onClick={() => onFocus({ kind: "review", proposal: p.id })}
    >
      <div
        className="rv-when"
        title={p.updated_at ? `Last changed ${when(p.updated_at)}` : undefined}
      >
        <span>{p.updated_at ? ago(p.updated_at) : ""}</span>
      </div>
      <StatusBadge status={p.status} />
      <div className="list-main">
        <div className="list-title">{titleOf(p)}</div>
        {p.first?.predicate && p.first.predicate !== "schema" && (
          <div className="rv-first">
            {humanize(p.first.predicate)} <Icon name="arrow" size={12} />{" "}
            <b>{p.first.value == null ? "ended" : String(p.first.value)}</b>
          </div>
        )}
        <div className="list-sub rv-sub">
          <BranchLabel branch={p.branch} />
          {p.entities.slice(0, 3).map((e) => (
            <span key={e} className="mono">
              {e}
            </span>
          ))}
          <span>
            by <Author by={p.created_by} me={me} />
          </span>
        </div>
      </div>
      <div className="list-meta rv-owners">
        {p.status === "rejected" && p.rejected_by ? (
          <span className="rv-owner rv-bad">
            <i /> <Decider user={p.rejected_by} me={me} />
          </span>
        ) : p.status === "published" ? (
          <span>
            {p.required_owners.length === 1
              ? "owner approved"
              : `${p.required_owners.length} owners approved`}
          </span>
        ) : p.status === "stale" ? (
          <span>needs a new review</span>
        ) : (
          p.required_owners.map((o) => (
            <span key={o} className={`rv-owner ${waiting.includes(o) ? "" : "rv-ok"}`}>
              <i /> <Who user={o} me={me} />
            </span>
          ))
        )}
      </div>
    </button>
  );
}

/* ---------- facts that disagree ---------- */

type Read<T> = ReturnType<typeof useRead<T>>;

/** How many conflicts one page shows. */
const CONFLICT_PAGE = 20;
/** The dream's decisions waiting for a builder that Needs you reads at a time. */
const WAITING_PAGE = 30;

function Conflicts({
  sel,
  me,
  admin,
  count,
  schema,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  admin: boolean;
  /** How many conflicts the reader may see in all, read by the inbox for its tab. */
  count: Read<{ total: number; extracting: boolean }>;
  schema?: Map<string, OrgType>;
  onFocus: (f: Focus) => void;
}) {
  const key = JSON.stringify([sel.org, sel.team]);
  // "Mine" asks memstore for the conflicts on what the reader owns.
  const [mine, setMine] = useFlag("mine");
  // The first page; "Show more" adds the next ones after it, and a reload starts again from the first.
  const r = useRead(
    () => review.conflictRows(sel, { mine: mine || undefined, limit: CONFLICT_PAGE }),
    [key, mine],
  );
  const [more, setMore] = useState<{
    of?: ConflictRowPage;
    pages: ConflictRowPage[];
    busy: boolean;
    error?: string;
  }>({ pages: [], busy: false });
  const pages = r.data ? [r.data, ...(more.of === r.data ? more.pages : [])] : [];
  const last = pages[pages.length - 1];
  const list = r.data ? pages.flatMap((p) => p.rows) : undefined;
  const showMore = () => {
    if (!r.data || !last?.next) return;
    const of = r.data;
    setMore((m) => ({ ...m, busy: true, error: undefined }));
    review.conflictRows(sel, { mine: mine || undefined, limit: CONFLICT_PAGE, after: last.next }).then(
      (p) =>
        setMore((m) => ({
          of,
          pages: [...(m.of === of ? m.pages : []), p],
          busy: false,
        })),
      (e: unknown) => setMore((m) => ({ ...m, busy: false, error: errorOf(e) })),
    );
  };
  const reload = () => {
    count.reload();
    r.reload();
  };

  if (r.error && !list) {
    const old = /unknown op|not supported|unexpected op/i.test(r.error);
    return old ? (
      <EmptyState icon="alert" title="Conflicting facts aren't on this server yet">
        They arrive with the next engine release.
      </EmptyState>
    ) : (
      <ErrorState message={r.error} onRetry={reload} />
    );
  }
  return (
    <div className="rv-layout">
      <div className="rv-main">
        <div className="rv-toolbar">
          <div className="rv-filters" role="tablist" aria-label="Filter conflicts">
            {(
              [
                [false, "All"],
                [true, "Mine"],
              ] as const
            ).map(([m, label]) => (
              <button
                key={label}
                role="tab"
                aria-selected={mine === m}
                className={`chip ${mine === m ? "chip-on" : ""}`}
                onClick={() => setMine(m)}
              >
                {label}
                {!m && count.data?.total ? <span className="rv-n">{count.data.total}</span> : null}
              </button>
            ))}
          </div>
          {admin && <CheckConflicts sel={sel} onDone={reload} />}
        </div>
        {!list ? (
          <Skeleton rows={3} title={false} />
        ) : list.length === 0 ? (
          <EmptyState icon="check" title={mine ? "Nothing for you to settle" : "No conflicts"}>
            {mine
              ? "Conflicts on what you own, and where your org lets people settle them, on what your own notes say, show here."
              : count.data?.extracting === false
                ? "Fact extraction is off for this memory: only a disagreement with a record's field, or with what a person or an admin wrote, shows here."
              : admin
                ? "Check for conflicts to compare what each source says now."
                : "When two sources disagree about something, it shows here."}
          </EmptyState>
        ) : (
          <div className="rv-conflicts">
            <div className="card rv-rows rv-conflict-rows">
              {list.map((c) => (
                <ConflictRowView
                  key={`${c.entity}\u001f${c.predicate}`}
                  sel={sel}
                  row={c}
                  me={me}
                  schema={schema}
                  onFocus={onFocus}
                />
              ))}
            </div>
            {last?.next && (
              <button className="btn rv-more" onClick={showMore} disabled={more.busy}>
                {more.busy
                  ? "Loading…"
                  : `Show more (${list.length} of ${last.total.toLocaleString()})`}
              </button>
            )}
            {more.error && more.of === r.data && (
              <p className="error-text rv-small" role="alert">
                {more.error}
              </p>
            )}
          </div>
        )}
      </div>
      <aside className="rv-rail" aria-label="Conflicts">
        <SettledCard sel={sel} me={me} onChanged={reload} onFocus={onFocus} />
        {admin && <AddFact sel={sel} onFocus={onFocus} />}
        <div className="card card-pad rv-how">
          <div className="h-section">What resolving does</div>
          <ul>
            <li>
              <Icon name="check" size={13} /> Keeping one ends the other as of now; both stay in the
              entity's history.
            </li>
            <li>
              <Icon name="lock" size={13} /> Writing the right value ends both and starts a new
              fact. On an entity with several owners it waits for the others to approve.
            </li>
          </ul>
        </div>
      </aside>
    </div>
  );
}

/**
 * One conflict as a list shows it: the thing, the attribute and its first two values. Opened, it reads the conflict in
 * full (each side's source and quote, who may settle it) and settles it there.
 */
function ConflictRowView({
  sel,
  row,
  me,
  schema,
  inEntity = false,
  onFocus,
}: {
  sel: Selection;
  row: ConflictRow;
  me?: string;
  schema?: Map<string, OrgType>;
  /** In its entity's card, which names the entity. */
  inEntity?: boolean;
  onFocus: (f: Focus) => void;
}) {
  const [open, setOpen] = useState(false);
  const [full, setFull] = useState<{ c?: Conflict | null; error?: string }>({});
  useEffect(() => {
    if (!open || full.c !== undefined) return;
    let live = true;
    review.conflict(sel, row.entity, row.predicate).then(
      (c) => live && setFull({ c }),
      (e: unknown) => live && setFull({ error: errorOf(e) }),
    );
    return () => {
      live = false;
    };
  }, [open, full.c, sel, row.entity, row.predicate]);
  const more = row.count - row.values.length;
  return (
    <div className={`rv-conflict-row ${open ? "rv-conflict-row-open" : ""}`}>
      <button
        className="list-row rv-row"
        aria-expanded={open}
        onClick={() => setOpen((o) => !o)}
      >
        <Icon name={open ? "down" : "chevron"} size={13} />
        <div className="list-main">
          <div className="list-title">
            {inEntity ? (
              <span className="rv-er-kind rv-er-kind-inline">
                <Icon name="compare" size={13} /> Disagree
              </span>
            ) : (
              <span className="mono" title={row.entity}>
                {row.entity}
              </span>
            )}{" "}
            <span className="rv-pred" title={row.predicate}>
              {humanize(row.predicate)}
            </span>
          </div>
          <div className="list-sub rv-conflict-values">
            {row.values.map((v, i) => (
              <span key={i}>
                {i > 0 && <span className="muted"> vs </span>}
                <b>{v}</b>
              </span>
            ))}
            {more > 0 && (
              <span className="muted">
                {" "}
                and {more} more {more === 1 ? "value" : "values"}
              </span>
            )}
          </div>
        </div>
      </button>
      {open &&
        (full.error ? (
          <p className="error-text rv-small rv-conflict-open" role="alert">
            {full.error}
          </p>
        ) : full.c === undefined ? (
          <div className="rv-conflict-open">
            <Skeleton rows={2} title={false} />
          </div>
        ) : full.c === null ? (
          <p className="muted rv-small rv-conflict-open">
            Already settled: the list shows it until it's read again.
          </p>
        ) : (
          <div className="rv-conflict-open">
            <ConflictCard
              sel={sel}
              c={full.c}
              me={me}
              values={closedValues(schema, full.c.entity, full.c.predicate)}
              onFocus={onFocus}
            />
          </div>
        ))}
    </div>
  );
}

function ConflictCard({
  sel,
  c,
  me,
  values,
  onFocus,
}: {
  sel: Selection;
  c: Conflict;
  me?: string;
  /** The values the conflict's attribute takes when the schema closes it: the right one is picked, not typed. */
  values?: string[];
  onFocus: (f: Focus) => void;
}) {
  const [writing, setWriting] = useState(false);
  const [value, setValue] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [done, setDone] = useState<Resolution | null>(null);
  const writes = useCanWrite();
  const ids: [string, string] = [c.facts[0].fact_id, c.facts[1].fact_id];

  const resolve = (how: { keep: string } | { value: string }) => {
    setBusy("keep" in how ? how.keep : "value");
    setErr(null);
    review.resolve(sel, ids, how).then(
      (r) => {
        setDone(r);
        setBusy(null);
      },
      (e: unknown) => {
        setErr(errorOf(e));
        setBusy(null);
      },
    );
  };
  // A viewer resolves nothing, not even a conflict on an entity they own.
  const live = c.can_resolve && !done && writes;
  return (
    <div className={`card rv-conflict ${done ? "rv-resolved" : ""}`}>
      <div className="rv-change-head rv-conflict-head">
        <button
          className="link mono"
          onClick={() => onFocus(entityFocus(c.entity))}
          title={c.entity}
        >
          {c.entity}
        </button>
        <span className="rv-pred" title={c.predicate}>
          {humanize(c.predicate)}
        </span>
        <span className="rv-conflict-owner muted rv-small">
          {c.owner ? (
            <>
              owner <Who user={c.owner} me={me} />
            </>
          ) : (
            "no owner"
          )}
        </span>
      </div>
      <div className="rv-sides">
        {c.facts.map((f, i) => (
          <ConflictSideView
            key={f.fact_id}
            f={f}
            label={i === 0 ? "Older" : "Newer"}
            kept={done ? done.kept === f.fact_id : undefined}
            onFocus={onFocus}
            action={
              live ? (
                <button
                  className="btn"
                  disabled={busy !== null}
                  onClick={() => resolve({ keep: f.fact_id })}
                >
                  <Icon name="check" size={14} />
                  {busy === f.fact_id ? "Keeping…" : "Keep this"}
                </button>
              ) : null
            }
          />
        ))}
      </div>
      {done ? (
        <ResolvedLine r={done} onFocus={onFocus} />
      ) : live ? (
        <div className="rv-resolve">
          {writing ? (
            <form
              className="rv-write"
              onSubmit={(ev) => {
                ev.preventDefault();
                if (value.trim()) resolve({ value: value.trim() });
              }}
            >
              <ValueField
                values={values}
                autoFocus
                value={value}
                onChange={setValue}
                placeholder={`The right ${humanize(c.predicate).toLowerCase()}`}
                label="The right value"
              />
              <button className="btn btn-primary" disabled={busy !== null || !value.trim()}>
                {busy === "value" ? "Saving…" : "Use this value"}
              </button>
              <button
                type="button"
                className="icon-btn"
                aria-label="Cancel"
                onClick={() => setWriting(false)}
              >
                <Icon name="close" size={13} />
              </button>
            </form>
          ) : (
            <button className="link rv-small" onClick={() => setWriting(true)}>
              Neither: write the right value
            </button>
          )}
        </div>
      ) : c.can_resolve && !writes ? (
        <p className="muted rv-small rv-resolve">{READS_ONLY}: you read this conflict, and resolve none.</p>
      ) : (
        <p className="muted rv-small rv-resolve">
          {c.owner ? `Only ${c.owner === me ? "you" : c.owner}` : "Only an org admin"}
          {c.owner ? " or an org admin" : ""} can resolve this.
        </p>
      )}
      {err && (
        <p className="error-text rv-small rv-resolve" role="alert">
          {err}
        </p>
      )}
    </div>
  );
}

function ConflictSideView({
  f,
  label,
  kept,
  action,
  onFocus,
}: {
  f: ConflictSide;
  label: string;
  /** After a resolution: whether this side stands. */
  kept?: boolean;
  action: React.ReactNode;
  onFocus: (f: Focus) => void;
}) {
  return (
    <div
      className={`rv-side ${kept === true ? "rv-side-kept" : kept === false ? "rv-side-ended" : ""}`}
    >
      <div className="rv-side-label muted rv-small">
        {label}
        {kept === true ? " · kept" : kept === false ? " · ended" : ""}
      </div>
      <div className="rv-side-value">{f.value}</div>
      <div className="rv-side-meta muted rv-small">
        <span className="mono" title="Its source">
          {f.source ?? "no source label"}
        </span>
        <span title={when(f.since)}>since {f.since_day}</span>
      </div>
      {f.quote && <div className="rv-excerpt">“{f.quote}”</div>}
      {(f.episode_id || action) && (
        <div className="rv-side-actions">
          {action}
          {f.episode_id && (
            <button
              className="link rv-small"
              onClick={() => onFocus({ kind: "episode", id: f.episode_id! })}
            >
              Its episode
            </button>
          )}
        </div>
      )}
    </div>
  );
}

function ResolvedLine({ r, onFocus }: { r: Resolution; onFocus: (f: Focus) => void }) {
  const published = r.status === "published";
  return (
    <div className={`banner rv-banner rv-resolve ${published ? "rv-banner-ok" : "banner-note"}`}>
      <Icon name={published ? "check" : "clock"} size={14} />
      <span>
        {published
          ? r.added
            ? "Resolved: the new value is on main, and both old facts ended."
            : "Resolved: published to main. Agents answer from the kept fact now."
          : "Resolved, and waiting for the entity's other owners to approve it."}
      </span>
      {r.review && !published && (
        <button
          className="btn"
          onClick={() => onFocus({ kind: "review", proposal: r.review!.proposal.id })}
        >
          Open its review
        </button>
      )}
    </div>
  );
}

/** What was settled lately that the reader may open again, each with who settled it and what it ended. Nothing where
 * there is none, or from a server before it. */
function SettledCard({
  sel,
  me,
  onChanged,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  onChanged: () => void;
  onFocus: (f: Focus) => void;
}) {
  const r = useRead(
    () => review.settled(sel).catch((): Settled[] => []),
    [JSON.stringify([sel.org, sel.team])],
  );
  const [busy, setBusy] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();
  if (!r.data?.length) return null;
  const reopen = (id: string) => {
    setBusy(id);
    setErr(null);
    review
      .reopen(sel, id)
      .then(
        () => {
          r.reload();
          onChanged();
        },
        (e: unknown) => setErr(errorOf(e)),
      )
      .finally(() => setBusy(null));
  };
  return (
    <div className="card card-pad rv-how rv-settled">
      <div className="h-section">Settled lately</div>
      <ul>
        {r.data.map((x) => (
          <li key={x.id}>
            <div>
              <button className="link mono" onClick={() => onFocus(entityFocus(x.entity))} title={x.entity}>
                {x.entity}
              </button>{" "}
              {humanize(x.predicate)}: <b>{x.now.join(", ") || "no value"}</b>
              {x.ended.length > 0 && <span className="muted"> · was {x.ended.join(", ")}</span>}
              <div className="muted rv-small">
                {x.by && (
                  <>
                    by <Who user={x.by} me={me} />{" "}
                  </>
                )}
                {ago(x.at)}
              </div>
              {writes && (
                <button
                  className="link rv-small"
                  disabled={busy !== null}
                  title="Both values stand again, and an admin settles them"
                  onClick={() => reopen(x.id)}
                >
                  {busy === x.id ? "Opening…" : "Open it again"}
                </button>
              )}
            </div>
          </li>
        ))}
      </ul>
      {err && (
        <p className="error-text rv-small" role="alert">
          {err}
        </p>
      )}
    </div>
  );
}

/** An admin's check now, rather than on the next schedule: an action on the list it fills. */
function CheckConflicts({ sel, onDone }: { sel: Selection; onDone: () => void }) {
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<ConflictCheck | null>(null);
  const [err, setErr] = useState<string | null>(null);
  return (
    <div className="rv-check">
      <div className="rv-check-row">
        <span className="rv-small muted" aria-live="polite">
          {busy
            ? "Comparing what each source says…"
            : said
              ? `${said.checked.toLocaleString()} ${said.checked === 1 ? "fact" : "facts"} checked · ${said.recorded} new`
              : null}
        </span>
        <button
          className="btn"
          disabled={busy}
          aria-busy={busy}
          onClick={() => {
            setBusy(true);
            setErr(null);
            review.checkConflicts(sel).then(
              (r) => {
                setSaid(r);
                setBusy(false);
                onDone();
              },
              (e: unknown) => {
                setErr(errorOf(e));
                setBusy(false);
              },
            );
          }}
        >
          <span className={busy ? "rv-spin" : undefined}>
            <Icon name="refresh" size={14} />
          </span>
          {busy ? "Checking…" : "Check now"}
        </button>
      </div>
      {said && !said.marked_in_reads && (
        <p className="rv-small rv-hint">
          <Icon name="alert" size={13} /> The conflicts setting is off for this memory, so searches
          and agents don't flag these facts yet. Listing and resolving them here still works.
        </p>
      )}
      {err && (
        <p className="error-text rv-small" role="alert">
          {err}
        </p>
      )}
    </div>
  );
}

/** memstore's rule for an attribute's name. */
const PREDICATE = /^[A-Za-z][A-Za-z0-9_.-]{0,127}$/;
/** A source label: the account a fact comes from. */
const SOURCE = /^[A-Za-z0-9_.-]{1,64}$/;

/** An admin states a fact as a source would. On an owned entity their approval publishes it at once. */
function AddFact({ sel, onFocus }: { sel: Selection; onFocus: (f: Focus) => void }) {
  const [entity, setEntity] = useState("");
  const [predicate, setPredicate] = useState("");
  const [value, setValue] = useState("");
  const [source, setSource] = useState("");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<{ ok: boolean; text: string; proposal?: string } | null>(null);
  const e = entity.trim();
  const p = predicate.trim();
  const src = source.trim();
  const bad =
    e && !ENTITY.test(e)
      ? "entity looks like type:name, e.g. account:northwind"
      : p && !PREDICATE.test(p)
        ? "attribute: letters, digits and _ . -, e.g. renewal_date"
        : src && !SOURCE.test(src)
          ? "source: a short label (letters, digits, - _ .)"
          : null;
  const ready = Boolean(e && p && value.trim() && !bad);
  return (
    <form
      className="card card-pad rv-assign rv-add"
      onSubmit={(ev) => {
        ev.preventDefault();
        if (!ready) return;
        setBusy(true);
        review
          .addFact(sel, {
            entity: e,
            predicate: p,
            value: value.trim(),
            source: src || undefined,
            note: note.trim() || undefined,
          })
          .then(
            (r) => {
              const status = r.review?.status;
              setSaid({
                ok: true,
                text:
                  !r.review || status === "published"
                    ? "Added to main. Check for conflicts to compare it with what's there."
                    : "Added; it waits for the entity's owners to approve it.",
                proposal: r.review && status !== "published" ? r.review.proposal.id : undefined,
              });
              setValue("");
              setNote("");
              setBusy(false);
            },
            (err: unknown) => {
              setSaid({ ok: false, text: errorOf(err) });
              setBusy(false);
            },
          );
      }}
    >
      <div className="h-section">Add a fact</div>
      <label className="rv-label">
        <span>Entity</span>
        <input
          className="field mono"
          value={entity}
          onChange={(ev) => {
            setEntity(ev.target.value);
            setSaid(null);
          }}
          placeholder="e.g. account:northwind"
          aria-invalid={Boolean(e && !ENTITY.test(e))}
          spellCheck={false}
        />
      </label>
      <label className="rv-label">
        <span>Attribute</span>
        <input
          className="field mono"
          value={predicate}
          onChange={(ev) => setPredicate(ev.target.value)}
          placeholder="e.g. renewal_date"
          aria-invalid={Boolean(p && !PREDICATE.test(p))}
          spellCheck={false}
        />
      </label>
      <label className="rv-label">
        <span>Value</span>
        <input
          className="field"
          value={value}
          onChange={(ev) => setValue(ev.target.value)}
          placeholder="e.g. 2027-03-15"
          maxLength={2000}
        />
      </label>
      <label className="rv-label">
        <span>
          Source <em>optional</em>
        </span>
        <input
          className="field mono"
          value={source}
          onChange={(ev) => setSource(ev.target.value)}
          placeholder="e.g. crm"
          aria-invalid={Boolean(src && !SOURCE.test(src))}
          spellCheck={false}
        />
      </label>
      <label className="rv-label">
        <span>
          Note <em>optional</em>
        </span>
        <input
          className="field"
          value={note}
          onChange={(ev) => setNote(ev.target.value)}
          placeholder="Where it was said"
          maxLength={2000}
        />
      </label>
      <button className="btn btn-primary" disabled={busy || !ready}>
        {busy ? "Adding…" : "Add the fact"}
      </button>
      <p className={`rv-small ${bad || (said && !said.ok) ? "error-text" : "muted"}`}>
        {bad ??
          said?.text ??
          "Facts with one source label are one source revising itself: they never conflict."}
        {said?.proposal && (
          <>
            {" "}
            <button
              type="button"
              className="link"
              onClick={() => onFocus({ kind: "review", proposal: said.proposal })}
            >
              Open its review
            </button>
          </>
        )}
      </p>
    </form>
  );
}

/* ---------- owned entities ---------- */

/** memstore's rule for an entity id: a type, a colon, a name. */
const ENTITY = /^[a-z][a-z0-9_-]*:[^\s,]+$/;

function OwnersCard({
  sel,
  me,
  admin,
  proposals,
  onFocus,
}: {
  sel: Selection;
  me?: string;
  admin: boolean;
  proposals?: ProposalSummary[];
  onFocus: (f: Focus) => void;
}) {
  const key = JSON.stringify([sel.org, sel.team]);
  const ow = useRead(() => review.owners(sel), [key], "owners");
  const owners = ow.data ? [...ow.data].sort((a, b) => a.entity.localeCompare(b.entity)) : null;
  const pending = (o: Owner) =>
    (proposals ?? []).filter(
      (p) =>
        p.status === "pending_review" &&
        p.entities.includes(o.entity) &&
        !p.approvals.includes(o.user),
    ).length;
  const [err, setErr] = useState<string | null>(null);
  const act = (f: Promise<unknown>) =>
    f.then(
      () => {
        setErr(null);
        ow.reload();
      },
      (e: unknown) => setErr(errorOf(e)),
    );
  return (
    <div className="card card-pad rv-owners-card">
      <div className="h-section">
        Owned entities {owners && <span className="count">{owners.length}</span>}
      </div>
      {ow.error && !owners ? (
        <p className="error-text">{ow.error}</p>
      ) : !owners ? (
        <Skeleton rows={3} title={false} />
      ) : owners.length === 0 ? (
        <p className="muted rv-small">
          No entity has an owner yet. Changes publish as they always have.
        </p>
      ) : (
        <ul className="rv-own-list">
          {owners.map((o) => (
            <li key={o.entity}>
              <button className="link mono" onClick={() => onFocus(entityFocus(o.entity))}>
                {o.entity}
              </button>
              <span className="rv-own-who">
                <Who user={o.user} me={me} />
                {pending(o) > 0 && (
                  <span className="badge badge-accent" title={`${pending(o)} waiting on ${o.user}`}>
                    {pending(o)}
                  </span>
                )}
                {o.user === me && (
                  <TransferButton
                    sel={sel}
                    owner={o}
                    onDone={() => act(Promise.resolve())}
                    onError={setErr}
                  />
                )}
                {admin && (
                  <button
                    className="icon-btn rv-remove"
                    title={`Remove the owner of ${o.entity}: its changes publish without review again`}
                    aria-label={`Remove the owner of ${o.entity}`}
                    onClick={() => {
                      if (
                        confirm(
                          `Remove ${o.user} as owner of ${o.entity}?\n\nIts changes publish without review again.`,
                        )
                      )
                        void act(review.removeOwner(sel, o.entity, o.revision));
                    }}
                  >
                    <Icon name="close" size={13} />
                  </button>
                )}
              </span>
            </li>
          ))}
        </ul>
      )}
      {err && (
        <p className="error-text rv-small" role="alert">
          {err}
        </p>
      )}
      {admin && owners && (
        <AssignOwner sel={sel} taken={owners.map((o) => o.entity)} onDone={ow.reload} />
      )}
    </div>
  );
}

/** An admin names an entity and a member. Owning protects future changes; it doesn't vouch for what's there. */
export function AssignOwner({
  sel,
  taken,
  preset,
  onDone,
}: {
  sel: Selection;
  taken: string[];
  /** The entity is fixed (its own page): only the owner is asked. */
  preset?: string;
  onDone: () => void;
}) {
  const [entity, setEntity] = useState(preset ?? "");
  const [owner, setOwner] = useState("");
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<{ ok: boolean; text: string } | null>(null);
  const e = entity.trim();
  const bad = e && !ENTITY.test(e) ? "looks like type:name, e.g. policy:refund-window" : null;
  const dup = e && taken.includes(e) ? "already owned: its owner hands it on" : null;
  return (
    <form
      className="rv-assign"
      onSubmit={(ev) => {
        ev.preventDefault();
        if (bad || dup || !e || !owner.trim()) return;
        setBusy(true);
        review.setOwner(sel, e, owner.trim().toLowerCase()).then(
          () => {
            setSaid({ ok: true, text: `${e} is now ${owner.trim()}'s` });
            setEntity(preset ?? "");
            setOwner("");
            setBusy(false);
            onDone();
          },
          (err: unknown) => {
            setSaid({ ok: false, text: errorOf(err) });
            setBusy(false);
          },
        );
      }}
    >
      {!preset && <div className="h-section">Assign an owner</div>}
      {!preset && (
        <input
          className="field mono"
          value={entity}
          onChange={(ev) => {
            setEntity(ev.target.value);
            setSaid(null);
          }}
          placeholder="policy:refund-window"
          aria-label="Entity"
          aria-invalid={Boolean(bad || dup)}
          spellCheck={false}
        />
      )}
      <div className="rv-assign-row">
        <input
          className="field"
          type="email"
          value={owner}
          onChange={(ev) => setOwner(ev.target.value)}
          placeholder="owner@acme.com"
          aria-label="Owner"
        />
        <button
          className="btn btn-primary"
          disabled={busy || !e || !owner.trim() || Boolean(bad || dup)}
        >
          {busy ? "Assigning…" : "Assign"}
        </button>
      </div>
      <p className={`rv-small ${bad || dup || (said && !said.ok) ? "error-text" : "muted"}`}>
        {bad ??
          dup ??
          said?.text ??
          "Owning protects future changes; it doesn't vouch for what's there."}
      </p>
    </form>
  );
}

function TransferButton({
  sel,
  owner,
  onDone,
  onError,
}: {
  sel: Selection;
  owner: Owner;
  onDone: () => void;
  onError: (e: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [to, setTo] = useState("");
  const [busy, setBusy] = useState(false);
  const writes = useCanWrite();
  if (!writes) return null;
  if (!open)
    return (
      <button className="link rv-small" onClick={() => setOpen(true)}>
        Transfer
      </button>
    );
  return (
    <form
      className="rv-transfer"
      onSubmit={(ev) => {
        ev.preventDefault();
        if (!to.trim()) return;
        setBusy(true);
        review.setOwner(sel, owner.entity, to.trim().toLowerCase(), owner.revision).then(
          () => {
            setBusy(false);
            setOpen(false);
            onDone();
          },
          (e: unknown) => {
            setBusy(false);
            onError(errorOf(e));
          },
        );
      }}
    >
      <input
        className="field"
        type="email"
        autoFocus
        value={to}
        onChange={(ev) => setTo(ev.target.value)}
        placeholder="new owner's address"
        aria-label={`New owner of ${owner.entity}`}
      />
      <button className="btn" disabled={busy || !to.trim()}>
        {busy ? "…" : "Hand on"}
      </button>
      <button type="button" className="icon-btn" aria-label="Cancel" onClick={() => setOpen(false)}>
        <Icon name="close" size={13} />
      </button>
    </form>
  );
}

/* ---------- one proposal ---------- */

/** A change row's kind in a word. The engine names a row by its table (`episodes`, `fact_closures`). */
const KIND_WORD: Record<string, string> = {
  fact: "fact",
  facts: "fact",
  closure: "ends",
  fact_closures: "ends",
  quote: "quote",
  fact_quotes: "quote",
  retraction: "retracts",
  episode_retractions: "retracts",
  schema: "schema",
  schemas: "schema",
  document: "document",
  episode: "episode",
  episodes: "episode",
  aggregate: "aggregate",
  aggregates: "aggregate",
};

/** What a change row that isn't a fact holds, in words, from the fields the engine gives it: an episode or document
 * by its name and source, a quote by its words, what an ending or a retraction names. */
function rowSaid(c: Change): { what: string; meta: string[] } {
  const s = (k: string) => (typeof c[k] === "string" && c[k] ? (c[k] as string) : undefined);
  const short = (k: string) => (s(k) ? `${s(k)!.slice(0, 12)}…` : undefined);
  const word = KIND_WORD[c.kind] ?? c.kind;
  const named = s("name") ?? s("document");
  const [what, meta] =
    word === "episode"
      ? [
          named ?? "An episode",
          [s("document") && "a document", s("source") && `from ${s("source")}`, short("episode_id")],
        ]
      : word === "quote"
        ? [s("quote") ? `“${s("quote")}”` : "A quote", [short("fact_id")]]
        : word === "ends"
          ? ["Ends a fact", [short("fact_id")]]
          : word === "retracts"
            ? ["Retracts an episode", [short("episode_id")]]
            : [
                [s("subject") ?? s("key") ?? named ?? s("source") ?? word, s("value")]
                  .filter(Boolean)
                  .join(": "),
                [],
              ];
  return { what, meta: meta.filter((m): m is string => Boolean(m)) };
}

function ProposalPane({
  sel,
  id,
  me,
  admin,
  onFocus,
}: {
  sel: Selection;
  id: string;
  me?: string;
  admin: boolean;
  onFocus: (f: Focus) => void;
}) {
  const key = JSON.stringify([sel.org, sel.team, id]);
  const r = useRead(() => review.proposal(sel, id), [key]);
  const [view, setView] = useState<ReviewView | null>(null);
  const v = view ?? r.data ?? null;
  const [busy, setBusy] = useState<"approve" | "reject" | "repropose" | null>(null);
  const [rejecting, setRejecting] = useState(false);
  const [note, setNote] = useState("");
  const [err, setErr] = useState<string | null>(null);
  const writes = useCanWrite();

  if (r.error && !v) return <ErrorState message={r.error} onRetry={r.reload} />;
  if (!v) return <Skeleton rows={6} />;
  const p = v.proposal;
  const entities = [
    ...new Set(p.changes.map((c) => c.entity).filter((x): x is string => Boolean(x))),
  ];
  const schemaChange = p.changes.find((c) => c.kind === "schemas");
  const required = Boolean(me && p.required_owners.includes(me));
  const mine = Boolean(me && v.approvals.includes(me));
  const waiting = p.required_owners.filter((o) => !v.approvals.includes(o));
  const last = required && !mine && waiting.length === 1;
  // An org admin who isn't an owner may decide too: their approval publishes for every owner.
  const asAdmin = admin && !required;
  const decisions = v.decisions ?? [];
  const rejection = decisions.find((d) => !d.approve);
  // The automatic review's rejection binds only until an owner or admin approves: a person's rejection ends it.
  const modelRejected =
    v.status === "rejected" && decisions.every((d) => d.approve || d.user === AUTO_REVIEWER);
  const mayDecide =
    (required || asAdmin) && (v.status === "pending_review" || modelRejected) && !mine;
  // A viewer decides nothing, not even on an entity they own.
  const canDecide = mayDecide && writes;
  const byAdmin = decisions.find((d) => d.approve && d.admin);
  const byModel = decisions.find((d) => d.approve && d.user === AUTO_REVIEWER);
  const title = titleOf({
    entities,
    changes: p.changes.length,
    first: schemaChange && { predicate: "schema", value: schemaChange.value },
  });
  const evidence: EvidenceRef[] =
    v.evidence_details ?? p.evidence.map((id) => ({ id, readable: true }));
  const withheld = evidence.filter((e) => !e.readable).length;

  const decide = (decision: "approve" | "reject") => {
    setBusy(decision);
    setErr(null);
    review
      .decide(
        sel,
        p.id,
        p.digest,
        decision,
        decision === "reject" ? note.trim() || undefined : undefined,
      )
      .then(
        (next) => {
          setView(next);
          setBusy(null);
          setRejecting(false);
        },
        (e: unknown) => {
          setErr(errorOf(e));
          setBusy(null);
        },
      );
  };

  return (
    <section className="rv rv-proposal">
      <nav className="crumbs" aria-label="Location">
        <button onClick={() => onFocus({ kind: "review" })}>Review</button>
        <Icon name="chevron" size={12} />
        <button className="crumb-on" title={`Proposal ${p.id}`}>
          {title}
        </button>
      </nav>
      <div className="head">
        <span className="kind k-entity">
          <Icon name="lock" size={22} />
        </span>
        <div className="head-text">
          <div className="eyebrow">Proposal</div>
          <h1 className="title">{title}</h1>
          <div className="subtitle">
            <StatusBadge status={v.status} />
            <span>
              by <Author by={p.created_by} me={me} />
            </span>
            {p.created_at ? (
              <span title={when(p.created_at)}>opened {ago(p.created_at)}</span>
            ) : null}
            <BranchLabel branch={p.branch} />
          </div>
        </div>
      </div>

      <div className="rv-layout">
        <div className="rv-main">
          {v.status === "stale" && (
            <div className="banner banner-note rv-banner">
              <Icon name="alert" size={14} />
              <span>
                {STALE_TEXT[v.stale_reason ?? ""] ?? "What this proposal reviewed has moved."}{" "}
                Approvals on it are void; the owners review what is there now.
              </span>
              <button
                className="btn"
                disabled={busy !== null || !writes}
                title={writes ? undefined : READS_ONLY}
                onClick={() => {
                  setBusy("repropose");
                  review.repropose(sel, p.branch).then(
                    (next) => {
                      setBusy(null);
                      onFocus({ kind: "review", proposal: next.proposal.id });
                    },
                    (e: unknown) => {
                      setErr(errorOf(e));
                      setBusy(null);
                    },
                  );
                }}
              >
                Review what's there now
              </button>
            </div>
          )}
          {v.status === "rejected" && rejection && (
            <div className="banner banner-error rv-banner">
              <Icon name="close" size={14} />
              <span>
                <Decider user={rejection.user} me={me} /> rejected this
                {rejection.at ? ` ${ago(rejection.at)}` : ""}
                <DecisionNote d={rejection} />
                {rejection.note && rejection.user !== AUTO_REVIEWER ? "" : "."}
              </span>
            </div>
          )}
          {v.status === "published" && (
            <div className="banner rv-banner rv-banner-ok">
              <Icon name="check" size={14} />
              <span>
                Published to main{v.published_at ? ` ${ago(v.published_at)}` : ""}. Agents answer
                from it now.
              </span>
            </div>
          )}

          <div className="h-section">
            Changes <span className="count">{p.changes.length}</span>
          </div>
          <div className="card rv-changes">
            {p.changes.map((c, i) => (
              <ChangeRow key={c.id ?? i} c={c} onFocus={onFocus} />
            ))}
          </div>

          <div className="h-section">
            Evidence <span className="count">{evidence.length}</span>
          </div>
          {evidence.length === 0 ? (
            <div className="card card-pad muted">The rows cite no episode.</div>
          ) : (
            <div className="card">
              {evidence.map((e) =>
                e.readable ? (
                  <button
                    key={e.id}
                    className="list-row"
                    onClick={() => onFocus({ kind: "episode", id: e.id })}
                  >
                    <Icon name="episode" size={16} className="icon-episode" />
                    <div className="list-main">
                      <div className="list-title mono">{e.source ?? e.id}</div>
                      {e.excerpt && <div className="rv-excerpt">“{e.excerpt}”</div>}
                    </div>
                    <div className="list-meta">{e.occurred_at ? ago(e.occurred_at) : ""}</div>
                    <Icon name="chevron" size={14} className="icon-chevron" />
                  </button>
                ) : (
                  <div key={e.id} className="list-row rv-hidden">
                    <Icon name="lock" size={16} />
                    <div className="list-main">
                      <div className="list-title muted">An episode you can't read</div>
                      <div className="list-sub">
                        It backs this change; approving doesn't let you read it.
                      </div>
                    </div>
                  </div>
                ),
              )}
            </div>
          )}
          {withheld > 0 && (
            <p className="muted rv-small">
              {withheld} of the {evidence.length} episodes are withheld from you.
            </p>
          )}
        </div>

        <aside className="rv-rail" aria-label="Review">
          <div className="card card-pad">
            <div className="h-section">Owners</div>
            <ul className="rv-reviewers">
              {p.required_owners.map((o) => {
                const ok = v.approvals.includes(o);
                return (
                  <li key={o}>
                    <span
                      className={`rv-owner ${ok ? "rv-ok" : v.status === "rejected" && rejection?.user === o ? "rv-bad" : ""}`}
                    >
                      <i /> <Who user={o} me={me} />
                    </span>
                    <span className="muted rv-small">
                      {ok
                        ? "approved"
                        : rejection?.user === o
                          ? "rejected"
                          : v.status === "stale"
                            ? "must review again"
                            : v.status === "published"
                              ? byAdmin
                                ? "an admin approved"
                                : byModel
                                  ? "approved automatically"
                                  : "didn't decide"
                              : v.status === "rejected"
                                ? "didn't decide"
                                : "waiting"}
                    </span>
                  </li>
                );
              })}
            </ul>

            {canDecide ? (
              <div className="rv-decision">
                <p className="rv-small muted">
                  {modelRejected && "The automatic review's rejection stands until you approve. "}
                  {asAdmin
                    ? "You aren't an owner of this, but you are an org admin: approving publishes this revision to main for every owner."
                    : last
                      ? "You are the last owner: approving publishes this revision to main."
                      : `Approving records your decision; ${waiting.length - 1} more ${waiting.length - 1 === 1 ? "owner" : "owners"} must approve before it publishes.`}
                </p>
                {!rejecting ? (
                  <div className="rv-buttons">
                    <button
                      className="btn btn-primary"
                      disabled={busy !== null}
                      onClick={() => decide("approve")}
                    >
                      <Icon name="check" size={14} />
                      {busy === "approve"
                        ? "Approving…"
                        : asAdmin
                          ? "Approve as admin"
                          : last
                            ? "Approve and publish"
                            : "Approve"}
                    </button>
                    <button
                      className="btn"
                      disabled={busy !== null}
                      onClick={() => setRejecting(true)}
                    >
                      Reject
                    </button>
                  </div>
                ) : (
                  <form
                    className="rv-reject"
                    onSubmit={(ev) => {
                      ev.preventDefault();
                      decide("reject");
                    }}
                  >
                    <textarea
                      className="field rv-note"
                      autoFocus
                      value={note}
                      onChange={(ev) => setNote(ev.target.value)}
                      placeholder="Why: the proposer reads this"
                      rows={3}
                      maxLength={2000}
                    />
                    <div className="rv-buttons">
                      <button className="btn rv-danger" disabled={busy !== null}>
                        {busy === "reject" ? "Rejecting…" : "Reject"}
                      </button>
                      <button type="button" className="btn" onClick={() => setRejecting(false)}>
                        Cancel
                      </button>
                    </div>
                  </form>
                )}
              </div>
            ) : mayDecide ? (
              <p className="rv-small muted">{READS_ONLY}: you read this review, and decide none.</p>
            ) : required && mine && v.status === "pending_review" ? (
              <p className="rv-small muted">
                You approved. Waiting on {waiting.map((o) => o).join(", ")}.
              </p>
            ) : !required &&
              !admin &&
              (v.status === "pending_review" || v.status === "approved") ? (
              <p className="rv-small muted">Only its owners decide this one.</p>
            ) : null}
            {err && (
              <p className="error-text rv-small" role="alert">
                {err}
              </p>
            )}
            <div className="rv-digest">
              <span className="muted rv-small">Revision</span>
              <CopyId id={p.digest} n={12} />
            </div>
          </div>

          {decisions.length > 0 && (
            <div className="card card-pad">
              <div className="h-section">History</div>
              <ol className="rv-hist">
                {[...decisions].reverse().map((d, i) => (
                  <li key={i}>
                    <span className="mono muted">{d.at ? ago(d.at) : ""}</span>
                    <span>
                      <Decider user={d.user} me={me} /> {d.approve ? "approved" : "rejected"}
                      {d.admin ? " as admin" : ""}
                      <DecisionNote d={d} />
                    </span>
                  </li>
                ))}
                {p.created_at && (
                  <li>
                    <span className="mono muted">{ago(p.created_at)}</span>
                    <span>
                      <Author by={p.created_by} me={me} /> proposed
                    </span>
                  </li>
                )}
              </ol>
            </div>
          )}
        </aside>
      </div>
    </section>
  );
}

/** A schema change: the schema main moves from and to, and what that breaks and adds. */
function SchemaChangeRow({ c }: { c: Change }) {
  const breaking = c.breaking ?? [];
  const adds = c.adds ?? [];
  return (
    <div className="rv-change">
      <div className="rv-change-head">
        <span className="badge">schema</span>
        {c.before === null && <span className="badge badge-accent">new</span>}
        {breaking.length > 0 && <span className="badge badge-error">breaking</span>}
      </div>
      <div className="rv-diff">
        {c.before != null && (
          <>
            <span className="rv-before">{String(c.before)}</span>
            <Icon name="arrow" size={14} />
          </>
        )}
        <span className="rv-after">{String(c.value ?? c.name ?? "")}</span>
      </div>
      {breaking.length > 0 && (
        <ul className="rv-schema-list">
          {breaking.map((b) => (
            <li key={b} className="rv-schema-break">
              {b}
            </li>
          ))}
        </ul>
      )}
      {adds.length > 0 && (
        <ul className="rv-schema-list muted">
          {adds.map((a) => (
            <li key={a}>{a}</li>
          ))}
        </ul>
      )}
      {c.before != null && breaking.length === 0 && adds.length === 0 && (
        <div className="rv-change-meta muted">No type or attribute changes.</div>
      )}
    </div>
  );
}

function ChangeRow({ c, onFocus }: { c: Change; onFocus: (f: Focus) => void }) {
  if (c.kind === "schemas") return <SchemaChangeRow c={c} />;
  // A row with no entity or attribute (an episode, a quote, an ending): what it holds, never "ended".
  if (!c.entity && !c.predicate) {
    const { what, meta } = rowSaid(c);
    return (
      <div className="rv-change">
        <div className="rv-change-head">
          <span className="badge">{KIND_WORD[c.kind] ?? c.kind}</span>
        </div>
        <div className="rv-diff">
          <span className="rv-after">{what}</span>
        </div>
        {meta.length > 0 && (
          <div className="rv-change-meta muted">
            {meta.map((m) => (
              <span key={m}>{m}</span>
            ))}
          </div>
        )}
      </div>
    );
  }
  const unchanged = c.before !== undefined && c.before !== null && c.before === c.value;
  const fresh = c.before === null;
  // A predicate that holds several values: the row adds one beside what main holds, never replaces it.
  const many = c.many === true;
  const n = c.entity ? entityName(c.entity) : null;
  return (
    <div className={`rv-change ${unchanged ? "rv-unchanged" : ""}`}>
      <div className="rv-change-head">
        <span className="badge">{KIND_WORD[c.kind] ?? c.kind}</span>
        {c.entity && (
          <button
            className="link mono"
            onClick={() => onFocus(entityFocus(c.entity!))}
            title={c.entity}
          >
            {c.entity}
          </button>
        )}
        {c.predicate && (
          <span className="rv-pred" title={c.predicate}>
            {humanize(c.predicate)}
          </span>
        )}
        {fresh && <span className="badge badge-accent">{many ? "adds" : "new"}</span>}
        {unchanged && (
          <span className="badge badge-past">{many ? "already held" : "unchanged"}</span>
        )}
        {n?.type && <span className="chip chip-type">{humanize(n.type)}</span>}
      </div>
      <div className="rv-diff">
        {c.before !== undefined && !fresh && !unchanged && (
          <>
            <span className="rv-before">{String(c.before)}</span>
            <Icon name="arrow" size={14} />
          </>
        )}
        <span className="rv-after">
          {c.value == null ? <span className="muted">ended</span> : String(c.value)}
        </span>
        {many && c.held && c.held.length > 0 && (
          <span className="muted rv-held">alongside {c.held.join(", ")}</span>
        )}
      </div>
      {(c.valid_from || (c.evidence && c.evidence.length > 0)) && (
        <div className="rv-change-meta muted">
          {c.valid_from ? <span>from {when(c.valid_from)}</span> : null}
          {c.evidence && c.evidence.length > 0 && (
            <span>
              {c.evidence.length} {c.evidence.length === 1 ? "episode" : "episodes"}
            </span>
          )}
        </div>
      )}
    </div>
  );
}

/* ---------- an entity's owner panel (the Explorer's entity pane) ---------- */

export function EntityOwnership({
  entity,
  sel,
  me,
  admin,
  onFocus,
}: {
  entity: string;
  sel: Selection;
  me?: string;
  admin: boolean;
  onFocus: (f: Focus) => void;
}) {
  const key = JSON.stringify([sel.org, sel.team, entity]);
  const ow = useRead(() => review.owners(sel), [key], "owners");
  const ps = useRead(() => review.proposals(sel, entity), [key]);
  const [err, setErr] = useState<string | null>(null);
  const [assigning, setAssigning] = useState(false);
  // A memstore without owner review: say nothing on the entity's page.
  if (ow.error && /unknown op|not supported|unexpected op/i.test(ow.error)) return null;
  const owner = ow.data?.find((o) => o.entity === entity) ?? null;
  const open = (ps.data ?? []).filter(
    (p) => p.status === "pending_review" || p.status === "approved" || p.status === "stale",
  );
  const done = (ps.data ?? []).filter((p) => p.status === "published" || p.status === "rejected");
  // A panel only when there is something under the owner's line (changes waiting or reviewed, the assign form);
  // otherwise the owner is one quiet line.
  const quiet = !open.length && !done.length && !assigning;
  return (
    <div className={`rv-entity ${quiet ? "rv-entity-quiet" : "card card-pad"}`}>
      <div className="rv-entity-head">
        <span className="rv-entity-label">
          <Icon name="lock" size={13} /> Owner
        </span>
        {!ow.data && !ow.error ? (
          <span className="muted rv-owner-line">…</span>
        ) : owner ? (
          <p className="rv-owner-line">
            <Who user={owner.user} me={me} />
            {owner.since ? <span className="muted"> since {when(owner.since)}</span> : null}
            <span className="muted">
              {" "}
              · changes wait for {owner.user === me ? "you" : "them"}
              {open.length ? `; ${open.length} waiting now` : ""}
            </span>
            {owner.user === me && (
              <>
                {" "}
                <TransferButton sel={sel} owner={owner} onDone={ow.reload} onError={setErr} />
              </>
            )}
          </p>
        ) : (
          <p className="rv-owner-line muted">
            None · changes publish without review
            {admin && !assigning && (
              <>
                {" · "}
                <button className="link" onClick={() => setAssigning(true)}>
                  Assign an owner
                </button>
              </>
            )}
          </p>
        )}
        <button className="link rv-small rv-inbox" onClick={() => onFocus({ kind: "review" })}>
          Review inbox
        </button>
      </div>
      {!owner && admin && assigning && (
        <AssignOwner
          sel={sel}
          taken={[]}
          preset={entity}
          onDone={() => {
            setAssigning(false);
            ow.reload();
          }}
        />
      )}
      {err && (
        <p className="error-text rv-small" role="alert">
          {err}
        </p>
      )}
      {open.length > 0 && (
        <>
          <div className="h-section rv-tight">
            Waiting <span className="count">{open.length}</span>
          </div>
          <div className="rv-rows rv-rows-flat">
            {open.map((p) => (
              <ProposalRow key={p.id} p={p} me={me} onFocus={onFocus} />
            ))}
          </div>
        </>
      )}
      {done.length > 0 && (
        <details className="rv-done">
          <summary className="h-section rv-tight">
            <Icon name="chevron" size={12} /> Reviewed <span className="count">{done.length}</span>
          </summary>
          <div className="rv-rows rv-rows-flat">
            {done.map((p) => (
              <ProposalRow key={p.id} p={p} me={me} onFocus={onFocus} />
            ))}
          </div>
        </details>
      )}
    </div>
  );
}
