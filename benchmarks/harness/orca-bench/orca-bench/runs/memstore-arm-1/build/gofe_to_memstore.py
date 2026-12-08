#!/usr/bin/env python3
"""Load GOFE's compiled facts (memory-arms-1/memory/gofe/facts.md) into memstore's load format.

Each GOFE line `- [svc=..][kind=..][flag=..][signal=..] text (src: path[:line])` becomes one fact: entity = svc,
predicate = kind, value = the line without its bullet (tags kept, so a flag or signal name is searchable), citing the
corpus file its src names as an episode. Sources outside the corpus (the live telemetry schema, unnamed) get a
one-line episode holding just that fact, so reading it shows nothing GOFE didn't say. Episodes are not indexed for
passage search (index_text false): search returns GOFE's facts only, as in the file arm.

    python gofe_to_memstore.py <facts.md> <corpus dir> <out dir>
"""
import hashlib
import json
import os
import re
import sys
import uuid

OCCURRED_AT = 1776902400000000
ACL = ["group:bench"]
LINE = re.compile(r"^- (\[svc=([^\]]*)\]\[kind=([^\]]*)\]\[flag=([^\]]*)\]\[signal=([^\]]*)\].*)$")


def corpus_path(src, corpus):
    s = src.strip().strip("`")
    s = re.sub(r":\d+(-\d+)?$", "", s)  # drop :line
    for cand in (s, f"opentelemetry-demo/{s}", f"opentelemetry-demo/{s.lstrip('/')}"):
        if os.path.isfile(os.path.join(corpus, cand)):
            return cand
    if s in ("/app/docker-compose-base.yml", "docker-compose-base.yml"):
        return "env-config/docker-compose-base.yml"
    if s.endswith(".env") and s.strip("/").split("/")[-1] == ".env":
        return "opentelemetry-demo/dot-env.txt"
    if s.startswith("/app/opentelemetry-demo/"):
        c = "opentelemetry-demo/" + s[len("/app/opentelemetry-demo/"):]
        return c if os.path.isfile(os.path.join(corpus, c)) else None
    if s.startswith("/app/") and os.path.isfile(os.path.join(corpus, "env-config", s[5:])):
        return "env-config/" + s[5:]
    return None


def main():
    facts_md, corpus, out = sys.argv[1:4]
    os.makedirs(out, exist_ok=True)
    eps, facts, unmapped = {}, [], []

    def episode(source, body):
        eid = hashlib.sha256(body.encode()).hexdigest()
        eps.setdefault(eid, {"episode_id": eid, "source": source, "occurred_at": OCCURRED_AT, "scope": "team:gofe",
                             "acl": ACL, "index_text": False, "body": body})
        return eid

    for line in open(facts_md, encoding="utf-8"):
        m = LINE.match(line.rstrip("\n"))
        if not m:
            continue
        text, svc, kind = m.group(1), m.group(2).strip().lower(), m.group(3).strip()
        srcs = re.findall(r"\(src: ([^)]*)\)", text)
        cited = []
        for part in (p for s in srcs for p in re.split(r"[;,]\s*", s)):
            c = corpus_path(part, corpus)
            if c:
                cited.append(episode(f"file:{c}", open(os.path.join(corpus, c), encoding="utf-8").read()))
        if not cited:
            unmapped.append(srcs)
            cited.append(episode(f"gofe:fact:{hashlib.sha256(text.encode()).hexdigest()[:12]}", text))
        facts.append({"fact_id": str(uuid.uuid5(uuid.NAMESPACE_URL, "gofe|" + text)), "scope": "team:gofe",
                      "entity": svc or "all", "predicate": kind, "value": text, "valid_from": OCCURRED_AT,
                      "valid_to": None, "source_episodes": sorted(set(cited)), "supersedes": None, "quote": None})
    with open(f"{out}/episodes.jsonl", "w") as f:
        for e in eps.values():
            f.write(json.dumps(e) + "\n")
    with open(f"{out}/facts.jsonl", "w") as f:
        for x in facts:
            f.write(json.dumps(x) + "\n")
    print(f"{len(facts)} facts, {len(eps)} episodes; {len(unmapped)} facts cite no corpus file "
          f"(own one-line episode): {sorted(set(s for u in unmapped for s in u))[:10]}")


if __name__ == "__main__":
    main()
