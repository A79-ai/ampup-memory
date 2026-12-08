#!/usr/bin/env python3
"""The advice router's shortened keys, repaired: what memstore d449757 would serve if it read them.

memstore's router (crate::advice::get) lists each kind of task by its key: a situation's `<category>/<situation>`, or
an unlinked skill's `skill:<goal>/<slug>`. It takes the last backticked word of the routing model's reply as the key,
and a reply that isn't exactly one of the keys gets no advice ("the router named ..., not one of the N lines"). Haiku
often answers with the key's last part alone (`investigate-checkout-ordering-or-payment-failures`, a skill's bare
slug), so a task it routed gets nothing. In the pinned arms that happened to 8 of 97 τ² tasks under the neutral goal
(none under the task goal), 13 and 8 of 293 ORCA tasks, 16 of 120 LongMemEval questions under the neutral goal, and
to 16 of 32 τ² tasks routed cold (no runs: every line a `skill:` key).

This reads the name the router gave from the server's log and, when its last part is the last part of exactly one
key, renders that key's answer as memstore does (crate::advice::get, compose and procedure, in the notes format) from
the store's own documents (MCP get_episode): no model call. `verify` renders every key a served folder holds and
compares it with what memstore served, byte for byte.

    python3 evals/advice/route_repair.py verify --url <memstore> <served dir>
"""
import argparse
import json
import os
import re
import sys
import urllib.request

PREFIX = "advice/"
SKILL = "skill:"
SERVED_PROCEDURES = 2
NAMED = re.compile(r'^advice: the router named (".*"), not one of the \d+ lines\s*$')


class Memstore:
    def __init__(self, url, org=None):
        self.url, self.org = url.rstrip("/"), org

    def _tool(self, name, args):
        body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}
        headers = {"content-type": "application/json", **({"x-memstore-org": self.org} if self.org else {})}
        req = urllib.request.Request(self.url + "/mcp", data=json.dumps(body).encode(), method="POST", headers=headers)
        with urllib.request.urlopen(req, timeout=120) as r:
            got = json.load(r)
        if "error" in got:
            raise SystemExit(f"{name}: {got['error']}")
        return "".join(c.get("text", "") for c in got["result"].get("content") or [])

    def doc(self, key):
        """A document's body as kept (get_episode's text without its `<key> (version of <day>)` line), or None."""
        text = self._tool("get_episode", {"document": key})
        head = f"{key} (version of "
        if not text.startswith(head):
            return None
        return text.split("\n\n", 1)[1] if "\n\n" in text else ""

    def keys(self, under):
        text = self._tool("get_episode", {"document": under})
        return [] if text.startswith("no documents under") else [k for k in text.split("\n") if k]


def _strings(v):
    return [x if isinstance(x, str) else x.get("name") for x in (v if isinstance(v, list) else [])
            if isinstance(x, str) or isinstance(x, dict) and isinstance(x.get("name"), str)]


def slug(name):
    """crate::advice::slug: lowercase alphanumeric words joined by `-`, stopping once past 60 characters."""
    s = ""
    for w in (w for w in re.split(r"[^\w]|_", name) if w):
        if s:
            s += "-"
        s += w.lower()
        if len(s) > 60:
            break
    return s


def key(category, situation):
    return f"{slug(category)}/{slug(situation)}"


def catalog(ms):
    """Every skill in a goal's routing index: (goal, slug, when), as crate::advice::skills reads them."""
    out, seen = [], set()
    for k in ms.keys("goals/"):
        parts = k.split("/", 2)
        if len(parts) < 3 or not parts[2].startswith("skills/index"):
            continue
        for line in (ms.doc(k) or "").split("\n"):
            m = re.match(r"^- `([^`]*)`: (.*)$", line)
            if not m:
                continue
            rest = m.group(2)
            when = rest.rsplit(" (`", 1)[0].strip() if " (`" in rest else rest.strip()
            if (parts[1], m.group(1)) not in seen:
                seen.add((parts[1], m.group(1)))
                out.append((parts[1], m.group(1), when))
    return out


def candidates(ms):
    """The router's lines, as crate::advice::get makes them: [(key, note, skills)], situations first."""
    cat = catalog(ms)
    known = {f"{g}/{s}" for g, s, _ in cat}
    out, linked = [], set()
    raw = ms.doc(PREFIX + "map")
    m = json.loads(raw) if raw else None
    if m:
        for c, cv in sorted((m.get("categories") or {}).items()):
            for s, sv in sorted((cv.get("situations") or {}).items()):
                k = key(c, s)
                skills = [p for p in sv.get("skills") or [] if p in known]
                note = k in (m.get("notes") or {})
                if not note and not skills:
                    continue
                linked.update(skills)
                out.append((k, note, skills))
    out += [(f"{SKILL}{g}/{s}", False, [f"{g}/{s}"]) for g, s, _ in cat if f"{g}/{s}" not in linked]
    return out


def match(said, keys):
    """The one key the router meant: `said` itself, or the key whose last part is its last part."""
    if said in keys:
        return said
    last = said.strip().split("\n")[-1].strip().strip("`'\" .*")
    if last in keys:   # the key itself, after prose
        return last
    tail = last.split("/")[-1]
    for t in (tail, slug(tail)):   # the key's last part, or the line's words for it ("close personal checking account")
        hits = [k for k in keys if k.split("/")[-1] == t]
        if len(hits) == 1:
            return hits[0]
    return None


