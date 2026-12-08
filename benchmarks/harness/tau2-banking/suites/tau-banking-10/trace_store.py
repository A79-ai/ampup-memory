"""Store each run once: traces with documents as references, raw results without what the traces hold.

A run in a suite is kept as
  traces/<run>/<task>.json            the per-task trace from export_traces.py. Each knowledge-base document's
                                      text in a message is replaced by \\u0001<doc_id>\\u0001; the text is in
                                      data/tau2-banking-knowledge/documents/<doc_id>.json.
  results/traces/<run>.results.json   tau2-bench's raw results without each message's content and tool_calls,
                                      which are the ones in the run's traces. Timings, costs, usage, provider
                                      payloads and the rest stay, with two more savings: a long string that
                                      repeats (a reasoning text the provider returns under three names, a
                                      completion that is also the message) is kept at its first place and
                                      elsewhere is \\u0002<JSON pointer to it>\\u0002, and documents' text is
                                      \\u0001<doc_id>\\u0001 as in the traces. Its "trimmed" entry names the traces.
Both restore exactly: a trace with its documents' text, and a raw results file byte for byte (checked against
the original's sha256). A trace's Markdown is rendered from its JSON when you want to read it, not stored.

A compiled playbook in the system prompt is stored once the same way: evals/builds/tau2-banking/prompts/
prompt_<sha256[:12]>.json holds its text (`add_prompt`), and every raw results file that carries it has
\\u0001prompt_<sha256[:12]>\\u0001 instead.

Usage:
  python trace_store.py pack suites/<suite>...                   store a suite's runs this way, in place, after checking
                                                                 that every file restores exactly
  python trace_store.py restore <run>.results.json --out <file>  the full tau2-bench results.json
  python trace_store.py restore <traces dir> --out <dir>         the traces with the documents' text put back
  python trace_store.py md <traces dir> --out <dir>              a readable <task>.md for each trace

In code, load_trace(path) is a trace with the documents' text put back, and load_raw(path) a full results.json.
"""

import argparse
import copy
import gzip
import hashlib
import json
import re
from functools import cache
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DOCS_DIR = ROOT / "data/tau2-banking-knowledge/documents"
PROMPTS_DIR = ROOT / "evals/builds/tau2-banking/prompts"
MARK = "\u0001"
REF_RE = re.compile(f"{MARK}((?:doc|prompt)_[^{MARK}]+){MARK}")
ID_RE = re.compile(r"ID: (doc_\S+)")
MIN_DOC = 200  # shorter documents stay inline, as in the viewer's bundles
MIN_LINE = 20  # a document line this long marks the document as a candidate when a message has the same line
SAME = "\u0002"
SAME_RE = re.compile(f"{SAME}(/[^{SAME}]*){SAME}")
MIN_SAME = 200  # shorter repeated strings stay as they are
FORMATS = [dict(indent=i, ensure_ascii=a, separators=sep) for i in (1, None, 2, 4) for a in (True, False)
           for sep in (None, (",", ":"))]
TRIMMED_NOTE = ("Each message's content and tool_calls are in the per-task traces named below; repeated strings and "
                "documents' text are references. Rebuild the full tau2-bench results.json with: "
                "python suites/tau-banking-10/trace_store.py restore <this file> --out <file>")


@cache
def docs() -> dict:
    """Every text a reference can stand for: the knowledge-base documents, then the stored prompts."""
    files = sorted(DOCS_DIR.glob("*.json")) + sorted(PROMPTS_DIR.glob("prompt_*.json"))
    return {d["id"]: d["content"] for d in (json.load(open(f)) for f in files)}


def add_prompt(text: str, **about) -> str:
    """Store a long prompt text (a compiled playbook) once, so raw results refer to it; returns its id."""
    pid = f"prompt_{hashlib.sha256(text.encode()).hexdigest()[:12]}"
    path = PROMPTS_DIR / f"{pid}.json"
    if not path.exists():
        PROMPTS_DIR.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(f".{id(text)}.tmp")
        tmp.write_text(json.dumps({"id": pid, **about, "content": text}, indent=1))
        tmp.replace(path)
    if pid not in docs():
        docs.cache_clear()
        line_index.cache_clear()
    return pid


