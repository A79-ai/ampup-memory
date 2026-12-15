// Traces' Overview metrics (`#/sessions?show=overview`, an admin's, or `?tab=overview`): the OpenTelemetry traces
// the reader can read over the last 1, 7 or 30 days (`mdays`), from memstore's `/browse {op: "otel_metrics"}`.
// Tiles from the window's total (each trace counted once), and a bar chart of each figure a bucket at a time (an
// hour for 1 day, else a day, UTC). Grouped (`mby`: service, kind or model), a table of the groups; one picked
// (`mgroup`) is charted alone. One Filter holds the window, the grouping and the ingest key (`mkey`); none is on until
// picked, and each one on shows as a chip beside it. Every figure is of what this reader can read, never the whole org's.
import { useMemo } from "react";
import { useChoice, useOption } from "../memory/hashOptions";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { FilterSection, Pick, Seg, SortFilter } from "./listKit";
import { DashboardSkeleton } from "./otelKit";
import { BarChart, figureText, useRead } from "./traceMonitorsUi";
import { barsOf, groupsOf, METRICS, type MetricsAnswer, type MetricsBy } from "./traceMonitors";

const DAYS = [1, 7, 30] as const;
const BYS = ["", "service", "kind", "model"] as const;

export function TraceMetrics({ sel }: { sel: Selection }) {
  const [days, setDays] = useChoice("mdays", DAYS, 7);
  const [by, setBy] = useChoice("mby", BYS, "");
  const [group, setGroup] = useOption("mgroup");
  const [key, setKey] = useOption("mkey");
  const whole = useRead<MetricsAnswer>(sel, useMemo(() => ({ op: "otel_metrics", days, ...(key ? { key } : {}) }), [days, key]));
  const grouped = useRead<MetricsAnswer>(sel, useMemo(() => (by ? { op: "otel_metrics", days, by, ...(key ? { key } : {}) } : null), [days, by, key]));
  // The keys to pick from: those the window's traces came with (kept while one is picked, so it can be changed).
  const keys = useMemo(() => {
    const k = new Set(whole.a?.keys ?? []);
    if (key) k.add(key);
    return [...k].sort();
  }, [whole.a, key]);
  const windowText = days === 1 ? "Last 24 hours" : `Last ${days} days`;
  const BY_TEXT: Record<string, string> = { service: "Service", kind: "Kind", model: "Model" };
  const a = whole.a;
  const groups = useMemo(() => (grouped.a ? groupsOf(grouped.a) : []), [grouped.a]);
  const picked = by && groups.some((g) => g.name === group) ? group : "";
  const charted = picked && grouped.a ? grouped.a : a;

  if (a === null)
    return (
      <p className="ap-pad ap-error" role="alert">
        {errorText(whole.error)}
      </p>
    );
  const t = a?.total;
  const tiles: [string, string, string?][] = t
    ? [
        ["Traces", figureText(t.traces, {})],
        ["Model calls", figureText(t.calls, {}), t.call_errors ? `${t.call_errors.toLocaleString()} failed` : undefined],
        ["Errors", figureText(t.errors, {}), t.traces ? `${((100 * t.errors) / t.traces).toFixed(1)}% of traces` : undefined],
        ["p50 / p95", t.p50_ms == null ? "—" : `${figureText(t.p50_ms, { ms: true })} / ${figureText(t.p95_ms, { ms: true })}`, "a trace, top span to last end"],
        ["Tokens", figureText(t.input_tokens + t.output_tokens, {}), `${figureText(t.input_tokens, {})} in · ${figureText(t.output_tokens, {})} out`],
        ["Cost", figureText(t.cost, { money: true }), "as the spans reported it"],
        ["Auto-score hits", figureText(t.auto_scores, {}), "found by the scoring rules"],
        ["Bad feedback", figureText(t.bad_feedback, {}), "said by people"],
      ]
    : [];
  return (
    <section className="tm-metrics tv" aria-label="Trace metrics" data-days={days} data-by={by || undefined}>
      <div className="tm-bar-top tm-filterbar">
        <h2 className="tl-title">OpenTelemetry traces over time</h2>
        <SortFilter
          narrowed={!!key || !!by || days !== 7}
          onClear={() => {
            setDays(7);
            setBy("");
            setGroup(null);
            setKey(null);
          }}
        >
          <FilterSection title="Time window">
            <Seg label="Window" items={DAYS.map((d): [string, string] => [String(d), d === 1 ? "24h" : `${d}d`])} on={String(days)} set={(v) => setDays(Number(v) as (typeof DAYS)[number])} />
          </FilterSection>
          <FilterSection title="Ingest key">
            <Pick label="Ingest key" items={[["", "Any key"], ...keys.map((k): [string, string] => [k, k])]} on={key ?? ""} set={(v) => setKey(v || null)} />
          </FilterSection>
          <FilterSection title="Group by">
            <Seg
              label="Group by"
              items={[
                ["", "None"],
                ["service", "Service"],
                ["kind", "Kind"],
                ["model", "Model"],
              ]}
              on={by}
              set={(v) => {
                setBy(v as (typeof BYS)[number]);
                setGroup(null);
              }}
            />
          </FilterSection>
        </SortFilter>
        <span className="tm-chip tm-chip-window">{windowText}</span>
        {key && (
          <button type="button" className="tm-chip" onClick={() => setKey(null)} aria-label={`Remove the ingest key filter ${key}`}>
            Key: <strong>{key}</strong> <span aria-hidden="true">×</span>
          </button>
        )}
        {by && (
          <button
            type="button"
            className="tm-chip"
            onClick={() => {
              setBy("");
              setGroup(null);
            }}
            aria-label="Stop grouping"
          >
            By {BY_TEXT[by]?.toLowerCase()} <span aria-hidden="true">×</span>
          </button>
        )}
      </div>
      <p className="ap-muted ap-small tm-lede">
        Of the traces you can read, by when each started (UTC
        {a ? `, a bar each ${a.step}` : ""}). Someone who reads other traces sees other figures.
      </p>
      {a === undefined ? (
        <DashboardSkeleton />
      ) : (
        <>
          <dl className="trs-tiles tm-tiles">
            {tiles.map(([label, value, small]) => (
              <div key={label} data-tile={label}>
                <dt>{label}</dt>
                <dd>
                  <span className="trs-fig">
                    <span className="trs-value">{value}</span>
                    {small && <small>{small}</small>}
                  </span>
                </dd>
              </div>
            ))}
          </dl>
          {!t?.traces && <p className="ap-pad ap-muted">No OpenTelemetry trace you can read started in this window.</p>}
          {by && (
            <div className="tm-groups">
              {grouped.a === undefined ? (
                <p className="ap-muted ap-small">Reading the groups…</p>
              ) : grouped.a === null ? (
                <p className="ap-error ap-small" role="alert">
                  {errorText(grouped.error)}
                </p>
              ) : !groups.length ? (
                <p className="ap-muted ap-small">No {by} to group by in this window.</p>
              ) : (
                <GroupTable a={grouped.a} by={by as MetricsBy} picked={picked} pick={(g) => setGroup(g === picked ? null : g)} />
              )}
            </div>
          )}
          {charted && (
            <>
              {picked && (
                <p className="ap-small tm-picked">
                  Charted: {by} <strong>{picked}</strong>{" "}
                  <button type="button" className="ap-link" onClick={() => setGroup(null)}>
                    Chart every trace
                  </button>
                </p>
              )}
              <div className="tm-charts">
                {METRICS.map((m) => (
                  <BarChart
                    key={m.key}
                    label={m.label}
                    step={charted.step}
                    bars={barsOf(charted, m.key, picked || undefined)}
                    kind={{ ms: "ms" in m, money: "money" in m }}
                    bad={"bad" in m}
                  />
                ))}
              </div>
            </>
          )}
        </>
      )}
    </section>
  );
}

