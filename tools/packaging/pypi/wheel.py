#!/usr/bin/env python3
"""Wraps built binaries in a wheel for one platform, so `pip install <name>` (or `uv tool install`, `pipx install`)
puts them on PATH.

    tools/packaging/pypi/wheel.py <binary> <name> <release tag> <platform tag> <out dir> [--with=<binary>...]
        [--alias=<command>] [--server=<ampup-memory-<target>.tar.gz.sha256>] [<license file>...]

The tag is the release's (`client-v0.1.0`, `v0.2.0`, `v0.1.0-rc.13`); the wheel's version is its PEP 440 form
(`0.1.0`, `0.2.0`, `0.1.0rc13`). Each binary goes in the wheel's scripts by its own name: pip, pipx and uv install
them into the environment's bin/ and on PATH as they are (no Python launcher in between). `--with` adds another
binary. `--server` adds `ampup-memory`, the server and CLI, not as its binary, which at ~300 MB is over PyPI's
100 MiB file limit, but as a launcher (tools/packaging/pypi/ampup_memory_cli, a console script) that downloads the
release's `ampup-memory-<target>.tar.gz` on its first run and runs the binary in it: the release tag, the archive's
name and its sha256, from the checksum file the release publishes beside it, are baked into the wheel (release.json),
and the launcher refuses an archive that doesn't match them (so a release's archives must never change once its wheels
are on PyPI). The server's wheel is ampup-memory-client with `--server`. License files (LICENSE, NOTICE,
THIRD-PARTY-NOTICES.txt) go in the wheel's .dist-info/licenses/, which pip installs with the package's metadata.
`--alias` adds the first binary again under a second name (the name it had before a rename: `memstore-client` for
`ampup-memory-client`), a copy, as a wheel can't hold a link and what looks for the old name may want the file
itself. Standard library only: the binaries are already built and checked, nothing is compiled here.
"""

import base64
import hashlib
import json
import os
import re
import sys
import zipfile

LAUNCHER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ampup_memory_cli", "__init__.py")


def pep440(tag: str) -> str:
    v = re.sub(r"^(client-)?v", "", tag)
    return re.sub(r"-(a|b|rc)\.?(\d+)$", r"\1\2", v)


# The PyPI page of a wheel holding the server (ampup-memory) as well as the client.
SERVER_DESCRIPTION = """\
# AmpUp Memory

The memory for agents that gets better with use: it learns advice from the runs that went well and serves it
before the next one. This package is its command line: `ampup-memory` (the server and CLI) and
`ampup-memory-client` (the sign-in, hooks and MCP bridge coding agents run). The server is too big for PyPI: on its
first run `ampup-memory` downloads it from this version's GitHub release (70 to 90 MB by platform, once), checks it
against the sha256 this package was built with, and keeps it in `~/.ampup-memory/bin/`.

```bash
uv tool install ampup-memory-cli     # or: pipx install ampup-memory-cli, pip install ampup-memory-cli
ampup-memory install                 # download the server now (else the first run does, before its port opens)
ampup-memory serve --local           # a memory on this machine, MCP at http://127.0.0.1:8080/mcp
```

Or with nothing installed: `uvx --from ampup-memory-cli ampup-memory serve --local`.
Docs: https://docs.ampup.ai/ampup-memory/quickstart. Source: https://github.com/A79-ai/ampup-memory.
"""


