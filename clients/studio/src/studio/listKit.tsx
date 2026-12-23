// The list Advice is laid out as (Learned.tsx), for every page laid out so (Skills, Facts, Traces): a search and a
// "Sort & filter" button over the page's tiles (they count what the filter leaves) and the list under them, the one
// picked opening beside it with a close in its corner, the two columns running to the window's foot. The styles are
// learned.css's `ad-` ones.
import "./advice-page.css";
import "./learned.css";
// The base sheets first, so looks.css (which restyles them) always loads after them, whichever page loads first.
import "./studio.css";
import "./trace-views.css";
import "./trace-table.css";
import "./looks.css";
import { createContext, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon } from "../memory/ui";

/** Whether the list sits beside an open item (`ListSplit`): its bar moves over the list's column and goes compact. */
const Beside = createContext(false);

/**
 * The page's search and "Sort & filter", over its tiles: what they pick is what the tiles count. Narrow, with an item
 * open in the list's place, it hides, as the list does. Given to `ListSplit` as its `bar`, it knows from it whether an
 * item is open beside the list: then it sits over the list's column, with the page's `title`.
 */
export function ListBar({ title, children }: { title?: string; children: React.ReactNode }) {
  const open = useContext(Beside);
  // Over the list's column, the bar's height goes on the list as `--lv-bar-h`: its scrollbar starts under the bar.
  const bar = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const el = bar.current;
    const list = el?.parentElement;
    if (!el || !list?.classList.contains("lv-list")) return;
    const ro = new ResizeObserver(() => list.style.setProperty("--lv-bar-h", `${el.offsetHeight}px`));
    ro.observe(el);
    return () => {
      ro.disconnect();
      list.style.removeProperty("--lv-bar-h");
    };
  }, [open]);
  return (
    <Compact.Provider value={open}>
      <div ref={bar} className={`lv-tools lv-bar${open ? " picked" : ""}`}>
        {/* Beside an open item the page's head goes: its title stays, over the list's column alone. */}
        {open && title && <p className="lv-bar-title">{title}</p>}
        {children}
      </div>
    </Compact.Provider>
  );
}

/** Whether the bar sits over the list's column beside an open item: its buttons are icons alone then. */
const Compact = createContext(false);

