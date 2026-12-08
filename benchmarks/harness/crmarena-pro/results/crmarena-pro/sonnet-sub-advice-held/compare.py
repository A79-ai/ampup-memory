"""Sonnet 5.5 with advice learned from its own practice runs against Opus 5.5 alone (and Sonnet 5.5 alone, Haiku 5.5 with
advice learned from Haiku's runs) on CRMArena-Pro's 330 held-out questions.

    python3 results/crmarena-pro/sonnet-sub-advice-held/compare.py

Correct is token F1 >= 0.5 against the gold answer (advice_sql.py). Differences are paired over questions: a bootstrap
of 4,000 draws, seed 7, as sonnet-sub-held's and opus-sub-held's.

Cost per question is each run's own `cost`: the API-equivalent cost Claude Code reports per call for the subscription
runs, what OpenRouter charged for Haiku's. This run's also counts memstore's routing calls (get_advice, Haiku 5.5,
`raw/memstore-shim.jsonl`), spread evenly over the questions. Learning the advice once (Opus 5.5, the teacher) is shown
apart, with what it adds per question if spread over these 330; so are the 660 practice runs it learned from.
"""
import json
import random
from collections import defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
RAW = HERE / "raw"
CRM = HERE.parent
RUN_START = "2026-11-04T16:10:00"   # the learn-and-answer run that counts (raw/advice.log); earlier calls were tests
ARMS = [
    ("sonnet-own", RAW / "sql-memstore.jsonl", "Sonnet 5.5 + memstore advice from its own runs (this run)", "API-equivalent"),
    ("opus", CRM / "opus-sub-held/raw/sql.jsonl", "Opus 5.5 alone (`opus-sub-held`)", "API-equivalent"),
    ("sonnet", CRM / "sonnet-sub-held/raw/sql.jsonl", "Sonnet 5.5 alone (`sonnet-sub-held`)", "API-equivalent"),
    ("haiku-mem", CRM / "advice-haiku-held/raw/sql-memstore.jsonl",
     "Haiku 5.5 + memstore advice from its own runs (`advice-haiku-held`)", "OpenRouter"),
]


def rows(path):
    return {str(r["idx"]): r for r in map(json.loads, open(path))}


def bootstrap(a, b, idx, draws=4000, seed=7):
    rng = random.Random(seed)
    d = [a[i] - b[i] for i in idx]
    means = sorted(sum(rng.choice(d) for _ in d) / len(d) for _ in range(draws))
    return sum(d) / len(d), means[int(0.025 * draws)], means[int(0.975 * draws) - 1]


def main():
    data = {k: rows(p) for k, p, _, _ in ARMS}
    held = json.load(open(RAW / "sets.json"))["held"]
    idx = sorted(held, key=int)
    for k, r in data.items():
        assert all(i in r for i in idx), f"{k}: {sum(i in r for i in idx)} of {len(idx)} questions"
        errs = [i for i in idx if r[i]["err"]]
        assert not errs, f"{k} has error rows: {errs[:5]}"
    n = len(idx)
    ms = [c for c in map(json.loads, open(RAW / "memstore-shim.jsonl")) if c["at"] >= RUN_START]
    teach = [c for c in ms if "opus" in c["model"]]
    route = [c for c in ms if "haiku" in c["model"]]
    teach_usd, route_usd = sum(c["usd"] or 0 for c in teach), sum(c["usd"] or 0 for c in route)
    learn = list(map(json.loads, open(RAW / "sql_learn.jsonl")))
    extra = {"sonnet-own": route_usd / n}
    ok = {k: {i: int(r[i]["ok"]) for i in idx} for k, r in data.items()}

    print(f"{n} questions\n")
    print("| Arm | Correct | Exact match | Mean token F1 | Tool calls | Cost per question | This run won / lost |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for k, _, label, kind in ARMS:
        r = data[k]
        wl = "" if k == "sonnet-own" else \
            f"{sum(ok['sonnet-own'][i] > ok[k][i] for i in idx)} / {sum(ok['sonnet-own'][i] < ok[k][i] for i in idx)}"
        cost = sum(r[i]["cost"] for i in idx) / n + extra.get(k, 0)
        print(f"| {label} | {100 * sum(ok[k].values()) / n:.1f}% | {100 * sum(r[i]['exact'] for i in idx) / n:.1f}% "
              f"| {sum(r[i]['f1'] for i in idx) / n:.3f} | {sum(r[i]['tool_calls'] for i in idx) / n:.2f} "
              f"| ${cost:.4f} ({kind}) | {wl} |")
    print(f"\nRouting: {len(route)} Haiku calls, ${route_usd:.4f} (${route_usd / n:.5f} per question, included above)")
    print(f"Learning the advice once: {len(teach)} Opus calls, ${teach_usd:.2f} (${teach_usd / n:.4f} per question over"
          f" {n}); the {len(learn)} practice runs it learned from: ${sum(x['cost'] for x in learn):.2f}"
          f" ({100 * sum(x['ok'] for x in learn) / len(learn):.1f}% correct)\n")
    for x, y in (("sonnet-own", "opus"), ("sonnet-own", "sonnet"), ("sonnet-own", "haiku-mem"), ("opus", "sonnet")):
        m, lo, hi = bootstrap(ok[x], ok[y], idx)
        won = sum(ok[x][i] > ok[y][i] for i in idx)
        lost = sum(ok[x][i] < ok[y][i] for i in idx)
        print(f"{x} - {y}: {100 * m:+.1f} points [{100 * lo:+.1f}, {100 * hi:+.1f}], {won} won, {lost} lost")

    by = defaultdict(list)
    for i in idx:
        by[data["sonnet-own"][i]["task"]].append(i)
    print("\n| Task type | n | Sonnet + own advice | Opus | Sonnet | Haiku + own advice | vs Opus: won / lost |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for t in sorted(by, key=lambda t: (sum(ok["opus"][i] for i in by[t]) - sum(ok["sonnet-own"][i] for i in by[t]), t)):
        q = by[t]
        pct = {k: f"{100 * sum(ok[k][i] for i in q) / len(q):.0f}%" for k in ok}
        w = sum(ok["sonnet-own"][i] > ok["opus"][i] for i in q)
        lo = sum(ok["sonnet-own"][i] < ok["opus"][i] for i in q)
        print(f"| `{t}` | {len(q)} | {pct['sonnet-own']} | {pct['opus']} | {pct['sonnet']} | {pct['haiku-mem']} "
              f"| {w} / {lo} |")


if __name__ == "__main__":
    main()
