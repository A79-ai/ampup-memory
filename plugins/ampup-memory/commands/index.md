---
description: Index your last 30 days of Claude Code sessions into the team memory (AmpUp Memory), and see what your agents paid for twice
argument-hint: "[days, default 30]"
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" index:*), AskUserQuestion
---
Index this machine's recent Claude Code sessions into the team memory; what it finds shows in the org's console.

1. How far back: if `$ARGUMENTS` names a number of days (`14`, `30d`, `2 weeks`), use it; otherwise 30 (Claude Code keeps 30 days of sessions by default, so that is all there is). Never ask.

2. What it will take. Run, with N the days:

   ```
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" index --days N --estimate
   ```

   It sends no session and asks no model (where the org's console is known, it is told the counts alone). Tell the person in a line what it printed: how many sessions it will send (and how many it skips as too short), and the tokens the memory reads of them, about. This run asks no model for advice or fact tables: those are written only with the Memory Replay page (step 4).

   Its `Your skills in ~/.claude/skills:` line lists the person's own skills: those the memory has no skill of that name yet, and those it has. Where it lists any not in the memory yet, ask with AskUserQuestion, in one call, two questions. First "Import your own skills?", naming them: multiSelect, one option a skill not in the memory yet (at most four; with more, the first three and **All N**), and the person picks none to import none. Then "Who should read the ones you import?": **Only me (recommended)**: their agents load them on every machine they sign in on, and nobody else's do; **Everyone in the org**: every person's agents load them; **A group**: a group of the org they are in, which they name. Never import one they didn't pick, nor share one more widely than they chose. Where the line says none, or all are in the memory already, don't ask.

3. Run it, with a timeout of 10 minutes; where they picked skills of their own, add `--personal-skills` with those names comma-separated (`all` for **All N**) and `--share` with who reads them (`me`, `org`, or `group:<name>`):

   ```
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" index --days N [--personal-skills a,b --share me]
   ```

   It reads the sessions that started in those days where Claude Code keeps them, sends the ones the memory doesn't have yet to it (as the plugin's hooks would have at their end; sessions too short to learn from are skipped, and there is no daily most on them), imports the skills in those projects' `.claude/skills` as the team's, and the person's own skills they picked, read by whom they chose, and tells the org's console how it went and what was paid for twice (counts alone). It opens nothing and asks no model.

4. Say what it printed in a few lines: how many sessions it read and in which repositories, how many it sent to the memory, how many the memory had already and how many were too short to keep, what was paid for twice and the biggest kinds, what its `Skills:` line says of the projects' skills (imported as the team's, or skipped as the memory's already where a connected repository or a compiled skill has them), what its `Your skills:` line says of the ones they picked and who reads them (one shared is refused where another person's skill has its name: they keep it to themselves, or share it under another name). If it printed an `In the console:` link, give it as where to look next: the org's console shows each session as it is read, what the memory learned from it, and what was paid for twice.

   Then tell them that `ampup-memory-client index --days N --open`, run in a terminal, writes the Memory Replay page and opens it: with advice other teams' agents could use from their own corrections, the fact tables that would keep what their agents read most from each connector, and what those agents took from costly connector calls. For those it has Claude read their messages that read as corrections and samples of those connector calls, redacted first (secrets blanked, an email address kept to its domain): on the memory's server, on AmpUp's own model account, or through their own Claude Code sign-in on their own plan with `--notes-with claude`. `--estimate --open` says the tokens first. Don't run it for them.

   Then what the memory holds, from its "What the memory holds" lines, one line a connector: covered, missing early days (it starts inside the window: the days before need a backfill) or quiet (nothing in the window: it may have stopped). For each that isn't covered, say how it is filled: a connector the team's server reads (Slack, a CRM, call recordings) backfills as far as it was set up to when connected, so its admins set it again or run its backfill; a source this machine's server reads (`ampup-memory sources list` shows them) goes further back with `ampup-memory sources add <kind> <name> --since <date>`. Never guess which connectors are connected beyond what it printed: one with nothing in the memory isn't listed.

   Say any failure plainly, with its fix:
   - nobody is signed in to the memory: `/ampup-memory:login`;
   - `index` is an unknown command, or `--estimate`, `--personal-skills` or `--share` an unexpected argument: the client is older than the plugin; `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" update` installs the newest.
