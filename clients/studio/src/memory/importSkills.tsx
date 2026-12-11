import { useEffect, useRef, useState } from "react";
import { call } from "./api";
import { Modal } from "./modal";
import type { Selection } from "./types";
import { transport } from "../transport";
import { Icon } from "./ui";

// Import skills (Skills' "Import skills", anyone who reads the memory): SKILL.md files uploaded here, or sent from a project with
// `ampup-memory-client skills push`, become skills read by the importer alone, or everyone in the memory where they
// say so (memstore's `/skills/review` `import`, its `share`). Each is named by
// its frontmatter's `name`, else its folder (`<name>/SKILL.md`); the same words as the version there change nothing.

/** What an import did with each file. */
type Done = { path: string; name: string; key: string };
/** A skill of the same name the memory has already as another kind (a connected repository's, or compiled). */
type There = { key: string; origin: string; name: string; repo?: string | null; path?: string | null };
/** A file refused: why, and, for one the memory has already, the skill there (`duplicate_of`). */
type Refused = { path: string; why: string; name?: string; duplicate_of?: There[] };
type Imported = {
  imported: Done[];
  updated: Done[];
  unchanged: Done[];
  refused: Refused[];
  /** Imported as copies anyway (`duplicates: "import"`), beside the skill there. */
  duplicates?: { path: string; name: string; duplicate_of: There[] }[];
};

/** Largest SKILL.md the memory takes, and most files one import sends (memstore's `MAX_IMPORT_BYTES`, `MAX_IMPORT`). */
const MAX_BYTES = 256 * 1024;
const PER_IMPORT = 50;
/** Most bytes of skills one request sends: the memory reads at most 1 MB a request. */
const REQUEST_BYTES = 700 * 1024;

/** Who reads a skill imported (memstore's `share`): the importer alone unless they share it with the org. */
type Share = "me" | "org";

/** A file picked: where it was (its folder kept, so `<name>/SKILL.md` names it) and its text. */
type Picked = { path: string; body: string; size: number };

/** Whether a picked file is a skill: a folder's SKILL.md files, or any Markdown file picked on its own. */
const isSkill = (f: File, fromFolder: boolean) =>
  fromFolder ? /(^|\/)SKILL\.md$/i.test(f.webkitRelativePath || f.name) : /\.md$/i.test(f.name);

/** `skills` imported, a request at a time: what became of each. A skill the memory has already as another kind is
 * refused, naming that one, unless `copies` asks for a copy anyway. */
async function importAll(sel: Selection, skills: Picked[], share: Share, copies = false): Promise<Imported> {
  const out: Imported = { imported: [], updated: [], unchanged: [], refused: [], duplicates: [] };
  let batch: Picked[] = [];
  let bytes = 0;
  const send = async () => {
    if (!batch.length) return;
    const r = await call<Imported>(sel, "skills", {
      op: "import",
      skills: batch.map(({ path, body }) => ({ path, body })),
      duplicates: copies ? "import" : "skip",
      share,
    });
    out.imported.push(...r.imported);
    out.updated.push(...r.updated);
    out.unchanged.push(...r.unchanged);
    out.refused.push(...r.refused);
    out.duplicates!.push(...(r.duplicates ?? []));
    batch = [];
    bytes = 0;
  };
  for (const s of skills) {
    if (batch.length && (batch.length === PER_IMPORT || bytes + s.size > REQUEST_BYTES)) await send();
    batch.push(s);
    bytes += s.size;
  }
  await send();
  return out;
}

/** A command or prompt to copy: shown as it is, copied whole. */
function Copyable({ text, rows }: { text: string; rows?: number }) {
  const [done, setDone] = useState(false);
  return (
    <div className="is-copy">
      <pre className={`is-copy-text ${rows ? "is-tall" : ""}`}>{text}</pre>
      <button
        type="button"
        className="rs-icon-btn is-copy-btn"
        aria-label="Copy"
        title="Copy"
        onClick={() =>
          navigator.clipboard?.writeText(text).then(() => {
            setDone(true);
            setTimeout(() => setDone(false), 1200);
          })
        }
      >
        <Icon name={done ? "check" : "copy"} size={14} />
      </button>
    </div>
  );
}

/** A part of the CLI tab that opens and closes. */
function Fold({
  title,
  open = false,
  children,
}: {
  title: string;
  open?: boolean;
  children: React.ReactNode;
}) {
  return (
    <details className="is-fold" open={open}>
      <summary>
        {title}
        <Icon name="down" size={14} />
      </summary>
      <div className="is-fold-body">{children}</div>
    </details>
  );
}

