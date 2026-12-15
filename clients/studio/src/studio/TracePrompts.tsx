// Traces' Prompts tab (`#/sessions?tab=prompts`): each prompt the reader's model calls named (`gen_ai.prompt.name`)
// over the last 1, 7 or 30 days (`pdays`), its versions side by side, newest first, from memstore's `/browse {op:
// "otel_prompts"}`: calls, error rate, mean latency, tokens and cost a call, and the share of the feedback on its
// calls that says bad. What changed from the previous version to the newest is marked, worse or better. A version
// picked (`pver=<name>@<version>`) lists the traces that called it, each a click from its page.
import { useMemo } from "react";
import { useChoice, useOption } from "../memory/hashOptions";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import type { OtelTracesAnswer } from "./otelSteps";
import { agoOf } from "./traceFeedbackUi";
import { Seg } from "./listKit";
import { OtelEmpty, RowsSkeleton } from "./otelKit";
import { figureText, useRead } from "./traceMonitorsUi";
import {
  calledVersion,
  promptGroups,
  tokensOf,
  versionChange,
  VERSION_FIGURES,
  type PromptsAnswer,
  type PromptVersion,
  type VersionFigure,
} from "./traceMonitors";

const DAYS = [1, 7, 30] as const;

const shown = (f: VersionFigure, v: number | null): string => {
  if (v == null) return "—";
  switch (f) {
    case "error_rate":
    case "bad_rate":
      return `${(100 * v).toFixed(1)}%`;
    case "mean_ms":
      return figureText(v, { ms: true });
    case "cost":
      return v ? `$${v < 0.01 ? v.toPrecision(2) : v.toFixed(4)}` : "$0";
    case "tokens":
      return Math.round(v).toLocaleString();
    default:
      return v.toLocaleString();
  }
};

/** A version's figure as its cell says it, with what it was made of where a rate hides it. */
const sub = (f: VersionFigure, v: PromptVersion): string | undefined => {
  if (f === "error_rate") return `${v.errors.toLocaleString()} of ${v.calls.toLocaleString()} calls`;
  if (f === "bad_rate") return v.feedback ? `${v.bad} bad of ${v.feedback} said` : "no feedback yet";
  if (f === "tokens") return `${tokensOf(v).toLocaleString()} in all`;
  return undefined;
};

export function TracePrompts({ sel, onTrace }: { sel: Selection; onTrace: (id: string) => void }) {
  const [days, setDays] = useChoice("pdays", DAYS, 7);
  const [picked, setPicked] = useOption("pver");
  const read = useRead<PromptsAnswer>(sel, useMemo(() => ({ op: "otel_prompts", days }), [days]));
  const groups = useMemo(() => promptGroups(read.a?.versions ?? []), [read.a]);
  const at = picked.lastIndexOf("@");
  const pick = at > 0 ? { name: picked.slice(0, at), version: picked.slice(at + 1) } : null;

  return (
    <section className="tl-page tm-prompts" aria-label="Prompts" data-days={days}>
      <div className="tl-pad tm-bar-top">
        <Seg label="Window" items={DAYS.map((d): [string, string] => [String(d), d === 1 ? "24h" : `${d}d`])} on={String(days)} set={(v) => setDays(Number(v) as (typeof DAYS)[number])} />
        <span className="ap-muted ap-small">
          Of the model calls you can read that name their prompt (<code>gen_ai.prompt.name</code> and <code>.version</code>).
        </span>
      </div>
      {read.a === undefined ? (
        <RowsSkeleton label="Reading the prompts" />
      ) : read.a === null ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(read.error)}
        </p>
      ) : !groups.length ? (
        <OtelEmpty
          icon="prompt"
          title="No named prompts in this window"
          steps={[
            <>
              Set <code>gen_ai.prompt.name</code> and <code>gen_ai.prompt.version</code> on a model call&rsquo;s span (Langfuse&rsquo;s
              prompt attributes work too).
            </>,
            "Send the trace as usual: each version is listed here with its calls, failures, latency and cost.",
            "Pick two versions to see what changed and how each did.",
          ]}
        >
          Prompts appear once your model calls say which prompt and version they used.
        </OtelEmpty>
      ) : (
        <div className="tm-prompt-list" data-prompts={groups.length}>
          {groups.map((g) => (
            <PromptCard key={g.name} name={g.name} versions={g.versions} picked={pick?.name === g.name ? pick.version : null} onPick={(v) => setPicked(pick?.name === g.name && pick.version === v ? null : `${g.name}@${v}`)} />
          ))}
        </div>
      )}
      {pick && <VersionTraces sel={sel} days={days} name={pick.name} version={pick.version} onTrace={onTrace} onClose={() => setPicked(null)} />}
    </section>
  );
}

