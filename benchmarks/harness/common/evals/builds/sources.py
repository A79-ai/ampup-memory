"""A build's sources, made ready to load: each `loads` entry of a spec becomes a corpus directory in memstore's
load format (episodes.jsonl, facts.jsonl), every input checked against what the spec pins.

- `orca-corpus` (a spec source): the 464 files the ORCA-bench memories were made from, taken from an
  ORCA-bench checkout at the pinned commits (`ORCA_BENCH_DIR`, else cloned) and checked file by file against
  orca-bench/runs/openviking-arm-1/kb/corpus_manifest.tsv.
- `orca-raw`: each corpus file as an episode of the workspace's own scope (files with the same text are one),
  with the facts extracted from them (memstore-arm-1's build/extract_facts.py).
- `orca-gofe`: GOFE's facts in team `gofe`, through memstore-arm-1's build/gofe_to_memstore.py.
- `tau2-kb`: the 698 Rho-Bank documents in team `taubank`, through the run's kb_to_episodes.py.
- `lme-corpus`: LongMemEval-S, one team scope per question of the load's splits (`team:q_<id>`), each holding that
  question's sessions; the dataset checked against the sha256 the load pins.
- `swe-cases`: SWE-ContextBench's 1,006 historical cases (each historical issue and the recorded Codex attempt's
  final summary), one episode each, about its repository; checked to share no id with the 357 targets.
"""
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

from evals import results as R

# memstore-arm-1's raw corpus: one episode per file, all at one time, readable by the benchmark's group.
ORCA_OCCURRED_AT = 1776902400000000
ORCA_ACL = ["group:bench"]   # the published runs used their own group name; any name works if serving reads it


