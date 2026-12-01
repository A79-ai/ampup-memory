// Waiting: what apps paired to this memory from elsewhere (a chat app in the cloud, say) asked it to remember, held
// until the person approves it (memstore's `/admin` `held_list`, `held_approve`, `held_reject`). Only a local
// server's own caller reaches it, on the server's local port: the transport's `held` capability, probed.
//
// Everything shown here was written by an app, so it is shown as plain text only: React's text, never HTML, with
// control and direction-changing characters taken out first (`plain`), as `ampup-memory held list` does.
import { useCallback, useEffect, useMemo, useState } from "react";
import { call } from "./api";
import { usePoll } from "./poll";
import { Icon } from "./ui";
import { errorText } from "../transport";
import type { Selection } from "./types";
import "./held.css";

/** One held write, as `held_list` answers it. */
export interface HeldItem {
  id: string;
  kind: "note" | "session" | string;
  /** The held key's name: the app it was made for. */
  app: string;
  /** When the app sent it (a session: when it started), RFC 3339. */
  at: string;
  expires_at: string;
  /** A session: `open` until the app ends it, then `ended`. */
  state?: string;
  ended_at?: string;
  // A note's.
  source?: unknown;
  body?: unknown;
  for?: unknown;
  // A session's.
  context?: unknown;
  task?: unknown;
  transcript?: unknown;
  outcome?: unknown;
  reason?: unknown;
  repo?: unknown;
  reward?: unknown;
}

interface HeldList {
  held?: HeldItem[];
  expire_after_days?: string;
}

/**
 * `s` as text that can't redraw or hide part of itself: no control characters (but line breaks and tabs, where
 * `lines`), no zero-width or direction-changing ones. With `lines` false, on one line. Anything but a string is shown
 * as its JSON.
 */
export function plain(s: unknown, lines = true): string {
  if (s == null) return "";
  const text = typeof s === "string" ? s : JSON.stringify(s);
  const kept = text
    .replace(/\r\n?/g, "\n")
    // C0 and C1 controls (but \t and \n), and the invisible and bidi controls: zero-width spaces and marks,
    // embeddings, overrides and isolates, word joiners, the BOM, the Arabic letter mark.
    .replace(
      /[\u0000-\u0008\u000b-\u001f\u007f-\u009f؜᠎​-‏‪-‮⁠-⁯﻿￹-￻]/g,
      "",
    );
  if (!lines) return kept.replace(/\s+/g, " ").trim();
  return kept.replace(/\n{3,}/g, "\n\n").trim();
}

/**
 * What waits, read as the page opens and every half minute after (and again whenever `reload` is called): for the
 * sidebar's count, Home's banner and the page itself. `on`: whether the transport reaches it.
 */
export function useHeld(sel: Selection, on: boolean) {
  const [got, setGot] = useState<{ items?: HeldItem[]; days?: string; error?: unknown }>({});
  const key = JSON.stringify([sel.org, sel.team]);
  const load = useCallback(
    () =>
      call<HeldList>(sel, "admin", { op: "held_list" }).then(
        (r) => setGot({ items: r.held ?? [], days: r.expire_after_days }),
        (e: unknown) => {
          setGot((g) => ({ ...g, error: e }));
          throw e;
        },
      ),
    // The selection's memory, as `key` names it.
    [key],
  );
  useEffect(() => {
    if (on) void load().catch(() => {});
  }, [on, load]);
  usePoll(on, 30_000, load, [key]);
  return {
    items: on ? got.items : undefined,
    days: got.days,
    error: on ? got.error : undefined,
    reload: () => load().catch(() => {}),
  };
}