const FilterIcon = () => (
  <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden>
    <path d="M2 4h12M4.5 8h7M7 12h2" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
  </svg>
);
/** The columns a table shows, or the fields a card shows: rows of a sheet with a knob on each. */
const MetaIcon = () => (
  <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden>
    <rect x="2" y="2.5" width="12" height="11" rx="2" fill="none" stroke="currentColor" strokeWidth="1.4" />
    <path d="M2 6.5h12M6 6.5v7" stroke="currentColor" strokeWidth="1.4" />
  </svg>
);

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
  hint = true,
  children,
}: {
  value: string;
  onChange: (v: string) => void;
  /** What it searches, as its placeholder says it ("Search advice"). */
  label: string;
  /** Whether that shows in the empty box: not beside the filters on. */
  hint?: boolean;
  /** What is before the words: the filters on, each with its remove. */
  children?: React.ReactNode;
}) {
  return (
    <label className="lv-search">
      <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden>
        <circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
        <path d="M10.5 10.5L14 14" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
      </svg>
      {children}
      <input
        type="search"
        placeholder={hint ? label : undefined}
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
  columns,
  meta,
  children,
}: {
  /** The table's columns to show or hide: a second tab of the dialog, beside its filters, and a button of its own. */
  columns?: React.ReactNode;
  /**
   * What each card beside an open item shows (`MetaList`): the second tab there, named Metadata, in place of the
   * table's columns.
   */
  meta?: React.ReactNode;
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
  const [tab, setTab] = useState<"filters" | "columns">("filters");
  const compact = useContext(Compact);
  // Beside an open item the cards' fields stand in for the table's columns.
  const second = compact && meta ? meta : columns;
  const secondName = compact && meta ? "Metadata" : "Columns";
  const openAt = (t: "filters" | "columns") => {
    if (open && tab === t) setOpen(false);
    else {
      setTab(t);
      setOpen(true);
    }
  };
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
        className={`lv-sf-btn${narrowed ? " on" : ""}${compact ? " lv-sf-icon" : ""}`}
        aria-expanded={open && tab === "filters"}
        aria-haspopup="dialog"
        aria-label={compact ? (sorted ? "Sort and filter" : "Filter") : undefined}
        title={compact ? (sorted ? "Sort and filter" : "Filter") : undefined}
        onClick={() => openAt("filters")}
      >
        <FilterIcon />
        {!compact && (sorted ? (sorted.find(([id]) => id === sort)?.[1] ?? "Sort & filter") : "Filter")}
      </button>
      {second && (
        <button
          type="button"
          className={`lv-sf-btn${compact ? " lv-sf-icon" : ""}`}
          aria-expanded={open && tab === "columns"}
          aria-haspopup="dialog"
          aria-label={compact ? secondName : undefined}
          title={compact ? secondName : undefined}
          onClick={() => openAt("columns")}
        >
          <MetaIcon />
          {!compact && secondName}
        </button>
      )}
      {open && !modal && (
        <div className="lv-sf-pop" role="dialog" aria-label={sorted ? "Sort and filter" : "Filter"}>
          {second && (
            <div className="lv-sf-tabs lv-sf-tabs-pop" role="tablist" aria-label={`Filter or ${secondName.toLowerCase()}`}>
              {(["filters", "columns"] as const).map((t) => (
                <button key={t} type="button" role="tab" aria-selected={tab === t} onClick={() => setTab(t)}>
                  {t === "filters" ? (sorted ? "Sort & filter" : "Filters") : secondName}
                </button>
              ))}
            </div>
          )}
          {second && tab === "columns" ? (
            <div className="lv-sf-cols lv-sf-cols-pop" role="tabpanel">
              {second}
            </div>
          ) : (
          <>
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
          </>
          )}
          <hr />
          <div className="lv-sf-foot">
            {!(second && tab === "columns") && (
              <button className="ap-link lv-sf-clear" onClick={onClear}>
                Clear
              </button>
            )}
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
              {second && (
                <div className="lv-sf-tabs" role="tablist" aria-label={`Filter or ${secondName.toLowerCase()}`}>
                  {(["filters", "columns"] as const).map((t) => (
                    <button
                      key={t}
                      type="button"
                      role="tab"
                      aria-selected={tab === t}
                      onClick={() => setTab(t)}
                    >
                      {t === "filters" ? "Filters" : secondName}
                    </button>
                  ))}
                </div>
              )}
              {second && tab === "columns" ? (
                <div className="lv-sf-mbody lv-sf-cols" role="tabpanel">
                  {second}
                </div>
              ) : (
              <div className="lv-sf-mbody" role={second ? "tabpanel" : undefined}>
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
              )}
              <div className="lv-sf-foot lv-sf-mfoot">
                {/* The filters' own: the Columns or Metadata tab resets with its own link. */}
                {!(second && tab === "columns") && (
                  <>
                    {modal.note && <span className="ap-muted lv-sf-note">{modal.note}</span>}
                    <button className="lv-sf-reset" onClick={onClear}>
                      Reset to default
                    </button>
                  </>
                )}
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
function CloseButton({ onClose }: { onClose: () => void }) {
  return (
    <button className="lv-close" aria-label="Close" title="Close" onClick={onClose}>
      <Icon name="close" size={16} />
    </button>
  );
}

/** The link back to the list alone at the top of an open item ("← All advice"), shown narrow (learned.css). */
export function BackLink({ what, onBack }: { what: string; onBack: () => void }) {
  return (
    <button type="button" className="ap-link lv-back" onClick={onBack}>
      {`← All ${what}`}
    </button>
  );
}

/**
 * An open item's top bar: "← All …" on the left (narrow only), then the item's own controls (`actions`) and its close
 * on the right. `className` is the page's bar, which places it (Facts' overlaps the entity under it; a trace's sits in
 * the corner of its title row).
 */
export function SidePanelBar({
  what,
  onBack,
  onClose,
  actions,
  className,
}: {
  what: string;
  onBack: () => void;
  onClose: () => void;
  actions?: React.ReactNode;
  className: string;
}) {
  return (
    <div className={className}>
      <BackLink what={what} onBack={onBack} />
      {actions ? (
        <span className="lv-panel-acts">
          {actions}
          <CloseButton onClose={onClose} />
        </span>
      ) : (
        <CloseButton onClose={onClose} />
      )}
    </div>
  );
}

/** An open item's title row: its title and buttons (`children`), its close at the end. */
export function SidePanelHead({
  onClose,
  className = "lv-head",
  children,
}: {
  onClose: () => void;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <div className={className}>
      {children}
      <CloseButton onClose={onClose} />
    </div>
  );
}

/** The item open beside a list: the panel `ListSplit` slides in, its top a `SidePanelBar` or a `SidePanelHead`. */
export function SidePanel({
  label,
  className,
  children,
}: {
  label: string;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <article className={className ? `lv-detail ${className}` : "lv-detail"} aria-label={label}>
      {children}
    </article>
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
  useListGlide(ref, on);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !on) return;
    // To the window's foot: the padding under it (the page's, its host's) is pulled in under it rather than left
    // as a band below the columns, so their borders run to the bottom and the page still doesn't scroll.
    // A short window can't hold the columns under what is above them: the page scrolls then, and the tools bar that
    // sticks to its top (`.lv-tools`, a sibling before the split) would cover the columns' tops. They stick under it
    // instead (--lv-stick), and are never taller than the window below it.
    const fit = () => {
      const top = el.getBoundingClientRect().top + window.scrollY;
      let stick = 0;
      for (let s = el.previousElementSibling; s; s = s.previousElementSibling)
        if (getComputedStyle(s).position === "sticky") stick = Math.max(stick, (s as HTMLElement).offsetHeight);
      const room = window.innerHeight - top;
      el.style.setProperty("--lv-stick", `${stick}px`);
      el.style.setProperty("--ad-fill", `${room >= 360 ? room : Math.max(280, window.innerHeight - stick)}px`);
      el.style.setProperty("--ad-under", `${below(el)}px`);
    };
    fit();
    const ro = new ResizeObserver(fit);
    if (el.parentElement) ro.observe(el.parentElement);
    // Opening or closing an item moves the split (the page's head goes or comes back), without resizing its parent.
    const mo = new MutationObserver(fit);
    mo.observe(el, { attributes: true, attributeFilter: ["class"] });
    window.addEventListener("resize", fit);
    return () => {
      ro.disconnect();
      mo.disconnect();
      window.removeEventListener("resize", fit);
    };
  }, [on]);
}

/** The split's classes: an item open beside the list (`open`), or the list alone (none picked). */
export const splitClass = (picked: boolean, open: boolean, extra = "") =>
  `lv-split lv-fill${open ? " picked" : ""}${picked ? "" : " lv-list-only"}${extra ? ` ${extra}` : ""}`;

const LIST_W = "studio.lists.listWidth";
const LIST_W_DEFAULT = 420;
const LIST_W_MIN = 280;

/**
 * The edge between a list and the item open beside it (Advice, Skills, Facts, Traces), dragged (or moved with the
 * arrow keys) to give either more room. The width is kept for next time, the same on every page, and a double click
 * puts it back. It sets `--lv-list-w` on the split it sits in.
 */
function SplitResizer() {
  const handle = useRef<HTMLDivElement>(null);
  const [w, setW] = useState<number>(() => {
    const kept = Number(localStorage.getItem(LIST_W));
    return Number.isFinite(kept) && kept >= LIST_W_MIN ? kept : LIST_W_DEFAULT;
  });
  const most = () => Math.max(LIST_W_MIN, (handle.current?.parentElement?.clientWidth ?? 1200) * 0.62);
  const fit = (v: number) => Math.round(Math.min(most(), Math.max(LIST_W_MIN, v)));
  useEffect(() => {
    handle.current?.parentElement?.style.setProperty("--lv-list-w", `${w}px`);
    window.dispatchEvent(new Event("lv-list-width"));
  }, [w]);
  const keep = (v: number) => {
    setW(v);
    try {
      localStorage.setItem(LIST_W, String(v));
    } catch {
      /* private mode: the width lasts the visit */
    }
  };
  return (
    <div
      ref={handle}
      className="lv-resize"
      role="separator"
      aria-orientation="vertical"
      aria-label="Width of the list"
      aria-valuemin={LIST_W_MIN}
      aria-valuemax={Math.round(most())}
      aria-valuenow={w}
      tabIndex={0}
      title="Drag to resize; double-click to reset"
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        const el = e.currentTarget;
        const split = el.parentElement!;
        const left = split.getBoundingClientRect().left;
        el.setPointerCapture(e.pointerId);
        el.dataset.drag = "";
        split.dataset.dragging = "";
        let last = w;
        const move = (ev: PointerEvent) => {
          last = fit(ev.clientX - left);
          split.style.setProperty("--lv-list-w", `${last}px`);
        };
        const up = () => {
          el.removeEventListener("pointermove", move);
          el.removeEventListener("pointerup", up);
          el.removeEventListener("pointercancel", up);
          delete el.dataset.drag;
          delete split.dataset.dragging;
          keep(last);
        };
        el.addEventListener("pointermove", move);
        el.addEventListener("pointerup", up);
        el.addEventListener("pointercancel", up);
      }}
      onDoubleClick={() => keep(LIST_W_DEFAULT)}
      onKeyDown={(e) => {
        const step = e.shiftKey ? 64 : 16;
        if (e.key === "ArrowLeft") keep(fit(w - step));
        else if (e.key === "ArrowRight") keep(fit(w + step));
        else if (e.key === "Home") keep(LIST_W_MIN);
        else if (e.key === "End") keep(fit(most()));
        else return;
        e.preventDefault();
        e.stopPropagation();
      }}
    />
  );
}

