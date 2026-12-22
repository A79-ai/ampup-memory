// Feed: what the agents working in the memory read are doing right now (memstore's `/browse` `{"op": "live"}`,
// `crate::live`): a card per open session, grouped by repository, each with its task line (what it was asked to do,
// in a few words) and its last step, and sessions on the same work marked. Read again every few seconds while the
// page shows. Listed while the org's live feed is on (`/me`'s `live_feed`, the transport's `live` capability); on
// `serve --local`, the local caller's own sessions.
//
// Task lines, people's names and targets are other people's text: shown as plain text only (`plain`).
import { useCallback, useEffect, useMemo, useState } from "react";
import { ApiError, call } from "../memory/api";
import { usePoll } from "../memory/poll";
import { plain } from "../memory/held";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import "./feed.css";

/** How often the feed is read again while the page shows (ms). */
const EVERY = 5_000;

/** One open session, as the live read answers it. */
interface LiveSession {
  /** Stands for the session in this read (its id is its owner's alone). */
  key: string;
  person: string;
  /** The reader's own. */
  mine: boolean;
  harness?: string | null;
  repo?: string | null;
  /** When it started (µs). */
  started_at?: number | null;
  /** What it was asked to do, in a few words (the server's routing model writes it). */
  task?: string | null;
  last?: { tool: string; target?: string | null; agent_id?: string | null } | null;
  /** Its last heartbeat (µs). */
  at: number;
  /** The other sessions of this read on the same work, and why. */
  same_work?: { key: string; why: string }[];
}

interface Live {
  org: string;
  scope: string;
  fresh_secs: number;
  sessions: LiveSession[];
}

/** `at` (µs) as how long ago, in a few characters. */
function ago(at: number | null | undefined, now: number): string {
  if (!at) return "";
  const secs = Math.max(0, Math.floor((now - at / 1000) / 1000));
  if (secs < 60) return `${secs} s`;
  if (secs < 3600) return `${Math.floor(secs / 60)} min`;
  return `${Math.floor(secs / 3600)} h`;
}

/** A harness's name as people say it. */
function harnessName(h: string | null | undefined): string {
  const known: Record<string, string> = {
    "claude-code": "Claude Code",
    codex: "Codex",
    cursor: "Cursor",
    "gemini-cli": "Gemini CLI",
  };
  return h ? (known[h] ?? plain(h, false)) : "";
}

/**
 * Sessions by repository, in an order a heartbeat doesn't change, so no card moves while it is read: repositories by
 * name (none last), each one's sessions the latest started first.
 */
function byRepo(sessions: LiveSession[]): [string, LiveSession[]][] {
  const groups = new Map<string, LiveSession[]>();
  for (const s of sessions) {
    const repo = s.repo ? plain(s.repo, false) : "";
    groups.set(repo, [...(groups.get(repo) ?? []), s]);
  }
  return [...groups.entries()]
    .sort(([a], [b]) => (!a ? 1 : !b ? -1 : a.localeCompare(b)))
    .map(([repo, list]) => [
      repo,
      [...list].sort((x, y) => (y.started_at ?? 0) - (x.started_at ?? 0) || x.key.localeCompare(y.key)),
    ]);
}