@cache
def line_index() -> dict:
    index = {}
    for d, body in docs().items():
        if len(body) >= MIN_DOC:
            for line in body.split("\n"):
                if len(line) >= MIN_LINE:
                    index.setdefault(line, set()).add(d)
    return index


def strip_text(text: str) -> str:
    """Replace the full text of every document in `text` with \\u0001<doc_id>\\u0001, longest documents first."""
    if len(text) < MIN_DOC or MARK in text:
        return text
    found = {d for d in ID_RE.findall(text) if d in docs()}
    found |= {d for line in text.split("\n") for d in line_index().get(line, ())}
    for d in sorted(found, key=lambda d: (-len(docs()[d]), d)):
        body = docs()[d]
        if len(body) >= MIN_DOC and body in text:
            text = text.replace(body, f"{MARK}{d}{MARK}")
    return text


def restore_text(text: str) -> str:
    return REF_RE.sub(lambda m: docs()[m.group(1)], text) if MARK in text else text


def _map_contents(trace: dict, fn) -> dict:
    for m in trace.get("messages") or []:
        if isinstance(m.get("content"), str):
            m["content"] = fn(m["content"])
    return trace


def strip_trace(trace: dict) -> dict:
    return _map_contents(trace, strip_text)


def restore_trace(trace: dict) -> dict:
    return _map_contents(trace, restore_text)


def load_trace(path) -> dict:
    """A trace from traces/<run>/, with the documents' text put back."""
    return restore_trace(json.load(open(path)))


def detect_format(text: str, obj) -> dict | None:
    """The json.dumps arguments (and trailing newline) that write `obj` as exactly `text`."""
    newline = text.endswith("\n")
    body = text[:-1] if newline else text
    for f in FORMATS:
        if json.dumps(obj, **f) == body:
            return {"json": f, "newline": newline}
    return None


def dumps(obj, fmt: dict) -> str:
    return json.dumps(obj, **fmt["json"]) + ("\n" if fmt["newline"] else "")


def trace_name(sim: dict) -> str:
    """The file name export_traces.py gives a simulation's trace."""
    return sim["task_id"] + (f"_trial{sim['trial']}" if sim.get("trial") else "")


# --- strings in a raw results file

def _strings(x, path=""):
    """(container, key, JSON pointer) for every string in x, in the order json.dumps writes them."""
    for k, v in (x.items() if isinstance(x, dict) else enumerate(x) if isinstance(x, list) else ()):
        p = f"{path}/{str(k).replace('~', '~0').replace('/', '~1')}"
        if isinstance(v, str):
            yield x, k, p
        else:
            yield from _strings(v, p)


def _get(obj, pointer: str):
    for part in pointer.split("/")[1:]:
        part = part.replace("~1", "/").replace("~0", "~")
        obj = obj[int(part)] if isinstance(obj, list) else obj[part]
    return obj


def _share_strings(run: dict) -> None:
    """Keep each long string at its first place; a later copy becomes \\u0002<pointer to the first>\\u0002."""
    first = {}
    for parent, k, p in list(_strings(run)):
        v = parent[k]
        if len(v) < MIN_SAME or SAME in v:
            continue
        if v in first:
            parent[k] = f"{SAME}{first[v]}{SAME}"
        else:
            first[v] = p


def _unshare_strings(run: dict) -> None:
    for parent, k, _ in _strings(run):
        v = parent[k]
        if v.startswith(SAME) and (m := SAME_RE.fullmatch(v)):
            parent[k] = _get(run, m.group(1))  # earlier in the file, so already put back


def _map_strings(run: dict, fn) -> None:
    for parent, k, _ in list(_strings(run)):
        parent[k] = fn(parent[k])


