// The open trace's jump bar (trace-detail.css draws it and the label column). Each section's answer, in a few words, goes
// on its heading as `data-sub`, where the label column shows it under the section's name.
import "./trace-detail.css";
import { useEffect, useRef, useState, type ReactNode } from "react";

/** What a section comes to, in a few words, read from what the trace drew: the label column shows it under the name. */
function answerOf(sec: Element, id: string): string {
  const txt = (q: string) => (sec.querySelector(q)?.textContent ?? "").trim();
  // Memory's one line, when it served nothing, already says it in full.
  if (sec.classList.contains("tr-memline")) return "";
  switch (id) {
    case "tr-went-h":
      return txt(".tr-verdict-word");
    case "tr-work-h": {
      // Its figures sit beside it: the label column says only how it compares.
      const read = txt(".tr-work-read");
      if (read) return read.replace(" a typical session", " typical");
      const calls = [...sec.querySelectorAll(".tr-work-fig")].find((f) =>
        (f.querySelector(".tr-work-l")?.textContent ?? "").trim().startsWith("tool call"),
      );
      const n = (calls?.querySelector(".tr-work-n")?.firstChild?.textContent ?? "").trim();
      return n ? `${n} tool calls` : "";
    }
    case "tr-memory-h": {
      const given = sec.querySelectorAll(".tr-notes > li").length;
      if (!given) return "No advice";
      if (/hasn.t read/.test(txt(".tr-lead"))) return `${given} given`;
      return `${sec.querySelectorAll(".tr-notes .tr-pill-helped").length} of ${given} helped`;
    }
    case "tr-changed-h": {
      const prs = sec.querySelectorAll(".tr-pr").length;
      return prs ? `${prs} PR${prs > 1 ? "s" : ""}` : "No PRs";
    }
    case "tr-conv-h":
      return (sec.querySelector("h2")?.textContent ?? "").split(" · ")[1] ?? "";
    default:
      return sec.getAttribute("data-total") ?? "";
  }
}

/** The trace's sections as a bar that stays at the top and lights the one being read; `end` sits at its right (the
 * trace's open-in-a-tab and close). */
export function SectionIndex({ end }: { end?: ReactNode } = {}) {
  const box = useRef<HTMLDivElement>(null);
  const [heads, setHeads] = useState<{ id: string; text: string }[]>([]);
  const [lit, setLit] = useState<string | null>(null);
  // The trace's id, once its own (in the head) has scrolled up under the bar: the bar carries it then.
  const [id, setId] = useState<string | null>(null);
  useEffect(() => {
    const panel = box.current?.closest<HTMLElement>(".lv-detail");
    if (!panel) return;
    let secs: { h: HTMLElement; sec: HTMLElement }[] = [];
    let queued = 0;
    const read = () => {
      queued = 0;
      secs = [...panel.querySelectorAll<HTMLElement>(".tr section h2[id]")].map((h) => ({ h, sec: h.closest("section")! }));
      const hs = secs.map(({ h, sec }) => {
        const sub = answerOf(sec, h.id);
        if (sub) h.dataset.sub = sub;
        else delete h.dataset.sub;
        return { id: h.id, text: (h.textContent ?? "").split(" · ")[0]!.trim() };
      });
      setHeads((was) => (JSON.stringify(was) === JSON.stringify(hs) ? was : hs));
      watchId();
      spy();
    };
    // The trace draws in pieces as its parts arrive: read once a frame at most.
    const reread = () => {
      if (!queued) queued = requestAnimationFrame(read);
    };
    // The head's id: while it is out of sight above the bar, the bar shows it.
    let idOf: Element | null = null;
    const io = new IntersectionObserver(
      ([e]) => setId(e && !e.isIntersecting && e.boundingClientRect.top < (e.rootBounds?.top ?? 0) + 60 ? (idOf?.textContent ?? "").trim() || null : null),
      { root: panel, rootMargin: "-48px 0px 0px 0px" },
    );
    const watchId = () => {
      const now = panel.querySelector(".tr-head-pills .tr-id");
      if (now === idOf) return;
      if (idOf) io.unobserve(idOf);
      idOf = now;
      if (now) io.observe(now);
    };
    let ticking = 0;
    const spy = () => {
      ticking = 0;
      // Under the jump bar, with a little of the section showing.
      const top = panel.getBoundingClientRect().top;
      const line = top + (box.current?.offsetHeight ?? 48) + 24;
      // At the very top, the first section is the one being read, whatever its head's height.
      let on: string | null = panel.scrollTop < 4 ? (secs[0]?.h.id ?? null) : null;
      for (const { h, sec } of secs) {
        const r = sec.getBoundingClientRect();
        if (r.top <= line) on = h.id;
      }
      setLit(on);
    };
    const onScroll = () => {
      if (!ticking) ticking = requestAnimationFrame(spy);
    };
    read();
    const mo = new MutationObserver(reread);
    mo.observe(panel, { childList: true, subtree: true });
    panel.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      mo.disconnect();
      io.disconnect();
      cancelAnimationFrame(queued);
      cancelAnimationFrame(ticking);
      panel.removeEventListener("scroll", onScroll);
    };
  }, []);
  return (
    <div ref={box} className="tcn-index">
      {id && (
        <button
          type="button"
          className="tcn-index-id tr-id mono"
          title="Copy the id"
          onClick={() => box.current?.closest(".lv-detail")?.querySelector<HTMLButtonElement>(".tr-head-pills .tr-id")?.click()}
        >
          {id}
        </button>
      )}
      <nav className="tcn-index-links" aria-label="Sections of the trace">
        {heads.map((h, i) => (
          <a
            key={h.id}
            href={`#${h.id}`}
            aria-current={lit === h.id || undefined}
            onClick={(e) => {
              e.preventDefault();
              const sec = document.getElementById(h.id)?.closest("section");
              const panel = box.current?.closest<HTMLElement>(".lv-detail");
              if (!sec || !panel) return;
              // The first goes all the way up, to the trace's title and what was asked; the rest to just under the bar.
              const bar = box.current?.offsetHeight ?? 48;
              const top =
                i === 0 ? 0 : panel.scrollTop + sec.getBoundingClientRect().top - panel.getBoundingClientRect().top - bar - 8;
              // A section near the foot can't reach the top on its own: room is made under the trace so it can (the
              // next jump measures afresh).
              panel.style.removeProperty("--tcn-room");
              let room = 0;
              // Measured again once the room is in, as the trace's own foot margin stops collapsing into it.
              for (let k = 0; k < 2; k++) {
                const short = top - (panel.scrollHeight - panel.clientHeight);
                if (short <= 0) break;
                room += Math.ceil(short);
                panel.style.setProperty("--tcn-room", `${room}px`);
              }
              setLit(h.id);
              panel.scrollTo({ top, behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth" });
            }}
          >
            {h.text}
          </a>
        ))}
      </nav>
      {end && <div className="tcn-index-end">{end}</div>}
    </div>
  );
}