export function Feed({ sel }: { sel: Selection }) {
  const [got, setGot] = useState<{ live?: Live; error?: unknown; now: number }>({ now: Date.now() });
  const key = JSON.stringify([sel.org, sel.team]);
  const load = useCallback(
    () =>
      call<Live>(sel, "browse", { op: "live" }).then(
        (live) => setGot({ live, now: Date.now() }),
        (e: unknown) => {
          setGot((g) => ({ ...g, error: e, now: Date.now() }));
          throw e;
        },
      ),
    // The selection's memory, as `key` names it.
    [key],
  );
  useEffect(() => {
    setGot({ now: Date.now() });
    void load().catch(() => {});
  }, [load]);
  usePoll(true, EVERY, load, [key]);

  const { live, error, now } = got;
  const sessions = useMemo(() => live?.sessions ?? [], [live]);
  const groups = useMemo(() => byRepo(sessions), [sessions]);
  const byKey = useMemo(() => new Map(sessions.map((s) => [s.key, s])), [sessions]);
  const people = new Set(sessions.map((s) => s.person)).size;
  const off = error instanceof ApiError && error.status === 403;

  return (
    <div className="studio st-admin feed">
      <header className="st-banner">
        <div className="st-banner-who">
          <h1>Feed</h1>
        </div>
        {live && (
          <dl className="st-banner-facts">
            <div>
              <dt>Open sessions</dt>
              <dd className="st-fig">{sessions.length.toLocaleString()}</dd>
            </div>
            <div>
              <dt>People</dt>
              <dd className="st-fig">{people.toLocaleString()}</dd>
            </div>
          </dl>
        )}
      </header>
      <p className="st-lede st-quiet">
        The agent sessions open in this memory right now: what each was asked to do and its last step, read again every
        few seconds. Sessions on the same work in the same repository are marked, so their people can check with each
        other before doing it twice. Prompts, commands and file contents are never shown here.
      </p>
      {off ? (
        <p className="st-quiet st-pad" role="status">
          {plain((error as ApiError).message, false)}
        </p>
      ) : error && !live ? (
        <p className="st-error st-pad" role="alert">
          {errorText(error)}{" "}
          <button className="st-btn" onClick={() => void load().catch(() => {})}>
            Try again
          </button>
        </p>
      ) : !live ? (
        <p className="st-quiet st-pad">Reading the feed…</p>
      ) : sessions.length === 0 ? (
        <p className="st-quiet st-pad">
          No agent session is open in this memory right now. When someone starts one with AmpUp Memory's hooks, it shows
          here within a few seconds of its first step.
        </p>
      ) : (
        <div className="st-pad-x feed-groups">
          {groups.map(([repo, list]) => (
            <section key={repo || "-"} className="feed-group" aria-label={repo || "No repository"}>
              <h2 className="feed-repo">
                {repo || <span className="st-quiet">No repository</span>}
                <span className="feed-repo-count">{list.length}</span>
              </h2>
              <ul className="feed-list">
                {list.map((s) => (
                  <Card key={s.key} s={s} now={now} byKey={byKey} />
                ))}
              </ul>
            </section>
          ))}
        </div>
      )}
    </div>
  );
}

function Card({ s, now, byKey }: { s: LiveSession; now: number; byKey: Map<string, LiveSession> }) {
  const same = (s.same_work ?? []).filter((w) => byKey.has(w.key));
  const who = s.mine ? "You" : plain(s.person, false);
  const step = s.last
    ? [plain(s.last.tool, false), s.last.target ? plain(s.last.target, false) : ""].filter(Boolean).join(" ")
    : "";
  return (
    <li className={`feed-card ${same.length ? "feed-same" : ""}`}>
      <div className="feed-meta">
        <span className="feed-who">{who}</span>
        {s.harness && <span>{harnessName(s.harness)}</span>}
        {s.started_at ? <span>started {ago(s.started_at, now)} ago</span> : null}
      </div>
      <p className="feed-task">
        {s.task ? plain(s.task, false) : <span className="st-quiet">No task line yet</span>}
      </p>
      {step && (
        <p className="feed-step">
          <span className="feed-step-label">Last step</span> <code>{step}</code>{" "}
          <span className="st-quiet">
            {ago(s.at, now)} ago{s.last?.agent_id ? ", by a subagent" : ""}
          </span>
        </p>
      )}
      {same.length > 0 && (
        <p className="feed-overlap">
          Same work as{" "}
          {same.map((w, i) => {
            const other = byKey.get(w.key)!;
            // Another of yours from your own card; yours from someone else's.
            const name = other.mine
              ? s.mine
                ? "your other session"
                : "your session"
              : `${plain(other.person, false)}'s session`;
            return (
              <span key={w.key}>
                {i > 0 && (i === same.length - 1 ? " and " : ", ")}
                {name} ({plain(w.why, false)})
              </span>
            );
          })}
        </p>
      )}
    </li>
  );
}