def main() -> None:
    binary, name, tag, platform, out = sys.argv[1:6]
    rest = sys.argv[6:]
    aliases = [a.split("=", 1)[1] for a in rest if a.startswith("--alias=")]
    extra = [a.split("=", 1)[1] for a in rest if a.startswith("--with=")]
    servers = [a.split("=", 1)[1] for a in rest if a.startswith("--server=")]
    licenses = [a for a in rest if not a.startswith(("--alias=", "--with=", "--server="))]
    version = pep440(tag)
    dist = f"{name.replace('-', '_')}-{version}"
    binaries = [binary, *extra]
    exes = [os.path.basename(b) for b in binaries]
    commands = exes + aliases + ["ampup-memory"] * len(servers)
    if len(set(commands)) != len(commands):
        sys.exit(f"wheel.py: two commands by one name in {commands}")
    if servers:
        summary = "AmpUp Memory, team memory for coding agents: the ampup-memory server and CLI, and ampup-memory-client"
        description = SERVER_DESCRIPTION
    else:
        summary = f"{exes[0]}: the sign-in, hooks and MCP bridge for AmpUp Memory, AmpUp's team memory for coding agents"
        description = ""
    metadata = (
        f"Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n"
        f"Summary: {summary}\n"
        "Home-page: https://github.com/A79-ai/ampup-memory\n"
        "Project-URL: Source, https://github.com/A79-ai/ampup-memory\n"
        "License: Apache-2.0\nRequires-Python: >=3.8\n"
    )
    if description:
        metadata += f"Description-Content-Type: text/markdown\n\n{description}"
    wheel = (
        "Wheel-Version: 1.0\nGenerator: ampup-memory tools/packaging/pypi/wheel.py\nRoot-Is-Purelib: false\n"
        f"Tag: py3-none-{platform}\n"
    )
    files = [(f"{dist}.data/scripts/{exe}", open(b, "rb").read(), 0o755) for b, exe in zip(binaries, exes)]
    files += [(f"{dist}.data/scripts/{alias}", open(binary, "rb").read(), 0o755) for alias in aliases]
    for sums in servers:
        # `<sha256>  ampup-memory-<target>.tar.gz`, as shasum and sha256sum write it.
        asset = os.path.basename(sums)[: -len(".sha256")]
        fields = open(sums, encoding="utf-8").read().split()
        if not re.fullmatch(r"ampup-memory-[a-z0-9_]+-[a-z0-9_-]+\.tar\.gz\.sha256", os.path.basename(sums)):
            sys.exit(f"wheel.py: --server={sums} isn't an ampup-memory-<target>.tar.gz.sha256")
        named = fields[1:2] in ([], [asset], ["*" + asset])
        if not fields or not re.fullmatch(r"[0-9a-f]{64}", fields[0]) or not named:
            sys.exit(f"wheel.py: {sums} isn't {asset}'s sha256")
        release = {"tag": tag, "asset": asset, "sha256": fields[0]}
        files += [
            ("ampup_memory_cli/__init__.py", open(LAUNCHER, "rb").read(), 0o644),
            ("ampup_memory_cli/release.json", (json.dumps(release, indent=2) + "\n").encode(), 0o644),
            (f"{dist}.dist-info/entry_points.txt", b"[console_scripts]\nampup-memory = ampup_memory_cli:main\n", 0o644),
        ]
    files += [
        (f"{dist}.dist-info/METADATA", metadata.encode(), 0o644),
        (f"{dist}.dist-info/WHEEL", wheel.encode(), 0o644),
    ]
    files += [(f"{dist}.dist-info/licenses/{os.path.basename(f)}", open(f, "rb").read(), 0o644) for f in licenses]
    record = ""
    for path, data, _ in files:
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
        record += f"{path},sha256={digest},{len(data)}\n"
    record += f"{dist}.dist-info/RECORD,,\n"
    files.append((f"{dist}.dist-info/RECORD", record.encode(), 0o644))
    os.makedirs(out, exist_ok=True)
    path = os.path.join(out, f"{dist}-py3-none-{platform}.whl")
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for p, data, mode in files:
            info = zipfile.ZipInfo(p, date_time=(1980, 1, 1, 0, 0, 0))
            # A regular file's type bits too: pip marks a script executable only when they say it is one.
            info.external_attr = (0o100000 | mode) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            z.writestr(info, data, compresslevel=9)
    print(path)


if __name__ == "__main__":
    main()
