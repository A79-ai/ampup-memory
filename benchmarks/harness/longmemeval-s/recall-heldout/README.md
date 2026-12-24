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
