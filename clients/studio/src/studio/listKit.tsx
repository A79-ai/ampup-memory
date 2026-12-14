// The list Advice is laid out as (Learned.tsx), for every page laid out so (Skills, Facts, Traces): a search and a
// "Sort & filter" button over the page's tiles (they count what the filter leaves) and the list under them, the one
// picked opening beside it with a close in its corner, the two columns running to the window's foot. The styles are
// learned.css's `ad-` ones.
import "./advice-page.css";
import "./learned.css";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon } from "../memory/ui";

/**
 * The page's search and "Sort & filter", over its tiles: what they pick is what the tiles count. Narrow, with an item
 * open in the list's place, it hides, as the list does.
 */
export function ListBar({ open, children }: { open: boolean; children: React.ReactNode }) {
  return <div className={`lv-tools lv-bar${open ? " picked" : ""}`}>{children}</div>;
}

/**
 * A tile that counts a filter's subset ("Needs review"): clicked, it turns that filter on, and again, off. Its own
 * `<div>` of the tiles' `<dl>`, the button its label, stretched over the tile.
 */
export function TileFilter({
  label,
  on,
  toggle,
  children,
}: {
  label: string;
  /** Whether its filter is on (the tile is lit). */
  on: boolean;
  toggle: () => void;
  /** The count, as the tile's `<dd>` holds it. */
  children: React.ReactNode;
}) {
  return (
    <div className={`lv-tile-btn${on ? " on" : ""}`}>
      <dt>
        <button type="button" aria-pressed={on} onClick={toggle}>
          {label}
        </button>
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

/** The list's search box. */
export function SearchBox({
  value,
  onChange,
  label,
}: {
  value: string;
  onChange: (v: string) => void;
  /** What it searches, as its placeholder says it ("Search advice"). */
  label: string;
}) {
  return (
    <label className="lv-search">
      <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden>
        <circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
        <path d="M10.5 10.5L14 14" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
      </svg>
      <input
        type="search"
        placeholder={label}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        aria-label={label}
      />
    </label>
  );
}

/** A row of choices, one on. */
export function Seg<T extends string | null>({
  label,
  items,
  on,
  set,
}: {
  label: string;
  items: [T, string][];
  on: T;
  set: (v: T) => void;
}) {
  return (
    <div className="lv-sf-seg" role="radiogroup" aria-label={label}>
      {items.map(([id, text]) => (
        <button key={String(id)} role="radio" aria-checked={on === id} onClick={() => set(id)}>
          {text}
        </button>
      ))}
    </div>
  );
}

/** A choice among more than a row holds (a type, a repository): a menu. */
export function Pick({
  label,
  items,
  on,
  set,
}: {
  label: string;
  /** Each choice's value and words; `""` is every one. */
  items: [string, string][];
  on: string;
  set: (v: string) => void;
}) {
  return (
    <select className="lv-sf-select" aria-label={label} value={on} onChange={(e) => set(e.target.value)}>
      {items.map(([id, text]) => (
        <option key={id} value={id}>
          {text}
        </option>
      ))}
    </select>
  );
}

/** One section of the popover: its heading, then its choices. */
export function FilterSection({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <>
      <div className="lv-sf-h">{title}</div>
      {children}
    </>
  );
}

/**
 * The "Sort & filter" button and the popover it opens under itself: the sorts (each highest first, or lowest), then
 * the filters a page gives (`children`), then Clear and Done.
 */
export function SortFilter<S extends string>({
  sorts,
  sort,
  setSort,
  desc,
  setDesc,
  narrowed,
  onClear,
  modal,
  children,
}: {
  /** Each sort's id, name and what it counts; none, the list keeps the order it comes in. */
  sorts?: [S, string, string][];
  sort?: S;
  setSort?: (s: S) => void;
  desc?: boolean;
  setDesc?: (d: boolean) => void;
  /** Whether a filter is on (the button is lit). */
  narrowed: boolean;
  onClear: () => void;
  /**
   * Open as a dialog over the page rather than a popover under the button, for a long set of filters: its own title,
   * its sections scrolling between a header and a footer that stay, and in the footer `note` (what is kept) beside
   * "Reset to default" (`onClear`) and Done.
   */
  modal?: { title?: string; note?: string };
  children?: React.ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const btn = useRef<HTMLButtonElement>(null);
  const dlg = useRef<HTMLDivElement>(null);
  const close = () => {
    setOpen(false);
    btn.current?.focus();
  };
  // The page's root, the outermost `.studio` around the button.
  const root = () => {
    let r: Element | null = null;
    for (let e = box.current?.closest(".studio") ?? null; e; e = e.parentElement?.closest(".studio") ?? null) r = e;
    return r;
  };
  useEffect(() => {
    if (open && modal) dlg.current?.focus();
  }, [open, modal]);
  useEffect(() => {
    if (!open) return;
    // A dialog closes on its backdrop, its close and Done; a popover on a click anywhere else.
    const away = (e: MouseEvent) =>
      !modal && box.current && !box.current.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open, modal]);
  const sorted = sorts?.length ? sorts : null;
  return (
    <div className="lv-sf" ref={box}>
      <button
        ref={btn}
        className={`lv-sf-btn${narrowed ? " on" : ""}`}
        aria-expanded={open}
        aria-haspopup="dialog"
        onClick={() => setOpen((o) => !o)}
      >
        <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden>
          <path d="M2 4h12M4.5 8h7M7 12h2" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
        </svg>
        {sorted ? (sorted.find(([id]) => id === sort)?.[1] ?? "Sort & filter") : "Filter"}
      </button>
      {open && !modal && (
        <div className="lv-sf-pop" role="dialog" aria-label={sorted ? "Sort and filter" : "Filter"}>
          {sorted && setSort && setDesc && (
            <>
              <div className="lv-sf-h">Sort by</div>
              <div role="radiogroup" aria-label="Sort by" className="lv-sf-sorts">
                {sorted.map(([id, label, what]) => (
                  <div key={id} className="lv-sf-sort">
                    <button
                      role="radio"
                      aria-checked={sort === id}
                      className="lv-sf-radio"
                      onClick={() => setSort(id)}
                    >
                      <span className="lv-sf-dot" aria-hidden />
                      {label}
                    </button>
                    <span className="ap-muted lv-sf-what">{what}</span>
                    <button
                      className={`lv-sf-dir${sort === id ? " on" : ""}`}
                      aria-label={`${label}: ${sort === id && !desc ? "lowest first" : "highest first"}`}
                      title={sort === id && !desc ? "Lowest first" : "Highest first"}
                      onClick={() => {
                        if (sort === id) setDesc(!desc);
                        else {
                          setSort(id);
                          setDesc(true);
                        }
                      }}
                    >
                      {sort === id && !desc ? "↑" : "↓"}
                    </button>
                  </div>
                ))}
              </div>
              {children && <hr />}
            </>
          )}
          {children}
          <hr />
          <div className="lv-sf-foot">
            <button className="ap-link lv-sf-clear" onClick={onClear}>
              Clear
            </button>
            <button className="lv-sf-done" onClick={() => setOpen(false)}>
              Done
            </button>
          </div>
        </div>
      )}
      {open &&
        modal &&
        // Outside the page's `.studio`, whose container query would hold a fixed box to itself: the backdrop takes the
        // root's classes instead (its controls are styled under them), without its container query.
        createPortal(
          <div
            className={`${root()?.className ?? ""} lv-sf-back`}
            style={{ containerType: "normal" }}
            onMouseDown={(e) => e.target === e.currentTarget && close()}
          >
            <div
              ref={dlg}
              tabIndex={-1}
              className="lv-sf-pop lv-sf-modal"
              role="dialog"
              aria-modal="true"
              aria-label={modal.title ?? (sorted ? "Sort and filter" : "Filter")}
            >
              <div className="lv-sf-mhead">
                <h2>{modal.title ?? (sorted ? "Sort and filter" : "Filter")}</h2>
                <button className="lv-sf-x" aria-label="Close" title="Close" onClick={close}>
                  <Icon name="close" size={16} />
                </button>
              </div>
              <div className="lv-sf-mbody">
          {sorted && setSort && setDesc && (
            <>
              <div className="lv-sf-h">Sort by</div>
              <div role="radiogroup" aria-label="Sort by" className="lv-sf-sorts">
                {sorted.map(([id, label, what]) => (
                  <div key={id} className="lv-sf-sort">
                    <button
                      role="radio"
                      aria-checked={sort === id}
                      className="lv-sf-radio"
                      onClick={() => setSort(id)}
                    >
                      <span className="lv-sf-dot" aria-hidden />
                      {label}
                    </button>
                    <span className="ap-muted lv-sf-what">{what}</span>
                    <button
                      className={`lv-sf-dir${sort === id ? " on" : ""}`}
                      aria-label={`${label}: ${sort === id && !desc ? "lowest first" : "highest first"}`}
                      title={sort === id && !desc ? "Lowest first" : "Highest first"}
                      onClick={() => {
                        if (sort === id) setDesc(!desc);
                        else {
                          setSort(id);
                          setDesc(true);
                        }
                      }}
                    >
                      {sort === id && !desc ? "↑" : "↓"}
                    </button>
                  </div>
                ))}
              </div>
              {children && <hr />}
            </>
          )}
                {children}
              </div>
              <div className="lv-sf-foot lv-sf-mfoot">
                {modal.note && <span className="ap-muted lv-sf-note">{modal.note}</span>}
                <button className="lv-sf-reset" onClick={onClear}>
                  Reset to default
                </button>
                <button className="lv-sf-done" onClick={close}>
                  Done
                </button>
              </div>
            </div>
          </div>,
          root()?.parentElement ?? document.body,
        )}
    </div>
  );
}

/** The close in an open item's corner (wide; narrow, its "← All …" link does it). */
export function CloseButton({ onClose }: { onClose: () => void }) {
  return (
    <button className="lv-close" aria-label="Close" title="Close" onClick={onClose}>
      <Icon name="close" size={16} />
    </button>
  );
}

/** How much of the page below `el` is not its own: what follows it and its containers' bottom padding. */
function below(el: HTMLElement): number {
  let n = 0;
  for (let e: HTMLElement | null = el; e && e !== document.body; e = e.parentElement) {
    const cs = getComputedStyle(e);
    // Not the split's own margin: that is what pulls this space in (useFill).
    if (e !== el)
      n +=
        (parseFloat(cs.marginBottom) || 0) +
        (parseFloat(cs.paddingBottom) || 0) +
        (parseFloat(cs.borderBottomWidth) || 0);
    for (let s = e.nextElementSibling; s; s = s.nextElementSibling)
      if (getComputedStyle(s).position !== "fixed" && getComputedStyle(s).position !== "absolute")
        n += (s as HTMLElement).offsetHeight;
  }
  return n;
}

/** The split (`.lv-split.lv-fill`) runs to the window's foot, each column scrolling on its own. */
export function useFill(ref: React.RefObject<HTMLDivElement | null>, on: boolean) {
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !on) return;
    // To the window's foot: the padding under it (the page's, its host's) is pulled in under it rather than left
    // as a band below the columns, so their borders run to the bottom and the page still doesn't scroll.
    const fit = () => {
      const top = el.getBoundingClientRect().top + window.scrollY;
      el.style.setProperty("--ad-fill", `${Math.max(420, window.innerHeight - top)}px`);
      el.style.setProperty("--ad-under", `${below(el)}px`);
    };
    fit();
    const ro = new ResizeObserver(fit);
    if (el.parentElement) ro.observe(el.parentElement);
    window.addEventListener("resize", fit);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", fit);
    };
  }, [on]);
}

/** The split's classes: an item open beside the list (`open`), or the list alone (none picked). */
export const splitClass = (picked: boolean, open: boolean, extra = "") =>
  `lv-split lv-fill${open ? " picked" : ""}${picked ? "" : " lv-list-only"}${extra ? ` ${extra}` : ""}`;
