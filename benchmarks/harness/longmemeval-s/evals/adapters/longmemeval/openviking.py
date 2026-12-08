"""LongMemEval-S's generic memory: OpenViking, one collection per question (the `openviking` arm).

**The build** (evals/builds/longmemeval/openviking.yaml). Each question's sessions are written as dated Markdown
files and ingested into a collection of their own, `viking://resources/lme-or/<question id>`, on OpenViking 0.4.23,
whose every model call goes through OpenRouter: it writes a Claude Haiku 5.5 summary of every file and folder and
embeds them with text-embedding-3-small. A session is `<YYYY-MM-DD>_<HHMM>_<session id>.md`: the line
`Session date: <its date>`, a blank line, then its turns as `<role>: <content>`, separated by blank lines. OpenViking
keeps each file as a folder of that name and splits a session longer than about 6,000 characters into parts
(`<name>_1.md`, `<name>_2.md`, ...) at paragraph breaks; a session two questions share is ingested once for each.
A session the dataset lists twice in one history, at two dates, is written twice, as the `none` arm shows it twice.

    python3 -m evals.adapters.longmemeval openviking-ingest --url http://127.0.0.1:9201 --src <dir> --split mini

**Serving.** For a question, one `find` with the question's text, scoped to its collection (`target_uri`), for its
passages (`level: 2`, the files) with their text (`read_content`). The answerer is shown the top passages, whole, in
the order OpenViking ranks them, until the arm's budget is spent (the last one cut to fit); then in date order, each
headed by its session's date, as the `passages` arm shows memstore's windows. Before a question's first search its
collection is checked to hold exactly one folder per session of its history.
"""
import json
import os
import re
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

from evals.adapters import InfraError

ROOT = "viking://resources/lme-or"
DATE_LINE = re.compile(r"\ASession date: [^\n]*\n+")


def collection(qid):
    """The collection a question's sessions are ingested into."""
    return f"{ROOT}/{qid}"


def session_name(date, sid):
    """A session's file (and so folder) name: its date, then its id. "2023/05/20 (Sat) 02:21", "answer_4be1b6b4_2"
    -> "2023-05-20_0221_answer_4be1b6b4_2". OpenViking keeps the name as it is (letters, digits, `_` and `-`, at most
    43 characters for LongMemEval's ids; it rewrites other characters and shortens names over 50)."""
    name = f"{date[:10].replace('/', '-')}_{date[-5:].replace(':', '')}_{sid}"
    if re.search(r"[^A-Za-z0-9_\-]", name) or len(name) > 50:
        raise ValueError(f"session {sid!r} at {date!r}: {name!r} isn't a name OpenViking keeps as it is")
    return name


def session_text(date, sess):
    return f"Session date: {date}\n\n" + "\n\n".join(f"{t['role']}: {t['content']}" for t in sess) + "\n"


def sessions(q):
    """[(name, date, text)] for every session of a question's history, in the dataset's order. Names are unique."""
    out = [(session_name(d, sid), d, session_text(d, s))
           for d, s, sid in zip(q["haystack_dates"], q["haystack_sessions"], q["haystack_session_ids"])]
    names = [n for n, _, _ in out]
    if len(set(names)) != len(names):
        raise ValueError(f"question {q['question_id']}: two sessions would share a file name")
    return out


def write(q, src):
    """A question's sessions as files in `<src>/<question id>/`, made afresh; returns the folder."""
    d = os.path.join(src, q["question_id"])
    os.makedirs(d, exist_ok=True)
    for f in os.listdir(d):
        os.remove(os.path.join(d, f))
    for name, _, text in sessions(q):
        with open(os.path.join(d, name + ".md"), "w") as f:
            f.write(text)
    return d


# --- the server ------------------------------------------------------------------------------------------


