// Whether a trace is still under way, apart from how the pages show it. A unit of work sends its own span when it
// ends, after the spans of what it did: a trace whose top span has not arrived (its spans name a parent that is
// not among them), or whose top span says no end, may still be running. It may as well never end (a crash sends
// no end either), so it is read as running only while something of it is recent. Pure functions of what was read
// and the time: the trace check (tools/dev/otel-traces) reads a trace with them as the pages do.
import type { OtelListed, Span } from "./otelSteps";

/** A trace nothing was heard of for this long is not running: it ended without saying so. */
export const LIVE_CAP_MS = 15 * 60_000;
/** How often a running trace's page reads it again, and the list its rows. */
export const LIVE_EVERY_MS = 3_000;
export const LIST_EVERY_MS = 10_000;

const ms = (ns: bigint) => Number(ns / 1_000_000n);

/** A span says no end. */
export const isOpen = (s: Span): boolean => s.end <= 0n || s.end < s.start;

/** The trace's top is missing or open: a span names a parent that is not among them, or a span with no parent
 * says no end. */
export function unfinished(spans: Span[]): boolean {
  const ids = new Set(spans.map((s) => s.id));
  return spans.some((s) => (s.parent && !ids.has(s.parent)) || (!s.parent && isOpen(s)));
}

/** When something of the trace was last heard (ms since the epoch): its last span's end, or start where it says
 * no end. */
export const lastHeard = (spans: Span[]): number => spans.reduce((at, s) => Math.max(at, ms(isOpen(s) ? s.start : s.end)), 0);

/** Whether a trace read whole is running at `now` (ms since the epoch). */
export const isRunning = (spans: Span[], now: number): boolean => spans.length > 0 && unfinished(spans) && now - lastHeard(spans) < LIVE_CAP_MS;

/** Whether a trace of the list is running at `now`: the server says its top is missing or open, and its last
 * span is recent. A server from before it said so lists none as running. */
export const isListedRunning = (t: OtelListed, now: number): boolean =>
  t.unfinished === true && now - (Date.parse(t.started_at) + t.duration_ms) < LIVE_CAP_MS;
