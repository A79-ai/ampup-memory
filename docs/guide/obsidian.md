# Exporting to Obsidian

`ampup-memory export obsidian <DIR>` writes what the memory holds into `DIR` as an [Obsidian](https://obsidian.md)
vault: a note per entity with its facts, a note per source episode those facts came from, and `[[links]]` between
them, so Obsidian's graph view shows the entities and what connects them. `ampup-memory-client export obsidian`
is the same command.

```bash
ampup-memory export obsidian ~/Documents/Memory
```

## Which memory, read as whom

It reads the memory the hooks and the CLI use, as you: `AMPUP_MEMORY_URL` (with `AMPUP_MEMORY_TOKEN`, an API key, and
`AMPUP_MEMORY_ORG` / `AMPUP_MEMORY_TEAM` where set), else the context `join` saved and its sign-in, else the local
server (`serve --local`, or personal mode's port). A note holds only what that caller may read: export the same
team's memory as two people and each vault holds what each of them may read.

It reads through `POST /facts/list` and `POST /browse`, so a server must answer those routes to the caller. A
personal server's keyed port answers only the memory routes the SDKs call, not these: export from its local port.

## What it writes

| Path | What it holds |
|---|---|
| `Entities/<type>/<name>.md` | One entity (`Entities/<name>.md` for an untyped one): its facts that hold now, then those that ended (`## Earlier`). |
| `Notes/<first words>.md` | One remembered note, with its text. |
| `Sources/<day> <title> <id>.md` | One episode a fact cites (a conversation, a document, a note), with its text. |
| `AmpUp Memory.md` | An index: every entity, by type. |

Each fact is a line: its attribute, its value, since when it holds, and a link to each episode it came from (with the
quote it rests on, where extraction kept one). A value that names another exported entity, by its id or its name,
links to that entity's note.

Each note starts with YAML frontmatter:

```yaml
---
type: "person"
aliases:
  - "Ann"
updated: 2026-11-30
id: "person:ann"
ampup-memory: "entity person:ann"
---
```

- `type` is the entity's type (`entity` for an untyped one, `note`, `source`, `index`); `aliases` are its other
  names, so `[[Ann]]` in a note of your own resolves to it; `updated` is when its newest fact took effect.
- `ampup-memory` marks the note as the export's, naming what it holds.

Links in what a source says (`[[...]]` written wherever it came from) are kept as plain brackets: they name notes
of that other place, not of this vault.

## Running it again

Export into the same folder to bring it up to date. The export finds its own notes by the `ampup-memory` marker,
wherever they are in the folder:

- it rewrites them in place, and only those whose content changed (a second run with nothing new touches no file);
- it removes those whose entity or episode the memory no longer has, or you may no longer read (a forgotten note,
  a deleted source), and the folders that leaves empty. It asks for each by its id first: one the memory still has
  but didn't list, as it changed while it was read, stays as it was and is said at the end. If the server can't
  answer, the export stops and removes nothing more;
- it never changes or removes a note without the marker. Your own notes can sit beside the export's and link to
  them; a name one of your notes holds already is never taken (the export's note gets the entity's key added).

An exported note is rewritten whenever what it holds changes: write your own thoughts in notes of your own. Taking
the marker out of an exported note makes it yours: the export leaves it alone and writes that entity anew elsewhere.

One folder holds one memory's export. Exporting another server, org or scope into the same folder removes the first
one's notes (they are notes of the export's the memory read now doesn't hold), as would an export that reads nothing.
Give each memory a folder of its own.

## Bringing it into another memory

The vault is a folder of Markdown notes, so an import that reads a folder of notes reads it back into another
memory: each note becomes an episode, and the facts are learned from them again with the model that memory runs.
What comes back is what the notes say, typed by that memory's schema, not the same facts with the same ids. An
entity's note and the source notes it cites say much the same, so a fact can be learned from both; and the model may
read a fact differently than the first memory did (whose it is, which entity it belongs to).
