// Feed: what the agents working in the memory read are doing right now (memstore's `/browse` `{"op": "live"}`,
// `crate::live`): a timeline with a post per open session, the latest started on top, each with its task line (what
// it was asked to do, in a few words), its repository and last step, and sessions on the same work marked. Read again
// every few seconds while the page shows: a session that started since comes in at the top. Listed while the org's
// live feed is on (`/me`'s `live_feed`, the transport's `live` capability); on `serve --local`, the local caller's own
// sessions.
//
// Task lines, people's names and targets are other people's text: shown as plain text only (`plain`).
import { useCallback, useEffect, useMemo, useState } from "react";
import { ApiError, call } from "../memory/api";
import { usePoll } from "../memory/poll";
import { plain } from "../memory/held";
import { harnessName } from "./harness";
import { Avatar, personLabel } from "./sessionTable";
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
  last?: {
    tool: string;
    target?: string | null;
    agent_id?: string | null;
  } | null;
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

/** `at` (µs) as how long ago, as a timeline says it: "8s", "6m", "2h". */
function ago(at: number | null | undefined, now: number): string {
  if (!at) return "";
  const secs = Math.max(0, Math.floor((now - at / 1000) / 1000));
  if (secs < 60) return `${secs}s`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m`;
  return `${Math.floor(secs / 3600)}h`;
}

/** Sessions the latest started first: a new one comes in at the top, and a heartbeat moves none. */
function newestFirst(sessions: LiveSession[]): LiveSession[] {
  return [...sessions].sort((x, y) => (y.started_at ?? 0) - (x.started_at ?? 0) || x.key.localeCompare(y.key));
}

/**
 * The sessions of `next` that weren't in `prev`, to show coming in. None on the first read, nor where no key carried
 * over (the server restarted, and gave every session a new key).
 */
function arrived(prev: Live | undefined, next: Live): Set<string> {
  if (!prev) return new Set();
  const before = new Set(prev.sessions.map((s) => s.key));
  const kept = next.sessions.some((s) => before.has(s.key));
  if (before.size > 0 && !kept) return new Set();
  return new Set(next.sessions.filter((s) => !before.has(s.key)).map((s) => s.key));
}

export function Feed({ sel }: { sel: Selection }) {
  const [got, setGot] = useState<{
    live?: Live;
    error?: unknown;
    now: number;
    fresh?: Set<string>;
  }>({
    now: Date.now(),
  });
  const key = JSON.stringify([sel.org, sel.team]);
  const load = useCallback(
    () =>
      call<Live>(sel, "browse", { op: "live" }).then(
        (live) =>
          setGot((g) => ({
            live,
            now: Date.now(),
            fresh: arrived(g.live, live),
          })),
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

  const { live, error, now, fresh } = got;
  const sessions = useMemo(() => live?.sessions ?? [], [live]);
  const timeline = useMemo(() => newestFirst(sessions), [sessions]);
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
        The agent sessions open in this memory right now, the latest started on top: what each was asked to do and its
        last step, read again every few seconds. Sessions on the same work in the same repository are marked, so their
        people can check with each other before doing it twice. Prompts, commands and file contents are never shown
        here.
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
        <div className="st-pad-x">
          <ol className="feed-timeline" aria-label="Open sessions, the latest started first">
            {timeline.map((s) => (
              <Post key={s.key} s={s} now={now} byKey={byKey} fresh={fresh?.has(s.key) ?? false} />
            ))}
          </ol>
        </div>
      )}
    </div>
  );
}

function Post({
  s,
  now,
  byKey,
  fresh,
}: {
  s: LiveSession;
  now: number;
  byKey: Map<string, LiveSession>;
  /** Started since the last read: shown coming in. */
  fresh: boolean;
}) {
  const same = (s.same_work ?? []).filter((w) => byKey.has(w.key));
  const person = plain(s.person, false);
  const step = s.last
    ? [plain(s.last.tool, false), s.last.target ? plain(s.last.target, false) : ""].filter(Boolean).join(" ")
    : "";
  return (
    <li className={`feed-post${fresh ? " feed-fresh" : ""}${same.length ? " feed-same" : ""}`}>
      <Avatar id={person} />
      <div className="feed-body">
        <div className="feed-head">
          <span className="feed-name">{s.mine ? "You" : personLabel(person)}</span>
          <span className="feed-handle">{person}</span>
          {s.started_at ? (
            <span className="feed-time" title={new Date(s.started_at / 1000).toLocaleString()}>
              · {ago(s.started_at, now)}
            </span>
          ) : null}
        </div>
        <p className="feed-task">
          {s.task ? plain(s.task, false) : <span className="st-quiet">No task line yet</span>}
        </p>
        {same.length > 0 && (
          <div className="feed-quote">
            Same work as{" "}
            {same.map((w, i) => {
              const other = byKey.get(w.key)!;
              // Another of yours from your own post; yours from someone else's.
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
          </div>
        )}
        <div className="feed-foot">
          {s.repo && <span className="feed-repo">{plain(s.repo, false)}</span>}
          {s.harness && <span>{harnessName(s.harness)}</span>}
          {step && (
            <span className="feed-step">
              <code>{step}</code> {ago(s.at, now)} ago
              {s.last?.agent_id ? ", by a subagent" : ""}
            </span>
          )}
        </div>
      </div>
    </li>
  );
}