/** A date as the reader's clock says it. */
function at(rfc: string | undefined): string {
  if (!rfc) return "";
  const t = new Date(rfc);
  return Number.isNaN(t.getTime())
    ? plain(rfc, false)
    : t.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** How it went for each item decided: approved, rejected, or why it failed. */
type Outcome = { done: "approved" | "rejected" } | { failed: string };

export function Held({
  sel,
  items,
  days,
  error,
  reload,
}: {
  sel: Selection;
  items: HeldItem[] | undefined;
  days?: string;
  error?: unknown;
  reload: () => Promise<unknown>;
}) {
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState<Set<string>>(new Set());
  const [said, setSaid] = useState<string | null>(null);
  const [failed, setFailed] = useState<Record<string, string>>({});
  const list = useMemo(() => items ?? [], [items]);
  // What is picked and still waits (an item decided elsewhere drops out).
  const ids = useMemo(() => new Set(list.map((i) => i.id)), [list]);
  const chosen = [...picked].filter((id) => ids.has(id));
  const all = list.length > 0 && chosen.length === list.length;

  const decide = async (which: string[], approve: boolean) => {
    if (!which.length) return;
    setSaid(null);
    setBusy((b) => new Set([...b, ...which]));
    const out: Record<string, Outcome> = {};
    // One at a time: each approval is a write to the memory.
    for (const id of which) {
      try {
        await call(sel, "admin", { op: approve ? "held_approve" : "held_reject", id });
        out[id] = { done: approve ? "approved" : "rejected" };
      } catch (e) {
        out[id] = { failed: errorText(e) };
      }
    }
    const ok = Object.values(out).filter((o) => "done" in o).length;
    const bad = Object.entries(out).filter(
      (e): e is [string, { failed: string }] => "failed" in e[1],
    );
    setFailed((f) => {
      const next = { ...f };
      for (const id of which) delete next[id];
      for (const [id, o] of bad) next[id] = o.failed;
      return next;
    });
    // What failed stays picked, to try again.
    setPicked((p) => new Set([...p].filter((id) => !(out[id] && "done" in out[id]))));
    setBusy((b) => new Set([...b].filter((id) => !which.includes(id))));
    const verb = approve ? "Approved" : "Rejected";
    setSaid(
      [
        ok > 0 &&
          (approve
            ? `${verb} ${ok}: ${ok === 1 ? "it is" : "they are"} in your memory now.`
            : `${verb} ${ok}: ${ok === 1 ? "it is" : "they are"} gone.`),
        bad.length > 0 && `${bad.length} couldn't be ${approve ? "approved" : "rejected"}.`,
      ]
        .filter(Boolean)
        .join(" "),
    );
    await reload();
  };

  const toggle = (id: string) =>
    setPicked((p) => {
      const next = new Set(p);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  return (
    <div className="studio st-admin held">
      <header className="st-banner">
        <div className="st-banner-who">
          <h1>Waiting for approval</h1>
        </div>
        {items && (
          <dl className="st-banner-facts">
            <div>
              <dt>Waiting</dt>
              <dd className="st-fig">{list.length.toLocaleString()}</dd>
            </div>
          </dl>
        )}
      </header>
      <p className="st-lede st-quiet">
        What apps you connected to this memory from elsewhere (a chat app in the cloud, say) asked it to remember. None
        of it is in your memory yet, and no search or advice serves it, until you approve it here. Rejected, it is
        gone. Unapproved, each is dropped after {days ?? "14"} days.
      </p>
      {said && (
        <p className="held-said" role="status">
          {said}
        </p>
      )}
      {error && !items ? (
        <p className="st-error" role="alert">
          {errorText(error)}{" "}
          <button className="st-btn" onClick={() => void reload()}>
            Try again
          </button>
        </p>
      ) : !items ? (
        <p className="st-quiet st-pad">Reading what waits…</p>
      ) : list.length === 0 ? (
        <p className="st-quiet st-pad">
          Nothing is waiting. When an app you connected remembers something, it shows here for you to approve.
        </p>
      ) : (
        <div className="st-pad-x">
          <div className="held-bar" role="toolbar" aria-label="Approve or reject the items picked">
            <label className="held-all">
              <input
                type="checkbox"
                checked={all}
                ref={(el) => {
                  if (el) el.indeterminate = chosen.length > 0 && !all;
                }}
                onChange={() => setPicked(all ? new Set() : new Set(list.map((i) => i.id)))}
              />
              <span>{chosen.length ? `${chosen.length} picked` : "Pick all"}</span>
            </label>
            <button
              className="st-btn st-btn-strong"
              disabled={!chosen.length || busy.size > 0}
              onClick={() => void decide(chosen, true)}
            >
              Approve picked
            </button>
            <button
              className="st-btn"
              disabled={!chosen.length || busy.size > 0}
              onClick={() => {
                if (
                  confirm(
                    `Reject ${chosen.length === 1 ? "this item" : `these ${chosen.length} items`}? ${chosen.length === 1 ? "It is" : "They are"} deleted, not kept.`,
                  )
                )
                  void decide(chosen, false);
              }}
            >
              Reject picked
            </button>
          </div>
          <ul className="held-list" aria-label="Waiting for approval">
            {list.map((item) => (
              <Row
                key={item.id}
                item={item}
                picked={picked.has(item.id)}
                busy={busy.has(item.id)}
                failed={failed[item.id]}
                onPick={() => toggle(item.id)}
                onApprove={() => void decide([item.id], true)}
                onReject={() => {
                  if (confirm(`Reject this ${item.kind === "session" ? "session" : "note"}? It is deleted, not kept.`))
                    void decide([item.id], false);
                }}
              />
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}

function Row({
  item,
  picked,
  busy,
  failed,
  onPick,
  onApprove,
  onReject,
}: {
  item: HeldItem;
  picked: boolean;
  busy: boolean;
  failed?: string;
  onPick: () => void;
  onApprove: () => void;
  onReject: () => void;
}) {
  const session = item.kind === "session";
  const app = plain(item.app, false) || "an app";
  const text = session ? plain(item.task ?? item.context) : plain(item.body);
  const transcript = session ? plain(item.transcript) : "";
  const outcome = session ? plain(item.outcome, false) : "";
  const source = session ? "" : plain(item.source, false);
  const forWhom = plain(item.for, false);
  const label = `${session ? "Session" : "Note"} from ${app}`;
  return (
    <li className={`held-item ${picked ? "on" : ""}`} aria-busy={busy || undefined}>
      <input
        type="checkbox"
        className="held-pick"
        aria-label={`Pick: ${label}, ${at(item.at)}`}
        checked={picked}
        disabled={busy}
        onChange={onPick}
      />
      <div className="held-main">
        <div className="held-meta">
          <span className="held-app">{app}</span>
          <span className="held-kind">
            {session ? `session${item.state === "open" ? ", still open" : ""}` : "note"}
          </span>
          <time dateTime={plain(item.at, false)}>{at(item.at)}</time>
          {forWhom && <span className="held-kind">for {forWhom === "me" ? "you" : forWhom}</span>}
        </div>
        {text ? (
          <p className="held-text">{text}</p>
        ) : (
          <p className="held-text st-quiet">{session ? "(no task given)" : "(empty)"}</p>
        )}
        {source && (
          <div className="held-detail st-quiet">
            Source: <span className="held-mono">{source}</span>
          </div>
        )}
        {session && outcome && (
          <div className="held-detail st-quiet">
            Outcome: {outcome}
            {typeof item.reward === "number" ? ` (reward ${item.reward})` : ""}
          </div>
        )}
        {session &&
          (transcript ? (
            <details className="held-transcript">
              <summary>Transcript ({transcript.length.toLocaleString()} characters)</summary>
              <pre>{transcript}</pre>
            </details>
          ) : (
            <div className="held-detail st-quiet">
              {item.state === "open" ? "No transcript yet: the app hasn't ended it." : "No transcript."}
            </div>
          ))}
        {failed && (
          <p className="st-error" role="alert">
            {failed}
          </p>
        )}
      </div>
      <div className="held-actions">
        <button className="st-btn st-btn-strong" disabled={busy} onClick={onApprove} aria-label={`Approve: ${label}`}>
          <Icon name="check" size={14} /> Approve
        </button>
        <button className="st-btn" disabled={busy} onClick={onReject} aria-label={`Reject: ${label}`}>
          <Icon name="close" size={14} /> Reject
        </button>
      </div>
    </li>
  );
}
