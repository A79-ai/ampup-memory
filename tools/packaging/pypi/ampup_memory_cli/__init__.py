"""`ampup-memory` as the ampup-memory-cli wheel installs it: the server's binary (~300 MB) is over PyPI's 100 MiB
file limit, so the wheel holds this launcher in its place. On its first run it downloads the server of the wheel's
own release (`ampup-memory-<target>.tar.gz` from the GitHub release), checks it against the release's `.sha256` and
the checksum tools/packaging/pypi/wheel.py baked into the wheel (release.json beside this file), refusing it unless both
match, keeps the binary in `~/.ampup-memory/bin/<tag>/`, and runs it with the same arguments; later runs run that
binary straight away. Standard library only, and Python 3.8's.

    AMPUP_MEMORY_INSTALL_FROM  a directory holding the release's files, read instead of downloading them (the release
                               workflow checks a wheel this way before its release is published; checked the same)
"""

import json
import os
import sys

REPO = "A79-ai/ampup-memory"
INSTALLER = "curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh"
BIN = "ampup-memory"


def say(message: str, end: str = "\n") -> None:
    # Flushed each time: before 3.9 a stderr that isn't a terminal is block-buffered, and exec drops the buffer.
    sys.stderr.write(f"{BIN}: {message}{end}")
    sys.stderr.flush()


def fail(message: str):
    say(message)
    sys.exit(1)


def state_dir() -> str:
    """~/.ampup-memory, or ~/.memstore where only that exists (from before the rename): the server moves it to
    ~/.ampup-memory on its first run, unless ~/.ampup-memory is already there, so this never makes that first."""
    home = os.path.expanduser("~")
    new, old = os.path.join(home, ".ampup-memory"), os.path.join(home, ".memstore")
    if not os.path.lexists(new) and os.path.isdir(old) and not os.path.islink(old):
        return old
    return new


def tilde(path: str) -> str:
    home = os.path.expanduser("~")
    return "~" + path[len(home) :] if path.startswith(home + os.sep) else path


def fetch(release: dict, name: str, dest, progress: bool = False) -> str:
    """Release file `name` written to `dest` (a file open for writing), from AMPUP_MEMORY_INSTALL_FROM or the
    release's download URL; its sha256 is returned."""
    import hashlib

    digest = hashlib.sha256()
    local = os.environ.get("AMPUP_MEMORY_INSTALL_FROM")
    if local:
        try:
            src = open(os.path.join(local, name), "rb")
        except OSError as e:
            fail(f"AMPUP_MEMORY_INSTALL_FROM={local}: {e}")
        with src:
            while True:
                chunk = src.read(1 << 20)
                if not chunk:
                    return digest.hexdigest()
                digest.update(chunk)
                dest.write(chunk)

    import ssl
    import urllib.error
    import urllib.request

    url = f"https://github.com/{REPO}/releases/download/{release['tag']}/{name}"
    try:
        with urllib.request.urlopen(url, timeout=60) as r:
            total = int(r.headers.get("Content-Length") or 0)
            done, shown = 0, -1
            if progress:
                size = f" ({total / 2**20:.0f} MiB)" if total else ""
                where = tilde(os.path.join(state_dir(), "bin", release["tag"]))
                say(f"downloading the {release['tag']} server{size} to {where}, once")
            while True:
                chunk = r.read(1 << 20)
                if not chunk:
                    break
                digest.update(chunk)
                dest.write(chunk)
                done += len(chunk)
                percent = done * 100 // total if total else -1
                if progress and total and sys.stderr.isatty() and percent != shown:
                    shown = percent
                    sys.stderr.write("\r")
                    say(f"{percent}% of {total / 2**20:.0f} MiB", end="")
            if progress and total and sys.stderr.isatty():
                sys.stderr.write("\n")
                sys.stderr.flush()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            fail(
                f"{release['tag']} has no {release['asset']} (no server build for this machine in that release): "
                f"install the newest release built for this machine with\n  {INSTALLER}"
            )
        fail(f"couldn't download {url}: HTTP {e.code} {e.reason}")
    except (urllib.error.URLError, OSError) as e:
        reason = getattr(e, "reason", e)
        if isinstance(reason, ssl.SSLCertVerificationError):
            fail(
                f"couldn't download {url}: this Python can't verify GitHub's certificate ({reason.verify_message}); "
                "on macOS with Python from python.org, run its Install Certificates.command, or install with\n"
                f"  {INSTALLER}"
            )
        fail(
            f"couldn't download {url} ({reason}): the server is downloaded once, on the first run, and this "
            "machine looks offline. Try again once it is online"
        )
    return digest.hexdigest()


def install(release: dict, home: str) -> None:
    """The release's server binary into `home`, verified, or nothing at all (fail closed)."""
    import shutil
    import tarfile
    import tempfile

    asset, want = release["asset"], release["sha256"]
    parent = os.path.dirname(home)
    os.makedirs(parent, exist_ok=True)
    tmp = tempfile.mkdtemp(prefix=f".{release['tag']}.", dir=parent)
    try:
        sums = os.path.join(tmp, asset + ".sha256")
        with open(sums, "wb") as f:
            fetch(release, asset + ".sha256", f)
        with open(sums, encoding="utf-8", errors="replace") as f:
            published = (f.read().split() or [""])[0].lower()
        if published != want:
            fail(
                f"refusing {asset}: the release's checksum ({published or 'none'}) isn't the one this package was "
                f"built with ({want})"
            )
        tarball = os.path.join(tmp, asset)
        with open(tarball, "wb") as f:
            got = fetch(release, asset, f, progress=True)
        if got != want:
            fail(f"refusing {asset}: its sha256 is {got}, not {want} (the release's and this package's)")
        # The one regular file by the binary's name: never extractall (the archive's links, and Python versions'
        # different extraction filters).
        with tarfile.open(tarball, "r:gz") as t:
            member = next((m for m in t.getmembers() if m.name in (BIN, "./" + BIN) and m.isfile()), None)
            if member is None:
                fail(f"{asset} has no {BIN} in it")
            src = t.extractfile(member)
            out = os.path.join(tmp, BIN)
            with src, open(out, "wb") as f:
                while True:
                    chunk = src.read(1 << 20)
                    if not chunk:
                        break
                    f.write(chunk)
        os.chmod(out, 0o755)
        for f in (tarball, sums):
            os.remove(f)
        try:
            os.rename(tmp, home)
        except OSError as e:
            # Another first run got there first: its binary is the same, checked as this one was.
            if not os.path.isfile(os.path.join(home, BIN)):
                fail(f"couldn't put the server in {home}: {e}")
        say(f"{release['tag']} matches its sha256; installed in {tilde(home)}")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> None:
    with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "release.json"), encoding="utf-8") as f:
        release = json.load(f)
    home = os.path.join(state_dir(), "bin", release["tag"])
    binary = os.path.join(home, BIN)
    if not os.path.isfile(binary):
        install(release, home)
    argv0 = sys.argv[0] if sys.argv and sys.argv[0] else BIN
    try:
        os.execv(binary, [argv0, *sys.argv[1:]])
    except OSError as e:
        fail(f"couldn't run {binary}: {e}")


if __name__ == "__main__":
    main()
