// "Worth a look", ruled: one band between two rules, a column for each kind of task worth a look (one to four of them),
// each leading with its figure in the colour of what it says. Every figure is one the server already sends.
import "./worth.css";
import { useEffect, useState, type ReactNode } from "react";

export type Tone = "bad" | "warn" | "plain";

/** One insight, as every look draws it. */
export interface Worth {
  key: string;
  tone: Tone;
  kind: string;
  topic: string;
  title: string;
  line: string;
  /** The figure that says it: "13×", "0%", "1 in 5", "100". */
  big: string;
  /** What the figure is, under it. */
  bigSay: string;
  /** This kind and all sessions, each with its share of the scale (0 to 1). */
  a: { label: string; value: string; share: number };
  b: { label: string; value: string; share: number };
  /** For the dot fields: how many dots, how many lit, what a dot is. */
  units: { n: number; lit: number; each: string; more?: number };
  go?: () => void;
  /** Its sessions are the ones the table shows: clicking it again clears that. */
  on?: boolean;
}

const still = () => typeof matchMedia !== "undefined" && matchMedia("(prefers-reduced-motion: reduce)").matches;

/** A figure that counts up to itself once, from its number's start (`13×` counts 0 → 13); text that is no number stays. */
function Counted({ text }: { text: string }) {
  const m = /^(\D*)(\d+(?:\.\d+)?)(.*)$/.exec(text);
  const [n, setN] = useState(() => (m && !still() ? 0 : null));
  useEffect(() => {
    if (!m || still()) return;
    const to = parseFloat(m[2]!);
    const t0 = performance.now();
    let raf = 0;
    const step = (t: number) => {
      const p = Math.min(1, (t - t0) / 700);
      const e = 1 - Math.pow(1 - p, 3);
      setN(to * e);
      if (p < 1) raf = requestAnimationFrame(step);
      else setN(null);
    };
    raf = requestAnimationFrame(step);
    return () => cancelAnimationFrame(raf);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [text]);
  if (!m || n == null) return <>{text}</>;
  const dec = m[2]!.includes(".") ? m[2]!.split(".")[1]!.length : 0;
  return (
    <>
      {m[1]}
      {n.toFixed(dec)}
      {m[3]}
    </>
  );
}

/** The card's way in: the kind's sessions, or nothing for a tool. */
function Go({ w, children, className }: { w: Worth; children: ReactNode; className: string }) {
  return w.go ? (
    <button type="button" className={`${className} wl-goes${w.on ? " is-on" : ""}`} aria-pressed={!!w.on} onClick={w.go}>
      {children}
    </button>
  ) : (
    <div className={className}>{children}</div>
  );
}
const goSay = (w: Worth) =>
  !w.go ? null : w.on ? (
    <span className="wl-go wl-go-on">
      <span className="wl-go-state">Showing its sessions</span>
      <span className="wl-clear">
        Clear <span aria-hidden="true">×</span>
      </span>
    </span>
  ) : (
    <span className="wl-go">Show its sessions</span>
  );

function Ruled({ list }: { list: Worth[] }) {
  return (
    <div className="wl-ruled" data-n={list.length}>
      {list.map((w) => (
        <Go key={w.key} w={w} className={`wl-ruled-i wl-t-${w.tone}`}>
          <span className="wl-num">
            <Counted text={w.big} />
          </span>
          <span className="wl-ruled-text">
            <span className="wl-say">{w.bigSay}</span>
            <span className="wl-title">{w.title}</span>
            <span className="wl-line">{w.line}</span>
            {goSay(w)}
          </span>
        </Go>
      ))}
    </div>
  );
}

/** The section: its heading, and a column for each kind of task worth a look. */
export function WorthALook({ list }: { list: Worth[] }) {
  if (!list.length) return null;
  return (
    <section className="trs-ins wl" aria-label="Worth a look">
      <h2 className="wl-h">Worth a look</h2>
      <Ruled list={list} />
    </section>
  );
}
