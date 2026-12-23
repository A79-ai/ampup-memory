import { entityName, humanize } from "./format";
import type { Pred, Shape } from "./shape";
import type { Fact, Focus } from "./types";
import { Icon } from "./ui";

/** The most values a field's group shows open; a longer one starts folded. */
const GROUP_OPEN = 5;

/** Another entity, as a chip that opens it. */
export function EntityLink({ entity, onFocus }: { entity: string; onFocus: (f: Focus) => void }) {
  const i = entity.indexOf(":");
  const path =
    i < 0 ? ["entities", "_", entity] : ["entities", entity.slice(0, i), entity.slice(i + 1)];
  const n = entityName(entity);
  return (
    <button className="chip" title={entity} onClick={() => onFocus({ kind: "entity", path })}>
      <Icon name="entity" size={12} />
      {n.type && <span className="chip-type">{n.type}</span>}
      <span className="chip-name">{n.name}</span>
    </button>
  );
}

/** The kinds of fact the generic extraction names (`crates/memstore/src/extract/mod.rs` `KINDS`, and
 * `what_happened`), as some writers put them before a value. */
const KINDS = new Set([
  "decision",
  "issue",
  "owner",
  "how_it_works",
  "how_to_enable",
  "supports",
  "shipped_in",
  "changed_in",
  "requested_by",
  "what_happened",
]);

/**
 * A fact's value as words: the kind some writers put before it (`(how_it_works) …`) as a quiet label, and markdown
 * bold (`**…**`) drawn bold, never as its markers. The value as stored stays in the title.
 */
export function FactText({ value }: { value: string }) {
  const m = /^\(([a-z]+(?:_[a-z]+)*)\)\s+(\S[\s\S]*)$/.exec(value);
  const kind = m && KINDS.has(m[1]!) ? m : null;
  const text = kind ? kind[2]! : value;
  const parts = text.split(/\*\*(\S(?:[\s\S]*?\S)?)\*\*/g);
  if (!kind && parts.length === 1) return <>{value}</>;
  return (
    <span title={value}>
      {kind && <span className="fact-kind">{humanize(kind[1]!)} · </span>}
      {parts.map((p, i) => (i % 2 ? <b key={i}>{p}</b> : p))}
    </span>
  );
}

/** A value that is an entity's id (`account:acme`), of a type the memory holds: never one that only looks like one
 * (a URL, a time, words with a colon in them). */
export function entityRef(value: string, types: ReadonlySet<string>): boolean {
  const m = /^([a-z][a-z0-9_]*):([^\s/]+)$/.exec(value.trim());
  return !!m && types.has(m[1]!);
}

/** Enum values that read as good, middling or bad, so their badge says so. */
const TONE: Record<string, string> = {
  won: "badge-ok",
  done: "badge-ok",
  completed: "badge-ok",
  resolved: "badge-ok",
  confirmed: "badge-ok",
  approved: "badge-ok",
  supportive: "badge-ok",
  lost: "badge-error",
  dropped: "badge-error",
  rejected: "badge-error",
  opposed: "badge-error",
  cancelled: "badge-error",
  no_show: "badge-error",
};

/** One value, as its predicate's type draws it. */
export function Value({
  type,
  value,
  onFocus,
}: {
  type: string;
  value: string;
  onFocus: (f: Focus) => void;
}) {
  switch (type) {
    case "ref":
      return <EntityLink entity={value} onFocus={onFocus} />;
    case "money": {
      const n = Number(value.replace(/[^0-9.-]/g, ""));
      return (
        <span className="field-money">
          {Number.isFinite(n) && value.trim() ? `$${n.toLocaleString()}` : value}
        </span>
      );
    }
    case "enum":
      return <span className={`badge ${TONE[value] ?? ""}`}>{value.replace(/_/g, " ")}</span>;
    case "date":
    case "timestamp":
      return <span className="mono">{value}</span>;
    default:
      return <FactText value={value} />;
  }
}

const newestFirst = (a: Fact, b: Fact) => b.valid_from - a.valid_from;

/**
 * An entity's fields as its type declares them, drawn the same way for every type so a deal reads like a repo or a
 * person: each predicate a group named for it, with how many values it holds and each value as its type draws it
 * (an amount as money, a stage as a badge, a person as a chip). A group longer than `GROUP_OPEN` starts folded.
 * Each predicate shows its current value, or "not known yet". `facts` are the current ones.
 */
export function Layout({
  type,
  shape,
  facts,
  onFocus,
}: {
  type: string;
  shape: Shape;
  facts: Fact[];
  onFocus: (f: Focus) => void;
}) {
  const of = (p: Pred) => facts.filter((f) => f.predicate === p.key).sort(newestFirst);
  const known = shape.preds.filter((p) => of(p).length > 0).length;
  return (
    <details className="history layout-fields" open>
      <summary className="h-section">
        <Icon name="chevron" size={14} /> As {humanize(type)}{" "}
        <span className="count">
          {known} of {shape.preds.length} known
        </span>
      </summary>
      <div className="card layout">
        <div className="layout-body">
          {shape.preds.map((p) => {
            // A one-valued predicate shows its latest value, a many-valued one all of them.
            const shown = p.card === "many" ? of(p) : of(p).slice(0, 1);
            return (
              <details
                key={p.key}
                className="history layout-note"
                open={shown.length <= GROUP_OPEN}
                title={`${p.key}: ${p.type}${p.from === "base" ? "" : ` (goal ${p.from})`}`}
              >
                <summary className="field-k">
                  <Icon name="chevron" size={12} /> {humanize(p.key)}
                  {shown.length > 1 && <span className="count">{shown.length}</span>}
                </summary>
                {shown.length ? (
                  <ul className={`layout-values layout-values-${p.type}`}>
                    {shown.map((f) => (
                      <li key={f.fact_id}>
                        <Value type={p.type} value={f.value} onFocus={onFocus} />
                      </li>
                    ))}
                  </ul>
                ) : (
                  <span className="unset">not known yet</span>
                )}
              </details>
            );
          })}
        </div>
      </div>
    </details>
  );
}
