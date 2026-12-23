import type { Lessons } from "./studio/Learned";
import type { AgentRow } from "./studio/traceStats";
import type { OtelListed } from "./studio/otelSteps";
import type { Selection } from "./memory/types";
import { ApiError, type Area, type Capabilities, type Transport } from "./transport";

/** What `ampup-memory-client admin advice|traces … --html` writes into the page: the server's own answers, by what
 * each is of. */
export interface SavedData {
  page: "advice" | "traces";
  /** When it was saved (µs). */
  at: number;
  /** The days its numbers are counted over; null, all of them. */
  days: number | null;
  /** The one item it was saved for (`show`), else it is a list. */
  one?: string;
  /** `advice`: `/browse {op: "lessons"}`, every note whole, by the days counted (`all`; and `30`, a note's activity). */
  lessons?: Record<string, Lessons>;
  /** A note's versions (`/browse {op: "ls"}`), by its category and situation. */
  versions?: Record<string, unknown>;
  /** The text of each version, by its episode. */
  episodes?: Record<string, unknown>;
  /** `traces`: the rows listed. */
  rows?: { sessions: AgentRow[]; model: OtelListed[] };
  /** More were left out than listed. */
  cut?: boolean;
  /** `/admin {op: "conversation"}`, by session. */
  sessions?: Record<string, unknown>;
  /** A session's full transcript, every page of it joined. */
  transcripts?: Record<string, unknown>;
  /** A model-call trace: `otel_trace`, its links (`linked_from`) and `otel_feedback`. */
  model?: Record<string, { trace: unknown; links?: unknown; feedback?: unknown }>;
}

/** A note as `versions` names it. */
export const noteName = (l: { category: string; situation: string }) => `${l.category}/${l.situation}`;

/**
 * Answers the pages from a saved file. A read is found by what it is of (its op, the item's id and the days counted), never by
 * its exact body, so a page that asks with another limit still finds it; anything the file doesn't carry is refused, writes
 * included.
 */
export class SavedTransport implements Transport {
  readonly capabilities: Capabilities = { write: false };

  constructor(private readonly data: SavedData) {}

  async call<T>(_sel: Selection, area: Area, body: Record<string, unknown> = {}): Promise<T> {
    const found = this.find(area, body);
    if (found == null) throw new ApiError(404, "This isn't in the saved page.");
    return found as T;
  }

  private find(area: Area, body: Record<string, unknown>): unknown {
    const d = this.data;
    const id = String(body.id ?? "");
    switch (`${area} ${String(body.op ?? "")}`) {
      case "lessons ": {
        const read = d.lessons?.[String(body.days ?? "all")];
        if (!read) return null;
        const mine = read.reader.user.toLowerCase();
        const lessons = read.lessons.filter(
          (l) =>
            (!body.key || l.key === body.key) &&
            (!body.show ||
              (body.show === "team" ? l.owner == null : (l.owner ?? "").toLowerCase() === (body.show === "mine" ? mine : body.show))),
        );
        return { ...read, lessons, count: lessons.length, next: null };
      }
      case "browse ls": {
        const [top, , category, situation] = (body.path as string[] | undefined) ?? [];
        return top === "advice" && category && situation ? d.versions?.[noteName({ category, situation })] : null;
      }
      case "browse episode":
        return d.episodes?.[id];
      case "admin conversation":
        return body.full ? d.transcripts?.[id] && { full_transcript: d.transcripts[id] } : d.sessions?.[id];
      case "browse otel_trace": {
        const m = d.model?.[String(body.trace_id)];
        return body.linked_from ? m?.links : m?.trace;
      }
      case "browse otel_feedback":
        return d.model?.[String(body.trace_id ?? "")]?.feedback;
      default:
        return null;
    }
  }
}
