#!/bin/sh
# Installs ampup-memory-client, what the AmpUp Memory plugins run (the sign-in, the hooks and the MCP bridge, a few
# MB), from the public GitHub releases of A79-ai/ampup-memory, for this machine: macOS on Apple Silicon or Intel,
# Linux on arm64 or x86_64, or Windows on x86_64 (arm64 too, emulated), run by Git Bash (Git for Windows' sh, which
# Claude Code runs its hooks with there). Client releases are the tags client-v* (the server's are v*); with no version named, it
# installs the newest client release that has a build for this machine (pre-releases only when named). Releases from
# before the rename name their archive memstore-client-<target>.tar.gz, and it takes those too.
#
#   curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/clients/plugins/ampup-memory/bin/install.sh | sh
#   sh install.sh --latest   prints the newest client release's tag (client-v0.1.0) and installs nothing
#
#   AMPUP_MEMORY_VERSION       a client release tag such as client-v0.1.0 (v0.1.0 means the same; default: the newest)
#   AMPUP_MEMORY_INSTALL_DIR   where it goes (default: ~/.local/bin)
#   AMPUP_MEMORY_CLIENT_REPO   the repository whose releases hold it (default: AMPUP_MEMORY_REPO, else
#                              A79-ai/ampup-memory)
#   AMPUP_MEMORY_INSTALL_FROM  a directory holding the release's files, instead of downloading them (for tests)
#   GITHUB_TOKEN               optional, and only sent to GitHub's API, which is asked for the newest release only
#                              when the releases page's feed didn't name one: without it the API allows 60 lookups
#                              an hour from one address, which an office or a CI runner shares
#
# Each AMPUP_MEMORY_* variable is also read under its old name (MEMSTORE_*) when the new one isn't set.
#
# It installs ampup-memory-client and leaves memstore-client next to it as a link to it, the old name that older
# plugins and scripts run.
set -eu
repo=${AMPUP_MEMORY_CLIENT_REPO:-${MEMSTORE_CLIENT_REPO:-${AMPUP_MEMORY_REPO:-${MEMSTORE_REPO:-A79-ai/ampup-memory}}}}
dir=${AMPUP_MEMORY_INSTALL_DIR:-${MEMSTORE_INSTALL_DIR:-$HOME/.local/bin}}
from=${AMPUP_MEMORY_INSTALL_FROM:-${MEMSTORE_INSTALL_FROM:-}}
want_version=${AMPUP_MEMORY_VERSION:-${MEMSTORE_VERSION:-}}

# The binary's file name ends in .exe on Windows.
exe=
case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-gnu ;;
  MINGW* | MSYS* | CYGWIN*) os=pc-windows-msvc exe=.exe ;;
  *) echo "ampup-memory-client builds for macOS, Linux and Windows only, not $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64 | aarch64) arch=aarch64 ;;
  x86_64 | amd64) arch=x86_64 ;;
  *) echo "ampup-memory-client builds for arm64 and x86_64 only, not $(uname -m)" >&2; exit 1 ;;