/* ---------- A list with the item picked from it open beside it ---------- */

/** Whether an item is picked from a list, and whether it shows beside the list. */
export type PanelState = {
  /** An item is picked. */
  picked: boolean;
  /** The picked item shows beside the list: narrow, its back link leaves the list alone until another is picked. */
  beside: boolean;
  /** The back link: the list alone. */
  back: () => void;
  /** Show the picked item again (picking the same one after going back). */
  show: () => void;
};

/**
 * The open item's state for a list: `key` names the item picked (none, the list alone); `picked` says whether it is
 * one the page has (by default, any key). Picking another brings it beside the list again.
 */
export function useSidePanel(key: string | null | undefined, picked: boolean = !!key): PanelState {
  const [listOnly, setListOnly] = useState(false);
  useEffect(() => setListOnly(false), [key]);
  return {
    picked,
    beside: picked && !listOnly,
    back: () => setListOnly(true),
    show: () => setListOnly(false),
  };
}

/** The list column's own props: its name, and the page whose Metadata choices its cards follow (`MetaStyle`). */
export type ListColumnProps = Omit<React.ComponentPropsWithRef<"aside">, "children" | "aria-label"> & {
  label: string;
  metaPage?: string;
};

/**
 * A page's list and the item picked from it, the one layout Advice, Skills, Facts and Traces share: the search and
 * filter (`bar`) over what the page puts `above` the list (its tiles), then the split running to the window's foot,
 * the list in its own column and the item (`panel`) sliding in beside it from the right, with the edge between them
 * dragged to resize. Beside an open item the bar moves over the list's column alone.
 */