class Client:
    """An openviking-server's HTTP API, at `url`."""

    def __init__(self, url):
        self.url = url.rstrip("/")

    def _call(self, path, body=None, timeout=120, tries=4):
        err = None
        for attempt in range(tries):
            req = urllib.request.Request(self.url + path, method="POST" if body is not None else "GET",
                                         data=json.dumps(body).encode() if body is not None else None,
                                         headers={"Content-Type": "application/json"})
            try:
                with urllib.request.urlopen(req, timeout=timeout) as r:
                    return json.load(r)
            except urllib.error.HTTPError as e:
                if e.code == 404:
                    return None
                err = f"{e.code}: {e.read()[:300]!r}"
                if e.code < 500:
                    break
            except (OSError, json.JSONDecodeError) as e:
                err = e
            time.sleep(2 ** attempt)
        raise InfraError(f"openviking {path}: {err}")

    def ls(self, uri):
        """The names of the entries directly under `uri`, or None when it doesn't exist."""
        r = self._call(f"/api/v1/fs/ls?uri={urllib.request.quote(uri, safe='')}&limit=10000")
        if r is None or r.get("status") == "error":
            return None
        if r.get("has_more"):
            raise InfraError(f"openviking listed only part of {uri}")
        return sorted(e["uri"].rstrip("/").rsplit("/", 1)[-1] for e in r.get("result") or [])

    def find(self, query, uri, limit):
        """OpenViking's `find` for `query` under `uri`: its files (level 2) with their text, best first."""
        r = self._call("/api/v1/search/find", {"query": query, "target_uri": uri, "limit": limit, "level": 2,
                                               "read_content": True})
        return ((r or {}).get("result") or {}).get("resources") or []


def check(client, q):
    """The number of sessions in a question's collection; InfraError unless it holds exactly one folder per session
    of the question's history and nothing else."""
    want = {n for n, _, _ in sessions(q)}
    got = client.ls(collection(q["question_id"]))
    if got is None:
        raise InfraError(f"no OpenViking collection {collection(q['question_id'])}")
    if set(got) != want or len(got) != len(want):
        missing, extra = sorted(want - set(got)), sorted(set(got) - want)
        raise InfraError(f"{collection(q['question_id'])} holds {len(got)} entries, not the question's {len(want)} "
                         f"sessions: {len(missing)} missing (e.g. {missing[:2]}), {len(extra)} unexpected (e.g. {extra[:2]})")
    return len(got)


# --- serving ---------------------------------------------------------------------------------------------


def where(uri, qid):
    """(session folder, file) of a passage's uri in a question's collection, or None for a uri outside it."""
    base = collection(qid) + "/"
    if not uri.startswith(base):
        return None
    parts = uri[len(base):].split("/")
    return (parts[0], parts[-1]) if len(parts) >= 2 else None


def part_no(name, file):
    """A passage's part number in its session: `<name>_<k>.md` is part k, `<name>.md` (a session OpenViking didn't
    split) part 1."""
    m = re.fullmatch(re.escape(name) + r"_(\d+)\.md", file)
    return int(m.group(1)) if m else 1


def passages(hits, q, chars, most):
    """The passages the answerer is shown: hits in OpenViking's order, whole, until `chars` characters are shown or
    `most` passages (the last cut to fit). Each is {name, date, part, uri, score, text}; a hit outside the question's
    collection or not a session's is skipped (the trace counts them)."""
    dates = {n: d for n, d, _ in sessions(q)}
    out, used, skipped = [], 0, 0
    for h in hits:
        w = where(h.get("uri", ""), q["question_id"])
        if not w or w[0] not in dates:
            skipped += 1
            continue
        if used >= chars or len(out) >= most:
            break
        text = DATE_LINE.sub("", h.get("content") or "").strip()[: chars - used]
        if not text:
            continue
        out.append({"name": w[0], "date": dates[w[0]], "part": part_no(*w), "uri": h["uri"],
                    "score": round(float(h.get("score") or 0), 4), "text": text})
        used += len(text)
    return out, skipped


