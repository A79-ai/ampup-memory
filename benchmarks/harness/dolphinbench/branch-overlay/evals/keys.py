"""The one API key a run needs: OPENROUTER_API_KEY. Every model call goes through OpenRouter, and grading happens
later on the laptop through Codex, so no run holds another provider's key.

- **Shipped:** a pool's `secrets` (evals/vms.yaml) are files holding OPENROUTER_API_KEY alone. `check` refuses a file
  that names any other key, before anything is shipped (evals.remote) or run here (evals.runner), and names the file
  and the key, never a value.
- **On a VM:** the shard starts with every other key-like variable unset (`SCRUB_SH`), and ORCA's launcher reads
  OPENROUTER_API_KEY from the shipped file (`read_sh`), never by sourcing a file.
- **On the laptop:** every `python -m evals` command drops every other key-like variable from its own environment
  before it starts anything (`scrub_environ`), so no harness, server, build step or judge it starts can reach
  another provider with a key the shell exports (an OPENAI_API_KEY would let litellm or memstore call OpenAI
  directly). Codex's ChatGPT sign-in is a file (~/.codex/auth.json), not a variable. The one exception is the S3
  credentials of memstore's catalog store while AWS_ENDPOINT is evals/memstore-experiments.sh's local port-forward:
  they reach that store only, and builds and replays read it.
- **The ORCA image:** its /opt/orca/.env.full held the original bench's OpenAI key beside its OpenRouter key. Nothing
  reads that file now, and setup-orca.sh removes every other key from it (`strip`).
- **Builds and arms call OpenRouter only.** A build spec (evals/builds/<benchmark>/<name>.yaml) whose memstore settings,
  OpenViking embedding or summary model, or recorded model calls name another provider is refused when it is built or
  replayed (`check_build`), and so is a memstore environment that would embed, extract, compile, learn advice or judge
  elsewhere (`memstore_calls`: the shell's MEMSTORE_EMBED=openai, an embeddings key file). A spec that only records a
  past build says why in `recorded_only:`; it may be restored, but a run never reads it, and an arm that says
  `recorded_only:` never runs (`check_arms`).

Run as a script, it needs only Python 3.8 and the standard library (the ORCA disk's own python3 can run it):
    python3 evals/keys.py check <file>...    # exits 1, naming file and key, if any holds a key but OPENROUTER_API_KEY
    python3 evals/keys.py strip <file>       # drops every other key's line from the file, in place
"""
import os
import re
import sys

