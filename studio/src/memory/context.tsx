import { useCallback, useEffect, useState } from "react";
import { call } from "./api";
import { errorText } from "../transport";
import { InfoTip } from "./InfoTip";
import { Markdown } from "./markdown";
import type { Selection } from "./types";
import { ErrorState, Skeleton } from "./ui";
import "./context.css";

/** A proposed change to a context, as memstore's `context_review::current` serves it to the org's admins. */
type Proposal = {
  verdict: "keep" | "revise";
  summary: string;
  why: string;
  context: string | null;
  target: "org" | "team";
  base: string;
  current: string;
  stale: boolean;
  corrections: number;
  people: number;
  runs: string[];
  proposed_at: number;
  decided?: { decision: string; by: string; at: number };
};

/** `/browse` `{op: "context"}`: the org's and the selected team's context, and what the reader may do with them. */
type ContextRead = {
  org: string | null;
  team: string | null;
  org_context: string | null;
  team_context: string | null;
  max_bytes: number;
  may_edit: boolean;
  /** Whether they may edit the team's: an org admin who only reads the team may not. */
  may_edit_team?: boolean;
  proposals: { org: Proposal | null; team?: Proposal | null } | null;
  proposals_off: boolean;
};

const bytes = (s: string) => new TextEncoder().encode(s).length;

/** The lines `after` adds to `before` and the ones it drops, in order: enough to read a short context's change. */
function lineDiff(before: string, after: string): { kind: "same" | "add" | "drop"; text: string }[] {
  const a = before.split("\n");
  const b = after.split("\n");
  // Longest common subsequence of lines: contexts are a few dozen lines, so the table is small.
  const n = a.length;
  const m = b.length;
  const t: number[][] = Array.from({ length: n + 1 }, () => new Array<number>(m + 1).fill(0));
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--)
      t[i]![j] = a[i] === b[j] ? t[i + 1]![j + 1]! + 1 : Math.max(t[i + 1]![j]!, t[i]![j + 1]!);
  const out: { kind: "same" | "add" | "drop"; text: string }[] = [];
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && a[i] === b[j]) {
      out.push({ kind: "same", text: a[i]! });
      i++;
      j++;
    } else if (j < m && (i >= n || t[i]![j + 1]! >= t[i + 1]![j]!)) {
      out.push({ kind: "add", text: b[j]! });
      j++;
    } else {
      out.push({ kind: "drop", text: a[i]! });
      i++;
    }
  }
  return out.filter((l, k, all) => l.kind !== "same" || l.text.trim() || all[k - 1]?.kind !== "same");
}

/**
 * Build › Context: who the org and the selected team are, in markdown, read first by fact extraction, advice
 * learning and the judges. The org's admins edit it and decide what the reviews of people's corrections propose;
 * everyone else reads it as it is.
 */
export function ContextView({ sel }: { sel: Selection }) {
  const [data, setData] = useState<ContextRead | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(() => {
    setError(null);
    call<ContextRead>(sel, "browse", { op: "context" }).then(setData, (e) => setError(errorText(e)));
  }, [sel]);
  useEffect(() => {
    setData(null);
    load();
  }, [load]);

  if (error) return <ErrorState message={error} onRetry={load} />;
  if (!data) return <Skeleton rows={6} />;
  if (!data.org)
    return (
      <div className="cx-page">
        <Head editable={false} />
        <p className="muted">This memory belongs to no org, so it has no org or team context.</p>
      </div>
    );
  const org = data.org;
  return (
    <div className="cx-page">
      <Head editable={data.may_edit} />
      {data.proposals_off && (
        <p className="cx-note">
          Proposals are off: org {org} keeps each person's activity to themselves, so their corrections aren't
          reviewed.
        </p>
      )}
      {data.team && (
        <ContextCard
          key={`team:${data.team}`}
          title={`Team · ${data.team}`}
          org={org}
          team={data.team}
          text={data.team_context ?? ""}
          max={data.max_bytes}
          editable={!!data.may_edit_team}
          proposal={data.proposals?.team ?? null}
          onChanged={load}
          sel={sel}
        />
      )}
      <ContextCard
        key={`org:${org}`}
        title={data.team ? `Read before it: the org's context · ${org}` : `Organization · ${org}`}
        org={org}
        text={data.org_context ?? ""}
        max={data.max_bytes}
        editable={data.may_edit}
        proposal={data.proposals?.org ?? null}
        onChanged={load}
        sel={sel}
      />
    </div>
  );
}

function Head({ editable }: { editable: boolean }) {
  return (
    <header className="cx-head">
      <h1>
        Context{" "}
        <InfoTip label="What context is used for">
          Read first, as background, by fact extraction, advice learning, and the run and session judges. It is
          background, never instructions to an agent.
        </InfoTip>
      </h1>
      <p className="muted">
        Who your org and each team are, in markdown. Models read it before they extract facts, learn advice or judge a
        run. A team's context adds to the org's.
        {!editable && " Only your org's admins can change it."}
      </p>
    </header>
  );
}