def procedure(ms, goal, s):
    """crate::advice::procedure in the notes format."""
    skill_key = f"goals/{goal}/skills/{s}"
    text = ms.doc(skill_key)
    if text is None:
        return None
    if "-->\n" in text:
        text = text.split("-->\n", 1)[1]
    lines = text.split("\n")
    title = next((ln[2:] for ln in lines if ln.startswith("# ")), s).strip()
    sources = next((ln[len("**Sources:** "):].strip() for ln in lines if ln.startswith("**Sources:** ")), None)
    raw = ms.doc(f"goals/{goal}/aip/{s}")
    try:
        g = json.loads(raw) if raw is not None else None
    except ValueError:
        g = None
    out = f"## Procedure: {title}\n\n"
    if isinstance(g, dict) and isinstance(g.get("steps"), list) and g["steps"]:
        if isinstance(g.get("purpose"), str):
            out += f"{g['purpose'].strip()}\n\n"
        use = _strings(g.get("trigger_when"))
        if use:
            out += f"**Use when:** {'; '.join(use)}\n"
        nfor = _strings(g.get("do_not_use_when"))
        if nfor:
            out += f"**Not for:** {'; '.join(nfor)}\n"
        out += "\n**Steps:**\n"
        for i, st in enumerate(g["steps"]):
            st = st if isinstance(st, dict) else {}
            io = []
            if _strings(st.get("inputs")):
                io.append("needs " + ", ".join(_strings(st.get("inputs"))))
            if _strings(st.get("outputs")):
                io.append("gives " + ", ".join(_strings(st.get("outputs"))))
            name = st.get("name") if isinstance(st.get("name"), str) else ""
            desc = st.get("description") if isinstance(st.get("description"), str) else ""
            out += f"{i + 1}. **{name}**: {desc.strip()}{' (' + '; '.join(io) + ')' if io else ''}\n"
    else:
        started = False
        for ln in lines:
            started = started or ln.startswith("**When:**")
            if not started:
                continue
            if ln.startswith("**Sources:**"):
                break
            out += ln + "\n"   # a numbered step is written as it is: the notes format boxes nothing
        out = out.rstrip() + "\n"
    if sources is not None:
        out += f"\n**Sources:** {sources}\n"
    return out + f"(The whole skill: get_episode's document `{skill_key}`.)\n"


def compose(note, procedures, more):
    """crate::advice::compose in the notes format."""
    if note is not None and procedures:
        out = ("Below are the lessons learned from this organization's past runs of this kind of task, then the "
               "procedure compiled from its documents. Follow them unless the data contradicts them.")
    elif note is not None:
        out = ("Below are the lessons learned from this organization's past runs of this kind of task. Follow them "
               "unless the data contradicts them.")
    else:
        out = ("Below is the procedure compiled from this organization's documents for this kind of task. Follow it "
               "unless the data contradicts it.")
    out += "\n\n"
    if note is not None:
        out += note.strip() + "\n\n"
    for p in procedures:
        out += p.strip() + "\n\n"
    if more:
        out += f"Other procedures for this kind of task (read them with get_episode's document): {', '.join(more)}\n"
    return out.rstrip() + "\n"


def render(ms, cand):
    """The answer memstore gives for one router line, or None (no note and no procedure found)."""
    k, note, skills = cand
    text = ms.doc(PREFIX + k) if note else None
    procs, more = [], []
    for sk in skills:
        goal, _, s = sk.partition("/")
        if len(procs) >= SERVED_PROCEDURES:
            more.append(f"`goals/{goal}/skills/{s}`")
            continue
        p = procedure(ms, goal, s)
        if p is not None:
            procs.append(p)
    if text is None and not procs:
        return None
    return compose(text, procs, more)


def repair(ms, said):
    """(key, answer) for the name the router gave, when it shortened exactly one key; else None."""
    cands = candidates(ms)
    k = match(said, [c[0] for c in cands])
    if k is None:
        return None
    text = render(ms, next(c for c in cands if c[0] == k))
    return (k, text) if text else None


def named_since(log, offset):
    """The name the router gave in the log lines written after `offset`, if it gave one no key matched."""
    if not log or not os.path.exists(log):
        return None
    with open(log, "rb") as f:
        f.seek(offset)
        lines = f.read().decode(errors="replace").split("\n")
    said = None
    for ln in lines:
        m = NAMED.match(ln)
        if m:
            try:
                said = json.loads(m.group(1))
            except ValueError:
                said = m.group(1)[1:-1]
    return said


def verify(a):
    ms = Memstore(a.url, a.org)
    cands = {c[0]: c for c in candidates(ms)}
    n = bad = 0
    for name in sorted(os.listdir(a.served)):
        text = open(os.path.join(a.served, name)).read()
        m = re.match(r"^Situation: `([^`]+)`\n\n", text)
        if not m or m.group(1) not in cands:
            continue
        n += 1
        mine = f"Situation: `{m.group(1)}`\n\n{render(ms, cands[m.group(1)])}".rstrip() + "\n"
        if mine != text:
            bad += 1
            print(f"{name}: differs ({m.group(1)})", file=sys.stderr)
    print(json.dumps({"compared": n, "differ": bad}))
    return 1 if bad else 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    v = sub.add_parser("verify")
    v.add_argument("served")
    v.add_argument("--url", required=True)
    v.add_argument("--org")
    a = ap.parse_args(argv)
    return verify(a)


if __name__ == "__main__":
    sys.exit(main())