ONLY = "OPENROUTER_API_KEY"
# A variable that holds a credential, by its name: *_API_KEY, *_KEY, *_TOKEN, *SECRET*, *PASSWORD*.
KEYLIKE = re.compile(r"(KEY|TOKEN)$|SECRET|PASSWORD", re.I)
_LINE = re.compile(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=")
# Bash: unset every exported key-like variable but OPENROUTER_API_KEY (the same names as KEYLIKE).
SCRUB_SH = ("shopt -s nocasematch; for v in $(compgen -e); do case $v in " + ONLY + ") ;; "
            "*KEY|*TOKEN|*SECRET*|*PASSWORD*) unset \"$v\" 2>/dev/null || true ;; esac; done; shopt -u nocasematch")


def keylike(name):
    return bool(KEYLIKE.search(name))


def names(text):
    """The variables a .env file's KEY=value lines set (comments skipped)."""
    if isinstance(text, bytes):
        text = text.decode(errors="replace")
    out = []
    for line in text.splitlines():
        m = _LINE.match(line)
        if m and not line.lstrip().startswith("#"):
            out.append(m.group(1))
    return out


def others(text):
    """The key-like variables a .env file sets other than OPENROUTER_API_KEY."""
    return [n for n in names(text) if keylike(n) and n != ONLY]


def check(files):
    """{label: contents}: refuse (SystemExit) a file that sets a key other than OPENROUTER_API_KEY. Says which file and
    which key, never a value."""
    bad = [(label, n) for label, data in files.items() for n in others(data)]
    if bad:
        raise SystemExit("only OPENROUTER_API_KEY goes to a run, and these hold other keys: "
                         + "; ".join(f"{label}: {n}" for label, n in bad)
                         + ". Keep a file with OPENROUTER_API_KEY alone for the run (evals/keys.py)")


def check_paths(paths):
    """`check` on files by path; a file that isn't here is skipped."""
    files = {}
    for label, p in paths:
        if os.path.isfile(p):
            with open(p, "rb") as f:
                files[label] = f.read()
    check(files)


def value(text, name=ONLY):
    """A variable's value in a .env file's text (the last line that sets it, quotes stripped), else None."""
    if isinstance(text, bytes):
        text = text.decode(errors="replace")
    got = None
    for line in text.splitlines():
        m = re.match(r"\s*(?:export\s+)?" + re.escape(name) + r"\s*=\s*(.*)$", line)
        if m and not line.lstrip().startswith("#"):
            got = m.group(1).strip().strip("'\"")
    return got or None


def read_sh(path, var=ONLY):
    """Bash: `var`'s value from a .env file, as `value` reads it, without sourcing the file (nothing else in it is set).
    Empty, and no error, if the file or the line isn't there."""
    q = "'" + path.replace("'", "'\\''") + "'"
    return (f"$({{ sed -n -E 's/^[[:space:]]*(export[[:space:]]+)?{var}[[:space:]]*=[[:space:]]*//p' {q} 2>/dev/null "
            "|| true; } | tail -n 1 | tr -d '\\r' | sed -E \"s/[[:space:]]*$//; s/^[\\\"']//; s/[\\\"']$//\")")


def scrub(env, keep=(ONLY,)):
    """An environment without its key-like variables but those in `keep`."""
    return {k: v for k, v in env.items() if k in keep or not keylike(k)}


def store_creds(env):
    """The S3 credentials kept on the laptop: memstore's catalog store's, while AWS_ENDPOINT is the local port-forward
    evals/memstore-experiments.sh makes to the shared namespace's s3. They reach no model."""
    local = re.match(r"https?://(127\.0\.0\.1|localhost)(:\d+)?/?$", env.get("AWS_ENDPOINT", ""))
    return ("AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN") if local else ()


def scrub_environ(environ=None):
    """Drop every key-like variable but OPENROUTER_API_KEY (and `store_creds`) from this process's environment, so
    every process it starts inherits none; returns the names dropped."""
    environ = os.environ if environ is None else environ
    keep = (ONLY, *store_creds(environ))
    gone = sorted(k for k in list(environ) if keylike(k) and k not in keep)
    for k in gone:
        del environ[k]
    return gone


OPENROUTER_URL = re.compile(r"https://openrouter\.ai(/|$)")
# memstore's model settings (the AmpUp Memory README): each is a backend, with `_URL` and `_KEY` beside it. `local`
# embeds on the CPU and calls nothing; every other backend but OpenRouter's calls a provider directly (openai,
# anthropic, bedrock, vertex, cortex).
MEMSTORE_ROLES = ("EXTRACT", "COMPILE", "ADVICE", "ADVICE_ROUTE", "JUDGE", "EMBED")
MEMSTORE_OK = ("off", "local", "openrouter", "openrouter-batch")


def memstore_calls(env):
    """The settings with which memstore, run in `env`, would call a model or embed other than through OpenRouter, as
    `NAME=value` strings ([] if none). An unset backend follows memstore's own defaults: embeddings go to OpenAI when an
    embeddings key of their own is set (MEMSTORE_EMBED_KEY or _KEY_FILE), else to OpenRouter with OPENROUTER_API_KEY,
    else to OpenAI with OPENAI_API_KEY, else local; the other roles fall back to extraction's, which is OpenRouter's
    or nothing."""
    bad = []
    for role in MEMSTORE_ROLES:
        k = f"MEMSTORE_{role}"
        v = (env.get(k) or "").strip().lower()
        url = (env.get(f"{k}_URL") or "").strip()
        if role == "EMBED" and not v:
            v = ("openai" if env.get("MEMSTORE_EMBED_KEY") or env.get("MEMSTORE_EMBED_KEY_FILE")
                 else "openrouter" if env.get(ONLY) else "openai" if env.get("OPENAI_API_KEY") else "local")
        if v in ("off", "local"):
            continue
        if url and not OPENROUTER_URL.match(url):
            bad.append(f"{k}_URL={url}")
        elif v and v not in MEMSTORE_OK and not (v == "openai" and OPENROUTER_URL.match(url)):
            bad.append(f"{k}={v}" + (" (api.openai.com)" if v == "openai" else ""))
    return bad


def build_calls(s, env=None):
    """What making or serving build spec `s` would call other than OpenRouter, in words ([] if nothing). memstore: its
    spec's `memstore.env` in `env` (the environment memstore would get; by default a run's, OPENROUTER_API_KEY alone).
    OpenViking: its embedding's and summary model's endpoints. Any spec: each recorded model call says `via: openrouter`."""
    bad = []
    if s.get("system") == "memstore":
        spec_env = {k: str(v) for k, v in ((s.get("memstore") or {}).get("env") or {}).items()}
        bad += memstore_calls(env if env is not None else {ONLY: "-", **spec_env})
    if s.get("system") == "openviking":
        ov = s.get("openviking") or {}
        e = ov.get("embedding") or {}
        if e and not OPENROUTER_URL.match(e.get("api_base") or ""):
            bad.append(f"embedding {e.get('model')} at {e.get('api_base') or e.get('provider')}")
        v = ov.get("vlm") or {}
        if v and not (str(v.get("model", "")).startswith("openrouter/") or OPENROUTER_URL.match(v.get("api_base") or "")):
            bad.append(f"summaries from {v.get('model')}")
    for c in ((s.get("cost") or {}).get("model_calls") or []):
        if isinstance(c, dict) and c.get("model") and c.get("via") != "openrouter":
            bad.append(f"{c['model']}" + (f" ({c['role']})" if c.get("role") else "") + f" via {c.get('via') or 'its provider'}")
    return bad


def check_build(s, env=None):
    """Refuse (SystemExit) build spec `s` if making or serving it would call anything but OpenRouter (`build_calls`),
    unless it is marked `recorded_only:`, which only records a past build: it may be restored, and no run reads it."""
    bad = build_calls(s, env)
    if bad and not s.get("recorded_only"):
        raise SystemExit(f"{s.get('ref', s.get('name'))}: builds call models and embed through OpenRouter only "
                         f"(evals/MINI.md, The one key); this one would call {'; '.join(bad)}. Name OpenRouter's "
                         "endpoint and models, or mark a spec that only records a past build `recorded_only: <why>`")
    return bad


def check_arms(arms):
    """Refuse (SystemExit) a run of arms that would call anything but OpenRouter: an arm marked `recorded_only:`, or one
    whose build spec is recorded-only or names another provider (`check_build`), or whose goal build was made with
    one. External builds (mem0, Zep, a recorded OpenViking collection) say nothing here: each must be pinned, or the
    run allowed unpinned."""
    from evals import builds, workspaces
    bad = []
    for a in arms:
        b = a.get("build") or {}
        if a.get("recorded_only"):
            bad.append(f"arm {a['name']} is recorded-only: {a['recorded_only']}")
        elif b.get("kind") in ("workspace", "openviking", "mem0-platform"):
            s = builds.spec(b["spec"])
            if s.get("recorded_only"):
                bad.append(f"arm {a['name']} reads {b['spec']}, a recorded-only build: {s['recorded_only']}")
            elif build_calls(s):
                bad.append(f"arm {a['name']} reads {b['spec']}, which calls {'; '.join(build_calls(s))}")
        elif b.get("kind") == "goal":
            m = workspaces.goal_build(b["benchmark"], b["id"]) or {}
            made = {k: v for k, v in (m.get("model") or {}).items() if k.startswith("MEMSTORE_")}
            made.update((m.get("memstore") or {}).get("embed") or {})
            calls = memstore_calls(dict(made, **{ONLY: "-"})) if m else []
            if calls:
                bad.append(f"arm {a['name']} reads {b['benchmark']} build {b['id']}, made with {'; '.join(calls)}")
    if bad:
        raise SystemExit("a run calls models through OpenRouter only (evals/MINI.md, The one key): " + "; ".join(bad))


def strip(path):
    """Drop every line of a .env file that sets a key other than OPENROUTER_API_KEY, in place; returns their names."""
    with open(path) as f:
        lines = f.read().splitlines(True)
    keep, gone = [], []
    for line in lines:
        m = _LINE.match(line)
        if m and not line.lstrip().startswith("#") and keylike(m.group(1)) and m.group(1) != ONLY:
            gone.append(m.group(1))
        else:
            keep.append(line)
    if gone:
        st = os.stat(path)
        tmp = path + ".evals-tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, st.st_mode & 0o777)
        with os.fdopen(fd, "w") as f:
            f.write("".join(keep))
        if os.geteuid() == 0:
            os.chown(tmp, st.st_uid, st.st_gid)
        os.replace(tmp, path)
    return gone


def main(argv):
    if len(argv) >= 2 and argv[0] == "check":
        try:
            check_paths([(p, p) for p in argv[1:]])
        except SystemExit as e:
            print(e, file=sys.stderr)
            return 1
        return 0
    if len(argv) == 2 and argv[0] == "strip":
        gone = strip(argv[1]) if os.path.isfile(argv[1]) else []
        print(f"{argv[1]}: removed {', '.join(gone)}" if gone else f"{argv[1]}: no key but {ONLY}")
        return 0
    print(__doc__.split("Run as a script")[1], file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
