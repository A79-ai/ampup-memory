// An agent's turn drawn as a graph (traceGraph.ts): the agent on the left, the models it called in the middle and
// the tools it ran on the right, an arrow from each to what followed it, thicker and counted where it followed
// often. Picking a node narrows the waterfall under it to that node's runs.
import { useMemo } from "react";
import { AGENT, type Graph, type GraphNode } from "./traceGraph";
import { took } from "./traceModel";

const W = 760;
const [NW, NH, GAP] = [190, 46, 22];
const COL: Record<GraphNode["role"], number> = { agent: 20, model: 285, tool: 550 };

export function TraceGraph({ g, picked, onPick }: { g: Graph; picked: string | null; onPick: (key: string | null) => void }) {
  const at = useMemo(() => {
    const out = new Map<string, { x: number; y: number }>();
    const tall = Math.max(...(["agent", "model", "tool"] as const).map((r) => g.nodes.filter((n) => n.role === r).length), 1);
    const h = tall * (NH + GAP) + GAP;
    for (const role of ["agent", "model", "tool"] as const) {
      const col = g.nodes.filter((n) => n.role === role);
      const top = (h - col.length * (NH + GAP) + GAP) / 2;
      col.forEach((n, i) => out.set(n.key, { x: COL[role], y: top + i * (NH + GAP) }));
    }
    return { of: out, h };
  }, [g]);
  const most = Math.max(...g.edges.map((e) => e.count), 1);
  const cut = (s: string, n: number) => ([...s].length > n ? `${[...s].slice(0, n - 1).join("")}…` : s);
  return (
    <div className="tg" data-graph>
      <svg viewBox={`0 0 ${W} ${at.h}`} role="img" aria-label="The agent's steps as a graph: what followed what, and how often" className="tg-svg">
        <defs>
          <marker id="tg-arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" markerUnits="userSpaceOnUse" orient="auto-start-reverse">
            <path d="M0 0L8 4L0 8z" className="tg-head" />
          </marker>
        </defs>
        {g.edges.map((e) => {
          const [a, b] = [at.of.get(e.from)!, at.of.get(e.to)!];
          const on = picked != null && (e.from === picked || e.to === picked);
          const width = 1.25 + (2.5 * (e.count - 1)) / Math.max(most - 1, 1);
          let d: string;
          let label: { x: number; y: number };
          if (e.from === e.to) {
            // A step that followed itself: a loop over its node.
            const [x, y] = [a.x + NW - 40, a.y];
            d = `M${x} ${y} C${x - 6} ${y - 26} ${x + 34} ${y - 26} ${x + 26} ${y}`;
            label = { x: x + 13, y: y - 22 };
          } else {
            // Left to right leaves a node's right side; right to left, or down a column, bows the other way, so an
            // edge and the one back never lie on each other.
            const fwd = b.x > a.x;
            const same = b.x === a.x;
            const [x1, y1] = same ? [a.x + NW, a.y + NH / 2] : fwd ? [a.x + NW, a.y + NH / 2 - 7] : [a.x, a.y + NH / 2 + 7];
            const [x2, y2] = same ? [b.x + NW, b.y + NH / 2] : fwd ? [b.x, b.y + NH / 2 - 7] : [b.x + NW, b.y + NH / 2 + 7];
            const bow = same ? 46 + Math.abs(b.y - a.y) / 6 : 0;
            const mid = (x1 + x2) / 2;
            d = same
              ? `M${x1} ${y1} C${x1 + bow} ${y1} ${x2 + bow} ${y2} ${x2} ${y2}`
              : `M${x1} ${y1} C${mid} ${y1 + (fwd ? -10 : 10)} ${mid} ${y2 + (fwd ? -10 : 10)} ${x2} ${y2}`;
            label = same ? { x: x1 + bow * 0.78, y: (y1 + y2) / 2 + 4 } : { x: mid, y: (y1 + y2) / 2 + (fwd ? -9 : 18) };
          }
          return (
            <g key={`${e.from}>${e.to}`} className={`tg-edge${on ? " on" : ""}${picked != null && !on ? " off" : ""}`} data-edge={`${e.from}>${e.to}`} data-count={e.count}>
              <path d={d} strokeWidth={width} markerEnd="url(#tg-arrow)" />
              {e.count > 1 && (
                <text x={label.x} y={label.y} textAnchor="middle" className="tg-count">
                  ×{e.count}
                </text>
              )}
            </g>
          );
        })}
        {g.nodes.map((n) => {
          const p = at.of.get(n.key)!;
          const on = picked === n.key;
          return (
            <g
              key={n.key}
              className={`tg-node tg-${n.role}${on ? " on" : ""}${n.failed ? " tg-failed" : ""}`}
              transform={`translate(${p.x} ${p.y})`}
              role="button"
              tabIndex={0}
              aria-pressed={on}
              aria-label={`${n.label}: ${n.runs} run${n.runs === 1 ? "" : "s"}. ${on ? "Show every span" : "Show only its spans"}`}
              data-node={n.key}
              onClick={() => onPick(on || n.key === AGENT ? null : n.key)}
              onKeyDown={(e) => {
                if (e.key !== "Enter" && e.key !== " ") return;
                e.preventDefault();
                onPick(on || n.key === AGENT ? null : n.key);
              }}
            >
              <title>{n.label}</title>
              <rect width={NW} height={NH} rx={8} />
              <text x={12} y={19} className="tg-name">
                {cut(n.label, 24)}
              </text>
              <text x={12} y={36} className="tg-meta">
                {n.role === "agent" ? "agent" : `${n.role} · ${n.runs.toLocaleString()}×`} · {took(n.time)}
                {n.failed > 0 ? ` · ${n.failed} failed` : ""}
              </text>
            </g>
          );
        })}
      </svg>
    </div>
  );
}
