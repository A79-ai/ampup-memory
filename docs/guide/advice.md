# Advice, sessions and procedures

This is the part of AmpUp Memory that improves with use. An agent asks for advice before a task; the memory
answers with what it learned from earlier runs of that kind of task, or with a procedure compiled from your
documents; how the run went teaches the next answer.

All of it needs a model. With no model configured, `get_advice` is not listed over MCP and `POST /advice` answers
503 ("advice is routed by a model: this server has none").

## Sessions

A session is one conversation, start to end.

| Step | MCP | HTTP |
|---|---|---|
| Open, and get advice for the opening context | `start_session {context, harness?}` | `POST /sessions` |
| Ask for advice for a task | `get_advice {session_id, question, conversation_so_far?, moment?}` | `POST /advice` with `session_id` |
| Close, with transcript and outcome | `end_session {session_id, transcript?, outcome?, reward?, reason?}` | `POST /sessions/end` |

- `moment` says where in the task the agent is. `start` (the default) routes the task to its note. `fork`,
  `stuck` and `done` re-read the note the session was already served (steps and pitfalls, pitfalls, or pitfalls
  and verification), with no model call: the person's own note and the team's answer both, when they were served
  together. `next` is sent by the Claude Code hooks when a step finishes.
- Each note is served once per session; asked again, the answer says it was given earlier.
- `get_advice` with no `session_id`, from a person, opens a session and returns its id.
- A session nobody ends is ended after `AMPUP_MEMORY_SESSION_IDLE_SECS` (1800) without a step, with the last
  conversation it was sent as its transcript.
- The opening context, transcript and conversation are the caller's own episodes, readable by them alone, with
  secret-looking words redacted. At most `AMPUP_MEMORY_SESSIONS_PER_DAY` (10,000) sessions a person a day; past sessions `index` sends have no
  daily most and never count toward it.

### Judging

How a session went is settled first, from what happened and what the person did, never from a model's reading: what
became of its pull requests, else the person's rating, else how they answered each request (their next message
accepted or corrected it, graded by the grading model, Claude Haiku 5.5 by default). That outcome (succeeded, failed
or unclear) is the session's reward, 1 or -1, when nobody else gave one, and it is kept in step as PRs land and
grades come in. Writing advice learns from each graded request on its own (one example per request the person
accepted or corrected), even when a PR result set the reward; a session with no graded request, or one a reviewer
graded, is one example as a whole.

Then a judge model reads the session's notes and transcript (fenced as data), is told that outcome and each of the
person's requests with its grade, and gives credit for it: per note, whether the agent applied it and whether it
helped, and per item whether it helped, was redundant (the agent would have done it anyway) or harmed.

Where nothing the person did settled the outcome, the judge decides it from the transcript (succeeded, failed, or
unclear only when the transcript shows nothing either way), kept as `judge_verdict` with `outcome_by: judge`. That
gives the session its reward, 1 or -1, with a reason starting `judged: `. It backs the notes the session was served,
as a reward someone gave does, and the advice writer sees it as the judge's decision; it counts toward retiring a
note only as the judge's other readings do (`AMPUP_MEMORY_ADVICE_RETIRE_JUDGED=on`). A PR result, rating or grade that comes later replaces it. The judge
still gives credit only against an outcome people settled: where it decided the outcome itself, or none was
decided, it says only what was applied and redundant. Each note keeps a tally (served, applied, helped, not helped),
counting each person's latest judged session only.

### The person's rating

The person whose session it was can rate it: in Claude Code or Codex, `+` or `-` typed alone as a prompt (the hooks
record it and keep it from the agent; see [coding agents](coding-agents.md)), or `/ampup-memory:good|bad [why]`.
The hooks send `POST /runs/reward {run_id: <session id>, reward: 1 or -1, reason?, by: "person"}`. With `by:
"person"` the reward is also the session's rating (`helpful` or `not_helpful`), and:

- learning reads it as the person's response, above the judge's reading and a reward the agent gave itself (only
  what became of the session's PRs and a reviewer's grade rank higher), with their words as the reason;
- the judge still reads the session, but never replaces its reward;
- it counts in each note's tally of outcomes people gave (`checked` in the advice trail).

