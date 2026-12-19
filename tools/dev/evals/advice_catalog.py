"""Repeat the fixed catalog regression test in paired, isolated processes."""

import argparse
from pathlib import Path
import re
from statistics import median
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
CASES = (
    "cold", "repeat", "other reader", "known without note", "wrong task",
    "personal", "private denied", "revoked", "granted", "new version",
    "old visible version", "retracted version", "held", "skill edit",
    "skill restored", "no map", "purged body",
)
ROW = re.compile(r"catalog cached=(true|false) (.+?): (\d+) us hits=(\d+) misses=(\d+)")


def replay(cached):
    prefix = "" if cached else "uncached_"
    name = f"advice_fit::{prefix}catalog_replay_respects_visibility_and_retractions"
    result = subprocess.run(
        [
            "cargo", "test", "--locked", "--features", "dylib", "--test", "it",
            name, "--", "--exact", "--nocapture", "--test-threads=1",
        ],
        cwd=ROOT, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    )
    rows = ROW.findall(result.stdout)
    if (
        result.returncode
        or tuple(row[1] for row in rows) != CASES
        or any(row[0] != str(cached).lower() for row in rows)
    ):
        print(result.stdout, file=sys.stderr)
        raise SystemExit(f"{name} failed or produced unexpected cases")
    return {
        label: (int(us), int(hits), int(misses))
        for _, label, us, hits, misses in rows
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=5, help="number of pairs")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    samples = {False: [], True: []}
    for i in range(args.runs):
        for cached in ((True, False) if i % 2 else (False, True)):
            samples[cached].append(replay(cached))
    print(f"{len(CASES)} cases passed in both modes across {args.runs} pairs")
    print("case\tmedian off (us)\tmedian on (us)\ton hits (total)\ton misses (total)")
    for label in CASES:
        off = [r[label][0] for r in samples[False]]
        times, hits, misses = zip(*(r[label] for r in samples[True]))
        print(f"{label}\t{median(off)}\t{median(times)}\t{sum(hits)}\t{sum(misses)}")


if __name__ == "__main__":
    main()
