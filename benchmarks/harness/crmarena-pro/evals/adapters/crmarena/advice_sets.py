"""The question sets of the advice experiment, all from CRMArena's train split (the test split is never read).

    python3 -m evals.adapters.crmarena.advice_sets held <eval dir> <out.json>
        per type, the train questions in split order: the first 30 are the learning set, the next 15 held out.
    python3 -m evals.adapters.crmarena.advice_sets splits <eval dir> <held.json> <learn runs.jsonl> <out dir>
        the types the SQL agent gets wrong at least 6 of 30 times on the learning set, then over those types'
        45-question pools a 20/80 split (9 learn) and a 50/50 split (22 learn), shuffled per type with a fixed seed.
"""
import json
import random
import sys
from collections import Counter, defaultdict
from pathlib import Path


def _types(eval_dir):
    return {str(t["idx"]): t["task"] for t in json.load(open(Path(eval_dir) / "tasks_b2b.json"))}


def held(eval_dir, out):
    task = _types(eval_dir)
    by = defaultdict(list)
    split = Path(eval_dir) / "split.json"
    if not split.exists():   # the published runs' train/test split isn't public: use the shipped sets.json
        sys.exit(f"no {split}: results/crmarena-pro/advice-haiku-held/raw/sets.json holds the ids this made")
    for i in json.load(open(split))["train"]:
        by[task[str(i)]].append(str(i))
    types = sorted(by)
    sets = {"types": types, "learn": [i for t in types for i in by[t][:30]], "held": [i for t in types for i in by[t][30:45]]}
    json.dump(sets, open(out, "w"))
    print(len(sets["learn"]), "learn,", len(sets["held"]), "held out")


def splits(eval_dir, held_json, learn_runs, out_dir):
    task, sets = _types(eval_dir), json.load(open(held_json))
    wrong = Counter(r["task"] for r in map(json.loads, open(learn_runs)) if not r["ok"])
    types = sorted(t for t in sets["types"] if wrong[t] >= 6)
    by = defaultdict(list)
    for i in sets["learn"] + sets["held"]:
        by[task[i]].append(int(i))
    for name, k in (("s20", 9), ("s50", 22)):
        L, E = [], []
        for t in types:
            pool = sorted(by[t])
            random.Random(f"{name}:{t}").shuffle(pool)
            L += map(str, pool[:k])
            E += map(str, pool[k:])
        json.dump({"types": types, "learn": L, "eval": E}, open(Path(out_dir) / f"{name}.json", "w"))
        print(name, len(types), "types,", len(L), "learn,", len(E), "eval")


if __name__ == "__main__":
    {"held": held, "splits": splits}[sys.argv[1]](*sys.argv[2:])
