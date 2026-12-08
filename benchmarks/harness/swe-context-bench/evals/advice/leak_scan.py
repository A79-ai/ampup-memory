#!/usr/bin/env python3
"""Scan an AmpUp arm's served advice for each scored task's own answer before the folder is pinned.

    python3 evals/advice/leak_scan.py orca <served dir> --tasks-dir <orca-bench tasks>
    python3 evals/advice/leak_scan.py tau2 <served dir>

Each served file `<task>.md` is checked for the strings only that task's answer holds:
- ORCA-bench: every root-cause event's time, as `HH:MM UTC`, `YYYY-MM-DDTHH:MM`, `YYYY-MM-DD HH:MM` and `HH:MM:SS`.
- τ²-bench banking: the customer's name, emails and phone numbers, every number of four or more digits in the
  scenario (account and card numbers, dates), and the expected actions' argument values that are task-specific:
  ids and emails, amounts (as `$X`, `X.XX` and, for 1,000 or more, `X,XXX`) and free-text values longer than
  20 characters. A string the knowledge base's documents contain is left out (discoverable tool names, enumerated
  values such as a `reason`, published fees): the documents define it, so naming it is procedure.
Prints each hit and the totals; exits 1 on any hit.
"""
import argparse
import json
import os
import re
import sys
import tomllib
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
TAU2_TASKS = os.path.join(ROOT, "data", "tau2-banking-knowledge", "tasks")
TAU2_DOCS = os.path.join(ROOT, "data", "tau2-banking-knowledge", "documents")
_KB = []


def kb_text():
    if not _KB:
        _KB.append("\n".join(open(os.path.join(TAU2_DOCS, f)).read() for f in sorted(os.listdir(TAU2_DOCS))))
    return _KB[0]


def orca_strings(tasks_dir, task):
    meta = tomllib.load(open(os.path.join(tasks_dir, task, "task.toml"), "rb"))["metadata"]
    out = set()
    for e in meta.get("events") or []:
        t = datetime.fromisoformat(e["event_time"].replace("Z", "+00:00")).astimezone(timezone.utc)
        out |= {t.strftime("%H:%M UTC"), t.strftime("%Y-%m-%dT%H:%M"), t.strftime("%Y-%m-%d %H:%M"),
                t.strftime("%H:%M:%S")}
    return out


EMAIL = re.compile(r"[\w.+-]+@[\w-]+\.[\w.]+")
PHONE = re.compile(r"\(?\d{3}\)?[-. ]\d{3}[-. ]\d{4}")
DIGITS = re.compile(r"\d[\d-]{2,}\d")
NAME = re.compile(r"(?:Your character is|Your name is|You are|provide your name \()\s*([A-Z][a-z]+(?: [A-Z][a-z'-]+)+)")


def _amounts(v):
    out = {f"${v:,.2f}", f"{v:.2f}"}
    if float(v).is_integer():
        out.add(f"${int(v):,}")
    return {s for s in out if len(s.strip("$").replace(",", "").replace(".", "")) >= 3}


def tau2_strings(task):
    d = json.load(open(os.path.join(TAU2_TASKS, f"{task}.json")))
    text = (d.get("user_scenario") or {}).get("instructions") or ""
    if not isinstance(text, str):
        text = json.dumps(text)
    out = set(EMAIL.findall(text)) | set(PHONE.findall(text)) | set(NAME.findall(text))
    out |= {s for s in DIGITS.findall(text) if sum(c.isdigit() for c in s) >= 4}

    def walk(v, key=""):
        if isinstance(v, dict):
            for k, x in v.items():
                walk(x, k)
        elif isinstance(v, list):
            for x in v:
                walk(x, key)
        elif isinstance(v, bool) or v is None:
            return
        elif isinstance(v, (int, float)):
            out.update(_amounts(v))
        elif isinstance(v, str):
            s = v.strip()
            if EMAIL.fullmatch(s) or (re.search(r"\d", s) and len(s) >= 4) or len(s) > 20:
                out.add(s)
    for a in ((d.get("evaluation_criteria") or {}).get("actions") or []):
        walk(a.get("arguments") or {})
    walk(d.get("initial_state") or {})
    kb = kb_text()
    return {s for s in out if len(s) >= 4 and s not in kb}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("bench", choices=["orca", "tau2"])
    ap.add_argument("served")
    ap.add_argument("--tasks-dir")
    a = ap.parse_args()
    if a.bench == "orca" and not a.tasks_dir:
        ap.error("--tasks-dir is required for orca")
    files = sorted(f for f in os.listdir(a.served) if f.endswith(".md"))
    checked = hits = 0
    for f in files:
        task = f[:-3]
        body = open(os.path.join(a.served, f)).read()
        strings = orca_strings(a.tasks_dir, task) if a.bench == "orca" else tau2_strings(task)
        checked += len(strings)
        for s in sorted(strings):
            if s in body:
                hits += 1
                i = body.index(s)
                print(f"HIT {task}: {s!r} … {body[max(0, i - 80):i + 80]!r}")
    print(f"{a.bench}: {len(files)} served files, {checked} task-specific strings checked, {hits} hits")
    sys.exit(1 if hits else 0)


if __name__ == "__main__":
    main()