def context(client, q, serve):
    """(what the answerer is shown, what was shown in numbers) for a question: the top passages of its collection,
    in date order, each headed by its session's date."""
    chars, most = serve.get("chars", 11400), serve.get("passages", 12)
    hits = client.find(q["question"], collection(q["question_id"]), serve.get("limit", most))
    got, skipped = passages(hits, q, chars, most)
    ctx = "\n\n".join(f"[{p['date']}]\n{p['text']}" for p in sorted(got, key=lambda p: (p["name"], p["part"])))
    return ctx, {"collection": collection(q["question_id"]), "passages": len(got),
                 "sessions": len({p["name"] for p in got}), "chars": sum(len(p["text"]) for p in got),
                 "hits": len(hits), "outside": skipped,
                 "shown": [{"uri": p["uri"], "score": p["score"], "chars": len(p["text"])} for p in got]}


# --- the build -------------------------------------------------------------------------------------------


def _ov_env(url, d):
    """The `ov` CLI's environment: its config file (the server's url) and nothing key-like."""
    conf = os.path.join(d, "ovcli.conf")
    with open(conf, "w") as f:
        json.dump({"url": url, "timeout": 600}, f)
    return {"HOME": os.environ.get("HOME", "/tmp"), "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "LANG": "en_US.UTF-8", "OPENVIKING_CLI_CONFIG_FILE": conf}


def task(client, uri):
    """The latest add_resource task for `uri`: {status, result, ...}, or None."""
    r = client._call(f"/api/v1/tasks?task_type=add_resource&resource_id={urllib.request.quote(uri, safe='')}&limit=50")
    ts = sorted((r or {}).get("result") or [], key=lambda t: t.get("created_at") or 0)
    return ts[-1] if ts else None


def ingest(url, qs, src, workers=4, timeout=7200, log=print):
    """Each question's sessions into its own collection; a collection already holding every session is left as it
    is, one holding part of them is removed and made again. Returns {question id: sessions}.

    `ov add-resource` queues the import (its `--wait` gives up after about a minute, while a question takes one to
    two), so each import's task is polled until OpenViking has summarised and embedded the question's files. The
    first question goes alone (it makes the `lme-or` folder), then `workers` at a time; at the end the server's
    queues are drained (`ov wait`: the refreshed overviews of `lme-or` itself)."""
    client, done = Client(url), {}
    with tempfile.TemporaryDirectory(prefix="lme-ov-") as d:
        env = _ov_env(url, d)

        def ov(*args):
            r = subprocess.run(["ov", *args, "-o", "json"], env=env, capture_output=True, text=True)
            if r.returncode:
                raise SystemExit(f"ov {' '.join(args[:2])}: exited {r.returncode}: {(r.stderr or r.stdout)[-800:]}")
            return r.stdout

        def settled(qid, coll, t0):
            """Its latest import once it has finished: None if there was none, SystemExit if it failed."""
            while True:
                t = task(client, coll)
                if t is None:
                    return None
                res = t.get("result") or {}
                if t.get("status") in ("failed", "cancelled") or (t.get("status") == "completed" and (
                        res.get("errors") or res.get("status") != "success")):
                    raise SystemExit(f"{qid}: OpenViking's import {t.get('status')}: {json.dumps(t)[:800]}")
                if t.get("status") == "completed":
                    return t
                if time.time() - t0 > timeout:
                    raise SystemExit(f"{qid}: OpenViking's import didn't finish in {timeout}s: {json.dumps(t)[:300]}")
                time.sleep(5)

        def one(q):
            qid, coll, t0 = q["question_id"], collection(q["question_id"]), time.time()
            settled(qid, coll, t0)   # an import still running from before is waited for
            try:
                done[qid] = check(client, q)
                log(f"{qid}: {done[qid]} sessions already in {coll}")
                return
            except InfraError:
                pass
            if client.ls(coll) is not None:
                ov("rm", coll, "--recursive", "--wait")
            ov("add-resource", write(q, src), "--to", coll, "--include", "*.md")
            time.sleep(2)
            if not settled(qid, coll, t0):
                raise SystemExit(f"{qid}: OpenViking has no import task for {coll}")
            done[qid] = check(client, q)
            log(f"{qid}: {done[qid]} sessions -> {coll} in {time.time() - t0:.0f}s")

        if qs:
            one(qs[0])
        with ThreadPoolExecutor(max(1, workers)) as ex:
            for f in [ex.submit(one, q) for q in qs[1:]]:
                f.result()
        ov("wait", "--timeout", str(timeout))
    return done
