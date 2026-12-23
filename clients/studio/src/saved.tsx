// One file that shows the Studio's own Advice or Traces page with no server behind it: `ampup-memory-client admin
// advice|traces list|show --html` puts what the server answered in the `saved` slot of this page's build
// (dist/saved.html, vite.saved.config.ts) and writes it out. Read only: it changes nothing and loads nothing.
import { StrictMode, useMemo, useState, useSyncExternalStore } from "react";
import { createRoot } from "react-dom/client";
import "@fontsource/atkinson-hyperlegible-next/latin-400.css";
import "@fontsource/atkinson-hyperlegible-next/latin-600.css";
import "@fontsource/atkinson-hyperlegible-next/latin-700.css";
import "@fontsource/atkinson-hyperlegible-mono/latin-400.css";
import "./base.css";
import "./memory/memory.css";
import { when } from "./memory/format";
import { NAVIGATE, optionsOf, subscribe, viewOf } from "./memory/hashOptions";
import { Saved, type SavedPage } from "./memory/saved";
import type { Selection } from "./memory/types";
import { CanWrite } from "./memory/writes";
import { AmpUpMark } from "./mark";
import { noteName, SavedTransport, type SavedData } from "./saved-transport";
import "./memory/learn.css";
import "./studio/traces.css";
import { Learned, lessonId } from "./studio/Learned";
import { ListBar, ListSplit, SearchBox } from "./studio/listKit";
import { isOtel } from "./studio/otelSteps";
import { OtelTrace } from "./studio/OtelTrace";
import { Trace } from "./studio/Trace";
import { gridOf, rowOfOtel, rowOfSession, scaleOf, sortRows, TableHead, TableRow, useTableView } from "./studio/traceTable";
import { setTransport } from "./transport";
import "./theme.css";
import "./local.css";
import "./saved.css";

const SEL: Selection = { org: "Local memory" };
const NONE = new Set<string>();

function go(hash: string) {
  history.pushState(history.state, "", hash);
  dispatchEvent(new Event(NAVIGATE));
  scrollTo(0, 0);
}
const openTrace = (id: string) => go(`#/conversation/${encodeURIComponent(id)}`);

/** The traces saved, newest first, under the columns the Traces page has; one picked opens as its page. */
function TraceList({ data }: { data: SavedData }) {
  const [q, setQ] = useState("");
  const all = useMemo(() => {
    const rows = [
      ...(data.rows?.sessions ?? []).map((s) => rowOfSession(s)),
      ...(data.rows?.model ?? []).map((t) => rowOfOtel(t, undefined, undefined, false)),
    ];
    return rows.sort((a, b) => b.at - a.at);
  }, [data]);
  const every = useTableView(true, !!data.rows?.sessions.length);
  // A column no row says anything in (a gateway that names no cost) only pushes the others out.
  const view = { ...every, cols: every.cols.filter((c) => c.fixed || !c.key || all.some((r) => c.key!(r) != null)) };
  const words = q.trim().toLowerCase();
  const rows = sortRows(
    all.filter((r) => !words || `${r.name} ${r.sub} ${r.type} ${r.person ?? ""} ${r.status.text}`.toLowerCase().includes(words)),
    (r) => r,
    view.sort,
  );
  const scale = scaleOf(rows);
  return (
    <div className="studio ap lr ad trc">
      <header className="lv-top">
        <div>
          <h1>Traces</h1>
          <p className="ap-muted">
            {data.cut ? `The newest ${all.length.toLocaleString()}` : all.length.toLocaleString()}{" "}
            {all.length === 1 ? "trace" : "traces"} of the last {data.days} days.
          </p>
        </div>
      </header>
      <ListSplit
        state={{ picked: false, beside: false }}
        className="trc-split"
        bar={
          <ListBar title="Traces">
            <SearchBox value={q} onChange={setQ} label="Search traces" />
          </ListBar>
        }
        list={{ label: "Traces", className: "lv-cols-trace-table lv-cols-who", style: gridOf(view.cols) }}
      >
        {rows.length ? (
          <>
            <TableHead view={view} />
            <ul className="lv-items">
              {rows.map((r) => (
                <TableRow key={r.key} r={r} view={view} on={false} scale={scale} meta={NONE} pick={() => openTrace(r.key)} />
              ))}
            </ul>
          </>
        ) : (
          <p className="ap-muted lv-pad">{words ? "Nothing matches." : "No traces."}</p>
        )}
      </ListSplit>
    </div>
  );
}

function Page({ data }: { data: SavedData }) {
  const hash = viewOf(useSyncExternalStore(subscribe, () => location.hash));
  if (data.page === "advice") {
    // Saved for one note, it is open whatever the link says.
    const only = data.one ? data.lessons?.all?.lessons[0] ?? data.lessons?.[String(data.days)]?.lessons[0] : undefined;
    const picked = /^#\/learned\/(.+)$/.exec(hash)?.[1];
    // Picking a note keeps the list's filter.
    const at = (view: string) => {
      const keep = new URLSearchParams();
      for (const k of ["show", "filter"]) {
        const v = optionsOf(location.hash).get(k);
        if (v) keep.set(k, v);
      }
      go(`${view}${keep.size ? `?${keep}` : ""}`);
    };
    return (
      <Learned
        sel={SEL}
        admin={false}
        lesson={only ? lessonId(only) : picked && decodeURIComponent(picked)}
        onLesson={(id) => at(`#/learned/${encodeURIComponent(id)}`)}
        onClose={() => at("#/advice")}
      />
    );
  }
  const id = data.one ?? decodeURIComponent(/^#\/conversation\/([^/]+)/.exec(hash)?.[1] ?? "");
  if (!id) return <TraceList data={data} />;
  const list = () => go("#/sessions");
  return isOtel(id) ? (
    <OtelTrace key={id} sel={SEL} id={id} onTraces={list} onOpen={openTrace} />
  ) : (
    <Trace key={id} sel={SEL} id={id} onTraces={list} onOpen={openTrace} />
  );
}

function SavedApp({ data }: { data: SavedData }) {
  setTransport(useMemo(() => new SavedTransport(data), [data]));
  const saved = useMemo<SavedPage>(
    () => ({
      days: data.days,
      has: (what, id) => !!(what === "versions" ? data.versions : data.transcripts)?.[id],
    }),
    [data],
  );
  return (
    <div className="local-shell" data-one={data.one ? "" : undefined}>
      <header className="local-top">
        <span className="local-brand">
          <AmpUpMark size={22} />
          <span>AmpUp Memory</span>
        </span>
        <span className="local-where">Saved {when(data.at)}</span>
      </header>
      <main className="local-main">
        <Saved.Provider value={saved}>
          <CanWrite.Provider value={false}>
            <div className="memory-studio" data-studio-theme="system" data-navigation="host">
              <section className="studio-goals">
                <Page data={data} />
              </section>
            </div>
          </CanWrite.Provider>
        </Saved.Provider>
      </main>
    </div>
  );
}

document.documentElement.dataset.studioTheme = "system";
const data = JSON.parse(document.getElementById("saved")?.textContent || "null") as SavedData | null;
createRoot(document.getElementById("root")!).render(
  <StrictMode>
    {data ? (
      <SavedApp data={data} />
    ) : (
      <p>This page shows what `ampup-memory-client admin advice` or `traces` saves into it with --html.</p>
    )}
  </StrictMode>,
);
