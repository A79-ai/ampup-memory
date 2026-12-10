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

   It sends no session (where the org's console is known, it is told the counts alone). Then ask with AskUserQuestion, "Whose Claude should write your advice and fact tables?", saying in the question what it printed: how many sessions it will send (and how many it skips as too short), and the tokens, about. Claude reads the person's messages that read as corrections (for advice other teams' agents could use, each quoting them) and samples of the connector calls that returned most (for the fact tables that would keep those answers, and what their agents took from each), all redacted first (secrets blanked, an email address kept to its domain). The options:
   - **AmpUp's key (recommended)**: Claude on the memory's server, on AmpUp's own model account (its key stays on the server); nothing to set up.
   - **My own Claude Code**: through this machine's Claude Code sign-in (or a token from `claude setup-token` in `CLAUDE_CODE_OAUTH_TOKEN`), on the person's own plan.

   Its `Your skills in ~/.claude/skills:` line lists the person's own skills: those the memory has no skill of that name yet, and those it has. Where it lists any not in the memory yet, ask in the same AskUserQuestion call two more questions. First "Import your own skills?", naming them: multiSelect, one option a skill not in the memory yet (at most four; with more, the first three and **All N**), and the person picks none to import none. Then "Who should read the ones you import?": **Only me (recommended)**: their agents load them on every machine they sign in on, and nobody else's do; **Everyone in the org**: every person's agents load them; **A group**: a group of the org they are in, which they name. Never import one they didn't pick, nor share one more widely than they chose. Where the line says none, or all are in the memory already, don't ask.

3. Run, with a timeout of 10 minutes, `--notes-with memory` for AmpUp's key or `--notes-with claude` for their own, and, where they picked skills of their own, `--personal-skills` with those names comma-separated (`all` for **All N**) and `--share` with who reads them (`me`, `org`, or `group:<name>`):

   ```
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" index --days N --notes-with memory [--personal-skills a,b --share me]
   ```

   It reads the sessions that started in those days where Claude Code keeps them, sends the ones the memory doesn't have yet to it (as the plugin's hooks would have at their end; sessions too short to learn from are skipped, and there is no daily most on them), imports the skills in those projects' `.claude/skills` as the team's, and the person's own skills they picked, read by whom they chose, has Claude write advice from the person's corrections and fact tables for the connectors their agents read most and say what those agents took from costly connector calls, and tells the org's console how it went and what was paid for twice (counts alone). It opens nothing.

4. Say what it printed in a few lines: how many sessions it read and in which repositories, how many it sent to the memory, how many the memory had already and how many were too short to keep, what was paid for twice and the biggest kinds, what its `Written by` line says (how much advice and how many connectors' fact tables Claude wrote, or why not) and the tokens it took (`Tokens the model took:`), what its `Questions:` lines say the agents kept paying connectors to answer, what its `Skills:` line says of the projects' skills (imported as the team's, or skipped as the memory's already where a connected repository or a compiled skill has them), what its `Your skills:` line says of the ones they picked and who reads them (one shared is refused where another person's skill has its name: they keep it to themselves, or share it under another name). If it printed an `In the console:` link, give it as where to look next: the org's console shows each session as it is read, what the memory learned from it, and what was paid for twice.

   Then what the memory holds, from its "What the memory holds" lines, one line a connector: covered, missing early days (it starts inside the window: the days before need a backfill) or quiet (nothing in the window: it may have stopped). For each that isn't covered, say how it is filled: a connector the team's server reads (Slack, a CRM, call recordings) backfills as far as it was set up to when connected, so its admins set it again or run its backfill; a source this machine's server reads (`ampup-memory sources list` shows them) goes further back with `ampup-memory sources add <kind> <name> --since <date>`. Never guess which connectors are connected beyond what it printed: one with nothing in the memory isn't listed.

   Say any failure plainly, with its fix:
   - the advice and fact tables weren't written through their own Claude Code: sign in to Claude Code with `claude`, or run `claude setup-token` in a terminal and set `CLAUDE_CODE_OAUTH_TOKEN` to the token it prints, or pick AmpUp's key, then run `/ampup-memory:index` again;
   - they weren't written on AmpUp's key: offer to run it with `--notes-with claude` instead;
   - nobody is signed in to the memory: `/ampup-memory:login`;
   - `index` is an unknown command, or `--estimate`, `--notes-with`, `--personal-skills` or `--share` an unexpected argument: the client is older than the plugin; `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" update` installs the newest.