function PromptCard({ name, versions, picked, onPick }: { name: string; versions: PromptVersion[]; picked: string | null; onPick: (v: string) => void }) {
  const change = versions.length > 1 ? versionChange(versions[0]!, versions[1]!) : null;
  return (
    <article className="tm-prompt" data-prompt={name} data-versions={versions.length}>
      <header className="tm-prompt-head">
        <h3 className="tl-title">{name}</h3>
        <span className="ap-muted ap-small">
          {versions.length === 1 ? "1 version" : `${versions.length} versions, newest first`}
          {versions[0]!.services.length ? ` · ${versions[0]!.services.join(", ")}` : ""}
        </span>
      </header>
      <div className="tv-table-wrap">
        <table className="tv-table tm-versions">
          <thead>
            <tr>
              <th />
              {versions.map((v, i) => (
                <th key={v.version} className={`tm-ver${i === 0 && change ? " tm-ver-new" : ""}${picked === v.version ? " on" : ""}`}>
                  <button type="button" className="tv-lk" data-version={v.version} aria-pressed={picked === v.version} onClick={() => onPick(v.version)} title="List the traces that called this version">
                    v {v.version}
                  </button>
                  <div className="ap-muted ap-small">
                    {i === 0 && versions.length > 1 ? "newest · " : ""}since {agoOf(v.first_at)}
                  </div>
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {VERSION_FIGURES.map((f) => (
              <tr key={f.key} data-figure={f.key}>
                <th scope="row">{f.label}</th>
                {versions.map((v, i) => {
                  const c = i === 0 && change ? change[f.key] : null;
                  return (
                    <td key={v.version} className={`tl-num${c?.tone === "worse" ? " tm-worse" : c?.tone === "better" ? " tm-better" : ""}`} data-tone={c?.tone ?? undefined}>
                      {shown(f.key, f.of(v))}
                      {c && c.delta != null && c.tone !== "same" && f.key !== "calls" && (
                        <span className="tm-delta" title={`From v ${versions[1]!.version}: ${shown(f.key, c.from)}`}>
                          {c.delta > 0 ? " ▲" : " ▼"}
                        </span>
                      )}
                      {sub(f.key, v) && <div className="ap-muted ap-small">{sub(f.key, v)}</div>}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {change && (
        <p className="ap-small tm-change" data-change>
          v {versions[0]!.version} against v {versions[1]!.version}:{" "}
          {VERSION_FIGURES.filter((f) => change[f.key].tone === "worse" || change[f.key].tone === "better")
            .map((f) => `${f.label.toLowerCase()} ${shown(f.key, change[f.key].from)} → ${shown(f.key, change[f.key].to)}`)
            .join("; ") || "no figure moved"}
          .
        </p>
      )}
    </article>
  );
}

/** The traces of the window that called one version, among the newest the server lists. */
function VersionTraces({
  sel,
  days,
  name,
  version,
  onTrace,
  onClose,
}: {
  sel: Selection;
  days: number;
  name: string;
  version: string;
  onTrace: (id: string) => void;
  onClose: () => void;
}) {
  const read = useRead<OtelTracesAnswer>(sel, useMemo(() => ({ op: "otel_traces", days }), [days]));
  const rows = useMemo(() => (read.a?.traces ?? []).filter((t) => calledVersion(t, name, version)), [read.a, name, version]);
  return (
    <section className="tl-pad tm-version-traces" aria-label={`Traces that called ${name} v ${version}`} data-traces={read.a ? rows.length : undefined}>
      <div className="tl-headline">
        <h3 className="tl-title">
          Traces that called {name} v {version}
        </h3>
        <button type="button" className="ap-link" onClick={onClose}>
          Close
        </button>
      </div>
      {read.a === undefined ? (
        <p className="ap-muted">Reading the traces…</p>
      ) : read.a === null ? (
        <p className="ap-error" role="alert">
          {errorText(read.error)}
        </p>
      ) : (
        <>
          {read.a.total > read.a.traces.length && (
            <p className="ap-muted ap-small">
              Among the newest {read.a.traces.length.toLocaleString()} of {read.a.total.toLocaleString()} traces in the window: older ones that called it aren&rsquo;t listed.
            </p>
          )}
          {!rows.length ? (
            <p className="ap-muted">None listed.</p>
          ) : (
            <table className="tv-table tl-table">
              <thead>
                <tr>
                  <th>Trace</th>
                  <th>Service</th>
                  <th className="tl-num">Calls of it</th>
                  <th>Started</th>
                  <th>Outcome</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((t) => (
                  <tr key={t.trace_id} data-trace={t.trace_id} onClick={() => onTrace(`otel:${t.trace_id}`)}>
                    <td>
                      <button type="button" className="tv-lk" onClick={(e) => (e.stopPropagation(), onTrace(`otel:${t.trace_id}`))}>
                        {t.root || t.trace_id.slice(0, 12)}
                      </button>
                    </td>
                    <td>{t.service}</td>
                    <td className="tl-num">{t.prompts?.find((p) => p.name === name && p.version === version)?.calls ?? 0}</td>
                    <td>{agoOf(t.started_at)}</td>
                    <td className={t.failed || t.errors ? "tv-bad" : undefined}>{t.failed ? "failed" : t.errors ? `${t.errors} errors` : "ok"}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </>
      )}
    </section>
  );
}