esac
# Windows on Arm runs the x86_64 build, emulated: there is no arm64 one.
[ "$os" != pc-windows-msvc ] || arch=x86_64
# A shell under Rosetta reports x86_64 on Apple Silicon, where the arm64 build runs natively; an Intel Mac gets the
# x86_64 build.
if [ "$os" = apple-darwin ] && [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
  arch=aarch64
fi
target=$arch-$os
# The archive's name, and the binary's in it: ampup-memory-client from the rename on, memstore-client before.
asset=ampup-memory-client-$target.tar.gz
old_asset=memstore-client-$target.tar.gz

# The public half of the key client releases are signed with (CLIENT_SIGNING_KEY, in the `release` environment:
# .github/workflows/release.yml): ECDSA P-256 over the archive, the signature beside it as <archive>.sig. The same key
# is in the repository's install.sh and in crates/memstore-client/src/update.rs, which check it too. A release's
# sha256 comes from the release itself, so it shows only that the download arrived whole; the signature shows the
# archive is one this repository's release workflow built, which a file swapped into a release afterwards isn't.
release_key='-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEJIIdjoDBHSmktXmEPWUzHEwYsBaD
/5unmh/e8S2Z0z4lOmOl1lEArYIu6RrkrRYiGJgSyik0q3mYRToEe/3uJA==
-----END PUBLIC KEY-----'
# The newest client release from before releases were signed: one after it without a valid signature is refused.
last_unsigned=0.1.60

# Whether client release $1 (client-v1.2.3, or v1.2.3) is from after last_unsigned, when every release is signed.
signed_release() {
  v=${1#client-}
  v=${v#v}
  [ -n "$v" ] && [ "$v" != "$last_unsigned" ] &&
    [ "$(printf '%s\n%s\n' "$v" "$last_unsigned" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n1)" = "$v" ]
}

# Checks archive $tmp/$1 of release $2 (empty where unknown) against its signature, $tmp/$1.sig: refused where the
# signature doesn't verify, or where a release that is signed has none. Without openssl (some bare Linux machines)
# it can't check, and says so; the checksum is still checked.
check_signature() {
  if [ -s "$tmp/$1.sig" ]; then
    if command -v openssl >/dev/null; then
      printf '%s\n' "$release_key" >"$tmp/release-key.pem"
      openssl dgst -sha256 -verify "$tmp/release-key.pem" -signature "$tmp/$1.sig" "$tmp/$1" >/dev/null 2>&1 || {
        echo "$1 isn't signed by AmpUp Memory's release key: refusing to install it" >&2
        exit 1
      }
    else
      echo "warning: there is no openssl here, so $1's signature can't be checked (its checksum is)" >&2
    fi
  elif signed_release "$2"; then
    echo "$1 has no signature ($1.sig), which every client release after client-v$last_unsigned has: refusing to install it" >&2
    exit 1
  fi
}

# A GitHub API response (the path after https://api.github.com/) on stdout, with GITHUB_TOKEN when it is set.
api() {
  url=https://api.github.com/$1
  if command -v curl >/dev/null; then
    if [ -n "${GITHUB_TOKEN:-}" ]; then
      curl -fsSL --retry 3 --max-time 20 -H 'Accept: application/vnd.github+json' -H "Authorization: Bearer $GITHUB_TOKEN" "$url"
    else
      curl -fsSL --retry 3 --max-time 20 -H 'Accept: application/vnd.github+json' "$url"
    fi
  elif [ -n "${GITHUB_TOKEN:-}" ]; then
    wget -q -T 20 -O - --header='Accept: application/vnd.github+json' --header="Authorization: Bearer $GITHUB_TOKEN" "$url"
  else
    wget -q -T 20 -O - --header='Accept: application/vnd.github+json' "$url"
  fi
}

# The client releases the releases page's feed names (client-v<digits and dots>: no pre-release), highest version
# first. The feed is a page, not the API: it has no hourly limit per address. It lists the last ten releases, the
# server's among them.
feed_tags() {
  url=https://github.com/$repo/releases.atom
  if command -v curl >/dev/null; then
    curl -fsSL --retry 3 --max-time 20 "$url"
  else
    wget -q -T 20 -O - "$url"
  fi 2>/dev/null |
    sed -En 's#.*/releases/tag/client-v([0-9][0-9.]*)".*#\1#p' |
    sort -u -t. -k1,1nr -k2,2nr -k3,3nr | sed 's/^/client-v/'
}

# Whether a release has this file: GitHub answers a release's file with a redirect to it, and 404 without one.
has() {
  url=https://github.com/$repo/releases/download/$1/$2
  if command -v curl >/dev/null; then
    curl -fsI --max-time 20 "$url" >/dev/null 2>&1
  else
    wget -q -S --spider --max-redirect=0 -T 20 "$url" 2>&1 | grep -q ' 302'
  fi
}

# The newest client release with a build for this machine, under either archive name: from the feed, and from
# GitHub's API only when the feed named none (ten server releases since the last client's, or the feed unreachable).
# No jq: each asset's download URL in the API's answer names its tag (.../releases/download/<tag>/<asset>), and
# GitHub lists releases newest first.
newest() {
  for tag in $(feed_tags); do
    if has "$tag" "$asset" || has "$tag" "$old_asset"; then
      echo "$tag"
      return 0
    fi
  done
  api "repos/$repo/releases?per_page=100" | tr ',' '\n' |
    sed -En "s#.*\"browser_download_url\": *\"https://github.com/[^\"]*/releases/download/(client-v[0-9][0-9.]*)/(ampup-memory|memstore)-client-$target\\.tar\\.gz\".*#\\1#p" |
    head -n1
}

if [ "${1:-}" = --latest ]; then
  tag=$(newest) && [ -n "$tag" ] && echo "$tag"
  exit $?
fi

fetch() {
  if command -v curl >/dev/null; then
    curl -fsSL --retry 3 -o "$tmp/$2" "$1/$2"
  else
    wget -q -O "$tmp/$2" "$1/$2"
  fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if [ -n "$from" ]; then
  [ -f "$from/$asset" ] || asset=$old_asset
  cp "$from/$asset" "$from/$asset.sha256" "$tmp/"
  [ ! -f "$from/$asset.sig" ] || cp "$from/$asset.sig" "$tmp/"
  version=$want_version
else
  version=$want_version
  case "$version" in
    "") version=$(newest) || version=""
      [ -n "$version" ] || {
        echo "found no client release of $repo with $asset (https://github.com/$repo/releases): is the repository public and spelled right (AMPUP_MEMORY_CLIENT_REPO)? Over GitHub's unauthenticated limit, set GITHUB_TOKEN or name a release with AMPUP_MEMORY_VERSION" >&2
        exit 1
      } ;;
    v*) version=client-$version ;;
  esac
  base=https://github.com/$repo/releases/download/$version
  # A release from before the rename has the archive under its old name only.
  fetch "$base" "$asset" 2>/dev/null || { asset=$old_asset; fetch "$base" "$asset"; } ||
    { echo "couldn't download $base/$asset" >&2; exit 1; }
  fetch "$base" "$asset.sha256" || { echo "couldn't download $base/$asset.sha256" >&2; exit 1; }
  # Missing from a release from before signing; a signed release without one is refused below.
  fetch "$base" "$asset.sig" 2>/dev/null || rm -f "$tmp/$asset.sig"
fi

# The checksum file names the archive as it was built: compare the hashes alone.
want=$(cut -d' ' -f1 "$tmp/$asset.sha256")
if command -v sha256sum >/dev/null; then
  got=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
else
  got=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)
fi
[ "$want" = "$got" ] || { echo "$asset doesn't match its checksum ($got, not $want)" >&2; exit 1; }
check_signature "$asset" "$version"

mkdir -p "$tmp/out" "$dir"
tar -xzf "$tmp/$asset" -C "$tmp/out"
bin=$tmp/out/ampup-memory-client$exe
[ -f "$bin" ] || bin=$tmp/out/memstore-client
# Moved into place whole: a hook running the old copy keeps it, the next one runs the new.
mv "$bin" "$dir/ampup-memory-client.new"
chmod 755 "$dir/ampup-memory-client.new"
# Signed with a Developer ID and notarized (a release built with the signing secrets): any quarantine flag stays, for
# Gatekeeper to check. Unsigned (one built without them): a quarantined download would be refused, so its flag goes.
if [ "$os" = apple-darwin ] && ! codesign --verify -R='anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13]' "$dir/ampup-memory-client.new" 2>/dev/null; then
  xattr -d com.apple.quarantine "$dir/ampup-memory-client.new" 2>/dev/null || true
fi
if [ -n "$exe" ]; then
  # Windows won't replace a program while it runs (the MCP server runs it all session), but it will rename it: the
  # old one is moved aside, and removed by the next install once nothing runs it.
  rm -f "$dir"/ampup-memory-client.old-*.exe 2>/dev/null || true
  [ ! -e "$dir/ampup-memory-client.exe" ] || mv -f "$dir/ampup-memory-client.exe" "$dir/ampup-memory-client.old-$$.exe"
  mv -f "$dir/ampup-memory-client.new" "$dir/ampup-memory-client.exe"
  # Gone at once where nothing runs it (Windows refuses to remove a running program: that one waits).
  rm -f "$dir/ampup-memory-client.old-$$.exe" 2>/dev/null || true
  echo "installed $("$dir/ampup-memory-client.exe" --version) to $dir/ampup-memory-client.exe"
else
  mv -f "$dir/ampup-memory-client.new" "$dir/ampup-memory-client"
  # The old name, for what still runs it (an older plugin, a script): a link, so it is always this one.
  ln -sf ampup-memory-client "$dir/memstore-client.new" && mv -f "$dir/memstore-client.new" "$dir/memstore-client"
  echo "installed $("$dir/ampup-memory-client" --version) to $dir/ampup-memory-client (and memstore-client, its old name)"
fi
case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "(the plugins find it there; to run it yourself, add $dir to your PATH)" ;;
esac
if [ -n "$exe" ]; then
  # No local server is built for Windows.
  echo "next: sign in with ampup-memory-client join <your team's server> --org <your org> (your team's setup page gives the exact line)"
else
  echo "next: sign in with ampup-memory-client join <your team's server> --org <your org> (your team's setup page gives the exact line); with no team server, run a local one (ampup-memory serve --local), which needs no sign-in"
fi
