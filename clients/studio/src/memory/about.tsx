import { useCallback, useEffect, useState } from "react";
import { call, ApiError } from "./api";
import { day } from "./format";
import { Modal } from "./modal";
import { ErrorState, Icon, Skeleton } from "./ui";
import { useCanWrite } from "./writes";
import type { Selection } from "./types";
import "./about.css";

// About you (`#/about`): what the reader's agents should know of them, handed first at every session's start,
// whatever its task (memstore's `/about`, `crates/memstore/src/about.rs`). Theirs alone: no one else reads it here,
// an org's admins neither. Its basics are theirs to write; its lines are their profile's (or, with none, their newest notes): they add
// and forget lines, and the memory adds some where it learns from their sessions. Two switches: handed at the start,
// and learned from their sessions. Reset clears what it holds and keeps the switches.

/** What `/about` answers (`about_op` in memstore's server). */
type AboutYou = {
  about: {
    name?: string;
    call_me?: string;
    work?: string;
    at_start: boolean;
    learn: boolean;
  };
  /** The basics as an agent reads them, first; none with no basics written. */
  line: string | null;
  /** Whether the memory learns their profile from their sessions now. */
  learning: boolean;
  /** Whether their org lets it (its `profile` setting). */
  learning_allowed: boolean;
  /** `first`: a line of their profile, handed first; else a note, handed when a task it bears on comes up. */
  lines: { text: string; at: number; notes: string[]; first?: boolean }[];
};

type Basics = { name: string; call_me: string; work: string };
const FIELD_CHARS = 200;
/** memstore's `HANDED_CHARS`: the longest line a session's start hands. */
const LINE_CHARS = 600;

const ask = (sel: Selection, body: Record<string, unknown>) =>
  call<AboutYou>(sel, "about", body);

const basicsOf = (a: AboutYou): Basics => ({
  name: a.about.name ?? "",
  call_me: a.about.call_me ?? "",
  work: a.about.work ?? "",
});

const errorOf = (e: unknown) =>
  e instanceof ApiError || e instanceof Error ? e.message : String(e);