export function ListSplit({
  state,
  bar,
  above,
  list,
  panel,
  className,
  data,
  children,
}: {
  state: Pick<PanelState, "picked" | "beside">;
  bar?: React.ReactNode;
  above?: React.ReactNode;
  list: ListColumnProps;
  /** The open item, a `SidePanel`; none, the list alone. */
  panel?: React.ReactNode;
  /** The split's own class, for a page's styles (`trc-split`). */
  className?: string;
  /** The split's own `data-` attributes (`data-review`), for tests and styles. */
  data?: Record<`data-${string}`, string>;
  /** The list column's content: its `ListHead`, its rows, its notes. */
  children: React.ReactNode;
}) {
  const split = useRef<HTMLDivElement>(null);
  useFill(split, true);
  const { label, metaPage, className: listClass, ...aside } = list;
  return (
    <Beside.Provider value={state.beside}>
      {!state.beside && bar}
      {above}
      <div ref={split} className={splitClass(state.picked, state.beside, className)} {...data}>
        <aside
          {...aside}
          className={listClass ? `lv-list ${listClass}` : "lv-list"}
          aria-label={label}
          data-meta-page={metaPage}
        >
          {state.beside && bar}
          {children}
        </aside>
        <SplitResizer />
        {panel}
      </div>
    </Beside.Provider>
  );
}

