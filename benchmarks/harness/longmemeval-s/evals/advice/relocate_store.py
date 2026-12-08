#!/usr/bin/env python3
"""Copy a `memstore serve --local` store to another path, so an experiment never serves (or writes) a pinned one.

A local store records its own absolute path: `catalog.json` and the Iceberg metadata (JSON) name every metadata
file, and the manifest lists and manifests (Avro, written uncompressed) name every manifest and data file. So a
plain copy, served elsewhere, would still read and write the original. This copies the store (an APFS clone, `cp -c`)
and rewrites that path to the new one in every JSON and Avro file. An Avro string carries its length, so the new path
must be exactly as long as the old: then each rewrite is a byte-for-byte swap and nothing else in the file moves.

The usual source is a frozen `<store>.pristine`, which records `<store>` (it was copied from there); the copy is made
at `<dest>.pristine` recording `<dest>`, so `ampup_fold.sh` can reset `<dest>` from it as it does any store:

    python3 evals/advice/relocate_store.py $AMPUP_BENCH_HOME/goal/tau2.pristine $AMPUP_BENCH_HOME/gd/t2g-j1
    python3 evals/advice/relocate_store.py --suggest $AMPUP_BENCH_HOME/goal/tau2.pristine tau2-goal-judge

`--suggest` prints a destination of the right length under `--root` (default $AMPUP_BENCH_HOME/gd, a symlink to
$AMPUP_BENCH_HOME/exp/goal-design/stores, so the data sits in the experiment's own folder): the label cut or padded
with a short hash of it.
"""
import argparse
import hashlib
import json
import os
import subprocess
import sys

ROOT = os.path.join(os.environ.get("AMPUP_BENCH_HOME", "/var/tmp/ampup-bench"), "gd")
SUFFIX = ".pristine"


def recorded_root(store):
    """The store path a local store's catalog records (the part of each metadata location before /warehouse/)."""
    cat = json.load(open(os.path.join(store, "catalog.json")))
    roots = set()
    for t in cat.get("tables") or []:
        loc = t["metadata_location"]
        loc = loc[len("file://"):] if loc.startswith("file://") else loc
        i = loc.find("/warehouse/")
        if i < 0:
            raise SystemExit(f"{store}: a metadata location outside a warehouse: {loc}")
        roots.add(loc[:i])
    if len(roots) != 1:
        raise SystemExit(f"{store}: the catalog records {len(roots)} store paths: {sorted(roots)}")
    return roots.pop()


def suggest(src, label, root=ROOT):
    """A destination under `root` exactly as long as the path `src` records (`<dest>.pristine` for a .pristine)."""
    want = len(recorded_root(src)) - len(root) - 1
    if want < 4:
        raise SystemExit(f"{src} records a path too short for a name under {root}")
    h = hashlib.sha256(label.encode()).hexdigest()
    name = label if len(label) == want else (label[: want - 5] + "-" + h[:4] if want > 8 else h[:want])
    return os.path.join(root, name[:want].ljust(want, "x"))


def _avro_codec(path):
    with open(path, "rb") as f:
        head = f.read(4096)
    i = head.find(b"avro.codec")
    if i < 0:
        return "null"
    rest = head[i + len(b"avro.codec"):]
    return "null" if rest[1:5] == b"null" else rest[1:12].decode(errors="replace")


def relocate(src, dest, move=False):
    """Copy `src` to `dest`(.pristine when src is one), rewriting the path it records to `dest`. Returns the copy.
    With `move`, `src` (a scratch copy, such as an archive just extracted) is moved there instead of copied, so a large
    store never takes twice its space."""
    old = recorded_root(src)
    if len(dest) != len(old):
        raise SystemExit(f"{dest} is {len(dest)} characters; the store records {old} ({len(old)}): they must match "
                         f"(--suggest prints one that does)")
    out = dest + SUFFIX if src.rstrip("/").endswith(SUFFIX) else dest
    if os.path.exists(out):
        raise SystemExit(f"{out} exists: a relocated store is never overwritten")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    if move:
        os.rename(src, out)
    else:
        subprocess.run(["cp", "-cR", src, out], check=True)
    a, b = old.encode(), dest.encode()
    changed = 0
    for d, _, files in os.walk(out):
        for n in files:
            p = os.path.join(d, n)
            if not n.endswith((".json", ".avro")):
                continue
            if n.endswith(".avro") and _avro_codec(p) != "null":
                raise SystemExit(f"{p}: a compressed Avro file; only uncompressed ones are rewritten")
            data = open(p, "rb").read()
            if a in data:
                os.remove(p)   # a new file, never a write into the clone (copy-on-write would keep the source safe
                with open(p, "wb") as f:   # anyway; this doesn't depend on it)
                    f.write(data.replace(a, b))
                changed += 1
    left = [os.path.join(d, n) for d, _, fs in os.walk(out) for n in fs if a in open(os.path.join(d, n), "rb").read()]
    if left:
        raise SystemExit(f"{len(left)} files still name {old}, e.g. {left[0]}")
    if move and os.path.exists(src):
        raise SystemExit(f"{src} is still there after the move")
    if recorded_root(out) != dest:
        raise SystemExit(f"{out} doesn't record {dest}")
    print(json.dumps({"from": src, "to": out, "records": dest, "was": old, "files_rewritten": changed}))
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("src", help="a local store, usually <store>.pristine")
    ap.add_argument("dest", help="the path the copy records (with --suggest: a label to name it by)")
    ap.add_argument("--suggest", action="store_true", help="print a destination of the right length and stop")
    ap.add_argument("--root", default=ROOT)
    ap.add_argument("--move", action="store_true", help="move src (a scratch copy) instead of copying it")
    a = ap.parse_args(argv)
    if a.suggest:
        print(suggest(a.src, a.dest, a.root))
        return
    relocate(a.src.rstrip("/"), a.dest.rstrip("/"), move=a.move)


if __name__ == "__main__":
    sys.exit(main())