# --- a raw results file's messages

def _trim_message(rm: dict, tm: dict) -> None:
    """Drop the content and tool_calls the trace message holds, where _restore_message can put them back in place."""
    keys = list(rm)
    if "role" not in rm or "content" not in rm or keys.index("content") != keys.index("role") + 1:
        return
    if "tool_calls" in rm and keys.index("tool_calls") == keys.index("content") + 1 \
            and rm["tool_calls"] is not None and rm["tool_calls"] == tm.get("tool_calls"):
        del rm["tool_calls"]
    if rm["content"] is not None and rm["content"] == tm.get("content"):
        del rm["content"]


def _restore_message(rm: dict, tm: dict) -> dict:
    """Put the trace message's content back right after role, and its tool_calls right after content."""
    out = {}
    for k, v in rm.items():
        out[k] = v
        if k == "role" and "content" not in rm:
            out["content"] = tm["content"]
        if k == "role" and "content" not in rm or k == "content":
            if "tool_calls" not in rm and "tool_calls" in tm:
                out["tool_calls"] = tm["tool_calls"]
    return out


def _restore_sims(run: dict, traces_dir: Path) -> None:
    for sim in run["simulations"]:
        f = traces_dir / f"{trace_name(sim)}.json"
        if f.exists() and len(tms := load_trace(f)["messages"]) == len(sim["messages"]):
            sim["messages"] = [_restore_message(rm, tm) for rm, tm in zip(sim["messages"], tms)]


def _restore(trimmed: dict) -> tuple[bytes, dict]:
    run = dict(trimmed)
    note = run.pop("trimmed")
    _restore_sims(run, ROOT / note["traces"])
    _map_strings(run, restore_text)
    _unshare_strings(run)
    return dumps(run, note["format"]).encode(), note


def restore_raw(path) -> bytes:
    """The raw results file as it was before trimming, checked against the original's sha256."""
    out, note = _restore(json.load(open(path)))
    if hashlib.sha256(out).hexdigest() != note["sha256"]:
        raise SystemExit(f"{path}: restored file doesn't match the original's sha256")
    return out


def load_raw(path) -> dict:
    """A raw results.json, restored first if it was trimmed."""
    run = json.load(open(path))
    return json.loads(restore_raw(path)) if "trimmed" in run else run


def trim_raw(path: Path, traces_dir: Path) -> Path | None:
    """Trim a raw results file in place (a .json.gz becomes .json). Returns the new path, or None if left as is."""
    data = gzip.decompress(path.read_bytes()) if path.suffix == ".gz" else path.read_bytes()
    text = data.decode()
    run = json.loads(text)
    if "trimmed" in run:
        return None
    fmt = detect_format(text, run)
    if fmt is None or any(SAME_RE.fullmatch(parent[k]) for parent, k, _ in _strings(run)):
        print(f"  {path}: unrecognized JSON formatting or strings that look like references; left as is")
        return None
    _share_strings(run)
    for sim in run["simulations"]:
        f = traces_dir / f"{trace_name(sim)}.json"
        if not f.exists() or len(tms := load_trace(f)["messages"]) != len(sim["messages"]):
            continue
        before = copy.deepcopy(sim["messages"])
        for rm, tm in zip(sim["messages"], tms):
            _trim_message(rm, tm)
        if json.dumps([_restore_message(rm, tm) for rm, tm in zip(sim["messages"], tms)]) != json.dumps(before):
            sim["messages"] = before  # json.dumps compares key order too
    _map_strings(run, strip_text)
    note = {"note": TRIMMED_NOTE, "traces": str(traces_dir.resolve().relative_to(ROOT)), "format": fmt,
            "sha256": hashlib.sha256(data).hexdigest(), **({"was_gzipped": True} if path.suffix == ".gz" else {})}
    trimmed = {"trimmed": note, **run}
    if _restore(json.loads(json.dumps(trimmed)))[0] != data:
        print(f"  {path}: trimmed file doesn't restore exactly; left as is")
        return None
    out = path.with_suffix("") if path.suffix == ".gz" else path
    out.write_text(dumps(trimmed, fmt))
    if out != path:
        path.unlink()
    return out


