# Advice catalog regression check

The first 16 cases were baselined on engine `f6fab3fe` before catalog caching. The final case guards the missing-body behavior of `Session::document`. The expectations live in [advice_fit.rs](../../../crates/memstore/tests/it/advice_fit.rs). The cases use synthetic documents, two readers and a deterministic local routing and fit model. They test what the model is allowed to see and what the caller receives. The test never contacts a model provider.

Both paths read the visible document body before using it. The opt-in path overlaps up to four independent skill index reads, consumes them in order and reuses parsed data. A hit saves parsing, not storage I/O.

Run from the repository root with `python3 tools/dev/evals/advice_catalog.py --runs 5`. Each pair uses fresh stores and alternates which mode runs first. Both modes also run in the regular Rust integration suite.

## Expected behavior

| Cases | Required result |
| --- | --- |
| Cold, repeat, other reader | Same team note. Alice sees the private skill, Bob does not. Repeat uses four cache hits when enabled. |
| Known task with no note | A second routing pass sees only the visible skills. No neighboring note is served. |
| Wrong task | Reject a candidate when the fit check fails. |
| Personal, private denied | Only Alice gets her personal note. Bob sees no routing lines from her private map. |
| Revoked, granted | After the skill index changes audience, Alice loses the private line and Bob gains it. |
| New version, old visible version, retracted version | Resolve the newest version each caller may see, then fall back correctly after retraction. |
| Held | The held note is absent even when the router selects the situation. |
| Skill edit, skill restored | The new description replaces the old one, and retraction restores it. Duplicate slugs retain first-visible order. |
| No map | Only authorized skill lines remain. No deleted note reaches the caller. |
| Purged body | A physically deleted skill index disappears even if the pinned snapshot still lists it. |

All 17 expected outcomes must pass. A reordered list, extra fallback stage, unexpected answer or missing case fails the run. Preserve the expected answers independently of the implementation. A behavior change needs a reviewed expectation change explaining the intended improvement. Add a reproducer for any new miss or leak before changing the read path.

## Before enabling the cache for a deployment

Run the harness in each mode with `AMPUP_MEMORY_ADVICE_CATALOG_CACHE=off tools/dev/harness-e2e/check.sh` and again with `on`. Use matched staging runs with the same corpus revision, caller permissions, model replies and holdout assignment. Compare advice keys, text and abstentions per request. Investigate every difference before rollout. Check both cold and warm p50 and p95 with and without concurrent search. Keep client and server time separate and include session setup errors and timeouts in the report.

Local microsecond timings include a loopback model. They are diagnostic, not a staging latency target. The fixture cannot establish how often live model choices are relevant. For that, review real sessions with the existing `advice_replay.py` and `advice_review.py` tools in an authorized environment.