/* ---------- The list's column headings ---------- */

/** One column heading: sortable when the head is given a sort and the column says so. */
export type HeadCol<Id extends string = string> = {
  label: React.ReactNode;
  /** The column's id, on its heading as `data-col` and what `sort.by` names. */
  id?: Id;
  /** A count: set right, and sorted highest first at a first click. */
  num?: boolean;
  tip?: string;
  sortable?: boolean;
};

export type HeadSort<Id extends string = string> = { by: Id; desc: boolean; sortBy: (id: Id) => void };

/** The sort mark: one arrow, the way the column is sorted; on a column not sorted by, a faint one on hover saying the
 * way a click would sort it. */
const Arrow = ({ up }: { up: boolean }) => (
  <svg className="tt-arrow" width="12" height="12" viewBox="0 0 12 12" aria-hidden>
    <path
      d={up ? "M6 2.5v7M3 5.5l3-3 3 3" : "M6 9.5v-7M3 6.5l3 3 3-3"}
      stroke="currentColor"
      strokeWidth="1.5"
      fill="none"
      strokeLinecap="round"
      strokeLinejoin="round"
    />
  </svg>
);

/**
 * The list's column headings, the one header every list draws, shown when the list is wide enough to be a table
 * (learned.css). With a `sort`, its sortable columns are buttons and it is the table's header row; without, it is
 * only a picture of the columns, hidden from assistive tech (each row names its own cells).
 */
export function ListHead<Id extends string>({ cols, sort }: { cols: HeadCol<Id>[]; sort?: HeadSort<Id> }) {
  if (!sort)
    return (
      <div className="lv-thead" aria-hidden>
        {cols.map((c, i) => (
          <span key={c.id ?? i} data-col={c.id} className={c.num ? "lv-c-num" : undefined} title={c.tip}>
            {c.label}
          </span>
        ))}
      </div>
    );
  return (
    <div className="lv-thead tt-head" role="row">
      {cols.map((c, i) => {
        const id = c.id;
        const on = id != null && sort.by === id;
        return (
          <span
            key={c.id ?? i}
            role="columnheader"
            data-col={c.id}
            className={c.num ? "lv-c-num" : undefined}
            aria-sort={on ? (sort.desc ? "descending" : "ascending") : undefined}
            title={c.tip}
          >
            {c.sortable && id != null ? (
              <button type="button" className={`tt-sort${on ? " on" : ""}`} onClick={() => sort.sortBy(id)}>
                <span className="tt-sort-t">{c.label}</span>
                <Arrow up={on ? !sort.desc : !c.num} />
              </button>
            ) : (
              c.label
            )}
          </span>
        );
      })}
    </div>
  );
}

/* ---------- What a card beside an open item shows (the Metadata tab) ---------- */

/** One field a card can show under its title: its id (a cell's `data-meta`) and its name in the Metadata tab. */
export type MetaField = { id: string; label: string };

/** The list's width now, as the resizer keeps it. */
function listWidth(): number {
  const kept = Number(localStorage.getItem(LIST_W));
  return Number.isFinite(kept) && kept >= LIST_W_MIN ? kept : LIST_W_DEFAULT;
}

/**
 * How many fields fit on a card under its title at a list width: two lines of them, each field about 70px of a
 * line's room. 4 at the narrowest list (280px), 5 at the default (420px), up to 8 at the widest.
 */
export function metaRoom(width = listWidth()): number {
  if (width < 340) return 4;
  if (width < 470) return 5;
  if (width < 600) return 6;
  if (width < 760) return 7;
  return 8;
}