export function AboutYouPage({ sel }: { sel: Selection }) {
  const canWrite = useCanWrite();
  const [now, setNow] = useState<AboutYou | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const [basics, setBasics] = useState<Basics>({
    name: "",
    call_me: "",
    work: "",
  });
  const [line, setLine] = useState("");
  // What is on its way to the server ("basics", "line", "at_start", "learn", a line's text, "reset").
  const [busy, setBusy] = useState<string | null>(null);
  const [said, setSaid] = useState<{ ok: boolean; text: string } | null>(null);
  const [resetting, setResetting] = useState(false);

  const load = useCallback(() => {
    setFailed(null);
    ask(sel, { op: "get" }).then(
      (a) => {
        setNow(a);
        setBasics(basicsOf(a));
      },
      (e) => setFailed(errorOf(e)),
    );
  }, [sel]);
  useEffect(load, [load]);

  const change = async (
    what: string,
    body: Record<string, unknown>,
    done: string,
  ) => {
    setBusy(what);
    setSaid(null);
    try {
      const a = await ask(sel, body);
      setNow(a);
      if (what === "basics" || what === "reset") setBasics(basicsOf(a));
      if (what === "line") setLine("");
      setSaid({ ok: true, text: done });
      return true;
    } catch (e) {
      setSaid({ ok: false, text: errorOf(e) });
      return false;
    } finally {
      setBusy(null);
    }
  };

  if (failed)
    return (
      <div className="about-page">
        <h2>About you</h2>
        <ErrorState
          title="About you couldn't be read"
          message={failed}
          onRetry={load}
        />
      </div>
    );
  if (!now)
    return (
      <div className="about-page">
        <h2>About you</h2>
        <Skeleton rows={6} />
      </div>
    );

  const a = now.about;
  const edited =
    basics.name !== (a.name ?? "") ||
    basics.call_me !== (a.call_me ?? "") ||
    basics.work !== (a.work ?? "");
  const switches = { at_start: a.at_start, learn: a.learn };
  const set = (patch: Partial<Basics & typeof switches>) => ({
    op: "set",
    about: { ...basicsOf(now), ...switches, ...patch },
  });
  const empty = !now.line && now.lines.length === 0;
  // Handed first: the basics, then their profile's lines. The rest (their notes, where no profile holds them) reach
  // a task they bear on.
  const first = now.lines.filter((l) => l.first);
  const later = now.lines.filter((l) => !l.first);
  const row = (l: AboutYou["lines"][number]) => (
    <li className="about-line" key={l.notes.join(",") || l.text}>
      <span className="about-line-text">{l.text}</span>
      <span className="about-line-meta">{day(l.at)}</span>
      {canWrite && (
        <button
          type="button"
          className="about-forget"
          aria-label={`Forget: ${l.text}`}
          title="Forget this line"
          disabled={busy !== null}
          onClick={() =>
            void change(l.text, { op: "forget", notes: l.notes }, "Forgotten.")
          }
        >
          <Icon name="close" size={14} />
        </button>
      )}
    </li>
  );

  return (
    <div className="about-page">
      <header className="about-head">
        <h2>About you</h2>
        <p className="muted">
          What your agents should know about you. It's handed to them first, at
          the start of every session, whatever the task. Only you see this page:
          your org's admins don't.
        </p>
      </header>

      <section className="about-card about-switch-card">
        <Switch
          id="about-at-start"
          label="Add to the start of every session"
          hint={
            a.at_start
              ? "Your agents read everything below before your first message."
              : "Off: your agents start without it. Your notes still reach a task they bear on."
          }
          on={a.at_start}
          disabled={!canWrite || busy !== null}
          onChange={(v) =>
            void change(
              "at_start",
              set({ at_start: v }),
              v
                ? "Added to every session's start."
                : "No longer added at the start.",
            )
          }
        />
      </section>

      <section className="about-card">
        <h3>The basics</h3>
        <p className="muted small">You write these. Leave any empty.</p>
        <form
          className="about-basics"
          onSubmit={(e) => {
            e.preventDefault();
            void change("basics", set(basics), "Saved.");
          }}
        >
          <Field
            id="about-name"
            label="Full name"
            value={basics.name}
            placeholder="Alex Morgan"
            disabled={!canWrite}
            onChange={(name) => setBasics({ ...basics, name })}
          />
          <Field
            id="about-call-me"
            label="What should your agents call you?"
            value={basics.call_me}
            placeholder="Alex"
            disabled={!canWrite}
            onChange={(call_me) => setBasics({ ...basics, call_me })}
          />
          <Field
            id="about-work"
            label="What best describes your work?"
            value={basics.work}
            placeholder="Support lead for enterprise accounts"
            disabled={!canWrite}
            onChange={(work) => setBasics({ ...basics, work })}
          />
          {canWrite && (
            <div className="about-actions">
              <button
                type="submit"
                className="btn btn-primary"
                disabled={!edited || busy !== null}
              >
                {busy === "basics" ? "Saving…" : "Save"}
              </button>
              {edited && (
                <button
                  type="button"
                  className="btn"
                  disabled={busy !== null}
                  onClick={() => setBasics(basicsOf(now))}
                >
                  Cancel
                </button>
              )}
            </div>
          )}
        </form>
      </section>

      <section className="about-card">
        <div className="about-read-head">
          <h3>What your agents read</h3>
          {!a.at_start && (
            <span className="about-tag">Not added at the start</span>
          )}
        </div>
        <p className="muted small">
          What's handed to your agents, in this order. Add an instruction, or
          forget a line you no longer want them to follow.
        </p>
        <div className={`about-read${a.at_start ? "" : " about-read-off"}`}>
          {empty ? (
            <p className="about-empty muted">
              Nothing yet. Write the basics above, or add an instruction below.
            </p>
          ) : (
            <>
              {(now.line || first.length > 0) && (
                <>
                  <div className="about-group">
                    {a.at_start
                      ? "Handed first, at every session's start"
                      : "Handed first at a session's start, when that's on"}
                  </div>
                  <ul className="about-lines about-lines-first">
                    {now.line && (
                      <li className="about-line about-line-basics">
                        <span className="about-line-text">{now.line}</span>
                        <span className="about-line-meta">From the basics</span>
                      </li>
                    )}
                    {first.map(row)}
                  </ul>
                </>
              )}
              {later.length > 0 && (
                <>
                  <div className="about-group">
                    Handed when a task they bear on comes up
                  </div>
                  <ul className="about-lines">{later.map(row)}</ul>
                </>
              )}
            </>
          )}
          {canWrite && (
            <form
              className="about-add"
              onSubmit={(e) => {
                e.preventDefault();
                if (line.trim())
                  void change(
                    "line",
                    { op: "add", text: line.trim() },
                    "Added.",
                  );
              }}
            >
              <label htmlFor="about-line" className="sr-only">
                Add an instruction
              </label>
              <input
                id="about-line"
                className="about-input"
                value={line}
                maxLength={LINE_CHARS}
                placeholder="Add an instruction, e.g. Lead with the result, then the detail."
                onChange={(e) => setLine(e.target.value)}
              />
              <button
                type="submit"
                className="btn"
                disabled={!line.trim() || busy !== null}
              >
                <Icon name="plus" size={14} />{" "}
                {busy === "line" ? "Adding…" : "Add"}
              </button>
            </form>
          )}
        </div>
      </section>

      <section className="about-card">
        <h3>How it's updated</h3>
        <ul className="about-how muted small">
          <li>You write the basics and add instructions here.</li>
          <li>
            What you ask your agents to remember about how you work joins it as
            a line.
          </li>
          <li>
            Instructions you add here are handed when a task they bear on comes
            up, or first once they're in your profile.
          </li>
          <li>
            {now.learning_allowed
              ? "Where learning is on, the memory folds your notes into a short profile of how you work. Its lines are handed first."
              : "Your org hasn't turned on learning from sessions, so only what you write and ask to remember is here."}
          </li>
          <li>
            What's handed at a session's start shows in that session's
            transcript, which your org's admins can read where your org keeps
            activity.
          </li>
        </ul>
        <Switch
          id="about-learn"
          label="Learn from my sessions"
          hint={
            !now.learning_allowed
              ? "Your org's admins haven't turned this on."
              : a.learn
                ? "On: the memory keeps your profile up to date from your sessions."
                : "Off: only what you write and ask to remember is kept."
          }
          on={a.learn && now.learning_allowed}
          disabled={!canWrite || busy !== null || !now.learning_allowed}
          onChange={(v) =>
            void change(
              "learn",
              set({ learn: v }),
              v
                ? "Learning from your sessions."
                : "No longer learning from your sessions.",
            )
          }
        />
      </section>

      {canWrite && (
        <section className="about-card about-reset">
          <div>
            <h3>Reset</h3>
            <p className="muted small">
              Forget the basics and every line. Your switches stay as they are.
            </p>
          </div>
          <button
            type="button"
            className="btn about-danger"
            disabled={busy !== null || empty}
            onClick={() => setResetting(true)}
          >
            Reset
          </button>
        </section>
      )}

      <div className="about-status" role="status" aria-live="polite">
        {said && (
          <span className={said.ok ? "about-ok" : "about-err"}>
            {said.text}
          </span>
        )}
      </div>

      {resetting && (
        <Modal
          title="Reset About you?"
          onClose={() => setResetting(false)}
          footer={
            <>
              <button
                type="button"
                className="btn"
                onClick={() => setResetting(false)}
              >
                Cancel
              </button>
              <button
                type="button"
                className="btn about-danger-solid"
                disabled={busy !== null}
                onClick={() => {
                  setResetting(false);
                  void change("reset", { op: "reset" }, "Reset.");
                }}
              >
                Reset
              </button>
            </>
          }
        >
          <p>
            Your basics and every line are forgotten, and your agents start
            without them. This can't be undone.
          </p>
        </Modal>
      )}
    </div>
  );
}

