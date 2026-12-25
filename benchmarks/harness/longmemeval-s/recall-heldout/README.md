# LongMemEval-S on questions nobody tuned on

What a search of source text (no model, no extracted facts: the default since Dec 22, 2026) gives an answerer.

**Split**, frozen before any change:

- `dev.txt` (268): every question used before to develop or look at results one by one: the 101 dev questions, the
  120-question recall sample and the 120 `mini` questions.
- `heldout.txt` (232): the rest. They were only ever scored in the published 399-question runs, as part of the total.
- `heldout-120.txt`: the sample scored here, drawn with seed 7 from the held-out questions that have marked evidence
  (so none of the unanswerable ones), before any search of them.

**Setup.** One episode per exchange (a user turn and its reply), one scope per question, the default local embedder,
`/search` as an app calls it, with the question's date as `end_date`. The answerer reads every row's `text`.

**Measures**, set before the held-out run, each paired by question:

1. Answers right: Claude Opus 5.5 through `claude -p`, judged by the same model with LongMemEval's rules, ten answers
   a call.
2. Of the marked evidence turns, the share the returned text holds (0 for one not returned). No model.
3. Evidence exchanges found in the first 10 and 50 rows. No model.

`corpus.py` writes a corpus; `ampup-memory load <corpus> --local <store>` and `index <scope> --local <store>` build it;
`ev.py` searches; `metrics.py`, `shown.py` and `qa.py` score. Paths at their top are the ones they ran with.

## Result (Dec 24, 2026)

Before: release v0.2.50. After: a search row shows the part of its episode that holds the most different words of the
query. Which episodes come back, and their order, is the same in all 120. Per question: `heldout-120.csv`.

| Held out, 120 questions | Before | After | Difference [95% CI] | Won / lost |
|---|---|---|---|---|
| Answers right, as planned | 74.2% | 78.3% | +4.2 [−0.8, +9.2], within noise | 7 / 2 |
| Answers right, 14 questions asked again (below) | 80.8% | 85.8% | +5.0 [−0.8, +10.8], within noise | 10 / 4 |
| Evidence the returned text holds | 72.2% | 79.9% | +7.6 [+2.3, +13.1] | 22 / 7 |

All the evidence was in the first 10 rows for 66.7% of questions and in the first 50 for 85.8%, before and after.

**Second look at these 120.** The rows above were measured on the first version of the change. On long documents it did
worse than before (below), so its rule for ties was changed, using `dev.txt` and documents only, and the evidence was
scored once more here, with no model calls: 72.2% before, 80.3% after, +8.0 [+2.7, +13.6], 22 won, 6 lost. The answers
were not asked again; 119 of the 120 questions show the same share of the evidence as in the version that was answered.

**Long documents.** This repository's docs and the READMEs and other Markdown of open-source packages, each question a
section's heading and the evidence its first paragraph. Share of that paragraph shown:

| Documents | Before | First version | Now | Better / worse now |
|---|---|---|---|---|
| 60 questions, used to choose the rule | 50.6% | 27.7% | 57.7% | 5 / 0 |
| 90 questions, other packages only, scored once | 53.5% | not run | 54.0% | 2 / 1 |

**The 14.** The dataset dates some evidence after the question that asks for it, and `end_date` hid it from both sides.
Found after the planned run; those 14 were searched and answered again on both sides with no `end_date`.

**Not comparable** with the published 120-question recall table: other questions, another harness and prompt, no
extracted facts, and a judge reading ten answers a call. 299 `claude -p` calls in all.
