// Traces' Alerts tab (`#/sessions?tab=alerts`), an org admin's alone: the scoring rules checked on each span as it is
// stored, the alert rules checked on a schedule, the admin's own webhook and the alerts their rules fired, through
// the host's `trace_monitors` (memstore's `/traces/monitors`, which refuses anyone else; the tab isn't shown to
// them). A rule is its author's alone to change or delete: another admin's is shown read-only. Each admin names
// their own webhook; once saved it is shown masked, its path never put on the page. "Evaluate now" checks the
// admin's own alert rules at once, as the schedule does.
import { useEffect, useMemo, useState } from "react";
import { call, me } from "../memory/api";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { agoOf } from "./traceFeedbackUi";
import { useRead } from "./traceMonitorsUi";
import { NewButton, OtelEmpty, RowsSkeleton } from "./otelKit";
import {
  ALERT_METRICS,
  alertRuleBody,
  alertText,
  CHECKS,
  checkText,
  maskedUrl,
  nameProblem,
  scoreRuleBody,
  type AlertMetric,
  type AlertRule,
  type Check,
  type Evaluated,
  type MonitorsList,
  type ScoreRule,
} from "./traceMonitors";

type Said = { text: string; bad?: boolean } | null;

/** Who the reader is, as `/me` says: a rule whose author is them is theirs to change. */
function useMe(sel: Selection): string | null | undefined {
  const [who, setWho] = useState<string | null | undefined>(undefined);
  const key = JSON.stringify([sel.org, sel.team]);
  useEffect(() => {
    let live = true;
    me<{ user?: string }>(sel).then(
      (m) => live && setWho(m?.user ?? null),
      () => live && setWho(null),
    );
    return () => {
      live = false;
    };
  }, [key]);
  return who;
}

