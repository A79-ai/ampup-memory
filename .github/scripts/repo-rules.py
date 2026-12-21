#!/usr/bin/env python3
"""The repository's own rules, checked: what CLAUDE.md and CONTRIBUTING.md used to ask in prose.

    python3 .github/scripts/repo-rules.py      # from the checkout's root; CI's Lint job runs it

Each failure says what to do. The lists below are ratchets: they hold what the tree has today, so a new entry is a
choice a reviewer sees in the diff, never an accident.
"""

import hashlib
import pathlib
import re
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
# The server crate's integration tests, from ROOT.
TESTS = "crates/memstore/tests"

# Tests exist only for what can't be undone once it ships: memory reaching someone who must not read it, and memory
# that was deleted surviving. A change to one of those paths extends the module that covers it; nothing else gets a
# new module (no load, latency, CLI or feature tests) unless a maintainer asks for one. `deployment_agent` is the
# one a maintainer asked for: what a customer's install runs unattended (signed upgrades, rollback, cosign), run on
# its own by .github/workflows/deployment-agent.yml, never in the default suite.
TEST_MODULES = {
    "access_flow", "advice_files", "advice_fit", "advice_hold", "advice_never_blocks_agents", "advice_reads",
    "advice_versions", "agent_cells", "cache_budget", "cells", "classic_ranking", "compile_settings", "dream_jobs",
    "deployment_agent", "dream_prune", "error_leads", "facts_generation", "governance", "hooked_sessions", "hooks_never_block",
    "index_known_cap", "index_old_versions", "isolation", "kept_notes", "listing", "local_serve", "mcp_act_as",
    "merge_subjects", "note_subjects", "offboarding", "ontology", "org_retract", "overview_trends", "passage_dedupe",
    "personal_advice", "queued_records", "rest_catalog", "retention", "security_review",
    "session_end_keeps_everything", "train_log",
}

# Tests drive a user flow end to end (crates/memstore/tests/it), not a function in isolation: these files hold the
# in-module tests the tree has today, at most this many test attributes each. No other source file gets one.
UNIT_TESTS = {
    "crates/memstore-client/src/naming.rs": 6,
    "crates/memstore-core/src/lib.rs": 2,
    "crates/memstore-core/src/platform.rs": 3,
    "crates/memstore-core/src/query/schema.rs": 4,
    "crates/memstore-core/src/search/candidate_tests.rs": 2,
    "crates/memstore-core/src/search/mod.rs": 5,
    "crates/memstore-core/src/search/rows.rs": 5,
    "crates/memstore/src/agent/support.rs": 2,
    "crates/memstore/src/extract/goals.rs": 2,
    "crates/memstore/src/lessons.rs": 2,
    "crates/memstore/src/server/mod.rs": 8,
    "crates/memstore/src/sessions.rs": 7,
}

errors = []


def error(path, msg):
    errors.append(f"::error file={path}::{msg}")


def rel(p):
    return p.relative_to(ROOT).as_posix()


def test_layout():
    """TESTS/it is one test binary: a file directly in TESTS links a binary of its own, and a file in TESTS/it
    without its `mod` line never runs."""
    for f in sorted((ROOT / TESTS).glob("*.rs")):
        error(rel(f), f"move it to {TESTS}/it/ and add its mod line to {TESTS}/it/main.rs")
    main = (ROOT / TESTS / "it/main.rs").read_text()
    for f in sorted((ROOT / TESTS / "it").glob("*.rs")):
        m = f.stem
        if m == "main":
            continue
        if not re.search(rf"^mod {m};$", main, re.M):
            error(rel(f), f"add 'mod {m};' to {TESTS}/it/main.rs")
        if m not in TEST_MODULES:
            error(rel(f), "a new test module: tests are only for isolation and deletion flows, and a change to one "
                  "extends the module that covers it. Verify other changes by running them against a real "
                  "`ampup-memory serve`, or add the module to TEST_MODULES in .github/scripts/repo-rules.py "
                  "with a maintainer's OK")


TEST_ATTR = re.compile(r"#\[\s*(?:cfg\(\s*test\s*\)|test|tokio::test)\b")


def unit_tests():
    for d in sorted(p.as_posix() for p in (ROOT / "crates").glob("*/src")):
        for f in sorted((ROOT / d).rglob("*.rs")):
            n = len(TEST_ATTR.findall(f.read_text()))
            allowed = UNIT_TESTS.get(rel(f), 0)
            if n > allowed:
                error(rel(f), f"{n} test attributes where {allowed} may be: no in-module unit tests. Drive the flow "
                      f"end to end in {TESTS}/it (isolation and deletion flows only), or verify the change by "
                      "running it")