# --- a suite

def pack_traces(run_dir: Path) -> tuple[int, int]:
    """Strip the documents' text from a run's traces and remove each Markdown file that renders the same from its JSON."""
    from export_traces import to_md

    stripped = removed = 0
    for f in sorted(run_dir.glob("task_*.json")):
        text = f.read_text()
        t = json.loads(text)
        fmt = detect_format(text, t) or {"json": dict(indent=1), "newline": False}
        out = dumps(strip_trace(copy.deepcopy(t)), fmt)
        if dumps(restore_trace(json.loads(out)), fmt) != text:
            raise SystemExit(f"{f}: stripped trace doesn't restore exactly")
        if out != text:
            f.write_text(out)
            stripped += 1
        md = f.with_suffix(".md")
        if md.exists():
            if "refs" in t and to_md(restore_trace(t), t["refs"]) == md.read_text():
                md.unlink()
                removed += 1
            else:
                print(f"  {md}: kept, it doesn't render the same from the JSON")
    return stripped, removed


def raw_files(suite: Path) -> list[Path]:
    return sorted([*suite.glob("results/traces/*.results.json"), *suite.glob("results/traces/*.results.json.gz"),
                   *suite.glob("traces/*.results.json")])


def pack(suite: Path) -> None:
    for raw in raw_files(suite):
        traces_dir = suite / "traces" / raw.name.split(".results.json")[0]
        if not traces_dir.is_dir():
            print(f"  {raw.relative_to(ROOT)}: no {traces_dir.relative_to(ROOT)}; left as is")
            continue
        before = raw.stat().st_size
        if out := trim_raw(raw, traces_dir):
            print(f"  {out.relative_to(ROOT)}: {before / 1e6:.1f} MB -> {out.stat().st_size / 1e6:.1f} MB")
    for run_dir in sorted(p for p in (suite / "traces").iterdir() if p.is_dir()):
        stripped, removed = pack_traces(run_dir)
        print(f"  {run_dir.relative_to(ROOT)}: {stripped} traces stripped, {removed} Markdown files removed")
    for raw in raw_files(suite):
        if raw.suffix == ".json" and "trimmed" in json.load(open(raw)):
            restore_raw(raw)  # still exact now that the traces it relies on are stripped


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("pack")
    p.add_argument("suites", nargs="+", type=Path)
    r = sub.add_parser("restore")
    r.add_argument("path", type=Path, help="a trimmed <run>.results.json, or a traces/<run> folder")
    r.add_argument("--out", required=True, type=Path)
    m = sub.add_parser("md")
    m.add_argument("traces", type=Path)
    m.add_argument("--out", required=True, type=Path)
    a = ap.parse_args()
    if a.cmd == "pack":
        for s in a.suites:
            print(s)
            pack(s.resolve())
    elif a.cmd == "restore" and a.path.is_file():
        a.out.write_bytes(restore_raw(a.path))
        print(f"{a.path} -> {a.out}")
    elif a.cmd == "restore":
        a.out.mkdir(parents=True, exist_ok=True)
        for f in sorted(a.path.glob("task_*.json")):
            text = f.read_text()
            fmt = detect_format(text, json.loads(text)) or {"json": dict(indent=1), "newline": False}
            (a.out / f.name).write_text(dumps(load_trace(f), fmt))
        print(f"{a.path} -> {a.out}")
    else:
        from export_traces import to_md

        a.out.mkdir(parents=True, exist_ok=True)
        for f in sorted(a.traces.glob("task_*.json")):
            t = load_trace(f)
            (a.out / f.with_suffix(".md").name).write_text(to_md(t, t["refs"]))
        print(f"{a.traces} -> {a.out}")


if __name__ == "__main__":
    main()
