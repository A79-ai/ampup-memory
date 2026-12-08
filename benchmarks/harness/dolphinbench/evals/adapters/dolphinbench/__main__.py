"""python3 -m evals.adapters.dolphinbench fetch | split [--check] | corpus <dir> [--personas p,q] [--limit N]"""
import argparse
import os

from evals.adapters import dolphinbench as D


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("fetch", help="the pinned release, its venv and the per-test cache")
    sp = sub.add_parser("split", help="write the all, mini and smoke task lists (evals/splits/dolphinbench/)")
    sp.add_argument("--check", action="store_true", help="only check that the written lists are what the rules make")
    cp = sub.add_parser("corpus", help="the history as memstore episodes, for `python -m evals build dolphinbench`")
    cp.add_argument("out")
    cp.add_argument("--personas", help="comma-separated; default all three")
    cp.add_argument("--limit", type=int, help="each persona's first N messages only (a pilot)")
    a = ap.parse_args()
    if a.cmd == "fetch":
        print(D.fetch())
    elif a.cmd == "split":
        bad = []
        for name in ("all", "mini", "smoke"):
            ids, path = D.SPLITS[name](), D.split_path(name)
            if a.check:
                with open(path) as f:
                    if [l.strip() for l in f if l.strip()] != ids:
                        bad.append(name)
                continue
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as f:
                f.write("\n".join(ids) + "\n")
            print(f"{path}: {len(ids)} tasks")
        if bad:
            raise SystemExit(f"split lists differ from their rules: {', '.join(bad)}")
        if a.check:
            print("mini and smoke match their rules")
    elif a.cmd == "corpus":
        n = D.corpus(a.out, a.personas.split(",") if a.personas else None, a.limit)
        print(f"{a.out}/episodes.jsonl: {n} episodes")


if __name__ == "__main__":
    main()