def block(src, i):
    """The text of `src` from `i` to the brace that closes the first one opened at or after it."""
    i, depth, start = src.index("{", i), 0, i
    while i < len(src):
        c = src[i]
        if c == '"' or src.startswith('r#"', i) or src.startswith('r"', i):
            # A string literal: skip it, braces and all.
            if c == "r":
                hashes = len(re.match(r"r(#*)", src[i:]).group(1))
                i = src.index('"' + "#" * hashes, i + 2 + hashes) + 1 + hashes
                continue
            i += 1
            while src[i] != '"':
                i += 2 if src[i] == "\\" else 1
        elif src.startswith("'{'", i) or src.startswith("'}'", i):
            i += 2
        elif src.startswith("//", i):
            i = src.index("\n", i)
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return src[start:i + 1]
        i += 1
    raise ValueError(f"no closing brace after offset {start}")


def bodies(src):
    """(name, text) of each test function in `src`."""
    for m in re.finditer(r"#\[\s*(?:tokio::)?test\b[^\]]*\]", src):
        fn = re.compile(r"\bfn\s+(\w+)").search(src, m.end())
        if fn:
            yield fn.group(1), block(src, fn.end())


def own_process():
    """`cargo test` runs every test of tests/it in one process: a test that sets a process-wide environment variable
    calls `crate::own_process` first, so no other test sees it."""
    for f in sorted((ROOT / TESTS / "it").glob("*.rs")):
        for name, body in bodies(f.read_text()):
            setter = re.search(r"\benv::(?:set_var|remove_var)\b", body)
            # Directly, or through a helper given the test's own name (`Rest::from_env("name")` calls it).
            own = re.search(rf'\bown_process\(|"(?:{f.stem}::)?{name}"', body)
            if setter and (not own or own.start() > setter.start()):
                error(rel(f), f"{name} sets an environment variable: call `crate::own_process(\"{f.stem}::{name}\")` "
                      f"first and return when it says false ({TESTS}/it/main.rs)")


def workspace_deps():
    """A dependency's version is set once, in the root Cargo.toml's [workspace.dependencies]."""
    for f in [ROOT / "Cargo.toml", *sorted((ROOT / "crates").glob("*/Cargo.toml"))]:
        toml = tomllib.loads(f.read_text())
        tables = [(k, toml.get(k, {})) for k in ("dependencies", "dev-dependencies", "build-dependencies")]
        for target, t in toml.get("target", {}).items():
            tables += [(f"target.{target}.{k}", t.get(k, {})) for k in ("dependencies", "dev-dependencies")]
        for table, deps in tables:
            for name, spec in deps.items():
                if isinstance(spec, dict) and (spec.get("workspace") or "path" in spec):
                    continue
                error(rel(f), f"[{table}] {name}: put its version in the root Cargo.toml's [workspace.dependencies] "
                      f"and write `{name}.workspace = true` here (and in crates/memstore-deps for a runtime one)")


# What a directory snapshot is made of (crates/memstore-core/src/people/directory.rs): a snapshot of an older format
# would load as the wrong state, so a change to any of these bumps SNAPSHOT_FORMAT (docs/design/directory.md §4).
SNAPSHOT_PIN = (21, "bb429455fdd10e51")
SNAPSHOT_ITEMS = (r"struct SnapOrg\b", r"struct SnapKey\b", r"pub fn apply_events\b")


def snapshot_digest(src):
    text = "".join(block(src, re.search(p, src).start()) for p in SNAPSHOT_ITEMS)
    text = re.sub(r"//[^\n]*", "", text)  # comments and doc comments say, they don't change
    return hashlib.sha256("".join(text.split()).encode()).hexdigest()[:16]


def snapshot_format():
    path = "crates/memstore-core/src/people/directory.rs"
    src = (ROOT / path).read_text()
    fmt = int(re.search(r"pub const SNAPSHOT_FORMAT: i64 = (\d+);", src).group(1))
    digest = snapshot_digest(src)
    if (fmt, digest) == SNAPSHOT_PIN:
        return
    if fmt == SNAPSHOT_PIN[0]:
        error(path, f"SnapOrg, SnapKey or apply_events changed: bump SNAPSHOT_FORMAT, then set SNAPSHOT_PIN in "
              f".github/scripts/repo-rules.py to ({fmt + 1}, \"{digest}\"). If what a snapshot holds and how it "
              f"folds truly didn't change, set it to ({fmt}, \"{digest}\") and say why in the pull request")
    else:
        error(path, f"SNAPSHOT_FORMAT is {fmt}: set SNAPSHOT_PIN in .github/scripts/repo-rules.py to "
              f"({fmt}, \"{digest}\")")


def static_releases():
    """`--features dylib` is for local builds: a release links every dependency statically."""
    for f in sorted((ROOT / ".github/workflows").glob("release*.yml")):
        if "dylib" in f.read_text():
            error(rel(f), "a release build never uses the dylib feature (crates/memstore-deps)")


for check in (test_layout, unit_tests, own_process, workspace_deps, snapshot_format, static_releases):
    check()
print("\n".join(errors) or "repository rules: ok")
sys.exit(1 if errors else 0)
