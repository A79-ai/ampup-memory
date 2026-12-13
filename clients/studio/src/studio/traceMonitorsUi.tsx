// The reads and small parts Traces' Overview metrics, Prompts and Alerts tabs and a trace's auto-scores share: a
// `/browse` read kept per selection, whether the server answers each op at all (a server from before them, or a
// console that doesn't pass them, answers none, and the tab is hidden), the auto-scores of the trace open, and a
// bar chart of a figure over the window in plain SVG.
import "./trace-monitors.css";
import { createContext, useCallback, useContext, useEffect, useState } from "react";
import { browse, call } from "../memory/api";
import { transport } from "../transport";
import type { Selection } from "../memory/types";
import { count, money } from "./traceStats";
import { emptyBuckets, scoreText, type Bar, type MonitorsList, type Score } from "./traceMonitors";

/** A read through `area`, once per selection and body, again on `reload`: `undefined` while reading, `null` where it
 * was refused or the server doesn't answer it. `body` null: nothing read. */
export function useRead<T>(
  sel: Selection,
  body: Record<string, unknown> | null,
  area: "browse" | "trace_monitors" = "browse",
): { a: T | null | undefined; reload: () => void; error: unknown } {
  const key = JSON.stringify([sel.org, sel.team, sel.branch, area, body]);
  const [beat, setBeat] = useState(0);
  const [got, setGot] = useState<{ key: string; a: T | null; error?: unknown } | null>(null);
  useEffect(() => {
    if (!body) return;
    let live = true;
    (area === "browse" ? browse<T>(body, sel) : call<T>(sel, area, body)).then(
      (a) => live && setGot({ key, a }),
      (error: unknown) => live && setGot({ key, a: null, error }),
    );
    return () => {
      live = false;
    };
  }, [key, beat]);
  const mine = got?.key === key ? got : null;
  return { a: mine ? mine.a : undefined, reload: useCallback(() => setBeat((n) => n + 1), []), error: mine?.error };
}

/** Whether the server answers `op` for this reader (the smallest window): `undefined` while asking. */
function useOffered(sel: Selection, op: string): boolean | undefined {
  const { a } = useRead<unknown>(sel, { op, days: 1 });
  return a === undefined ? undefined : a !== null;
}

/** Whether the server keeps figures over time (`otel_metrics`): Overview's metrics. */
export const useMetricsOffered = (sel: Selection) => useOffered(sel, "otel_metrics");
/** Whether the server lists prompt versions (`otel_prompts`): the Prompts tab. */
export const usePromptsOffered = (sel: Selection) => useOffered(sel, "otel_prompts");

/**
 * Whether the reader may monitor traces here: the host forwards `trace_monitors`, and the server answers the
 * reader's `list` (it refuses anyone but an org admin, so the Alerts tab never shows to others). Monitoring is of
 * the memory as it is now: on a branch, it isn't offered.
 */
export function useMonitorsOffered(sel: Selection): boolean | undefined {
  const host = transport().capabilities.traceMonitors === true;
  const { a } = useRead<MonitorsList>(sel, host ? { op: "list" } : null, "trace_monitors");
  if (!host) return false;
  return a === undefined ? undefined : a !== null;
}

/** The auto-scores of the trace open, for its header and the rows of its waterfall deep below it. */
export const ScoresOf = createContext<Score[] | undefined>(undefined);
export const useScores = () => useContext(ScoresOf);

/** A trace's or a span's auto-scores, as pills apart from people's feedback: each rule that found it, and "auto". */
export function ScorePills({ scores, what }: { scores: Score[]; what: "trace" | "span" }) {
  if (!scores.length) return null;
  return (
    <div className="tm-scores" data-scores={scores.length} aria-label={`Auto-scores on this ${what}`}>
      <span className="tv-lb">Auto-scores</span>
      {scores.map((s, i) => (
        <span
          key={`${s.rule}:${s.span_id ?? ""}:${i}`}
          className="tm-score"
          data-rule={s.rule}
          data-source={s.source}
          title={`Found by the rule ${s.rule} as the ${s.kind === "span" ? "span" : "trace"} was stored (source: ${s.source}), not by a person`}
        >
          {scoreText(s)}
          <span className="tm-src">{s.source}</span>
        </span>
      ))}
    </div>
  );
}

/** A length of time from milliseconds: 840 ms, 3.2 s, 4 min. */
export function msText(n: number): string {
  if (n < 1000) return `${Math.round(n)} ms`;
  if (n < 60_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)} s`;
  return `${(n / 60_000).toFixed(1)} min`;
}

/** A figure as a tile or a chart says it. */
export function figureText(v: number | null, kind: { ms?: boolean; money?: boolean }): string {
  if (v == null) return "—";
  if (kind.ms) return msText(v);
  if (kind.money) return money(v);
  return count(Math.round(v * 100) / 100);
}

const bucketLabel = (at: string, step: "hour" | "day") => {
  const d = new Date(at);
  return step === "hour"
    ? d.toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", timeZone: "UTC" }) + " UTC"
    : d.toLocaleDateString(undefined, { month: "short", day: "numeric", timeZone: "UTC" });
};

/**
 * A figure over the window, a bar a bucket. A bucket no trace started in is drawn as a stub on the baseline, never
 * as a zero bar; latency, which an empty bucket can't have, leaves a gap there. The last bucket is the one now is
 * in, still filling: drawn lighter.
 */
export function BarChart({
  bars,
  step,
  label,
  kind,
  bad,
}: {
  bars: Bar[];
  step: "hour" | "day";
  label: string;
  kind: { ms?: boolean; money?: boolean };
  bad?: boolean;
}) {
  const W = 300;
  const H = 72;
  const max = Math.max(0, ...bars.map((b) => b.value ?? 0));
  const w = W / Math.max(1, bars.length);
  const gap = Math.min(2, w * 0.2);
  const empty = emptyBuckets(bars);
  const unit = step === "hour" ? "hour" : "day";
  return (
    <figure className="tm-chart" data-metric={label} data-empty={empty} data-buckets={bars.length}>
      <figcaption>
        <span className="tm-chart-label">{label}</span>
        <span className="tm-chart-max">max {figureText(max, kind)}</span>
      </figcaption>
      <svg viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="none" role="img" aria-label={`${label}, a bar each ${unit}`}>
        <line x1={0} x2={W} y1={H - 0.5} y2={H - 0.5} className="tm-base" />
        {bars.map((b, i) => {
          const x = i * w + gap / 2;
          const bw = Math.max(0.5, w - gap);
          const last = i === bars.length - 1;
          const tip = `${bucketLabel(b.at, step)}: ${b.empty ? "no trace" : figureText(b.value, kind)}${last ? " (so far)" : ""}`;
          if (b.empty || b.value == null)
            return (
              <rect key={b.at} x={x} y={H - 2} width={bw} height={2} className="tm-none" data-empty="1">
                <title>{tip}</title>
              </rect>
            );
          const h = max > 0 ? Math.max(2, ((H - 4) * b.value) / max) : 2;
          return (
            <rect key={b.at} x={x} y={H - h} width={bw} height={h} className={`tm-bar${bad && b.value > 0 ? " tm-bar-bad" : ""}${last ? " tm-bar-last" : ""}`}>
              <title>{tip}</title>
            </rect>
          );
        })}
      </svg>
      <div className="tm-chart-axis ap-muted">
        <span>{bars.length ? bucketLabel(bars[0]!.at, step) : ""}</span>
        <span>{empty ? `${empty} of ${bars.length} ${unit}s with no trace` : `every ${unit} has traces`}</span>
        <span>now</span>
      </div>
    </figure>
  );
}
