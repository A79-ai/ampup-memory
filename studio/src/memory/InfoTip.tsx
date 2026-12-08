import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Icon } from "./ui";

/** Where an open card is drawn first, to be measured. */
const UNPLACED: React.CSSProperties = { position: "fixed", left: 0, top: 0, visibility: "hidden" };

/**
 * An info button that opens a small card of detail (the toggletip pattern): hover or focus shows it, a click pins
 * it, Escape or a click elsewhere closes it. Its content is announced when it opens. Its classes are `cls`'s
 * (`hm-info`, `hm-info-btn`, `hm-pop` for Home's): each page styles it on its own tokens.
 */
export function InfoTip({
  label,
  children,
  cls = "hm",
}: {
  label: string;
  children: React.ReactNode;
  cls?: string;
}) {
  const [hover, setHover] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [at, setAt] = useState<React.CSSProperties>(UNPLACED);
  const ref = useRef<HTMLSpanElement>(null);
  const pop = useRef<HTMLSpanElement>(null);
  const open = hover || pinned;
  // Fixed, so a scrolling panel never clips it: under the button, or above it when there's no room. Drawn first at
  // its containing block's corner, unseen, to read where that is: a page that is a size container (Studio's) holds
  // fixed cards to itself, not to the viewport.
  useLayoutEffect(() => {
    if (!open) {
      setAt(UNPLACED);
      return;
    }
    if (!ref.current || !pop.current) return;
    const b = ref.current.getBoundingClientRect();
    const o = pop.current.getBoundingClientRect();
    const left = Math.max(8, Math.min(b.left - 8, window.innerWidth - o.width - 8));
    const top = window.innerHeight - b.bottom > o.height + 16 ? b.bottom + 8 : Math.max(8, b.top - 8 - o.height);
    setAt({ position: "fixed", left: left - o.left, top: top - o.top });
  }, [open]);
  useEffect(() => {
    if (!open) return;
    const away = (e: Event) => {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        setPinned(false);
        setHover(false);
      }
    };
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setPinned(false);
        setHover(false);
      }
    };
    const close = () => {
      setPinned(false);
      setHover(false);
    };
    document.addEventListener("pointerdown", away);
    document.addEventListener("keydown", esc);
    window.addEventListener("scroll", close, true);
    window.addEventListener("resize", close);
    return () => {
      document.removeEventListener("pointerdown", away);
      document.removeEventListener("keydown", esc);
      window.removeEventListener("scroll", close, true);
      window.removeEventListener("resize", close);
    };
  }, [open]);
  return (
    <span
      className={`${cls}-info`}
      ref={ref}
      onMouseEnter={() => setHover(true)}
      onMouseLeave={() => setHover(false)}
    >
      <button
        type="button"
        className={`${cls}-info-btn`}
        aria-label={label}
        aria-expanded={open}
        onClick={() => setPinned((p) => !p)}
        onFocus={() => setHover(true)}
        onBlur={() => setHover(false)}
      >
        <Icon name="info" size={14} />
      </button>
      <span role="status" className={`${cls}-info-live`}>
        {open && (
          <span className={`${cls}-pop`} style={at} ref={pop}>
            {children}
          </span>
        )}
      </span>
    </span>
  );
}
