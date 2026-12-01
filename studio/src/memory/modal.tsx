import { useEffect } from "react";
import { Icon } from "./ui";

/** A dialog over the page: closed by its ×, Escape, or a click outside it. */
export function Modal({
  title,
  sub,
  onClose,
  onBack,
  footer,
  children,
}: {
  title: React.ReactNode;
  sub?: React.ReactNode;
  onClose: () => void;
  onBack?: () => void;
  footer?: React.ReactNode;
  children: React.ReactNode;
}) {
  useEffect(() => {
    const key = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [onClose]);
  return (
    <div className="rs-backdrop" onMouseDown={onClose}>
      <div
        className="rs-modal"
        role="dialog"
        aria-modal="true"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="rs-modal-head">
          {onBack && (
            <button
              type="button"
              className="rs-icon-btn"
              aria-label="Back"
              onClick={onBack}
            >
              ←
            </button>
          )}
          <div className="rs-modal-title">
            <h3>{title}</h3>
            {sub && <div className="muted">{sub}</div>}
          </div>
          <button
            type="button"
            className="rs-icon-btn"
            aria-label="Close"
            onClick={onClose}
          >
            <Icon name="close" size={14} />
          </button>
        </div>
        <div className="rs-modal-body">{children}</div>
        {footer && <div className="rs-modal-foot">{footer}</div>}
      </div>
    </div>
  );
}
