---
description: Sign in to the team memory (AmpUp Memory) on this machine, through the browser
argument-hint: "[<server>] [--org <org>] [--create-org]"
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" login:*), Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" telemetry:*), Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" index:*), AskUserQuestion, Skill(ampup-memory:index)
disable-model-invocation: true
---
!`"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" login $ARGUMENTS 2>&1 || true`

Report AmpUp Memory's lines above in a line or two. If it signed in, say who as and in which org, and that the memory is on from the next session. If it says the active org changed, say plainly that this and later sessions now use the new org instead of the old one it names, and give its command to switch back. What this session was told before that (that nobody is signed in to a server, or that the memory is off or its tools failed to connect) is from before the sign-in: don't mention it. If it says the org is in use now ahead of the environment, say it is used from now on, in this session's memory tools too, instead of the other org it names. If it says the sign-in is not used in this terminal, say that plainly instead of "on from the next session": the environment names another org, and the command it gives, with its server, names this one so it is used instead. If it says the person is in no org yet, or in several, say so and that `/ampup-memory:login --org <org>` names the one (in none yet, that asks to join it, and its admins are emailed to approve). If it says the person signed in through an org's identity provider but isn't a member of that org, say that an admin of the org lets them in (adds them, maps a group of theirs to a team, or adds their email's domain) and that they then run `/ampup-memory:login` again; there is nothing to ask for. If it says the person asked to join the org, say that an admin of the org has been emailed to approve them, and to run `/ampup-memory:login` again once approved. If it made the person's own org, say its name, that it is theirs (they are its admin) on a free trial until the date it gave, and that the memory is on from the next session. If it says they could make their own org (`--create-org`), offer it: `/ampup-memory:login --create-org` makes it. If it says they couldn't make one, give its reason in plain words: an org of their own needs a Google or GitHub sign-in whose email the provider verified, so a password account can't; then run `/ampup-memory:login` again and choose Google or GitHub. With no server named it signs in to `AMPUP_MEMORY_URL`, else the plugin's own server. If it says personal mode is on, say that the memory is the local server on this machine, which needs no sign-in. If it says an address isn't an AmpUp Memory server, say that it is likely the console's page rather than the memory's server, and give the server it names. A team's own engine (a server their company runs, such as `https://memory.internal.example.com`) is `/ampup-memory:login <server>`: the engine names its org's identity provider (Okta, Entra ID, Cognito or another), and the sign-in happens there. Another team's server is `/ampup-memory:login <server> --org <org>`, or an admin sets `AMPUP_MEMORY_URL` and `AMPUP_MEMORY_ORG` for everyone.

If the output mentions AmpUp Gateway, include its line so the person knows whether they need to do anything else.

Then finish the setup, only where the lines above say the person signed in and the sign-in is used here (not where they asked to join, are in no org or several, or it is not used in this terminal). Say the sign-in's line or two first, then:

1. Run both, together:

   ```
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" telemetry
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" index --days 30 --estimate --local
   ```

   They change nothing and send nothing. Where one fails (a client from before it had them: `telemetry` an unrecognized subcommand, `--local` an unexpected argument), leave its question out and say nothing of it.

2. Ask what applies in one AskUserQuestion call, and where neither does, ask nothing and stop at the sign-in's line or two. Never explain a question you left out, but for the reasons named here:
   - **Telemetry**, only where its first line starts `Telemetry: off` or `Telemetry: elsewhere`: "Also send Claude Code's telemetry to <org>?" (for `elsewhere`, "Move Claude Code's telemetry from <that org> to <org>?", naming the account each is under where the line does). In the question, say what it adds (each call's timings, tokens and cost), that it carries their prompts, tool inputs and outputs and Claude's answers, that they and the org's admins read it, and that it changes the `settings.json` the output names. Options: **Yes (recommended)**, **Numbers only** (only where the output has a line on `--numbers-only`: say what that line says it leaves out) and **No**; for `elsewhere`, **Move it to <org>**, **Leave it as it is** and **Turn it off**. Where it says `on for everyone`, don't ask, and say in a line that their organization sends Claude Code's telemetry to the org's memory for everyone, what it carries and who reads it; where it says `on, to`, don't ask or mention it; where it says `not offered`, don't ask, and give its reason in a line only if it is that their own settings or an administrator's decide it.
   - **Past sessions**, only where the estimate would send at least one and says 0 are kept already: "Index your last 30 days of Claude Code sessions into <org>?", with how many it would send, about how many tokens the memory reads, and that they see each repository and can leave any out before anything is sent. Options: **Yes (recommended)** and **Not now**.

   Where you can't ask (no AskUserQuestion here), do neither: say that `/ampup-memory:login` in an interactive session offers telemetry, and that `/ampup-memory:index` indexes past sessions.

3. Do only what they chose:
   - telemetry, yes (or move it): `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" telemetry on`; say it is on from the next session, or, where it failed, its reason and that nothing changed. Numbers only: the same command with `--numbers-only` after `on`. For `off` answered No: `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" telemetry off`, so the next sign-in doesn't ask again, and say `ampup-memory-client telemetry on` turns it on later. For `elsewhere`: left as it is, run nothing; turned off, `telemetry off`.
   - past sessions, yes: use the `ampup-memory:index` skill with `30`. Not now: say `/ampup-memory:index` does it any time.

   Never turn telemetry on or index anything the person didn't say yes to; a question they dismissed is a no to both, with nothing run.
