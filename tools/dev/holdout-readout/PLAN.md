# AmpUp Memory own-team holdout test: plan

The forward test of whether the team's shared notes help a team that uses AmpUp Memory, run on our own org. This is
the public copy of the plan: the metric definitions, the kill criterion and the design, fixed before the test starts.
The earlier text of the plan (data, population, the exploratory retrospective and its numbers, amendments A1 to A11)
is kept with the data, not here. Rules the readout applies from it: A8, only sessions graded by request grader v5 or
later count; A9, a holdout session handed a team-shared note anyway is dropped as contaminated, and counted.

## Third amendment, 2026-12-18: holdout withholds all memory; window restarts at deploy

Owner's decision, written before any session drawn under the new rule exists. It supersedes B6's start and planned
end, and A9 where they differ. Everything else in the second amendment stands (headline, kill criterion, secondaries).

- D1. **What the holdout arm withholds.** Until this change the holdout arm withheld only the team's material (its
  routed note, kept notes, notes found by search, scripts), so the test measured team notes alone. From the engine
  release that records `arm_version` 2, a holdout session is handed nothing memory holds: no advice (the team's or
  the person's own, with the skills it hands), no kept notes or standing rules (the person's, their About you, or the
  team's), no hook recall, error leads, scripts, answers given for the person, or recent sessions. What the agent
  asks for itself (`search_memory`, `get_episode`, `remember_memory`) still answers; an explicit search in the
  holdout still leaves out the team's notes, as since #444. Both arms are judged and learned from as before; the arm
  draw (0.5, once a session) is unchanged.
- D2. **Which sessions count.** Every session drawn while the org's holdout runs records `arm_version` 2 on its arm
  record, in both arms. The readout's `--all-withheld` keeps only those, so both arms come from the same rule. A
  session without it after the window starts was drawn by a server from before the release (old and new servers
  overlap while it rolls out): dropped and counted.
- D3. **Window.** It restarts at deploy: it starts on the UTC day of the first holdout session that records
  `arm_version` 2, and runs TEST_DAYS (42) from there; the verdict, A8 and the power figures use that start. Every
  readout from now: `python3 readout.py --since 2026-12-18 --all-withheld` (the later of the two starts applies).
- D4. **A9, extended.** With `--all-withheld`, a holdout session the engine records anything handed to (a note served,
  its own too; a recall; a team-shared note; lines handed on at a step) is dropped as contaminated, and counted.
- D5. **Still not withheld, known before the window starts.** The team's skills the Claude Code plugin copies to the
  machine at a session's start (one copy per machine, not per session: an agent loads one only by choosing it); the
  repository recall a plugin cached on the machine before the release, handed once at the next session start in that
  repository and gone after it (the engine now returns nothing for a recall naming no session while a holdout runs, so
  the cache stays empty); and while the person is away, the plugin's wake to go on, which reads no memory. While a
  holdout runs, a hook recall that names no session (a session's start) hands nothing in either arm.

## Second amendment, 2026-12-17 (owner's decision; before the test window starts)

Written at 21:45 UTC on 2026-12-17, before any session of the test window (which starts 2026-12-18) exists. It
supersedes B1–B3 and B9 where they differ, and the line in B6 and B9 that leaves `share_people` as it is.

- C1. **Headline: human interventions per session** (as B3 defines it: corrected requests, interrupts and mid-turn
  messages, per person session, intention to treat by assigned arm, ratio of sums, 95% person-cluster bootstrap with
  10,000 resamples, seed 0). Sessions the grader didn't grade stay in, with no corrected requests; the grader doesn't
  see the arm, so they count the same way in both.
- C2. **Kill criterion: B2's, on the new headline.** At the planned end, if the relative drop in interventions per
  session is under 25%, or the 95% interval of the difference (served − withheld) includes 0, the result is not
  headlined. The readout prints the verdict every week, INTERIM before the planned end.
- C3. **The repeat-correction rate (B1) is reported as a secondary**, with its definition, threshold and
  preventable-repeat count (B9) unchanged. It has no kill criterion of its own.
- C4. **`share_people` for org ampup is 2** (set 2026-12-17 21:42 UTC; it was unset, so the server's 3 applied). 2 is
  the lowest the engine allows: one person's memory never reaches the team. A standing rule two people set is now
  shared, so a third person's repeat is preventable (B9's count, unchanged). A repeat by the second person is still
  not preventable by any served note. `advice_learn_people` is unchanged at 2. Everything else in B6 stands.

## Amendment, 2026-12-17 (owner's decisions; before the 50% holdout starts)

Written before any session of the test window exists and before any metric below was split by arm. It supersedes the earlier
primary metric, the note that repeats were exploratory only, and the proposed kill criterion. The plan and
its readout now live in the engine repo, `tools/dev/holdout-readout/` (no data there: `HOLDOUT_READOUT_DIR` points the
scripts at a local data folder).

- B1. **Headline: repeat-correction rate.** How often a person tells their agent something a teammate already told
  theirs. Unit: repeat corrections per 100 person sessions graded by request grader v5 or later. A *rule told* is a
  request the engine's grader gave a `rule`: a correction that holds beyond its task, or an always / never / from now
  on instruction, worded by the grader, which does not see the arm. A rule told is a *repeat* when a different person
  told a matching rule earlier, in any session of any arm since the data begins. Two rules match when the cosine of
  their TF-IDF vectors over content words is at least the threshold in `repeats.py` (fixed below by a hand check on
  pre-test rules, never tuned on test data). Intention to treat over person sessions by assigned arm, ratio of sums,
  95% person-cluster bootstrap (10,000 resamples, seed 0). Reported as served vs withheld (advice vs holdout arm), the
  difference, and the relative drop 1 − served/withheld with its own bootstrap interval. Also reported: repeats told
  as corrections, rules told per 100 sessions, and the share of rules told that repeat. As with the earlier offline extraction:
  the match is a proxy for "the same lesson"; it misses the same lesson in other words, and its hand-checked
  precision is recorded below.
- B2. **Kill criterion (adopted by the owner).** At the planned end, if the relative drop in the repeat-correction
  rate is under 25%, or its 95% interval includes 0, the result is not headlined. "Includes 0" is read on the
  difference's interval (served − withheld), which keeps every resample; the relative drop's own interval leaves out
  resamples with no withheld repeat, so it is reported but not decided on. The readout prints the verdict line
  every week, marked INTERIM before the planned end; only the final one counts. A true drop of exactly 25% passes the
  first condition only about half the time, so the criterion is met only if the real effect is clearly larger.
- B3. **Headline 2: human interventions per session.** Corrected requests (the grader's `corrected`, a "no, do X"),
  plus interrupts (`[Request interrupted`) and mid-turn messages ("The user sent a new message while you were
  working"), per person session, ITT, same interval and relative drop. Interrupts and mid-turn messages are read from
  transcripts, so only harnesses whose transcripts carry the person's messages count them (Codex's do not); coverage
  by harness is printed. No kill criterion of its own.
- B4. **Supporting.** Median cost, tokens and turns per priced session; correction share (the old A1 primary) and
  A7's secondaries, unchanged.
- B5. **Population.** Programs are excluded: program prompts (as before), accounts the org's `advice_learn_exclude`
  setting names, and accounts named as a bot, harness, eval or e2e. A8 (grader v5 only in the window) and A9 (drop
  holdout sessions handed a team-shared note, and count them) are applied by `readout.py`. A9 sees only the leaks the
  engine records. Still unrecorded and unfixed when the test starts: `search_memory` naming no session, `get_episode`,
  skills, and share_facts. They can only shrink the measured effect.
- B6. **Design.** Org ampup's own `advice_holdout` setting = 0.5 (it was unset, so the server's 0.15 applied).
  `share_people` is left as it is. Start: **2026-12-18** (UTC days; Dec 17 mixes 15% sessions with sessions before
  the #444 fix). Planned end: **2027-01-28**, six weeks (42 days). The user's range was 4–6 weeks; six is used because
  the headline is rare and the interim looks are not verdicts. Every readout: `python3 readout.py --since 2026-12-18`.
- B7. **Match threshold and its precision (fixed before the start, on pre-test rules only, not split by arm).** 0.4.
  On the 233 rules the v5 grader gave from 2026-11-17 to 2026-12-17, a hand check of every matched pair found 13 of
  19 pairs at cosine 0.4 or more to be the same lesson (68%), against 9 of 32 between 0.3 and 0.4 (28%). At 0.4 the
  pre-test data holds 14 repeats in 1,354 v5-graded person sessions (about 1 per 100 sessions).
  (B8, the power estimate, is kept in the full plan with the data.)
- B9. **Secondary, pre-registered: preventable repeats.** A team note can reach a person only once at least two
  people set the rule (`share_people`, server default 3 here; learned advice needs `advice_learn_people` = 2). So a
  second teller's repeat can't be prevented by any served note. Of the 14 pre-test repeats, 12 had one earlier teller
  and 2 had two. The readout also reports repeats of a rule at least 2 other people told earlier, per 100 sessions.
  It doesn't change B1 or B2. `share_people` stays as it is (the owner's call).
