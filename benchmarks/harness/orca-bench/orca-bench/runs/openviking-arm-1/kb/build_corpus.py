#!/usr/bin/env python3
"""Build the OpenViking arm's corpus from the raw sources the memory notes were built from, and write its manifest.

Sources (same as the notes' extraction agents read): the OpenTelemetry demo repository as deployed in the
task image (`opentelemetry-demo/`), its docs (`docs/demo/`, from opentelemetry.io/content/en/docs/demo) and
the snapshot's deployment configs (`env-config/`). Keeps UTF-8 text only and drops images, lockfiles,
generated and vendored code, and gettext translation files. OpenViking skips dotfiles, so `.env` is
added separately as `opentelemetry-demo/dot-env.txt`.

    python build_corpus.py <sources dir> <out dir> [--manifest manifest.tsv]
Then: ov add-resource <out dir> --to viking://resources/orca-otel-corpus --wait
"""
import argparse
import hashlib
import os
import shutil

SKIP_EXT = {".png", ".jpg", ".jpeg", ".gif", ".ico", ".svg", ".webp", ".lock", ".sum", ".bat", ".jar", ".slnx",
            ".po", ".pot"}
SKIP_NAME = {"package-lock.json", "yarn.lock", "gradlew", ".dockerignore", ".gitignore", "go.sum"}
SKIP_DIR = {"node_modules", "generated", ".git", "dist", "vendor"}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("src")
    ap.add_argument("out")
    ap.add_argument("--manifest")
    a = ap.parse_args()
    if os.path.exists(a.out):
        shutil.rmtree(a.out)
    kept = []
    for root, dirs, files in os.walk(a.src):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIR)
        for f in sorted(files):
            p = os.path.join(root, f)
            if os.path.splitext(f)[1].lower() in SKIP_EXT or f in SKIP_NAME:
                continue
            try:
                open(p, encoding="utf-8").read()
            except UnicodeDecodeError:
                continue
            rel = os.path.relpath(p, a.src)
            q = os.path.join(a.out, rel)
            os.makedirs(os.path.dirname(q), exist_ok=True)
            shutil.copy2(p, q)
            kept.append(rel)
    env = os.path.join(a.src, "opentelemetry-demo", ".env")
    if os.path.exists(env):
        shutil.copy2(env, os.path.join(a.out, "opentelemetry-demo", "dot-env.txt"))
        kept.append("opentelemetry-demo/dot-env.txt")
    if a.manifest:
        with open(a.manifest, "w") as m:
            m.write("path\tbytes\tsha256\n")
            for rel in sorted(kept):
                b = open(os.path.join(a.out, rel), "rb").read()
                m.write(f"{rel}\t{len(b)}\t{hashlib.sha256(b).hexdigest()}\n")
    print(f"{len(kept)} files, {sum(os.path.getsize(os.path.join(a.out, r)) for r in kept) / 1e6:.2f} MB")


if __name__ == "__main__":
    main()