export function TraceAlerts({ sel }: { sel: Selection }) {
  const list = useRead<MonitorsList>(sel, useMemo(() => ({ op: "list" }), []), "trace_monitors");
  const who = useMe(sel);
  const [said, setSaid] = useState<Said>(null);
  const [busy, setBusy] = useState(false);
  const [ran, setRan] = useState<Evaluated | null>(null);

  /** One change, then the list read again; what it said, or why it was refused. */
  const send = (body: Record<string, unknown>, done: string, then?: (r: unknown) => void) => {
    setBusy(true);
    setSaid(null);
    return call<unknown>(sel, "trace_monitors", body).then(
      (r) => {
        setBusy(false);
        setSaid({ text: done });
        then?.(r);
        list.reload();
        return true;
      },
      (e: unknown) => {
        setBusy(false);
        setSaid({ text: errorText(e), bad: true });
        return false;
      },
    );
  };

  if (list.a === undefined) return <RowsSkeleton label="Reading the rules" />;
  if (list.a === null)
    return (
      <p className="ap-pad ap-error" role="alert">
        {errorText(list.error)}
      </p>
    );
  const a = list.a;
  const mine = (author: string) => who != null && author === who;

  return (
    <section className="tl-page tm-alerts" aria-label="Alerts">
      <p className="tl-pad ap-muted ap-small tm-lede">
        A scoring rule marks only what arrives after it is set, never by a model. An alert rule reads the traces its author
        can read and posts to that author&rsquo;s webhook. Only the org&rsquo;s admins see Alerts.
      </p>
      {said && (
        <p className={`tl-pad tr-small ${said.bad ? "tv-bad" : "tv-ok"}`} role={said.bad ? "alert" : "status"} data-said={said.bad ? "error" : "ok"}>
          {said.text}
        </p>
      )}

      <Webhook url={a.webhook} busy={busy} send={send} />

      <div className="tl-pad tm-section" data-section="score-rules">
        <h3 className="tl-title">Scoring rules</h3>
        <RuleTable
          rows={a.score_rules}
          what={(r) => checkText(r)}
          mine={mine}
          busy={busy}
          onDelete={(r) => void send({ op: "delete_rule", kind: "score", name: r.name }, `Deleted ${r.name}.`)}
          edit={(r, close) => <ScoreForm rule={r} busy={busy} send={send} onDone={close} />}
          none={
            <OtelEmpty icon="rule" title="No scoring rules yet" compact>
              Mark traces as they arrive: a tool that failed, a call slower or costlier than you allow, a reply that was cut off.
            </OtelEmpty>
          }
        />
        <NewRule label="New scoring rule">{(close) => <ScoreForm busy={busy} send={send} onDone={close} taken={a.score_rules} />}</NewRule>
      </div>

      <div className="tl-pad tm-section" data-section="alert-rules">
        <div className="tl-headline">
          <h3 className="tl-title">Alert rules</h3>
          <button
            type="button"
            className="tv-f"
            disabled={busy}
            data-evaluate
            onClick={() => void send({ op: "evaluate" }, "Checked your alert rules now.", (r) => setRan(r as Evaluated))}
          >
            Evaluate now
          </button>
        </div>
        {ran && (
          <ul className="tm-ran" data-evaluated={ran.alerts.length}>
            {!ran.alerts.length && <li className="ap-muted ap-small">You have no alert rule to check.</li>}
            {ran.alerts.map((x) => (
              <li key={x.alert} data-alert={x.alert} data-state={x.state.split(":")[0]}>
                <strong>{x.alert}</strong>{" "}
                <span className={x.state === "fired" ? "tv-bad" : "ap-muted"}>{x.state}</span>
                {x.value != null && (
                  <span className="ap-muted">
                    {" "}
                    · {x.value} against {x.over}
                  </span>
                )}
                {x.sent && <span className="ap-muted"> · {x.sent}</span>}
              </li>
            ))}
          </ul>
        )}
        <RuleTable
          rows={a.alert_rules}
          what={(r) => alertText(r)}
          mine={mine}
          busy={busy}
          onDelete={(r) => {
            setRan(null);
            void send({ op: "delete_rule", kind: "alert", name: r.name }, `Deleted ${r.name}.`);
          }}
          edit={(r, close) => <AlertForm rule={r} busy={busy} send={send} onDone={close} />}
          none={
            <OtelEmpty icon="bell" title="No alert rules yet" compact>
              Watch a figure over a window (errors, p95 latency, cost, auto-score hits) and be told on your webhook when it
              crosses the line you set.
            </OtelEmpty>
          }
        />
        <NewRule label="New alert rule">{(close) => <AlertForm busy={busy} send={send} onDone={close} taken={a.alert_rules} />}</NewRule>
      </div>

      <div className="tl-pad tm-section" data-section="firings">
        <h3 className="tl-title">Fired in the last 7 days</h3>
        <p className="ap-muted ap-small">Your own rules&rsquo; alone: another admin&rsquo;s firings are theirs to read.</p>
        {!a.firings.length ? (
          <p className="ap-muted">Nothing fired.</p>
        ) : (
          <table className="tv-table tl-table" data-firings={a.firings.length}>
            <thead>
              <tr>
                <th>Alert</th>
                <th>Condition</th>
                <th className="tl-num">Value</th>
                <th>Fired</th>
                <th>Sent</th>
              </tr>
            </thead>
            <tbody>
              {a.firings.map((f, i) => (
                <tr key={`${f.alert}:${f.fired_at}:${i}`} data-firing={f.alert}>
                  <td>{f.alert}</td>
                  <td>{alertText({ ...f.rule, window_hours: f.window_hours ?? f.rule.window_hours })}</td>
                  <td className="tl-num tv-bad">{f.value}</td>
                  <td>{agoOf(f.fired_at)}</td>
                  <td className={f.sent?.startsWith("sent") ? undefined : "ap-muted"}>{f.sent ?? "—"}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </section>
  );
}

type Send = (body: Record<string, unknown>, done: string, then?: (r: unknown) => void) => Promise<boolean>;

/** The admin's own webhook: masked once saved; set anew or deleted. */
function Webhook({ url, busy, send }: { url: string | null; busy: boolean; send: Send }) {
  const [open, setOpen] = useState(false);
  const [typed, setTyped] = useState("");
  return (
    <div className="tl-pad tm-section" data-section="webhook" data-webhook={url ? "set" : "none"}>
      <h3 className="tl-title">Your webhook</h3>
      <p className="ap-muted ap-small">
        Where your alert rules&rsquo; firings are POSTed as JSON: the rule, the figure, the threshold, when, and links, never a
        word of a trace. https to a public address (a server on this machine also takes http to itself).
      </p>
      <div className="tf-choices">
        {url ? (
          <span className="tl-mono" data-masked>
            {maskedUrl(url)}
          </span>
        ) : (
          <span className="ap-muted">None set: firings are recorded here, and sent nowhere.</span>
        )}
        <button type="button" className="tv-f" aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Cancel" : url ? "Replace" : "Set webhook"}
        </button>
        {url && (
          <button type="button" className="tv-f" disabled={busy} onClick={() => void send({ op: "delete_webhook" }, "Your webhook is deleted.")}>
            Delete
          </button>
        )}
      </div>
      {open && (
        <form
          className="tf-choices tm-form"
          onSubmit={(e) => {
            e.preventDefault();
            void send({ op: "set_webhook", url: typed.trim() }, "Your webhook is saved.").then((ok) => {
              if (ok) {
                setTyped("");
                setOpen(false);
              }
            });
          }}
        >
          <input
            className="tf-input tm-url"
            type="url"
            aria-label="Webhook URL"
            placeholder="https://…"
            autoComplete="off"
            value={typed}
            onChange={(e) => setTyped(e.target.value)}
          />
          <button type="submit" className="tv-f on" disabled={busy || !typed.trim()}>
            Save
          </button>
        </form>
      )}
    </div>
  );
}

/** A table of rules: each one's name, what it checks and whose it is; Edit and Delete on the reader's own. */
function RuleTable<R extends ScoreRule | AlertRule>({
  rows,
  what,
  mine,
  busy,
  onDelete,
  edit,
  none,
}: {
  rows: R[];
  what: (r: R) => string;
  mine: (author: string) => boolean;
  busy: boolean;
  onDelete: (r: R) => void;
  edit: (r: R, close: () => void) => React.ReactNode;
  none: React.ReactNode;
}) {
  const [editing, setEditing] = useState<string | null>(null);
  if (!rows.length) return <>{none}</>;
  return (
    <table className="tv-table tl-table tm-rules" data-rules={rows.length}>
      <thead>
        <tr>
          <th>Name</th>
          <th>Checks</th>
          <th>Set by</th>
          <th />
        </tr>
      </thead>
      <tbody>
        {rows.map((r) => {
          const own = mine(r.author);
          return (
            <tr key={r.name} data-rule={r.name} data-own={own ? "1" : "0"}>
              <td className="tl-mono">{r.name}</td>
              <td>
                {editing === r.name ? edit(r, () => setEditing(null)) : what(r)}
              </td>
              <td>
                {own ? "you" : r.author}
                <div className="ap-muted ap-small">{agoOf(r.at)}</div>
              </td>
              <td className="tm-acts">
                {own ? (
                  <>
                    <button type="button" className="tv-lk" onClick={() => setEditing(editing === r.name ? null : r.name)}>
                      {editing === r.name ? "Cancel" : "Edit"}
                    </button>
                    <button type="button" className="tv-lk" disabled={busy} onClick={() => onDelete(r)}>
                      Delete
                    </button>
                  </>
                ) : (
                  <span className="ap-muted ap-small" title="A rule is its author's alone to change or delete">
                    read-only
                  </span>
                )}
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

function NewRule({ label, children }: { label: string; children: (close: () => void) => React.ReactNode }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="tm-new">
      <NewButton open={open} onClick={() => setOpen(!open)}>
        {label}
      </NewButton>
      {open && children(() => setOpen(false))}
    </div>
  );
}

/** Why a new rule's name won't do: its form, or another rule of that name (another admin's is theirs alone). */
const nameSaid = (name: string, taken?: { name: string }[]) =>
  !name.trim() ? null : (nameProblem(name.trim()) ?? (taken?.some((r) => r.name === name.trim()) ? "A rule of that name is set: edit it, or name yours otherwise." : null));

function ScoreForm({ rule, busy, send, onDone, taken }: { rule?: ScoreRule; busy: boolean; send: Send; onDone: () => void; taken?: ScoreRule[] }) {
  const [name, setName] = useState(rule?.name ?? "");
  const [check, setCheck] = useState<Check>(rule?.check ?? "tool_failed");
  const [value, setValue] = useState(rule?.value != null ? String(rule.value) : "");
  const [service, setService] = useState(rule?.service ?? "");
  const takes = CHECKS.find((c) => c.check === check)?.value;
  const problem = nameSaid(name, rule ? undefined : taken);
  const ok = !!name.trim() && !problem && (!takes || (value.trim() !== "" && Number(value) >= 0));
  return (
    <form
      className="tm-form"
      data-form="score-rule"
      onSubmit={(e) => {
        e.preventDefault();
        void send(scoreRuleBody({ name, check, value, service }), `Saved ${name.trim()}.`).then((done) => done && onDone());
      }}
    >
      <label>
        Name
        <input className="tf-input" name="name" value={name} readOnly={!!rule} maxLength={64} onChange={(e) => setName(e.target.value)} />
      </label>
      <label>
        Check
        <select className="tf-input" name="check" value={check} onChange={(e) => setCheck(e.target.value as Check)}>
          {CHECKS.map((c) => (
            <option key={c.check} value={c.check}>
              {c.label}
            </option>
          ))}
        </select>
      </label>
      {takes && (
        <label>
          Value ({takes})
          <input className="tf-input" name="value" type="number" min={0} step="any" value={value} onChange={(e) => setValue(e.target.value)} />
        </label>
      )}
      <label>
        <span>Service <span className="ap-muted">(optional)</span></span>
        <input className="tf-input" name="service" value={service} onChange={(e) => setService(e.target.value)} />
      </label>
      {problem && <span className="tv-bad ap-small">{problem}</span>}
      <button type="submit" className="tv-f on" disabled={busy || !ok}>
        {rule ? "Save" : "Add rule"}
      </button>
    </form>
  );
}

function AlertForm({ rule, busy, send, onDone, taken }: { rule?: AlertRule; busy: boolean; send: Send; onDone: () => void; taken?: AlertRule[] }) {
  const [name, setName] = useState(rule?.name ?? "");
  const [metric, setMetric] = useState<AlertMetric>(rule?.metric ?? "errors");
  const [over, setOver] = useState(rule ? String(rule.over) : "");
  const [hours, setHours] = useState(rule ? String(rule.window_hours) : "1");
  const [service, setService] = useState(rule?.service ?? "");
  const [kind, setKind] = useState(rule?.kind ?? "");
  const [model, setModel] = useState(rule?.model ?? "");
  const [prompt, setPrompt] = useState(rule?.prompt ?? "");
  const problem = nameSaid(name, rule ? undefined : taken);
  const h = Number(hours);
  const ok =
    !!name.trim() &&
    !problem &&
    over.trim() !== "" &&
    Number(over) >= 0 &&
    Number.isInteger(h) &&
    h >= 1 &&
    h <= 720 &&
    (metric !== "prompt_bad_rate" || !!prompt.trim());
  return (
    <form
      className="tm-form"
      data-form="alert-rule"
      onSubmit={(e) => {
        e.preventDefault();
        void send(alertRuleBody({ name, metric, over, window_hours: hours, service, kind, model, prompt }), `Saved ${name.trim()}.`).then(
          (done) => done && onDone(),
        );
      }}
    >
      <label>
        Name
        <input className="tf-input" name="name" value={name} readOnly={!!rule} maxLength={64} onChange={(e) => setName(e.target.value)} />
      </label>
      <label>
        Figure
        <select className="tf-input" name="metric" value={metric} onChange={(e) => setMetric(e.target.value as AlertMetric)}>
          {ALERT_METRICS.map(([k, label]) => (
            <option key={k} value={k}>
              {label}
            </option>
          ))}
        </select>
      </label>
      <label>
        Over
        <input className="tf-input" name="over" type="number" min={0} step="any" value={over} onChange={(e) => setOver(e.target.value)} />
      </label>
      <label>
        Window (hours)
        <input className="tf-input" name="window_hours" type="number" min={1} max={720} step={1} value={hours} onChange={(e) => setHours(e.target.value)} />
      </label>
      {metric === "prompt_bad_rate" ? (
        <label>
          Prompt
          <input className="tf-input" name="prompt" value={prompt} onChange={(e) => setPrompt(e.target.value)} />
        </label>
      ) : (
        <>
          <label>
            <span>Service <span className="ap-muted">(optional)</span></span>
            <input className="tf-input" name="service" value={service} onChange={(e) => setService(e.target.value)} />
          </label>
          <label>
            <span>Kind <span className="ap-muted">(optional)</span></span>
            <input className="tf-input" name="kind" value={kind} onChange={(e) => setKind(e.target.value)} />
          </label>
          <label>
            <span>Model <span className="ap-muted">(optional)</span></span>
            <input className="tf-input" name="model" value={model} onChange={(e) => setModel(e.target.value)} />
          </label>
        </>
      )}
      {problem && <span className="tv-bad ap-small">{problem}</span>}
      <button type="submit" className="tv-f on" disabled={busy || !ok}>
        {rule ? "Save" : "Add rule"}
      </button>
    </form>
  );
}
