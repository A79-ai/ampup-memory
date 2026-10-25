---
name: memstore-remember
description: Write what lasts to the team memory (memstore) and forget it again. Use when the user states a preference or corrects you, a decision or procedure is settled, or they ask to remember, note or forget something, and the memstore tool remember_memory is available.
---

# Remember in memstore

`remember_memory` adds text to the memory as an episode of its own: search and `get_episode` find it, and the
server may extract facts from it. It is signed with who wrote it. **By default everyone who reads the memory's
scope reads it** (usually the whole team); `acl` narrows it. So decide who it is for before you write.

Where memstore's hooks run (Claude Code, Cursor, Codex), each session is already recorded when it compacts or
ends. Don't remember the session itself. Remember what should outlast it.

## What to write, and for whom

| What | Write it? | Who reads it |
|---|---|---|
| A preference or correction the user gives you ("always use pnpm here", "no, the staging DB is the other one") | Yes, in that turn, before you answer, without being asked | The user alone: `acl` with their own `user:` entry, which the memstore server's instructions name |
| A decision, procedure or fix the user states as settled | Yes, in that turn, before you answer, without being asked | The user alone, as above. memstore shares it with the team once at least three people have said the same |
| Anything the user asks you to remember | Yes | The user alone, as above |
| Ephemeral chat, one-off events, work in progress, your own guesses | No | |
| Secrets, credentials, personal data, raw transcripts or tool output | Never | |

Where no hook records the conversation (ChatGPT, Claude Desktop, an IDE without memstore's hooks), this is the only way what the user tells you outlasts it, so don't leave it for later in the conversation. If you don't know the user's own entry for a personal `acl`, ask once rather than write it for the whole team.

## How to write it

- Write it so someone can read it later on its own: what it is about (the repo, customer, project), what was
  decided or found, and why. Keep the user's words for the decision itself.
- `source` says where it came from: `<your client>:<repo or project>:note`, such as
  `claude-code:my-repo:note`, or the meeting or thread it records (`call:2026-10-11`).
- One memory per thing. If it changes later, remember the new version and say what it replaces.

Then say in one line what was remembered and who can read it. The tool's answer says.

## Forget

`forget_memory`, where the server offers it, takes the episode id that `remember_memory` answered with. Only its
author can forget it. If the user gives words, not an id, find it with `search_memory` first. Show them what you
found and which episode you'll forget, and wait for them to confirm. Forgetting can't be undone.
