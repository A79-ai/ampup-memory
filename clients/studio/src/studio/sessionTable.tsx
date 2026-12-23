// A list of sessions as Studio shows one wherever it lists them (Advice's Served and Learned from, a skill's
// Sessions): each one's request, opening its trace, then whose it is, a chip for how it went or helped, who graded
// it where that is said, and when. The styles are learned.css's `ad-` ones.
import "./advice-page.css";
import "./learned.css";
import { ago, when } from "../memory/format";

/** A session as its row shows it. */
export type SessionRow = {
  /** Its answer id: what its trace opens by. */
  id: string;
  /** What was asked. */
  question: string;
  /** Whose it is; none where it isn't said. */
  user?: string | null;
  at: number;
  /** A word after the request ("· went well"), muted. */
  aside?: string;
  /** How it went or whether it helped. */
  chip?: React.ReactNode;
  /** Who said how it went ("Its PR"); a column only where some row says. */
  gradedBy?: string | null;
};

const same = (a: string | null | undefined, b: string | null | undefined) =>
  (a ?? "").toLowerCase() === (b ?? "").toLowerCase();

/** A person's first name, read off their id (`ada.lovelace@acme.com`: "Ada"). */
export function personLabel(id: string): string {
  const base = id.split("@")[0] ?? id;
  const word = base.split(/[._-]/)[0] ?? base;
  return word ? word[0]!.toUpperCase() + word.slice(1) : id;
}

export function Avatar({ id }: { id: string }) {
  return (
    <span className="lv-avatar" title={id} aria-hidden>
      {(id.split("@")[0] ?? id).slice(0, 2).toUpperCase()}
    </span>
  );
}

export function Person({ id, you }: { id: string; you?: boolean }) {
  return (
    <span className="lv-person" title={id}>
      <Avatar id={id} />
      {personLabel(id)}
      {you && <span className="ap-muted"> (you)</span>}
    </span>
  );
}

/** A chip for how a session went: went well, went wrong, still open, or unclear. */
export function WentChip({ went }: { went: boolean | null | "open" }) {
  return went === true ? (
    <span className="lv-chip lv-chip-ok">Went well</span>
  ) : went === false ? (
    <span className="lv-chip lv-chip-bad">Went wrong</span>
  ) : went === "open" ? (
    <span className="lv-chip">Still open</span>
  ) : (
    <span className="ap-muted ap-small">Unclear</span>
  );
}

export function SessionTable({
  rows,
  me,
  chip,
  onTrace,
}: {
  rows: SessionRow[];
  /** The reader, marked "(you)". */
  me: string;
  /** The chip column's heading ("Helped", "Outcome"). */
  chip: string;
  /** Opens a session's trace; none, its request is plain text. */
  onTrace?: (id: string) => void;
}) {
  const graded = rows.some((r) => r.gradedBy !== undefined);
  return (
    <table className="lv-table">
      <thead>
        <tr>
          <th>Session</th>
          <th>Person</th>
          <th>{chip}</th>
          {graded && <th>Graded by</th>}
          <th className="lv-num">When</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((r) => (
          <tr key={r.id}>
            <td>
              {onTrace ? (
                <button className="ap-link lv-q" onClick={() => onTrace(r.id)} title={r.question}>
                  {r.question || r.id.slice(0, 12)}
                </button>
              ) : (
                <span title={r.id}>{r.question || r.id.slice(0, 12)}</span>
              )}
              {r.aside && <span className="ap-muted ap-small"> · {r.aside}</span>}
            </td>
            <td>{r.user ? <Person id={r.user} you={same(r.user, me)} /> : <span className="ap-muted">—</span>}</td>
            <td>{r.chip ?? <span className="ap-muted ap-small">—</span>}</td>
            {graded && <td className="ap-muted">{r.gradedBy || "—"}</td>}
            <td className="lv-num ap-muted" title={when(r.at)}>
              {ago(r.at)}
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}