function Field({
  id,
  label,
  value,
  placeholder,
  disabled,
  onChange,
}: {
  id: string;
  label: string;
  value: string;
  placeholder: string;
  disabled: boolean;
  onChange: (v: string) => void;
}) {
  return (
    <div className="about-field">
      <label htmlFor={id}>{label}</label>
      <input
        id={id}
        className="about-input"
        value={value}
        maxLength={FIELD_CHARS}
        placeholder={placeholder}
        disabled={disabled}
        onChange={(e) => onChange(e.target.value)}
      />
    </div>
  );
}

function Switch({
  id,
  label,
  hint,
  on,
  disabled,
  onChange,
}: {
  id: string;
  label: string;
  hint: string;
  on: boolean;
  disabled: boolean;
  onChange: (on: boolean) => void;
}) {
  return (
    <div className="about-switch">
      <div>
        <label htmlFor={id} className="about-switch-label">
          {label}
        </label>
        <p className="muted small" id={`${id}-hint`}>
          {hint}
        </p>
      </div>
      <button
        id={id}
        type="button"
        role="switch"
        aria-checked={on}
        aria-describedby={`${id}-hint`}
        className={`about-toggle${on ? " on" : ""}`}
        disabled={disabled}
        onClick={() => onChange(!on)}
      >
        <span className="about-knob" />
      </button>
    </div>
  );
}
