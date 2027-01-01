import { useEffect, useState } from "react";
import { Icon } from "./ui";

/** A dialog over the page: closed by its ×, Escape, or a click outside it. */
export function Modal({
  title,
  sub,
  onClose,
  onBack,
  actions,
  footer,
  children,
}: {
  title: React.ReactNode;
  sub?: React.ReactNode;
  onClose: () => void;
  onBack?: () => void;
  /** Beside the close button. */
  actions?: React.ReactNode;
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
          {actions}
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

type Ask = { title: string; body: React.ReactNode; action: string; danger?: boolean };

/** A confirmation in Studio's own dialog: `ask` resolves true on its action, false on Cancel, ×, Escape or a click
 * outside. Render `dialog` anywhere in the component. */
export function useConfirm() {
  const [q, setQ] = useState<(Ask & { done: (ok: boolean) => void }) | null>(null);
  const ask = (a: Ask) =>
    new Promise<boolean>((resolve) =>
      setQ({
        ...a,
        done: (ok) => {
          setQ(null);
          resolve(ok);
        },
      }),
    );
  const dialog = q && (
    <Modal
      title={q.title}
      onClose={() => q.done(false)}
      footer={
        <>
          <button type="button" className="btn rs-confirm-cancel" onClick={() => q.done(false)}>
            Cancel
          </button>
          <button
            type="button"
            className={q.danger ? "btn rs-btn-danger" : "btn btn-primary"}
            autoFocus
            onClick={() => q.done(true)}
          >
            {q.action}
          </button>
        </>
      }
    >
      <p className="rs-confirm-body">{q.body}</p>
    </Modal>
  );
  return [ask, dialog] as const;
}
