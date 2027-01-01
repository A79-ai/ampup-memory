// A piece of work carried from agent to agent (`resume_session`), on the page of any of its sessions: where it went
// (each session in the order it took the work up, why one stopped, the checkout it left and which holds it now), and
// its sessions' transcripts read as one, in that order. `/admin {op: "conversation", chain: true}` answers the chain
// with no text, for the readers a session's full transcript has (its author, and the org's admins where the org lets
// them); each session's text is that same read, of one member at a time, so nothing here is read another way.
import { useEffect, useState, type ReactNode } from "react";
import { call } from "../memory/api";
import { when } from "../memory/format";
import type { Selection } from "../memory/types";
import { harnessName } from "./harness";
import { plural } from "./Trace";
import { WholeTranscript } from "./WholeTranscript";

interface Named {
  app: string;
  session_id: string;
}
export interface Member extends Named {
  holds: boolean;
  last_at: string;
  resumed_at?: string;
  from?: Named;
  stopped?: string;
  /** When its agent said the usage limit that stopped it clears, in seconds since 1970. */
  stopped_until?: number;
  checkout?: { remote?: string; branch?: string; head?: string; dirty?: number; ahead?: number };
  parts: { from: number; sent_at: string }[];
  /** Its logged sessions, by the id a trace page opens. */
  conversations: string[];
}
export interface Chain extends Named {
  repo: string;
  members: Member[];
}

const us = (t?: string | null) => (t ? Date.parse(t) * 1000 : null);
const same = (a: Named, b: Named) => a.app === b.app && a.session_id === b.session_id;
const STOPPED: Record<string, string> = { usage_limit: "Stopped at a usage limit" };
/** Whether the limit that stopped `m` is over, by what its agent said. */
const cleared = (m: Member) => m.stopped_until != null && m.stopped_until * 1000 <= Date.now();
/** A reset time as a card says it: the hour today, the day too on another. */
function clearsAt(secs: number): string {
  const d = new Date(secs * 1000);
  const time = d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  const today = d.toDateString() === new Date().toDateString();
  return today ? `at ${time}` : `${d.toLocaleDateString(undefined, { month: "short", day: "numeric" })} at ${time}`;
}

