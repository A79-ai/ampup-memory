// OpenTelemetry's shared pieces (Telemetry.tsx and its parts): the shape of a part while it is read, a part's empty
// state (what it is for, how something lands in it, and the one action that starts it), and its primary button.
import type { ReactNode } from "react";

/** A faint, shimmering block standing in for what is read. */
export const Sk = ({ w, h = 12, r }: { w?: number | string; h?: number; r?: number }) => (
  <span className="otel-sk" aria-hidden="true" style={{ width: w, height: h, borderRadius: r }} />
);

/** The Dashboard's shape while its figures are read: its tiles, then its charts. */
export function DashboardSkeleton() {
  return (
    <div className="otel-sk-dash" aria-busy="true" aria-label="Reading the figures">
      <div className="otel-sk-tiles">
        {Array.from({ length: 8 }, (_, i) => (
          <div key={i} className="otel-sk-tile">
            <Sk w="55%" h={9} />
            <Sk w="40%" h={20} />
            <Sk w="70%" h={9} />
          </div>
        ))}
      </div>
      <div className="otel-sk-charts">
        {Array.from({ length: 6 }, (_, i) => (
          <div key={i} className="otel-sk-chart">
            <Sk w="45%" h={10} />
            <div className="otel-sk-bars">
              {[18, 30, 24, 46, 38, 64, 80].map((h, j) => (
                <Sk key={j} h={h} r={3} />
              ))}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

/** A list's shape while it is read: a few rows. */
export function RowsSkeleton({ rows = 4, label }: { rows?: number; label: string }) {
  return (
    <div className="otel-sk-rows" aria-busy="true" aria-label={label}>
      {Array.from({ length: rows }, (_, i) => (
        <div key={i} className="otel-sk-row">
          <Sk w={`${38 - i * 4}%`} h={11} />
          <Sk w="14%" h={11} />
        </div>
      ))}
    </div>
  );
}

const ICONS: Record<string, ReactNode> = {
  queue: (
    <>
      <path d="M4 6h16M4 12h10M4 18h7" />
      <path d="M16 16l2 2 4-4" />
    </>
  ),
  set: (
    <>
      <rect x="4" y="4" width="16" height="16" rx="3" />
      <path d="M8 9h8M8 13h8M8 17h5" />
    </>
  ),
  prompt: (
    <>
      <path d="M5 5h14v10H9l-4 4z" />
      <path d="M9 9h6M9 12h4" />
    </>
  ),
  rule: (
    <>
      <path d="M12 3l7 4v5c0 4.5-3 7.5-7 9-4-1.5-7-4.5-7-9V7z" />
      <path d="M9 12l2 2 4-4" />
    </>
  ),
  bell: (
    <>
      <path d="M6 16V11a6 6 0 1112 0v5l1.5 2h-15z" />
      <path d="M10 20a2 2 0 004 0" />
    </>
  ),
};

/** A part with nothing in it yet: what it is for, how something comes to be in it, and what starts it. */
export function OtelEmpty({
  icon,
  title,
  children,
  steps,
  action,
  compact,
}: {
  icon: keyof typeof ICONS;
  title: string;
  children: ReactNode;
  /** How something lands here, in order. */
  steps?: ReactNode[];
  action?: ReactNode;
  /** Inside a section rather than a whole part. */
  compact?: boolean;
}) {
  return (
    <div className={`otel-empty${compact ? " compact" : ""}`} data-empty={icon}>
      <span className="otel-empty-ic" aria-hidden="true">
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
          {ICONS[icon]}
        </svg>
      </span>
      <div className="otel-empty-body">
        <h3>{title}</h3>
        <p>{children}</p>
        {steps && (
          <ol className="otel-empty-steps">
            {steps.map((s, i) => (
              <li key={i}>{s}</li>
            ))}
          </ol>
        )}
        {action && <div className="otel-empty-act">{action}</div>}
      </div>
    </div>
  );
}

/** A part's primary action: "New queue", "New set", "New alert rule". */
export function NewButton({ open, onClick, children, disabled }: { open?: boolean; onClick: () => void; children: ReactNode; disabled?: boolean }) {
  return (
    <button type="button" className={`otel-new${open ? " on" : ""}`} aria-expanded={open} onClick={onClick} disabled={disabled}>
      <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.4" strokeLinecap="round" aria-hidden="true">
        {open ? <path d="M6 6l12 12M18 6L6 18" /> : <path d="M12 5v14M5 12h14" />}
      </svg>
      {open ? "Cancel" : children}
    </button>
  );
}