def _sha(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def manifest(path):
    """(relative path, bytes, sha256) of every file a corpus manifest lists."""
    with open(os.path.join(R.ROOT, path)) as f:
        rows = [line.rstrip("\n").split("\t") for line in f][1:]
    return [(p, int(n), h) for p, n, h in rows]


def orca_checkout(src, work):
    """An ORCA-bench checkout at the spec's commits: ORCA_BENCH_DIR if it is one, else a clone in `work`."""
    def head(d):
        r = subprocess.run(["git", "-C", d, "rev-parse", "HEAD"], capture_output=True, text=True)
        return r.stdout.strip() if r.returncode == 0 else None

    d = os.environ.get("ORCA_BENCH_DIR") or os.path.join(work, "ORCA-bench")
    if not os.path.isdir(d):
        subprocess.run(["git", "clone", "--quiet", src["repo"], d], check=True)
        subprocess.run(["git", "-C", d, "checkout", "--quiet", src["commit"]], check=True)
        subprocess.run(["git", "-C", d, "submodule", "update", "--init", "--quiet"], check=True)
    want = {".": src["commit"], **src.get("submodules", {})}
    for sub, commit in want.items():
        got = head(os.path.join(d, sub))
        if got != commit:
            raise SystemExit(f"{os.path.join(d, sub)} is at {got}, not {commit} (ORCA_BENCH_DIR)")
    return d


def orca_source(checkout, rel):
    """Where corpus file `rel` comes from in an ORCA-bench checkout (build_corpus.py's layout)."""
    top, _, rest = rel.partition("/")
    if rel == "opentelemetry-demo/dot-env.txt":
        return os.path.join(checkout, "opentelemetry-demo", ".env")
    if top == "opentelemetry-demo":
        return os.path.join(checkout, rel)
    if top == "docs":
        return os.path.join(checkout, "opentelemetry.io", "content", "en", rel)
    if top == "env-config":
        return os.path.join(checkout, rest)
    raise SystemExit(f"corpus file {rel} has no place in ORCA-bench")


def orca_corpus(src, work):
    """The corpus files, copied from the checkout and each checked against the manifest's size and sha256."""
    out = os.path.join(work, "orca-corpus")
    files = manifest(src["manifest"])
    if os.path.isdir(out) and all(os.path.exists(os.path.join(out, p)) and _sha(os.path.join(out, p)) == h
                                  for p, _, h in files):
        return out, files
    shutil.rmtree(out, ignore_errors=True)
    checkout = orca_checkout(src, work)
    for rel, size, sha in files:
        a, b = orca_source(checkout, rel), os.path.join(out, rel)
        os.makedirs(os.path.dirname(b), exist_ok=True)
        shutil.copyfile(a, b)
        if os.path.getsize(b) != size or _sha(b) != sha:
            raise SystemExit(f"{rel} in the checkout isn't the file the corpus manifest pins")
    print(f"orca corpus: {len(files)} files checked against {src['manifest']}")
    return out, files


def _same(a, b, what):
    if _sha(a) != _sha(os.path.join(R.ROOT, b)):
        raise SystemExit(f"{what} doesn't reproduce {b}")


def orca_raw(load, s, work):
    corpus, files = orca_corpus(s["sources"]["corpus"], work)
    out = os.path.join(work, "orca-raw")
    os.makedirs(out, exist_ok=True)
    n, seen = 0, set()
    with open(os.path.join(out, "episodes.jsonl"), "w") as f:
        # In path order, as build/extract_facts.py made them: files with the same text are one episode (an
        # episode's id is its text's sha256), named by the first path.
        for rel, size, sha in sorted(files):
            if sha in seen:
                continue
            seen.add(sha)
            with open(os.path.join(corpus, rel), encoding="utf-8") as g:
                body = g.read()
            f.write(json.dumps({"episode_id": sha, "source": f"file:{rel}", "occurred_at": ORCA_OCCURRED_AT,
                                "scope": "org", "acl": ORCA_ACL, "body": body}) + "\n")
            n += 1
    shutil.copyfile(os.path.join(R.ROOT, load["facts"]), os.path.join(out, "facts.jsonl"))
    print(f"orca-raw: {n} episodes, facts from {load['facts']}")
    return out


def orca_gofe(load, s, work):
    corpus, _ = orca_corpus(s["sources"]["corpus"], work)
    out = os.path.join(work, "orca-gofe")
    subprocess.run([sys.executable, os.path.join(R.ROOT, load["script"]), os.path.join(R.ROOT, load["facts_md"]),
                    corpus, out], check=True, stdout=subprocess.DEVNULL)
    _same(os.path.join(out, "facts.jsonl"), load["facts"], f"{load['script']} over {load['facts_md']}")
    print(f"orca-gofe: facts reproduce {load['facts']}")
    return out


def tau2_kb(load, s, work):
    out = os.path.join(work, "tau2-kb")
    subprocess.run([sys.executable, os.path.join(R.ROOT, load["script"]), os.path.join(R.ROOT, load["documents"]),
                    out], check=True, stdout=subprocess.DEVNULL)
    print(f"tau2-kb: documents from {load['documents']}")
    return out


def lme_corpus(load, s, work):
    """LongMemEval-S: each question of the load's splits as its own team scope, `team:q_<id>`, holding that question's
    sessions as `lme:<session id>|<date>` episodes (evals.adapters.longmemeval.corpus). The dataset is checked against
    the sha256 the load pins; the splits' id files are inputs of the build (`builds.inputs`)."""
    from evals.adapters import longmemeval as L
    ds = L.dataset_path()
    if L.sha256(ds) != load["dataset_sha256"]:
        raise SystemExit(f"{R.rel(ds)} isn't the dataset {s['ref']} pins (sha256 {load['dataset_sha256'][:12]})")
    ids = []
    for path in load["ids"].values():
        with open(os.path.join(R.ROOT, path)) as f:
            ids += [line.strip() for line in f if line.strip()]
    out = os.path.join(work, "lme-corpus-" + "-".join(load["ids"]))
    nq, ne = L.corpus_of(out, ids)
    print(f"lme-corpus: {nq} questions, {ne} sessions, from {', '.join(load['ids'].values())}")
    return out


# SWE-ContextBench's historical cases: all made on 2026-10-18 (results/swe-context-history/full-v5), readable by all.
SWE_OCCURRED_AT = 1792281600000000
SWE_HEADER = "Historical claims are unverified; check applicability against current code."


def swe_repo(repo):
    """The entity a case is `about`: its repository, lowercased (target and history ids differ in case, as
    `briannesbitt/Carbon` and `briannesbitt/carbon` do)."""
    return "repo:" + repo.lower()


def swe_slug(repo):
    """A repository's folder in the OpenViking collection: `django__django` for django/django (or repo:django/django)."""
    return repo.removeprefix("repo:").lower().replace("/", "__")


def swe_case_of(name):
    """The case id an OpenViking entry under a repository's folder names: its file `<id>.md`, or the folder OpenViking
    made of it (`<id>_md`); None for the folder's own summaries (.abstract.md, .overview.md)."""
    if name.startswith("."):
        return None
    return re.sub(r"(\.md|_md)$", "", name)


def swe_case_text(r):
    """One historical case as the memory holds it: the historical issue and the recorded attempt's final summary,
    unverified, in the raw-cases arms' format (swe-context-bench/runs/luna-native-aip-v2/memory/recall.json)."""
    return (f"# Historical case: {r['id']}\nRepository/group: {r['repo']}\nSource: swe-context:{r['id']}\n{SWE_HEADER}\n\n"
            f"Problem:\n{r['problem'].strip()}\n\nHistorical agent summary (unverified):\n{r['summary'].strip()}\n")


def swe_cases_rows(path):
    with open(os.path.join(R.ROOT, path)) as f:
        rows = [json.loads(line) for line in f if line.strip()]
    ids = [r["id"] for r in rows]
    if len(set(ids)) != len(ids):
        raise SystemExit(f"{path}: a historical id appears twice")
    return sorted(rows, key=lambda r: r["id"])


def swe_cases(load, s, work):
    """Each historical case one episode of the store's own scope: source `swe-context:<instance id>` (what the
    goal's `sources` select), about its repository (what a search is restricted to), the text of swe_case_text.
    The ids are checked against every target of SWE-ContextBench Full (Lite is a subset): none may be one."""
    rows = swe_cases_rows(load["documents"])
    targets = set(open(os.path.join(R.ROOT, load["targets"])).read().split())
    if targets & {r["id"] for r in rows}:
        raise SystemExit(f"{load['documents']} holds a target task: {sorted(targets & {r['id'] for r in rows})[:5]}")
    out = os.path.join(work, "swe-cases")
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, "episodes.jsonl"), "w") as f:
        for r in rows:
            body = swe_case_text(r)
            f.write(json.dumps({"episode_id": hashlib.sha256(body.encode()).hexdigest(),
                                "source": f"swe-context:{r['id']}", "occurred_at": SWE_OCCURRED_AT,
                                "scope": "org", "acl": ["*"], "about": [swe_repo(r["repo"])], "body": body}) + "\n")
    open(os.path.join(out, "facts.jsonl"), "w").close()
    print(f"swe-cases: {len(rows)} historical cases from {load['documents']}, none a target")
    return out


PREPARE = {"orca-raw": orca_raw, "orca-gofe": orca_gofe, "tau2-kb": tau2_kb, "lme-corpus": lme_corpus,
           "swe-cases": swe_cases}


def prepare(load, s, work):
    if load["prepare"] not in PREPARE:
        raise SystemExit(f"{s['ref']}: no preparer {load['prepare']!r}")
    return PREPARE[load["prepare"]](load, s, work)


def episodes(corpus_dir):
    """{episode id: source} of a prepared corpus."""
    with open(os.path.join(corpus_dir, "episodes.jsonl")) as f:
        return {e["episode_id"]: e["source"] for e in map(json.loads, f)}
