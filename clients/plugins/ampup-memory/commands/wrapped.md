---
description: Your year with Claude Code as a story page (Claude Code Wrapped), from this machine's Claude Code files; asks for your email first, checked with a code
argument-hint: "[--year 2026] [--name Alex]"
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped:*)
---
Build the person's Claude Code Wrapped and open it. It asks for their email first, checked with a six-digit code
AmpUp Memory emails them: no account is made and nobody signs in. It can't ask them itself here, so you do.

1. Run, with a timeout of 10 minutes, passing on any `--year` or `--name` they gave in `$ARGUMENTS`:

   ```
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped $ARGUMENTS
   ```

   If it builds the page (their email was checked before), go to step 3.

2. If it stops before the page, it needs their email checked first:
   - If it says it emailed a code to this machine's Claude account's email, tell the person in one line that a
     6-digit code went to that address, and ask for the code, or for the right email if that address isn't theirs.
   - If it says it needs their email (no Claude account email was found), ask them for it in one line, then run
     `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped --email <their email>` (with any `--year` or `--name`).
     It emails the code and stops; ask them for it.

   Then:
   - They give the code: run `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped --code <the code>` (with any
     `--year` or `--name`). It checks the code, then builds the page and opens it.
   - They give another email: run `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped --email <that email>`
     (with any `--year` or `--name`) for a new code, and ask them for it.

   If the code isn't right, ask again (five tries). If it has expired, or there were too many tries, run it with
   `--email` again for a new code.

3. Say what it printed in two or three lines, without spoiling the slides: how many prompts and sessions it read,
   what the year was worth at API prices if it printed that, and the page's path (the browser opened it). Tell them
   to tap or use the arrow keys to go through it.

   Say any failure plainly, with its fix:
   - no Claude Code history, or none from that year: there is nothing to wrap on this machine yet; `--year` names an
     earlier year;
   - `wrapped` is an unknown command, or it doesn't know `--email`: the client is older than the plugin;
     `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" update` installs the newest.

4. If they ask why the tools, skills and receipts slides cover only the last few weeks: Claude Code deletes session
   transcripts after 30 days by default. `"cleanupPeriodDays": 400` in `~/.claude/settings.json` keeps a full year
   for next time; don't change their settings unless they ask.