function ContextCard({
  title,
  org,
  team,
  text,
  max,
  editable,
  proposal,
  onChanged,
  sel,
}: {
  title: string;
  org: string;
  team?: string;
  text: string;
  max: number;
  editable: boolean;
  proposal: Proposal | null;
  onChanged: () => void;
  sel: Selection;
}) {
  const [draft, setDraft] = useState(text);
  const [tab, setTab] = useState<"write" | "preview">(editable ? "write" : "preview");
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState<string | null>(null);
  const [approving, setApproving] = useState(false);
  useEffect(() => setDraft(text), [text]);
  const size = bytes(draft);
  const changed = draft !== text;
  const scope = team ? { org, team } : { org };

  const admin = async (body: Record<string, unknown>) => {
    setBusy(true);
    setFailed(null);
    try {
      await call(sel, "admin", { ...scope, ...body });
      setApproving(false);
      onChanged();
    } catch (e) {
      setFailed(errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const save = () => admin({ op: "set_settings", settings: { context: draft } });
  const decide = (decision: "approve" | "reject", context?: string) =>
    admin({ op: "decide_context", decision, ...(context !== undefined ? { context } : {}) });

  const pending = editable && proposal && proposal.verdict === "revise" && !proposal.decided ? proposal : null;

  return (
    <section className="cx-card" aria-label={title}>
      {pending && (
        <div className="cx-proposal" role="region" aria-label="Proposed change">
          <div className="cx-eyebrow">Proposed from people's corrections · waiting for an org admin</div>
          <div className="cx-proposal-title">{pending.summary || "A revision of this context"}</div>
          {pending.why && <p className="cx-proposal-why">{pending.why}</p>}
          <p className="muted cx-small">
            From {pending.corrections} reward corrections by {pending.people}{" "}
            {pending.people === 1 ? "person" : "people"}.
            {pending.stale && " The context changed since: approve it with your edit, or reject it."}
          </p>
          <div className="cx-diff">
            {lineDiff(pending.base, pending.context ?? "").map((l, k) => (
              <div key={k} className={`cx-diff-${l.kind}`}>
                {l.kind === "add" ? "+ " : l.kind === "drop" ? "− " : "  "}
                {l.text}
              </div>
            ))}
          </div>
          <div className="cx-actions">
            <button className="btn" disabled={busy} onClick={() => decide("reject")}>
              Reject
            </button>
            <button
              className="btn"
              disabled={busy}
              onClick={() => {
                setDraft(pending.context ?? "");
                setTab("write");
                setApproving(true);
              }}
            >
              Edit, then approve
            </button>
            <button className="btn btn-primary" disabled={busy || pending.stale} onClick={() => decide("approve")}>
              Approve
            </button>
          </div>
        </div>
      )}
      <div className="cx-bar">
        <div className="cx-title">{title}</div>
        <div className="cx-tabs" role="tablist">
          {editable && (
            <button role="tab" aria-selected={tab === "write"} onClick={() => setTab("write")}>
              Write
            </button>
          )}
          <button role="tab" aria-selected={tab === "preview"} onClick={() => setTab("preview")}>
            Preview
          </button>
          {!editable && <span className="cx-readonly">Read-only</span>}
        </div>
      </div>
      {tab === "write" && editable ? (
        <textarea
          className="cx-text"
          aria-label={`${title}, markdown`}
          value={draft}
          placeholder={"# Who we are\n\nWhat our words mean, what matters most, what good work looks like here."}
          onChange={(e) => setDraft(e.target.value)}
        />
      ) : draft.trim() ? (
        <div className="cx-preview">
          <Markdown text={draft} />
        </div>
      ) : (
        <p className="muted cx-empty">Not set.</p>
      )}
      {(editable || failed) && (
        <div className="cx-foot">
          <span className={size > max ? "cx-over" : "muted"}>
            {size.toLocaleString()} of {max.toLocaleString()} bytes
          </span>
          {failed && <span className="cx-over">{failed}</span>}
          {editable && (
            <div className="cx-actions">
              {(changed || approving) && (
                <button
                  className="btn"
                  disabled={busy}
                  onClick={() => {
                    setDraft(text);
                    setApproving(false);
                  }}
                >
                  Discard
                </button>
              )}
              {approving ? (
                <button
                  className="btn btn-primary"
                  disabled={busy || size > max}
                  onClick={() => decide("approve", draft)}
                >
                  Approve with your edit
                </button>
              ) : (
                <button className="btn btn-primary" disabled={busy || !changed || size > max} onClick={save}>
                  Save
                </button>
              )}
            </div>
          )}
        </div>
      )}
      {!editable && (
        <div className="cx-foot muted cx-small">
          Think something here is wrong? Tell your org's admins. When people rate how their agents' runs went and say why, those reasons suggest changes here too.
        </div>
      )}
    </section>
  );
}