export type CardMeta = {
  fields: MetaField[];
  /** Those picked, in the fields' order. */
  on: string[];
  /** Those a card shows: the picked ones that fit, in the fields' order. */
  shown: Set<string>;
  room: number;
  toggle: (id: string) => void;
  reset: () => void;
};

/**
 * The fields a page's cards show beside an open item, kept for next time (`studio.cardMeta.<page>`), and how many fit
 * at the list's width now: picked past the room, the first that fit are shown.
 */
export function useCardMeta(page: string, fields: MetaField[], defaults: string[]): CardMeta {
  const key = `studio.cardMeta.${page}`;
  const [on, setOn] = useState<string[]>(() => {
    try {
      const v = JSON.parse(localStorage.getItem(key) ?? "null");
      if (Array.isArray(v)) return v.filter((id) => typeof id === "string");
    } catch {
      /* none kept */
    }
    return defaults;
  });
  const [room, setRoom] = useState(metaRoom);
  useEffect(() => {
    const again = () => setRoom(metaRoom());
    window.addEventListener("lv-list-width", again);
    return () => window.removeEventListener("lv-list-width", again);
  }, []);
  const keep = (v: string[]) => {
    setOn(v);
    try {
      localStorage.setItem(key, JSON.stringify(v));
    } catch {
      /* private mode: lasts the visit */
    }
  };
  const ordered = fields.filter((f) => on.includes(f.id)).map((f) => f.id);
  return {
    fields,
    on: ordered,
    shown: new Set(ordered.slice(0, room)),
    room,
    toggle: (id) => keep(on.includes(id) ? on.filter((x) => x !== id) : [...on, id]),
    reset: () => {
      try {
        localStorage.removeItem(key);
      } catch {
        /* private mode */
      }
      setOn(defaults);
    },
  };
}

/** The Metadata tab: each field a card can show, as many as fit at the list's width, and Reset. */
export function MetaList({ meta }: { meta: CardMeta }) {
  const full = meta.on.length >= meta.room;
  return (
    <>
      <div className="tt-cols-top lv-meta-top">
        <span className="ap-muted">
          Each card shows its title, when it happened, and up to <b>{meta.room}</b> of these at the list&rsquo;s width now.
          Widen the list to fit more.
        </span>
        <button type="button" className="ap-link" onClick={meta.reset}>
          Reset
        </button>
      </div>
      <p className={`lv-meta-count${full ? " full" : ""}`} aria-live="polite">
        {Math.min(meta.on.length, meta.room)} of {meta.room} shown
        {full ? ". Turn one off to pick another." : ""}
      </p>
      {meta.fields.map((f) => {
        const on = meta.on.includes(f.id);
        return (
          <label key={f.id} className={`tt-cols-item${!on && full ? " off" : ""}`}>
            <input type="checkbox" checked={on} disabled={!on && full} onChange={() => meta.toggle(f.id)} />
            {f.label}
          </label>
        );
      })}
    </>
  );
}

/**
 * Hides, on the cards beside an open item, the fields a page's `CardMeta` leaves out: the cells marked
 * `data-meta="<id>"` in the list marked `data-meta-page="<page>"`.
 */
export function MetaStyle({ page, meta }: { page: string; meta: CardMeta }) {
  const off = meta.fields.filter((f) => !meta.shown.has(f.id));
  if (!off.length) return null;
  const css = off
    .map((f) => `.lv-split.picked .lv-list[data-meta-page="${page}"] [data-meta="${f.id}"]`)
    .join(",\n");
  return <style>{`${css} { display: none !important; }`}</style>;
}

/* ---------- Opening an item from the table: its row stays where it was and grows into its card ---------- */

type Ghost = { el: HTMLElement; left: number; scroll: number };
type Snap = { at: number; row: number; ids: (string | undefined)[]; rects: DOMRect[]; ghost: Ghost | null };

/** The table as it is, copied to fade out over the cards as they take its place. It sits in a split that is not
 * "picked" of its own, beside the real one, so it keeps drawing as a table. */
