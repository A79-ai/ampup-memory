// A session's steps on one line: a mark for each, so where the person spoke, where the agent worked, where advice
// came in and where things failed read at a glance. Picking a mark opens its step in the conversation below.
import "./trace-timeline.css";
import { useState } from "react";
import { shortTool, type Kind, type Step } from "./traceSteps";

/** How each kind of step is drawn and named, in the order the key lists them. */
const DRAWN: { kind: Kind[]; key: string; name: string }[] = [
  { kind: ["user"], key: "user", name: "Person" },
  { kind: ["assistant"], key: "assistant", name: "Agent" },
  { kind: ["tool"], key: "tool", name: "Tool call" },
  { kind: ["error"], key: "error", name: "Failed" },
  { kind: ["advice"], key: "advice", name: "Advice" },
  { kind: ["read", "write"], key: "memory", name: "Memory" },
  { kind: ["system", "session", "text"], key: "system", name: "System" },
];
const drawn = (k: Kind) => DRAWN.find((d) => d.kind.includes(k))!;

const ARGS = ["description", "command", "file_path", "path", "pattern", "query", "url", "task", "skill"];

/** A tool call's arguments as a person would say them: its description, else the command, file or query. */
function argsOf(text: string): string {
  try {
    const a = JSON.parse(text) as Record<string, unknown>;
    if (a && typeof a === "object") {
      for (const k of ARGS) if (typeof a[k] === "string" && a[k]) return a[k] as string;
      const first = Object.values(a).find((v) => typeof v === "string" && v);
      if (typeof first === "string") return first;
    }
  } catch {
    // Cut short, as the client keeps long arguments: read the fields from what is left.
    for (const k of ARGS) {
      const m = new RegExp(`"${k}"\\s*:\\s*"((?:[^"\\\\]|\\\\.)*)`).exec(text);
      if (m?.[1]) return m[1].replace(/\\n/g, " ").replace(/\\(.)/g, "$1");
    }
  }
  return text;
}

/** What a step is, in a few words: who or which tool, and the start of what it said or did. */
function said(s: Step): string {
  const what = (t: string) => {
    const one = t.replace(/\s+/g, " ").trim();
    return one.length > 140 ? `${one.slice(0, 140)}…` : one;
  };
  if (s.handed) return `Advice handed by the ${s.handed.event} hook${s.handed.key ? `: ${s.handed.key}` : ""}`;
  if (s.tool) {
    const head = `${shortTool(s.tool)}${s.text ? `: ${what(argsOf(s.text))}` : ""}`;
    return s.kind === "error" ? `${head} (failed)` : head;
  }
  if (s.kind === "system" && s.label === "cut") return "The middle of the conversation was cut here";
  const who = s.kind === "user" ? "Person" : s.kind === "assistant" ? "Agent" : drawn(s.kind).name;
  return s.text ? `${who}: ${what(s.text)}` : who;
}

export function TraceTimeline({
  all,
  breaks,
  given = new Map(),
  linked,
  compact = false,
  aside,
  onPick,
}: {
  all: Step[];
  /** The first step of each later part of the conversation, drawn with a gap before it. */
  breaks: number[];
  /** Advice the hooks gave with no step of its own, by the first step of the turn given it: the notes' names. */
  given?: Map<number, string[]>;
  /** The step linked to (1-based), drawn picked. */
  linked?: number;
  /** Smaller, for a row of the Traces table. */
  compact?: boolean;
  /** Opens step `i` (0-based) in the conversation. */
  onPick: (i: number) => void;
  /** What goes in the left column under the strip and its key; the step pointed at reads in the right one, in room
   * kept for it, so pointing moves nothing. Without it, the key and the step pointed at share one line. */
  aside?: React.ReactNode;
}) {
  const [at, setAt] = useState<number | null>(null);
  if (all.length < 2) return aside ? <>{aside}</> : null;
  const counts = new Map<string, number>();
  for (const s of all) {
    const k = drawn(s.kind).key;
    counts.set(k, (counts.get(k) ?? 0) + 1);
  }
  // A turn whose advice is a step of its own (an `advice handed` line, the agent's get_advice) shows it there.
  const dots = new Map<number, string[]>();
  for (const [lo, names] of given) {
    let own = false;
    for (let i = lo + 1; i < all.length && all[i]!.kind !== "user"; i++) if (all[i]!.kind === "advice") own = true;
    if (!own && all[lo]) dots.set(lo, names);
  }
  counts.set("advice", (counts.get("advice") ?? 0) + dots.size);
  const shown = at ?? (linked ? linked - 1 : null);
  const readOf = (i: number) =>
    dots.has(i) ? `${said(all[i]!)} · advice given: ${dots.get(i)!.join(", ")}` : said(all[i]!);
  return (
    <div className={compact ? "tl tl-compact" : "tl"} onMouseLeave={() => setAt(null)}>
      <div className="tl-strip" role="list" aria-label={`The ${all.length} steps of the session, in order`}>
        {all.map((s, i) => {
          const cut = s.kind === "system" && s.label === "cut";
          return (
            <span
              key={i}
              role="listitem"
              className={`tl-slot ${breaks.includes(i) ? "tl-break" : ""} ${dots.has(i) ? "tl-given" : ""}`}
            >
              <button
                className={`tl-mark tl-${drawn(s.kind).key} ${cut ? "tl-cut" : ""} ${linked === i + 1 ? "tl-on" : ""}`}
                style={{ "--i": i } as React.CSSProperties}
                aria-label={`Step ${i + 1}: ${readOf(i)}`}
                onMouseEnter={() => setAt(i)}
                onFocus={() => setAt(i)}
                onBlur={() => setAt(null)}
                onClick={() => onPick(i)}
              />
            </span>
          );
        })}
      </div>
      {aside ? (
        <>
          <div className="tl-keys">
            {DRAWN.filter((d) => counts.get(d.key)).map((d) => (
              <span key={d.key} className="tl-key">
                <span className={`tl-sw tl-${d.key}`} aria-hidden="true" />
                {d.name} <span className="tl-key-n">{counts.get(d.key)}</span>
              </span>
            ))}
          </div>
          <div className="tl-below">
            <div className="tl-aside">{aside}</div>
            <div className="tl-step" aria-live="polite">
              {shown != null && all[shown] ? (
                <>
                  <div className="tl-step-n">
                    <span className={`tl-sw tl-${drawn(all[shown]!.kind).key}`} aria-hidden="true" />
                    Step {shown + 1} of {all.length}
                  </div>
                  <p className="tl-step-t">{readOf(shown)}</p>
                </>
              ) : (
                <p className="tl-step-none">Point at a step above to read it here; click it to open it in the conversation.</p>
              )}
            </div>
          </div>
        </>
      ) : (
      <div className="tl-read" aria-live="polite">
        {shown != null && all[shown] ? (
          <>
            <span className="tl-read-n">
              Step {shown + 1} of {all.length}
            </span>
            <span className={`tl-sw tl-${drawn(all[shown]!.kind).key}`} aria-hidden="true" />
            <span className="tl-read-t">{readOf(shown)}</span>
          </>
        ) : (
          DRAWN.filter((d) => counts.get(d.key)).map((d) => (
            <span key={d.key} className="tl-key">
              <span className={`tl-sw tl-${d.key}`} aria-hidden="true" />
              {d.name} <span className="tl-key-n">{counts.get(d.key)}</span>
            </span>
          ))
        )}
      </div>
      )}
    </div>
  );
}
