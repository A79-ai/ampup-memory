---
name: ampup-memory-remember
description: Write what lasts to the team memory (AmpUp Memory) and forget it again. Use in the same turn, before you answer, whenever the user states a preference, corrects you (even in passing), picks between options you offered, or settles a decision or procedure, or asks to remember, note or forget something, and the AmpUp Memory tool remember_memory is available. Where no AmpUp Memory hooks run (claude.ai, ChatGPT, Claude Desktop, cloud agents) this call is the only way any of it outlasts the conversation.
---

# Remember in AmpUp Memory

`remember_memory` adds text to the memory as an episode of its own, signed with who wrote it. **By default it is
the user's alone** (`for` "me"): `start_session` hands it back to them in later conversations, and AmpUp Memory shares
it with the whole team once at least three people have said the same. `for` "team" is for a document or note
that isn't anyone's feedback, which everyone who reads the memory then reads. `for` "team_rule" is for a rule an org
admin sets for everyone: AmpUp Memory hands it to each person's sessions it bears on.

Where AmpUp Memory's hooks run (Claude Code, Cursor, Codex), each session is already recorded when it compacts or
ends. Don't remember the session itself. Remember what should outlast it.

## What to write, and for whom

| What | Write it? | Who reads it |
|---|---|---|
| A preference or correction the user gives you ("always use pnpm here", "no, the staging DB is the other one") | Yes, in that turn, before you answer, without being asked | The user alone (leave `for` out) |
| A decision, procedure or fix the user states as settled | Yes, in that turn, before you answer, without being asked | The user alone. AmpUp Memory shares it with the team once at least three people have said the same |
| Anything the user asks you to remember | Yes | The user alone |
| A document or reference note that isn't anyone's feedback (a runbook, a spec the user asks to file) | When asked | The team: `for` "team" |
| A rule the user asks you to set for the whole team ("make this a rule for everyone") | Only when asked | Everyone, in the sessions it bears on: `for` "team_rule", one short rule a call. Only an org admin may; if it is refused, say so and offer to keep it for them alone |
| Ephemeral chat, one-off events, work in progress, your own guesses | No | |
| Secrets, credentials, personal data, raw transcripts or tool output | Never | |

Where no hook records the conversation (ChatGPT, Claude Desktop, Grok Bot, an IDE without AmpUp Memory's hooks), this is the only way what the user tells you outlasts it, so don't leave it for later in the conversation. The server knows who signed in, so you never name the user.

## How to write it

- Write it so someone can read it later on its own: what it is about (the repo, customer, project), what was
  decided or found, and why. Keep the user's words for the decision itself.
- `source` says where it came from: `<your client>:<repo or project>:note`, such as
  `claude-code:my-repo:note`, or the meeting or thread it records (`call:2026-10-11`).
- One memory per thing. If it changes later, remember the new version and say what it replaces.

Then say in one line that it was remembered, what it is about in general words, and who can read it (the tool's answer
says). Don't repeat the text: where the conversation is recorded, a copy in it would outlive a forget of the note.

## Forget

When the user asks you to forget, delete or stop remembering something, call `forget_memory` in that turn, where the
server offers it: saying you'll forget it removes nothing. A turn of phrase ("forget it, let's move on", "I forgot my
keys") is no such request.

It takes the episode id that `remember_memory` answered with, and only its author can forget it. If the user gives
words, not an id, call it with `matching` (those words): it forgets nothing and lists, with ids, what they wrote that
holds them, and what may say the same in other words. Pick out every one that says what they want gone, and leave the
rest. Tell them what you found (each one's id and what it is about in general words) and which you'll forget, and wait
for them to confirm, even when they asked you to forget it. When a note says other things too, forget only the
sentence. Forgetting can't be undone.

Where the conversation is recorded, it would keep a copy of what they forget: don't quote what you found or repeat
their words, and don't search for them afterwards to check. Say what the tool's answer says may remain.