function ghostOf(split: HTMLElement, list: HTMLElement): Ghost | null {
  const box = list.getBoundingClientRect();
  if (!box.width) return null;
  const el = document.createElement("div");
  el.className = `${split.className.replace(/\bpicked\b/g, "")} lv-ghost`;
  el.setAttribute("aria-hidden", "true");
  el.setAttribute("inert", "");
  Object.assign(el.style, {
    position: "fixed",
    left: `${box.left}px`,
    top: `${box.top}px`,
    width: `${box.width}px`,
    height: `${box.height}px`,
    margin: "0",
    padding: "0",
    overflow: "hidden",
    pointerEvents: "none",
  });
  const copy = list.cloneNode(true) as HTMLElement;
  Object.assign(copy.style, { width: "100%", height: "100%", maxWidth: "none" });
  el.appendChild(copy);
  return { el, left: box.left, scroll: list.scrollTop };
}
const EASE = "cubic-bezier(0.16, 1, 0.3, 1)";
const GROW_MS = 440;

/** The list's rows, each an item's button, in order (a group's heading and its nested rows too: none holds another). */
const rowsOf = (list: Element) => [...list.querySelectorAll<HTMLElement>(".lv-item")];

/**
 * Opening an item from the table (no item open yet), wide and where motion is wanted: the row clicked keeps its place
 * on the screen and grows down into its card, the rows above it growing up and those below down, while the item slides
 * in beside them. Where the rows above can't fill the space over it (one near the top), the space is striped faintly
 * and stays so until the reader scrolls past it. Only transforms and clips move: nothing is measured
 * while it runs, and no text is scaled.
 */