/** Upload: SKILL.md files, or a folder of them, picked or dropped; then imported at once. */
function Upload({ sel, onImported }: { sel: Selection; onImported: () => void }) {
  const [picked, setPicked] = useState<Picked[]>([]);
  const [skipped, setSkipped] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [done, setDone] = useState<Imported | null>(null);
  // The files refused as skills the memory has already, kept to import as copies on request.
  const [dups, setDups] = useState<Picked[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [over, setOver] = useState(false);
  const [share, setShare] = useState<Share>("me");
  const files = useRef<HTMLInputElement | null>(null);
  const folder = useRef<HTMLInputElement | null>(null);

  const take = async (list: File[], fromFolder: boolean) => {
    setDone(null);
    setError(null);
    const out: Picked[] = [];
    const left: string[] = [];
    for (const f of list) {
      const path = f.webkitRelativePath || f.name;
      if (!isSkill(f, fromFolder)) continue;
      if (f.size > MAX_BYTES) {
        left.push(`${path}: over ${MAX_BYTES / 1024} KB`);
        continue;
      }
      out.push({ path, body: await f.text(), size: f.size });
    }
    if (!out.length && !left.length)
      left.push(fromFolder ? "No SKILL.md files in that folder." : "Pick Markdown files (.md).");
    setPicked((was) => {
      const by = new Map(was.map((p) => [p.path, p]));
      for (const p of out) by.set(p.path, p);
      return [...by.values()].sort((a, b) => a.path.localeCompare(b.path));
    });
    setSkipped(left);
  };

  const run = () => {
    setBusy(true);
    setError(null);
    importAll(sel, picked, share)
      .then((r) => {
        const already = new Set(r.refused.filter((x) => x.duplicate_of?.length).map((x) => x.path));
        setDups(picked.filter((p) => already.has(p.path)));
        setDone(r);
        setPicked([]);
        if (r.imported.length || r.updated.length) onImported();
      })
      .catch((e: Error) => setError(e.message))
      .finally(() => setBusy(false));
  };
  // "Import a copy anyway": the duplicates alone, as copies beside the skill there.
  const copies = () => {
    setBusy(true);
    setError(null);
    importAll(sel, dups, share, true)
      .then((r) => {
        setDone((was) =>
          was
            ? {
                imported: [...was.imported, ...r.imported],
                updated: [...was.updated, ...r.updated],
                unchanged: [...was.unchanged, ...r.unchanged],
                refused: [...was.refused.filter((x) => !x.duplicate_of?.length), ...r.refused],
                duplicates: [...(was.duplicates ?? []), ...(r.duplicates ?? [])],
              }
            : r,
        );
        setDups([]);
        if (r.imported.length || r.updated.length) onImported();
      })
      .catch((e: Error) => setError(e.message))
      .finally(() => setBusy(false));
  };

  return (
    <div className="is-pane">
      <p className="muted">
        Add SKILL.md files, or a folder of them (such as <code>.claude/skills</code>): each becomes a skill, named by
        its frontmatter's <code>name</code>, else its folder. Importing one again with changes adds a new version;
        importing it again for other readers changes who reads every version of it.
      </p>
      <label className="is-share">
        <span>Who reads them</span>
        <select value={share} onChange={(e) => setShare(e.target.value as Share)} disabled={busy}>
          <option value="me">Only me: my agents load them, nobody else's</option>
          <option value="org">Everyone in this memory: every person's agents load them</option>
        </select>
      </label>
      <div
        className={`is-drop ${over ? "is-over" : ""}`}
        onDragOver={(e) => {
          e.preventDefault();
          setOver(true);
        }}
        onDragLeave={() => setOver(false)}
        onDrop={(e) => {
          e.preventDefault();
          setOver(false);
          void take([...e.dataTransfer.files], false);
        }}
      >
        <Icon name="upload" size={20} />
        <span>Drop SKILL.md files here, or</span>
        <span className="is-drop-btns">
          <button type="button" className="btn" onClick={() => files.current?.click()}>
            Choose files
          </button>
          <button type="button" className="btn" onClick={() => folder.current?.click()}>
            Choose a folder
          </button>
        </span>
        <input
          ref={files}
          type="file"
          accept=".md,text/markdown"
          multiple
          style={{ display: "none" }}
          onChange={(e) => {
            void take([...(e.target.files ?? [])], false);
            e.target.value = "";
          }}
        />
        <input
          ref={(el) => {
            folder.current = el;
            el?.setAttribute("webkitdirectory", "");
          }}
          type="file"
          multiple
          style={{ display: "none" }}
          onChange={(e) => {
            void take([...(e.target.files ?? [])], true);
            e.target.value = "";
          }}
        />
      </div>
      {skipped.length > 0 && (
        <ul className="is-notes muted">
          {skipped.map((s) => (
            <li key={s}>{s}</li>
          ))}
        </ul>
      )}
      {picked.length > 0 && (
        <ul className="is-files">
          {picked.map((p) => (
            <li key={p.path}>
              <Icon name="doc" size={13} />
              <code>{p.path}</code>
              <span className="muted rs-small">{(p.size / 1024).toFixed(1)} KB</span>
              <button
                type="button"
                className="rs-icon-btn"
                aria-label={`Remove ${p.path}`}
                onClick={() => setPicked((was) => was.filter((x) => x.path !== p.path))}
              >
                <Icon name="close" size={12} />
              </button>
            </li>
          ))}
        </ul>
      )}
      {error && <p className="rs-error">{error}</p>}
      {done && <Result r={done} />}
      {done && dups.length > 0 && <Already r={done} busy={busy} onCopies={copies} />}
      <div className="is-actions">
        <button
          type="button"
          className="btn btn-primary"
          disabled={!picked.length || busy}
          onClick={run}
        >
          {busy
            ? "Importing…"
            : `Import ${picked.length || ""} ${picked.length === 1 ? "skill" : "skills"}`.replace("  ", " ")}
        </button>
      </div>
    </div>
  );
}

/** What an import did, a line a skill. */
function Result({ r }: { r: Imported }) {
  const lines: [string, string, string][] = [
    ...r.imported.map((d): [string, string, string] => ["Imported", d.name, d.path]),
    ...r.updated.map((d): [string, string, string] => ["New version", d.name, d.path]),
    ...r.unchanged.map((d): [string, string, string] => ["Unchanged", d.name, d.path]),
    ...r.refused
      .filter((d) => !d.duplicate_of?.length)
      .map((d): [string, string, string] => ["Refused", d.path, d.why]),
    ...(r.duplicates ?? []).map((d): [string, string, string] => [
      "Copy",
      d.name,
      `beside ${d.duplicate_of.map(where).join(", ")}`,
    ]),
  ];
  const already = r.refused.filter((d) => d.duplicate_of?.length).length;
  return (
    <div className="is-result" role="status">
      <strong>
        {r.imported.length} imported · {r.updated.length} updated · {r.unchanged.length} unchanged
        {already > 0 && ` · ${already} already in this memory`}
        {r.refused.length - already > 0 && ` · ${r.refused.length - already} refused`}
      </strong>
      <ul>
        {lines.map(([what, name, more], i) => (
          <li key={i} className={what === "Refused" ? "is-refused" : undefined}>
            <span className="is-what">{what}</span> <code>{name}</code>{" "}
            <span className="muted rs-small">{more}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

/** Where a skill of the same name is already: a repository's file, or a compiled skill. */
const where = (t: There) => (t.repo && t.path ? `${t.repo} · ${t.path}` : `compiled skill ${t.name}`);

/** The files refused as skills the memory has already: each with the one there to use instead, and a way to import
 * them as copies anyway (two skills of one name, each graded and revised alone). */
function Already({ r, busy, onCopies }: { r: Imported; busy: boolean; onCopies: () => void }) {
  const dups = r.refused.filter((d) => d.duplicate_of?.length);
  return (
    <div className="is-result is-already" role="status">
      <strong>
        {dups.length} {dups.length === 1 ? "skill is" : "skills are"} already in this memory
      </strong>
      <p className="muted rs-small">
        Use the one there: its sessions, votes and revisions are already that skill&apos;s. A copy would be a second
        skill of the same name, graded and revised on its own, and its uses counted on both.
      </p>
      <ul>
        {dups.map((d) => (
          <li key={d.path}>
            <code>{d.name ?? d.path}</code>{" "}
            {d.duplicate_of!.map((t) => (
              <a key={t.key} className="rs-small" href={`#/repo-skills/${encodeURIComponent(t.key)}`}>
                Use {where(t)}
              </a>
            ))}
          </li>
        ))}
      </ul>
      <div className="is-actions">
        <button type="button" className="btn" disabled={busy} onClick={onCopies}>
          {busy ? "Importing…" : `Import ${dups.length === 1 ? "a copy" : "copies"} anyway`}
        </button>
      </div>
    </div>
  );
}

/** CLI: how to send a project's skills from the command line, or have a coding agent do it. */
function Cli({ sel }: { sel: Selection }) {
  const [folder, setFolder] = useState(".claude/skills");
  const [connect, setConnect] = useState("ampup-memory-client join <server> --org <org>");
  // The host's own command, where it gives one (a console reads its memory's address first).
  useEffect(() => {
    let live = true;
    void Promise.resolve(transport().connectCommand?.(sel))
      .then((c) => live && c && setConnect(c))
      .catch(() => {});
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sel.org, sel.team]);
  const path = folder.trim() || ".claude/skills";
  const quoted = /^[\w./-]+$/.test(path) ? path : `'${path.replace(/'/g, `'\\''`)}'`;
  // A project's skills are the team's: everyone in the memory reads them.
  const push = `ampup-memory-client skills push ${quoted} --share org`;
  const prompt = [
    "Import this project's skills into our team memory (AmpUp Memory).",
    "",
    "1. Check that `ampup-memory-client` is installed (`ampup-memory-client --version`). If it isn't, install the AmpUp Memory plugin, which installs it: `/plugin marketplace add A79-ai/ampup-memory`, then `/plugin install ampup-memory@ampup-memory`.",
    `2. If it isn't connected to the memory yet, connect it: \`${connect}\`.`,
    `3. Find the folders holding SKILL.md files (${path}, or a plugin's skills/). Run \`${push} --dry-run\` and show me what it would import.`,
    `4. Then run \`${push}\` and tell me what was imported, updated, unchanged or refused (and why).`,
  ].join("\n");
  return (
    <div className="is-pane">
      <p className="muted">
        Choose what to import, then let your coding agent handle setup or run the command yourself. A skill someone
        else imported is updated by an admin.
      </p>
      <Fold title="First-time CLI setup">
        <p className="muted rs-small">
          <code>ampup-memory-client</code> comes with the AmpUp Memory plugin for Claude Code (
          <code>/plugin install ampup-memory@ampup-memory</code>). Connect it to this memory once:
        </p>
        <Copyable text={connect} />
      </Fold>
      <Fold title="Configure import command">
        <label className="is-field">
          <span className="muted rs-small">Folder with SKILL.md files (searched recursively), or one SKILL.md</span>
          <input
            className="field mono"
            value={folder}
            onChange={(e) => setFolder(e.target.value)}
            spellCheck={false}
          />
        </label>
        <p className="muted rs-small">
          Add <code>--dry-run</code> to list what it would import and send nothing.
        </p>
      </Fold>
      <div>
        <strong className="is-sub">Set up with your coding agent</strong>
        <p className="muted rs-small">Copy this prompt into Claude, Cursor, Copilot, or another coding agent.</p>
        <Copyable text={prompt} rows={6} />
      </div>
      <div>
        <p className="muted rs-small">Or run in your project directory:</p>
        <Copyable text={push} />
      </div>
      <Fold title="Updating later">
        <p className="muted rs-small">
          Run the same command again after you change a skill. A skill whose text is unchanged is left as it is; a
          changed one gets a new version, shown in its history, and is what agents load from then on.
        </p>
      </Fold>
    </div>
  );
}

/** The dialog: Upload or CLI. */
export function ImportSkills({
  sel,
  onClose,
  onImported,
}: {
  sel: Selection;
  onClose: () => void;
  /** Something new was imported: the list reads again. */
  onImported: () => void;
}) {
  const [tab, setTab] = useState<"upload" | "cli">("upload");
  return (
    <Modal title="Import skills" onClose={onClose}>
      <div className="is-tabs" role="tablist">
        {(["upload", "cli"] as const).map((t) => (
          <button
            key={t}
            type="button"
            role="tab"
            aria-selected={tab === t}
            className={tab === t ? "is-on" : ""}
            onClick={() => setTab(t)}
          >
            {t === "upload" ? "Upload" : "CLI"}
          </button>
        ))}
      </div>
      {tab === "upload" ? <Upload sel={sel} onImported={onImported} /> : <Cli sel={sel} />}
    </Modal>
  );
}