A session open or ended a moment ago takes the rating at once (it is held with the session's row), and a newer one
replaces it. `by` is taken on the route alone: the `reward_run` MCP tool, whose arguments a model chooses, ignores it.

### Holdout arm

- `AMPUP_MEMORY_ADVICE_HOLDOUT` (0 to 1, default 0): that share of new sessions, drawn once at each session's
  start, is handed nothing memory holds. Comparing the two arms measures what memory does for a session. An org or
  team sets its own share with the `advice_holdout` setting (`set_settings {"settings": {"advice_holdout": 0.5}}`; 0
  unsets it), so one org can run a holdout without changing it for the others on the server. Never in an org of one
  person.
- What a holdout session is not handed: advice at any moment (the team's and the person's own, and the skills it
  names), the notes kept for the person and their team (preferences, decisions, standing rules, their About you),
  the hooks' recall, error leads, scripts, answers given for the person, and their recent sessions. Its advice is
  still routed, and the team's notes it would have been handed are recorded as withheld for comparison. What the
  agent asks for itself still answers: `search_memory` (without the team's notes, as before), `get_episode` and
  `remember_memory`. Both arms are judged and learned from the same way.
- While a holdout runs (in an org of more than one person), a hook's recall that names no session hands nothing in
  either arm, since its arm isn't known yet. The hook clients name it: a session's start asks for what the memory
  holds about the repository once its session is open, and a prompt's recall waits for its session to open. A start
  that can't open its session in time recalls nothing rather than ask unnamed. What a recall finds is that session's
  alone: no client keeps it on the machine for the next session's start, which may be in the other arm.
- Each session drawn while a holdout runs records `arm_version: 2` beside its `arm`, in both arms (shown by `/admin`
  `activity` and `conversation`). A session without it is from before the holdout withheld everything: then it
  withheld the team's material alone.
- `AMPUP_MEMORY_HANDOVER_HOLDOUT` (0 to 1, default 0), or the `handover_holdout` setting: that share of new sessions,
  drawn apart from the advice holdout, is handed none of its person's recent sessions at its start. Each session
  keeps its handover arm (`handover_arm`: `handover` or `holdout`) and what its start handed it (`handover`: the
  sessions' ids and harnesses and the characters sent, or in the holdout those withheld), shown by `/admin` `activity`
  and `conversation`. What is kept is what the server sent: a hook client fitting it into its context's room may show
  fewer lines.

### Recurrence

A note is learned from what people had to tell an agent. If it works, they stop having to say it. Each learning
round reads the later messages (every request after the first) of the newest ended sessions a note was served in or
withheld from, and the decisions model says, lesson by lesson, whether the person had to tell the agent that lesson
again. The advice trail and lessons show the counts as `recurrence`: sessions and how many had a lesson said again,
on each side, per note and per item. `value` (withheld rate less served rate) appears once each side has
`AMPUP_MEMORY_ADVICE_PROOF_SESSIONS` sessions. A personal note withheld in the holdout is not recorded as withheld,
so personal notes have the served side only: an item said again in two sessions it was served in is one to rewrite.
A person's own sessions are read only on the extraction's route. Reported only: serving doesn't follow it.

- `AMPUP_MEMORY_ADVICE_RECUR_SESSIONS` (default 40, 0 turns it off): sessions checked per round, each once.
- `AMPUP_MEMORY_ADVICE_RECUR_MIN` (default 0.7): how sure the model must be that a lesson was said again.

### Ratified

Every note learning writes is served to everyone it is learned for; there is no trial arm and no gate. Whether a
team note is **ratified** is reported, never a condition of serving: `ratified` in `list_advice`, the advice trail,
`advice_usage` and `/lessons` (the Learned tab), and the evidence line an agent reads with the note. A team note is
ratified when an org admin ratified it (`/admin {"op": "ratify_advice", "org", "keys"}`; `ratify: false` withdraws
it, and a learn that writes the note again from other runs drops it), or when it is both:

- **backed**: outcomes or people's own responses (a rating, a next message, what became of a PR; a reward the
  recorder gave) back its situation's runs: a failure they showed against a success they showed, or successes they
  showed from two people, from at least the people bar's worth of people (`advice_learn_people`); and a step of the
  note rests on such runs. A model's reading (the judge's) backs nothing. A note that isn't carries `needs_backing`,
  saying why, until a learn finds it is;
- **past the evidence bar**: it helped more people than it didn't, counted by each person's latest judged session,
  up to the scope's evidence bar: the team's `advice_evidence` setting, else the org's, else
  `AMPUP_MEMORY_ADVICE_EVIDENCE` (default 3; 0 lets every note's evidence through).

Runs are not evidence; only judged sessions are.

## Runs and rewards

A run is one task an agent did, recorded by a harness, a CI job or a script.

```bash
curl -s localhost:8080/runs -d '{"task": "deploy billing", "trace": "ran ./deploy.sh billing", "outcome": "deployed"}'
# {"run_id": "…"}
curl -s localhost:8080/runs/reward -d '{"run_id": "…", "reward": 1, "reason": "deployed cleanly"}'
```

- `POST /runs {task, trace, used?, outcome?, advice?}`. `trace` is at most 20,000 characters and is the caller's
  own episode. `advice` is the situation key `get_advice` named, so a run says what it was served (several keys
  separated by `; `).
- `POST /runs/reward {run_id, reward: -1..1, reason?, by?}`. Only the recorder rewards its own run or session.
  `by: "person"` marks it the person's own rating ([above](#the-persons-rating)).
- **Batches.** `POST /runs {"runs": [...]}` takes up to 1,000 runs and 16 MiB, each with an inline `reward` and
  `reason`. Every run is checked before any is written; one bad run refuses the batch. Batch run ids are derived
  from the runs' content, so loading the same runs into a fresh store gives the same ids.
  `POST /runs/reward {"rewards": [...]}` rewards up to 1,000 runs at once.
- **From a file.** `ampup-memory runs load <scope> runs.jsonl --as <user>` records one run a line as one batch.
  With `--local <dir>` (server stopped) it writes a `serve --local` store.
- Limits: `AMPUP_MEMORY_RUNS_PER_DAY` (10,000) runs and `AMPUP_MEMORY_LOG_PER_DAY` (50,000) answer-log entries per person a day.
- **Imports.** An org's admin (or the operator) imports runs graded elsewhere as the org's:
  `POST /runs {"import": "ci-nightly", "runs": [...], "acl"?: [...]}`, or `ampup-memory runs load <scope> runs.jsonl
  --import ci-nightly`. Each run carries its `reward`. They are recorded as `import:ci-nightly`, not as a person;
  their traces are the org's admins' (or the `acl` named: members or `group:<org>.all`, never `*`). Importing the
  same runs again records nothing new. Imports have their own `AMPUP_MEMORY_IMPORT_RUNS_PER_DAY` (100,000) per scope and
  never count toward a person's caps. An imported run its grader rewarded counts as evidence of an outcome, so an
  import alone can teach a team note; one person's own runs still need a second person.
- Unrewarded runs older than `AMPUP_MEMORY_ADVICE_JUDGE_AFTER_SECS` (1800) are judged by a model (1, -1 or "can't
  tell"); a recorder's own reward later replaces the judgement. `AMPUP_MEMORY_ADVICE_JUDGE=off` turns that off.
  `ampup-memory qa-log <scope>` shows each judgement.

## How notes are learned

1. **Sort.** Rewarded runs and sessions are sorted, 60 tasks a batch, into a map: category, then situation. Only
   the task text is shown to the model.
2. **Link.** Each situation is linked to up to three compiled procedures that serve it.
3. **Write.** For each situation with at least `--min-wrong` (default 2) runs that went wrong, the learning model
   reads up to 40 of its runs (newest wrong and newest right, at least 10 right when it has them) and the linked
   procedures, and writes one note: *When*, *Steps*, *Pitfalls*, *Evidence*. It is a general procedure and never
   names a record's values.
4. **Keep.** Notes are versioned documents: `advice/index`, `advice/map`, `advice/<category>/<situation>`. A note
   is rewritten only after `AMPUP_MEMORY_ADVICE_NOTE_MIN_NEW` (5) new runs or 2 new wrong ones.

Rules that matter:

- **Team notes need people, not backing.** A team note is learned, and served, once its situation's runs come from at
  least `advice_learn_people` people (`AMPUP_MEMORY_ADVICE_LEARN_PEOPLE`, default 3, never below 2), whatever
  rewarded them: the judge's reading counts. Each step must cite runs of that many people, and each pitfall a run
  that went wrong. One person's traces can't make a team note. Whether outcomes or people back it decides only
  whether it is [ratified](#ratified); a note whose runs they don't back is written again after 5 new runs or 2 new
  wrong ones of any kind, one whose runs they do after that many new backed ones. A note an org admin wrote stays as written until an admin replaces or
  removes it ([Notes an admin writes](#notes-an-admin-writes)).
- **What a team note is held for.** A team note is served to no one when an org admin held it (`/admin {"op":
  "hold_advice", "org", "keys"}`), when its situation is the conversation itself (going on with or steering work
  under way: the team writes those no note), or, where the scope curates, when its served runs scored worse.
  A note written in a broken form is refused, and the one before it stays.
- **Personal notes.** A person with at least `AMPUP_MEMORY_ADVICE_MIN_NEW` (10) rewarded runs or sessions of their own
  also gets notes learned from those alone, served to them first, with no evidence bar.
- **On its own.** Where an org's or team's admins set `advice: true`, `serve` learns every `AMPUP_MEMORY_ADVICE_SECS`
  (600) once `AMPUP_MEMORY_ADVICE_MIN_NEW` (10) new rewarded runs are in. `serve --local` learns in its own scope
  without the setting. `AMPUP_MEMORY_ADVICE_LEARN=off` stops the timer; `AMPUP_MEMORY_ADVICE=off` stops learning.
- **Refusals don't stop a learn.** A sort batch the model refuses (a content filter, a reply with no JSON) is set
  aside, its run ids logged, and the learn goes on. Those runs are sorted at the next learn in a batch of their own;
  refused again, each alone; refused again alone, a run is parked (with why, in the map) and sorted again only by a
  resort. More than 4 batches refused one after another stop the learn as before, setting none aside. A note refused
  3 times for the same runs waits until they change. A refused link keeps the links as they were. An API that is down still
  stops the learn. Each learn logs one line of what it set aside and parked; `advice_status` counts parked runs.
- **A restart doesn't start a learn over.** A learn commits as it goes: the map after each sort batch, then each
  note as it is written, the map marked unfinished until the end. After a restart the timer picks the learn up at its
  next round, however few runs are new, and skips what was done: sorted runs, notes written from the same runs, links
  made from the same situations. Where the training log keeps the scope's calls, reflections are read back from it
  rather than asked for again.
- **By hand.** `ampup-memory advice <scope> [--acl …] [--min-wrong N] [--local DIR]`, or `/admin {"op":
  "learn_advice", "org", "team"?}` on a server. The admin op learns from every rewarded run not sorted yet, read as
  the log is now (the server that learns may not be the one the runs were recorded on), and learns again, up to 5
  passes, once runs recorded while it learned reach `AMPUP_MEMORY_ADVICE_MIN_NEW` (fewer wait for the timer).
- **Where it stands.** `/admin {"op": "advice_status", "org", "team"?}` (the org's admins): rewarded runs, how many
  are sorted and how many wait, situations and notes, the learn queued or under way (since when, which pass), what
  the last one did and skipped (too few runs, too few people, waiting for more runs, idle), and the last error (a
  learn whose server stopped before it finished is said to be interrupted, once the next server doing the
  background writing looks). A queued request the writer gave up on (the model refused it, or it kept failing a few
  tries apart) is under `failed_requests`, by its id, with why. `timer.team` says when the timer learns the team's
  advice: `every_round` once `learns_once_waiting` runs are new, or `nightly` where the team's notes are promoted from
  people's own (`AMPUP_MEMORY_ADVICE_TEAM=promote`), with the maintenance window, whether it is open now and when it
  next opens. Between two nights `runs.waiting` grows with no learn: that is the schedule, not a stalled timer.
- **Audience.** Learning reads every rewarded run in the scope, so only an org's admins start it or turn it on,
  and the notes are written for the audience they name (`--acl`, default `*`).

### Trust

A reward is its recorder's word, and the learning model reads reasons and traces as evidence. Anyone who may
record runs in a scope can steer what its notes say. Learn advice in scopes whose writers you trust, and read the
notes (`get_episode {document: "advice/…"}`) before relying on them. A judged reward is a model's opinion of the
trace's end, not the outcome.

### Curation (on by default)

Curation runs in each learn, for the team's advice and each person's own. `advice_curation: false` on an org or
team (or `AMPUP_MEMORY_ADVICE_CURATION=off` on the server) turns it off. It adds three things:

- **Withhold by reward.** A note is withheld when the runs served it score lower than its situation's other runs,
  with at least `AMPUP_MEMORY_ADVICE_RETIRE_MIN` (8) runs a side, a margin of `AMPUP_MEMORY_ADVICE_RETIRE_MARGIN` (0.2) and
  a one-sided z of at least 1.645. Only rewards somebody gave count, unless `AMPUP_MEMORY_ADVICE_RETIRE_JUDGED=on`.
- **Edit, don't rewrite.** The model returns item edits (add, modify, remove); an edit that would drop more than
  a quarter of the note's words is refused.
- **Merge.** Situations that are the same task under two names are merged; the old names stay as aliases.

`advice_merge: "aggressive"` (team over org; else `AMPUP_MEMORY_ADVICE_MERGE`; default `conservative`) merges
duplicated advice harder, with an undo:

- **Candidates** come from every pair of situations in the map, by embedding (kind of task or note) and by shared
  words. The bars drop to the embedder's own scale (mean + 3 standard deviations of all pairs). Each situation keeps
  its 4 best candidates, and one learn asks about at most 40 pairs.
- **A confirming model** (the decisions model, else the learning model in one call) says how likely one note would
  serve both. A merge needs 0.5, and a group holds at most 3 situations. A declined pair is asked again only after
  either side changes.
- **The merged note is a union, not a rewrite.** Every distinct item of both notes is kept, with its id and the runs
  it cites. An item that says what one already there says becomes one item citing both items' runs. A merge that
  would lose a distinct item is not made. The merged situation's When names both tasks, so routing finds it for
  either, and the old name stays an alias.
- **Undo.** `/admin {"op": "unmerge_advice", "org", "keys": [...]}` restores the situation, its runs and both notes,
  and keeps the pair apart from then on. `{"op": "merge_advice", "org"}` is a dry run: what a merge would do now,
  written nowhere. Both are for the org's admins; with `own: true`, for your own advice. Merges stay inside one
  map, the team's or one person's, so neither changes who reads anything.

## What `get_advice` serves

The routing model reads one line per kind of task the caller may be advised on and names one, or none.

- A situation with a note: **the note alone** (the default). `advice_procedures: true`, or `"procedures": true`
  on a call, serves the note with its linked procedures.
- A situation with no servable note: up to two linked procedures in full.
- A compiled skill no situation links: its procedure.

The MCP answer starts `Situation: <key>`, then `Skill: <key> (version <n>), learned from <n> runs …`.
`POST /advice` answers `{situation, advice, skills}`; each skill says `from: "runs"` or `from: "documents"`.

Options on `POST /advice`: `format` (`notes` or `checklist`; also `AMPUP_MEMORY_ADVICE_FORMAT`), `max_chars` (at
least 500), `procedures`, and `"notes": false` to serve compiled procedures only (an ablation a caller runs
itself).

- **Large libraries.** Above `AMPUP_MEMORY_ADVICE_ROUTE_SHORTLIST` (60) lines, lines are first ranked against the
  question (BM25 and embedding, fused by reciprocal rank) and the router sees the best 60.
- **Prompt caching.** The index goes in the request's system part, marked cacheable where the provider needs a
  mark, so repeated questions reuse it.
- **Lenient reading.** The router's reply is matched by key, by key without its prefix, or by readable name.

### Review checks by file (`POST /advice` with `files`)

`{"files", "title"?, "pr"?, "repo"?, "issues"?, "top"?}` returns review checks for a change: skills whose source
pull requests touched the same files, ranked by shared files (rare files count most), condensed by the routing
model into 2 to 8 bullets. Answers `{checks, skills, issues}`. No session.

### Similar past errors (opt-in)

With `error_leads: true` on an org or team, a question that carries an error (a Sentry short id or link, an
exception and message, or stack frames) also gets up to three leads: similar past errors from the caller's
`sentry:` episodes and the merged `github:` pull requests that name them. Matching is by exception, culprit,
message, shared frames and files, fused with BM25. No model is called. Answers carry `leads`.

### Scripts (opt-in)

With `advice_scripts: true` on an org or team (`set_settings`, or `memstore org settings <org> --advice-scripts
true`), each learn also keeps **scripts**: code the agents' right runs ran cleanly and then used, keyed by the API
calls it makes (the same functions in the same order), so a task with another goal on the same API gets it too.

- **What counts.** A fenced code block in an agent's turn (```` ```python ```` or a bare fence; a bare fence right
  after an `Output:` or `Result:` line is what came back) with the text after it, or a tool call's input (`  tool
  <name>: <code or JSON with a code field>`) with its `    -> ` result lines. The block calls the API (dotted
  calls such as `apis.music.login(...)`, not the language's own modules), what came back holds no traceback or
  `...Error:` line, a later block reads a name it assigned (or a value it printed), it makes two calls or more (or
  one in a loop; a run of consecutive single-call blocks, such as looking up a password and then signing in, reads
  as one block, blocks that call no API between them aside), calls that read the API's docs (`api_docs`, `help`) don't
  count as calls, and it names no process, file, network or code-loading module, builtin or attribute, no private (`_`) or non-ASCII name,
  imports nothing, and calls bare only builtins or what it defines (f-strings' expressions included).
- **Evidence.** At least three runs of three different tasks, from as many people as the scope's notes need
  (`advice_learn_people`; one where every run is an eval's training run). Fewer is no script.
- **The script.** One run's block as a function, comments left out: strings it passes the API become
  parameters, and so does every other literal unless the same value is in two blocks or more from as many people
  as the space needs; names it reads that an earlier block set are parameters too. It ends with the last statement
  that calls the API (what one task did with the result stays out), and returns what it gathers: the collections it
  fills, the values the runs went on to use and what its last call gave, never a loop's item or a page cursor. A script
  that a better-proven one holds whole is dropped. A body whose brackets don't
  close is no script. No model is called.
- **Cards.** Each learn also keeps a card per function that right runs of three different tasks or more called
  cleanly: the argument names they passed and the keys of what came back (names two runs or more used, from as many
  people as the space needs, and a third or more of the runs that showed any; no value
  either way), so an agent calls it without reading its docs again. A task gets the cards of the APIs it names
  first (1,500 characters at most), then the scripts.
- **Freshness.** A later run that called one of its functions and was told it doesn't exist (no such API, no
  attribute, not found) withholds it, with a `Freshness` line saying why; so does such an error in the step's own
  text.
- **Serving.** A session's task or step (`start_session`, `get_advice`, `POST /advice`, `POST /sessions`) that
  names one of its APIs or calls one of its functions gets up to fifteen cards and three scripts, after the advice,
  within 4,500 characters and what the caller's `max_chars` leaves, each once per session. JSON answers carry `scripts` and add their text to
  `advice`; `notes: false` serves none.
- **Erasure.** Scripts live in the scope's `advice_scripts` table and cite the transcripts they rest on: a forget,
  an offboarding, a retention purge or a delete of any of them deletes the script. Admins list them with
  `{"op": "advice_scripts", "org": ...}`.

### Public capabilities

`get_advice` and `POST /advice` may also suggest a public skill, plugin or MCP server from a small reviewed catalog
(catalog version `2026-11-08`) when a decisions model (`AMPUP_MEMORY_DECIDE`) is configured and is at least 0.9
confident. Send `available_capabilities` to suppress what the agent already has. `public_capabilities: false` per
call, or `AMPUP_MEMORY_PUBLIC_CAPABILITIES=off`, turns them off. They are suggestions, not installs.

## Notes an admin writes

A team may already have the note it wants served for a kind of task: its runbook or playbook, or a note learned
elsewhere (in another organization, by an earlier build). An org admin (or the operator) writes it into the team's
advice as it is, and `get_advice` serves it for that kind of task:

```json
{"op": "write_advice", "org": "acme", "team": "ops"?, "category": "Incident response", "about"?: "…",
 "situation": "Diagnose checkout failures", "when": "The report is about checkout errors or timeouts.",
 "note": "# Advice: …\n\n## When\n…\n\n## Steps\n1. …\n\n## Pitfalls\n- …",
 "label": "the payments team's runbook", "acl"?: ["*"], "dry_run"?: true}
```

- **Routed as any situation.** The situation goes into the map (its `when` is the line routing reads; needed for a
  situation the map doesn't hold, and given for one it does, it replaces it), so a question of that kind of task is
  routed to it as to a learned one.
- **Served as written.** The note is markdown in a learned note's sections, its Steps made of `- ` or `1. ` items
  (detail indented under each); one whose Steps hold no item, or a line outside an item, is refused. Nothing trims
  it: no note budget, no redundant items dropped. Like any note, it is served without its Evidence and Freshness
  sections, and without a dated `[state]` item once it is older than `AMPUP_MEMORY_ADVICE_STATE_DAYS`. `dry_run: true` writes nothing and answers the note as an agent would be served it.
- **Marked as the admin's.** Its skill line says `written by an admin (<label>)`, its `Skill` is `"from": "admin"`,
  and `/lessons` (the Learned tab) and `list_advice` carry `written_by` with the label, so nobody takes it for a note
  learned from runs. It is ratified: an admin vouched for it.
- **Pinned.** No learn writes it again, trims it, withholds it for its served runs' scores, merges its situation into
  another or takes it out of the map, whatever runs come in, `resort` and `rewrite` included; runs of its kind of
  task are still sorted into its situation and shown in its trail. It replaces the note the situation had, learned
  or a repository's (a rewrite on trial is dropped, a hold lifted).
- **Taken out.** The same op without `note` takes the note an admin wrote out of serving (it refuses a learned note:
  `hold_advice` holds those). Its situation stays only where runs are sorted into it or procedures linked to it, and
  learning may then write it a note from those runs. The note's document stays as its history, as a learned note's
  does.
- **Audience.** It is written for the map's audience, every note's: `acl` defaults to it (everyone, `*`, where the
  scope has no advice yet), and another is refused. A learn for another audience leaves it as written, readable by
  the audience it was written for, until an admin writes it again for the new one.
- On a server that doesn't do the background writing it is checked, then queued for the writer, as `hold_advice` is.

## Procedures: AIP skills and step graphs

A scope's chosen documents are compiled into a skill library as they come in. A skill is what an agent should do in
one situation the documents describe:

- the situation (*When*);
- numbered steps with the exact tools, values and checks the sources give;
- an *If* line per edge case;
- the sources it rests on.

Each new or changed skill is also compiled into an **AIP step graph** (purpose, triggers, when not to use it, and
ordered kebab-named steps with named inputs and outputs: the portable prose subset of AIP v0.3). Both are versioned
documents: `skills/<slug>`, `aip/<slug>`, `skills/index`.

```bash
ampup-memory org settings acme --compile-sources kb:,github:acme/        # what the org compiles from
AMPUP_MEMORY_COMPILE_SOURCES=kb: ampup-memory serve --local                   # a laptop server's own scope
ampup-memory compile team:acme/support --sources kb: --branch arm1        # once, on a branch
ampup-memory compile org --sources kb: --local ./store                    # a laptop store (server stopped)
```

- **Chosen, never on by default.** A scope compiles from its `compile_sources` (source prefixes, or `*`), else
  `AMPUP_MEMORY_COMPILE_SOURCES`. With none, nothing compiles. Versioned documents are never compiled.
- **Batches.** Sources go to the model 12 at a time (at most 60,000 characters), oldest first; each round sees the
  library the last one left. Tune with `AMPUP_MEMORY_COMPILE_BATCH`, `AMPUP_MEMORY_COMPILE_BATCH_CHARS`,
  `AMPUP_MEMORY_COMPILE_MAX_TOKENS` and `AMPUP_MEMORY_COMPILE_PARALLEL`.
- **Grounded.** Sources go in under handles (`SRC1`, …); a skill that cites none is dropped, and a graph that
  fails validation isn't written.
- **Audiences.** Sources with different audiences never share a batch. A source's audience is its ACL less the
  entries another of its entries already covers: beside `group:<org>.all` (what the org shares with all of it), no
  other entry adds a reader, since everyone who reads the org holds it. So an email shared with the org and its
  owner, or with the org and someone who has since left, compiles with the org's other sources. Without it, a
  `user:` entry and every other group stay. A skill is readable by exactly that audience, which every one of its sources' ACLs allows.
- `compile_kind: errors` tells the compiler its sources are error reports, so each skill's *When* names the
  exception and message.
- `compile_kind: changes` tells it its sources are records of single changes (pull requests, tickets, commits): a
  skill is a procedure people repeat (`add-a-database-migration`), which each change is folded into, not one skill
  per change; a one-off change gives none. `AMPUP_MEMORY_COMPILE_KIND` sets a kind for a server whose settings name
  none (`serve --local`), and `ampup-memory compile --kind` for one run.
- `compile_kind: conversations` does the same for meetings, chat threads and email: a skill is a procedure people
  repeat in them (`run-a-discovery-call`, `handle-a-pricing-objection`, `triage-a-customer-reported-bug`), written
  only once at least two conversations show it, and later conversations fold into it; chatter, status updates and
  small talk give none. Recurrence is judged within a round (a batch of sources), so a procedure that only ever
  shows up once per round gets no skill.
- **A kind per group of sources.** `compile_kinds` names a kind for each group of a scope's sources:
  `{"changes": ["github:"], "conversations": ["slack:", "email:", "meeting:"]}`. Each kind's sources compile with
  its prompt under a compiler id of their own, so adding a group compiles no other group again. Sources it doesn't
  name compile as `compile_kind` (and `compile_kind_sources`) say, as before. A scope that compiles its pull requests
  as `changes` adds its conversations by adding their prefixes to `compile_sources` and naming them in
  `compile_kinds` under `conversations`: the pull requests keep their compiler id and nothing of them is read again.
  With `*` in `compile_sources` the sources can't be split, and `compile_kind` is about all of them.
- **`changes` and `conversations` rebuild.** Once a scope compiles as `changes` (or `conversations`), skills compiled from those sources under other
  prompts (before the kind was set) aren't shown to the model, so the library is compiled again from the sources rather than from the old skills; those stay served
  until `ampup-memory compile <scope> --retire` lists the ones whose every source the current compile has read, and
  `--retire --apply` retires them on main (every version, kept in the ledger) and writes their indexes again. It
  also retires the documents compiled under `goals/` before skills were compiled per scope. A new model under the
  same prompt updates the library in place, as before, and other kinds never rebuild.
- `AMPUP_MEMORY_COMPILE=off` turns compiling off for the server; `set_settings {"compile": false}` for one org or team.

## Models

| Work | Default | Override |
|---|---|---|
| Learning advice (sort, link, write) | Claude Opus 5.5 | `AMPUP_MEMORY_ADVICE_MODEL` |
| Compiling skills | Claude Opus 5.5 | `AMPUP_MEMORY_COMPILE_MODEL` |
| AIP graphs | the compile model | `AMPUP_MEMORY_AIP_MODEL` |
| Routing `get_advice` | Claude Haiku 5.5 | `AMPUP_MEMORY_ADVICE_ROUTE_MODEL` |
| Judging sessions and runs | Claude Haiku 5.5 | `AMPUP_MEMORY_JUDGE_MODEL` |
| Grading each request by the person's next message | Claude Haiku 5.5 | `AMPUP_MEMORY_GRADE_MODEL` |

The learning models run rarely; what they write is read on every later task. Per-call work runs on the small model.
Backends and credentials are in [configuration.md](configuration.md#models).

## Model-call cache

Every model call can be answered from an earlier identical request (backend, model and request body, keyed by
SHA-256). Builds (`compile`, `advice`, `extract`, `aggregate`, `serve --local`) keep replies in
`~/.cache/memstore/model-calls` by default, so rebuilding the same memory pays nothing for calls already made.
Servers keep none unless `AMPUP_MEMORY_MODEL_CACHE` names a location (a directory, `gs://`, `s3://`, `file://`, or
`off`). The cache keeps replies after their data is forgotten: a deployment that must erase data leaves it off or
clears it too.