/** The chain logged session `id` is of, once read: null where it is of none, or its reader may not read it. */
export function useChain(sel: Selection, id: string, ask: boolean): Chain | null {
  const [chain, setChain] = useState<Chain | null>(null);
  useEffect(() => {
    setChain(null);
    if (!ask) return;
    let live = true;
    call<{ chain?: Chain | null }>({ org: sel.org, team: sel.team }, "admin", { op: "conversation", id, chain: true }).then(
      (v) => live && setChain(v.chain?.members?.length ? v.chain : null),
      // An engine from before chains, or a reader it refuses: the page is as it was.
      () => {},
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, id, ask]);
  return chain;
}

/** The agents in the order each took the work up: the one it began in first, and again where it took it back. */
export function pathOf(chain: Chain): string[] {
  const path = chain.members.map((m) => harnessName(m.app));
  const root = chain.members.find((m) => same(m, chain));
  if (root && chain.members[0] !== root) path.unshift(harnessName(root.app));
  return path;
}

function checkoutLine(c: NonNullable<Member["checkout"]>): string {
  const at = [c.branch && `branch ${c.branch}`, c.head && `at ${c.head.slice(0, 7)}`].filter(Boolean).join(" ");
  const left = [
    c.dirty != null && (c.dirty ? plural(c.dirty, "uncommitted file") : "nothing uncommitted"),
    c.ahead ? `${plural(c.ahead, "commit")} not pushed` : null,
  ].filter(Boolean);
  return [at, ...left].filter(Boolean).join(" · ");
}

export function ChainCard({
  chain,
  thread,
  onOpen,
}: {
  chain: Chain;
  /** The harness's id of the session this page shows. */
  thread: string;
  onOpen: (id: string) => void;
}) {
  return (
    <section className="tr-card" aria-labelledby="tr-chain-h">
      <div className="tr-card-head">
        <h2 id="tr-chain-h">Carried across agents</h2>
        <span className="tr-muted tr-small">
          {pathOf(chain).join(" → ")} · one id in each: <span className="mono">{chain.session_id}</span>
        </span>
      </div>
      <ol className="tr-chain">
        {chain.members.map((m) => {
          const began = same(m, chain);
          const here = m.session_id === thread;
          const open = m.conversations[m.conversations.length - 1];
          return (
            <li key={`${m.app}/${m.session_id}`} className={`tr-chain-m ${m.holds ? "tr-chain-holds" : ""}`}>
              <div className="tr-chain-name">
                <b>{harnessName(m.app)}</b>
                <span className="tr-muted tr-small mono">{m.session_id.slice(0, 8)}</span>
              </div>
              <div className="tr-muted tr-small">Last saved {when(us(m.last_at))}</div>
              <div className="tr-small">
                {began && "Began here"}
                {began && m.from && " · "}
                {m.from &&
                  `${began ? "took it back" : "Resumed"} from ${harnessName(m.from.app)}, ${when(us(m.resumed_at))}`}
              </div>
              {m.checkout && <div className="tr-muted tr-small">{checkoutLine(m.checkout)}</div>}
              {m.stopped_until != null && (
                <div className="tr-muted tr-small">
                  {cleared(m) ? "Its limit has cleared since" : `Its limit clears ${clearsAt(m.stopped_until)}`}
                </div>
              )}
              <div className="tr-chain-foot">
                {m.stopped && <span className="tr-pill tr-pill-bad">{STOPPED[m.stopped] ?? `Stopped: ${m.stopped}`}</span>}
                {m.holds && <span className="tr-pill tr-pill-ok">Holds it now</span>}
                {here ? (
                  <span className="tr-muted tr-small">this session</span>
                ) : open ? (
                  <button type="button" className="tr-link" onClick={() => onOpen(open)}>
                    Open this session
                  </button>
                ) : (
                  <span className="tr-muted tr-small">no session page</span>
                )}
              </div>
            </li>
          );
        })}
      </ol>
      <p className="tr-muted tr-small tr-none">
        A session is listed once, where it last took the work up. Each agent keeps its own session; resuming in another
        moves the work there.
      </p>
    </section>
  );
}

/** Every session of the chain read as one, in the order the work moved. */
export function ChainTranscript({
  chain,
  sel,
  id,
  person,
  at,
}: {
  chain: Chain;
  sel: Selection;
  /** The logged session the page shows: the read is its reader's. */
  id: string;
  person: string;
  at: number;
}) {
  const root = chain.members.find((m) => same(m, chain));
  // The session it began in took the work back: its turns before that come first, the others between.
  const split = root && root.from && chain.members[0] !== root ? root : null;
  // A session's checkout is the one its last save saw: said where its last turns are, not where it began.
  const head = (m: Member, what: string, last = true) => (
    <div className="tr-chain-row" role="separator">
      <b>
        {what} {harnessName(m.app)}
      </b>
      <span className="tr-muted tr-small">
        {[
          last && m.resumed_at && when(us(m.resumed_at)),
          last && m.checkout && `checkout when last saved: ${checkoutLine(m.checkout)}`,
        ]
          .filter(Boolean)
          .join(" · ")}
      </span>
    </div>
  );
  const one = (m: Member, between?: ReactNode) => (
    <WholeTranscript
      key={`${m.app}/${m.session_id}`}
      sel={sel}
      id={id}
      person={person}
      at={at}
      member={{ app: m.app, session_id: m.session_id }}
      split={between ? { between, after: head(m, "Resumed in") } : undefined}
    />
  );
  const others = chain.members.filter((m) => m !== split);
  const rest = others.map((m, k) => (
    <div key={`${m.app}/${m.session_id}`} className="tr-chain-part">
      {head(m, k === 0 && !split && same(m, chain) ? "Began in" : "Resumed in")}
      {one(m)}
    </div>
  ));
  if (!split) return <>{rest}</>;
  return (
    <div className="tr-chain-part">
      {head(split, "Began in", false)}
      {one(split, rest)}
    </div>
  );
}