function useListGlide(ref: React.RefObject<HTMLDivElement | null>, on: boolean) {
  useLayoutEffect(() => {
    const split = ref.current;
    if (!split || !on) return;
    let snap: Snap | null = null;
    let unvoid: (() => void) | null = null;
    const take = (e: Event) => {
      if (split.classList.contains("picked")) return;
      if (!matchMedia("(min-width: 861px)").matches || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
      const list = split.querySelector(".lv-list");
      const item = (e.target as Element | null)?.closest?.(".lv-item");
      if (!list || !item || !list.contains(item)) return;
      const rows = rowsOf(list);
      const row = rows.indexOf(item as HTMLElement);
      if (row < 0) return;
      snap = {
        at: performance.now(),
        row,
        ids: rows.map((r) => r.dataset.id),
        rects: rows.map((r) => r.getBoundingClientRect()),
        ghost: ghostOf(split, list as HTMLElement),
      };
    };
    const run = (s: Snap) => {
      const list = split.querySelector<HTMLElement>(".lv-list");
      const ul = list?.querySelector<HTMLElement>(".lv-items");
      if (!list || !ul) return;
      const rows = rowsOf(list);
      // The same rows in the same order, or, where the cards are not the table's own, each by what it is of (`data-id`).
      const wasAt = (r: HTMLElement, i: number) => (r.dataset.id ? s.ids.indexOf(r.dataset.id) : i);
      const a = rows.find((r, i) => wasAt(r, i) === s.row);
      const was = s.rects[s.row];
      if (!a || !was) return;
      // Keep the row clicked where it was: scroll the list so, or, where it can't scroll that far up, stripe the space.
      const need = list.scrollTop + (a.getBoundingClientRect().top - was.top);
      const pad = need < 0 ? Math.round(-need) : 0;
      const stripe = Math.max(36, Math.round(a.getBoundingClientRect().height));
      if (pad) {
        ul.style.paddingTop = `${pad}px`;
        ul.style.setProperty("--lv-void", `${pad}px`);
        ul.style.setProperty("--lv-stripe", `${stripe}px`);
        list.classList.add("lv-voiding");
      }
      list.scrollTop = Math.max(0, need);
      const view = list.getBoundingClientRect();
      const reach = view.height;
      for (let i = 0; i < rows.length; i++) {
        const li = rows[i]!;
        const now = li.getBoundingClientRect();
        if (now.bottom < view.top || now.top > view.bottom) continue;
        const old = s.rects[wasAt(li, i)];
        if (!old) continue;
        // Every row's head starts where its head was and its foot grows down from there. Each row's foot is the next
        // one's head at every frame, so they never overlap or part, and no title is ever cut.
        const grow = Math.max(0, now.height - old.height);
        const dy = Math.max(-reach, Math.min(reach, old.top - now.top));
        const seen = old.bottom > 0 && old.top < innerHeight;
        li.animate(
          [
            { transform: `translateY(${dy}px)`, clipPath: `inset(0 0 ${grow}px 0)`, opacity: seen ? 1 : 0 },
            { transform: "none", clipPath: "inset(0 0 0 0)", opacity: 1 },
          ],
          { duration: GROW_MS, easing: EASE },
        );
        // What a card says under its name comes in as the room for it opens, rather than being wiped into view.
        for (const line of li.querySelectorAll<HTMLElement>(".tc-sub, .tc-line, .lv-item-sub, .lv-item-meta")) {
          if (!line.offsetParent) continue;
          line.animate(
            [
              { opacity: 0, transform: "translateY(-4px)" },
              { opacity: 1, transform: "none" },
            ],
            { duration: GROW_MS - 120, delay: 120, easing: EASE, fill: "backwards" },
          );
        }
      }
      // The table's other columns, as they were, fade out under the panel coming over them.
      if (s.ghost) {
        const g = s.ghost;
        const cut = Math.max(0, list.getBoundingClientRect().right - g.left);
        g.el.style.clipPath = `inset(0 0 0 ${cut}px)`;
        // Over the list, under the panel sliding in: the panel is lifted a layer above it until the ghost goes.
        const panel = split.querySelector<HTMLElement>(":scope > .lv-detail");
        g.el.style.zIndex = "1";
        split.parentElement?.appendChild(g.el);
        if (panel) {
          if (getComputedStyle(panel).position === "static") panel.style.position = "relative";
          panel.style.zIndex = "2";
        }
        const done = () => {
          g.el.remove();
          if (panel) panel.style.zIndex = "";
          if (panel) panel.style.position = "";
        };
        const inner = g.el.querySelector<HTMLElement>(".lv-list");
        if (inner) inner.scrollTop = g.scroll;
        g.el
          .animate(
            [
              { opacity: 1, transform: "none" },
              { opacity: 0, transform: "translateX(-16px)" },
            ],
            { duration: 240, easing: "cubic-bezier(0.4, 0, 1, 1)", fill: "forwards" },
          )
          .finished.finally(done);
        // A tab that isn't drawing holds its animations: the copy goes all the same.
        window.setTimeout(done, 600);
      }
      split
        .querySelector<HTMLElement>(":scope > .lv-detail")
        ?.animate(
          [
            { transform: "translateX(72px)", opacity: 0 },
            { transform: "none", opacity: 1 },
          ],
          { duration: GROW_MS - 40, delay: 30, easing: EASE, fill: "backwards" },
        );
      if (!pad) return;
      // The striped space stays until the reader scrolls past it; then it goes without a jump, out of sight. Closing
      // the item takes it too.
      const past = () => {
        if (list.scrollTop < pad) return;
        const top = list.scrollTop;
        clear();
        list.scrollTop = top - pad;
      };
      list.addEventListener("scroll", past, { passive: true });
      unvoid = () => {
        list.removeEventListener("scroll", past);
        clear();
      };
      function clear() {
        list!.removeEventListener("scroll", past);
        list!.classList.remove("lv-voiding");
        ul!.style.paddingTop = "";
        ul!.style.removeProperty("--lv-void");
        ul!.style.removeProperty("--lv-stripe");
        unvoid = null;
      }
    };
    // The class changes in the same commit as the list's rows and the item: a mutation's callback runs after it and
    // before the frame is drawn, so the first frame drawn is the animation's first.
    const mo = new MutationObserver(() => {
      if (!split.classList.contains("picked")) unvoid?.();
      if (!snap || !split.classList.contains("picked")) return;
      const s = snap;
      snap = null;
      if (performance.now() - s.at < 1500) run(s);
    });
    mo.observe(split, { attributes: true, attributeFilter: ["class"] });
    split.addEventListener("click", take, true);
    split.addEventListener("keydown", take, true);
    return () => {
      mo.disconnect();
      split.removeEventListener("click", take, true);
      split.removeEventListener("keydown", take, true);
      unvoid?.();
    };
  }, [on]);
}