/** The groups over the window: each one's traces and what they add up to; a row picked is charted alone. By model,
 * a trace that called two models is in both rows, so the rows can add up to more than the tiles. */
function GroupTable({ a, by, picked, pick }: { a: MetricsAnswer; by: MetricsBy; picked: string; pick: (g: string) => void }) {
  const rows = a.series
    .map((s) => {
      const sum = (f: (p: (typeof s.points)[number]) => number) => s.points.reduce((n, p) => n + f(p), 0);
      return {
        name: s[by] ?? "",
        traces: sum((p) => p.traces),
        calls: sum((p) => p.calls),
        errors: sum((p) => p.errors),
        tokens: sum((p) => p.input_tokens + p.output_tokens),
        cost: sum((p) => p.cost),
        auto: sum((p) => p.auto_scores),
        bad: sum((p) => p.bad_feedback),
      };
    })
    .sort((x, y) => y.traces - x.traces || x.name.localeCompare(y.name));
  return (
    <div className="tv-table-wrap">
      <table className="tv-table tm-group-table" data-groups={rows.length}>
        <thead>
          <tr>
            <th>{by[0]!.toUpperCase() + by.slice(1)}</th>
            <th className="tl-num">Traces</th>
            <th className="tl-num">Calls</th>
            <th className="tl-num">Errors</th>
            <th className="tl-num">Tokens</th>
            <th className="tl-num">Cost</th>
            <th className="tl-num">Auto-scores</th>
            <th className="tl-num">Bad feedback</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.name} data-group={r.name} aria-selected={r.name === picked} className={r.name === picked ? "on" : undefined} onClick={() => pick(r.name)}>
              <td>
                <button type="button" className="tv-lk" onClick={(e) => (e.stopPropagation(), pick(r.name))}>
                  {r.name || "(none)"}
                </button>
              </td>
              <td className="tl-num">{r.traces.toLocaleString()}</td>
              <td className="tl-num">{r.calls.toLocaleString()}</td>
              <td className={`tl-num${r.errors ? " tv-bad" : ""}`}>{r.errors.toLocaleString()}</td>
              <td className="tl-num">{figureText(r.tokens, {})}</td>
              <td className="tl-num">{figureText(r.cost, { money: true })}</td>
              <td className="tl-num">{r.auto.toLocaleString()}</td>
              <td className="tl-num">{r.bad.toLocaleString()}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
