---
name: ampup-memory-advice
description: Run each conversation as an AmpUp Memory session so the team memory can advise on the task, keep what the user said, and learn whether its advice helped. Use on every turn whenever the AmpUp Memory tools start_session, get_advice, remember_memory or end_session are available, and above all where no AmpUp Memory hooks run (claude.ai, ChatGPT, Claude Desktop, cloud agents) - there, nothing reaches the memory unless you call these tools yourself. Use at the start of every conversation, every time the user asks for something new, after each step, when you need help, before you say a task is done, whenever the user states a preference, corrects you or settles a decision, and when the conversation ends.
---

# AmpUp Memory advice, over a session

AmpUp Memory learns advice from how past sessions went: for a kind of task, the steps that got the right outcome
and the pitfalls of the ones that didn't. A session is how it learns whether its advice works. You open one at
the start, ask for advice as tasks come up, and end it with what happened. The server then judges, for each
piece of advice it gave, whether you applied it and whether it helped.

## Is a session already open?

Look in your context for a line starting `AmpUp Memory session:` (`memstore session:` from a client older than
the rename). If it is there, the AmpUp Memory hooks opened the session and will end it. Use the `session_id` it
gives, skip step 1, and leave step 4 to the hooks.

If it isn't there, no hook runs here (claude.ai, ChatGPT, Claude Desktop, a cloud agent). Nothing reaches the
memory except the calls you make: no hook asks for advice at the first prompt, none records what the user said,
and none ends the session. You make every call below yourself, and the checklist that follows says when.

## Every turn, without hooks

Before you send each answer, run through this. Each check costs one call, and a call that finds nothing is cheap.
Skipping one loses that turn for good.

1. **No session yet?** Call `start_session` (step 1) before anything else.
2. **Did the user state a preference, correct you, or settle a decision or a procedure in this message?** Call
   `remember_memory` now, before you answer (the `ampup-memory-remember` skill says what to write). This includes
   small corrections ("no, use the other table") and choices the user makes between options you offered. Don't
   save it for later in the conversation: without hooks there is no later.
3. **Is this a new task, or a different kind of task from the last one?** Call `get_advice` with `moment`
   `start` once you've oriented, before you write, edit or answer.
4. **Did you finish a step this turn and are you moving to the next?** Call `get_advice` with `moment` `next`.
5. **Are you about to choose between approaches, or change something shared or hard to undo?** `moment` `fork`.
6. **Did the same error come back, or are you unsure?** `moment` `stuck`.
7. **Is this the answer that finishes the task?** Call `get_advice` with `moment` `done` before you send it.
   If something slowed you down that the next agent at this task would hit again (a broken script, a stale doc, a
   gotcha in the code or a setting), end your answer with one line per problem, at most two: what happened and
   where. Skip it when nothing did. Don't fix it now.
8. **Is the conversation over?** Call `end_session` (step 4).

A turn in a task-oriented conversation usually makes at least one of these calls. If you have answered several
turns in a row without one, you have most likely missed a step boundary or something the user settled. Go back
and make that call.

## The calls

1. **Start.** Before your first answer, call `start_session` with `context`: what the user asked, with
   anything that came with it (policy, constraints, the record they named). Pass `harness` if you know your
   client (`claude-ai`, `chatgpt`, `codex`, `cursor`, `copilot`, `grok`). Keep the `session_id` it returns for the whole conversation.
2. **Follow the advice.** If it returns advice, follow its steps and avoid its pitfalls, unless the data or the
   user says otherwise. When you deviate, say why in your answer. If it returns none, carry on as usual. Its
   `Skill:` line names the skill it served: learned from past runs (how many, right and wrong) or compiled from
   the org's documents. Its evidence line says how often it has helped before. Advice with no evidence yet is a
   candidate, so check its steps against the data before relying on them. The AmpUp Memory `skills` tool, where it
   is offered, lists every skill the memory has learned.
3. **Ask whenever it would help, and at each step boundary.** Call `get_advice` with the `session_id`, the
   task as `question`, a few lines of `conversation_so_far`, and the `moment`:
   - `start` (the default): before substantive work. Orient first (find the files, read what's there), then
     ask before you write, edit or answer. Ask again with `start` when the user moves to a different kind of
     task.
   - `next`: a step is finished (the file is written, the test passes, the question answered) and you are moving
     to the next. Pass the next step as `question`. A finished step is the cheapest time to learn what the
     steps ahead usually trip on. If the next step is a different kind of task, it routes it afresh.
   - `fork`: choosing between approaches, or about to change something shared or hard to undo.
   - `stuck`: you need help: the same error came back, the approach isn't converging, or you are unsure.
   - `done`: about to declare the task finished. Save the result first (write the file, commit). If something
     slowed you down that the next agent at this task would hit again (a broken script, a stale doc, a gotcha in
     the code or a setting), end your answer with one line per problem, at most two: what happened and where.
     Skip it when nothing did. Don't fix it now: the memory learns the pitfall from your answer.

   A later moment re-reads the advice the session was given with no model call, so asking often is cheap. If it has nothing, carry on.
4. **End.** When the conversation is over (the user is done, or the task is finished or abandoned), call
   `end_session` with the `session_id` and:
   - `transcript`: a condensed account of what was asked and what you did, including the tool calls that
     mattered, which advice steps you followed or skipped, and why. Leave out secrets and credentials.
   - `outcome`: how it turned out, in a sentence.
   - `reward` (-1 to 1) and `reason`: only when the user confirmed the result was right or wrong. Never
     guess one.

If you never end the session, the server ends it after a while from the last `conversation_so_far` you sent.
An explicit end gives the judge a better transcript.

## Notes

- Don't tell the user about the session mechanics unless they ask. Just do the work.
- The same `session_id` is good for the whole conversation. Never reuse one across conversations.
- If a session call fails, carry on without it. AmpUp Memory is never a reason to stop helping.
