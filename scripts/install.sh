#!/bin/sh
# Install the Leep CLI (`leep`) and MCP server (`leep-mcp`) on macOS or Linux
# from a prebuilt release, checked against the release manifest's SHA-256.
#
#   curl -fsSL <release site>/install.sh | sh
#   sh install.sh [--to VERSION] [--dir DIR] [--from URL]
#
# Environment (flags win):
#   LEEP_RELEASES_URL  release site (default https://leep.sidian.dev/dl/v1/releases)
#   LEEP_INSTALL_DIR   where the binaries go (default ~/.local/bin)
#   LEEP_VERSION       a release such as 0.2.0 (default: the latest)
#   LEEP_TOKEN         sent as a bearer token to the release site's own host
#                      while that site is private; never to any other host
#   LEEP_TARGET        override the detected Rust target triple
#
# Without a prebuilt archive for this machine it prints how to build from
# source with cargo instead, and exits 1. Needs curl or wget, tar, and
# sha256sum, shasum or openssl.
set -eu

base="${LEEP_RELEASES_URL:-https://leep.sidian.dev/dl/v1/releases}"
dir="${LEEP_INSTALL_DIR:-${HOME:?HOME is not set}/.local/bin}"
version="${LEEP_VERSION:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --to) version="$2"; shift 2 ;;
    --dir) dir="$2"; shift 2 ;;
    --from) base="$2"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0" 2>/dev/null || true; exit 0 ;;
    *) echo "install.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
base="${base%/}"
version="${version#v}"

say() { printf '%s\n' "$*" >&2; }
die() { say "install.sh: $*"; exit 1; }

from_source() {
  say ""
  say "Build from source instead (needs a Rust toolchain, https://rustup.rs):"
  say "  cargo install --locked --git <leep repository URL> leep-cli leep-mcp"
  say "Then run \`leep --version\` to check."
  exit 1
}

# This machine's Rust target triples, most fitting first.
if [ -n "${LEEP_TARGET:-}" ]; then
  targets="$LEEP_TARGET"
else
  os=$(uname -s); arch=$(uname -m)
  case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
  esac
  case "$os/$arch" in
    Linux/x86_64|Linux/aarch64) targets="$arch-unknown-linux-gnu $arch-unknown-linux-musl" ;;
    Darwin/x86_64)
      # Rosetta: an Apple-silicon Mac running this shell as x86_64.
      if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
        targets="aarch64-apple-darwin x86_64-apple-darwin"
      else
        targets="x86_64-apple-darwin"
      fi ;;
    Darwin/aarch64) targets="aarch64-apple-darwin" ;;
    *) say "install.sh: no prebuilt Leep for $os $arch."; from_source ;;
  esac
fi

host_of() { printf '%s\n' "$1" | sed -n 's#^\(https\{0,1\}://[^/]*\).*#\1#p'; }
site_host=$(host_of "$base")

# fetch URL FILE: the token goes only to the release site's own host.
fetch() {
  auth=
  if [ -n "${LEEP_TOKEN:-}" ] && [ "$(host_of "$1")" = "$site_host" ]; then
    auth="Authorization: Bearer $LEEP_TOKEN"
  fi
  if command -v curl >/dev/null 2>&1; then
    if [ -n "$auth" ]; then
      curl -fsSL --retry 3 -H @- -o "$2" "$1" <<EOF
$auth
EOF
    else
      curl -fsSL --retry 3 -o "$2" "$1"
    fi
  elif command -v wget >/dev/null 2>&1; then
    if [ -n "$auth" ]; then
      wget -q --header="$auth" -O "$2" "$1"
    else
      wget -q -O "$2" "$1"
    fi
  else
    die "needs curl or wget"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | cut -d' ' -f1
  elif command -v openssl >/dev/null 2>&1; then openssl dgst -sha256 "$1" | sed 's/.*= *//'
  else die "needs sha256sum, shasum or openssl to check the download"
  fi
}

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t leep-install)
trap 'rm -rf "$tmp"' EXIT INT TERM

if [ -n "$version" ]; then
  manifest_url="$base/$version/manifest.json"
else
  manifest_url="$base/manifest.json"
fi
fetch "$manifest_url" "$tmp/manifest.json" \
  || die "cannot download $manifest_url (a private site needs LEEP_TOKEN; check LEEP_RELEASES_URL)"
grep -q '"schema": *1' "$tmp/manifest.json" \
  || die "$manifest_url is not a release manifest this installer reads; get the latest install.sh"
rel_version=$(sed -n 's/^ *"version": *"\([^"]*\)".*/\1/p' "$tmp/manifest.json" | head -1)

# The manifest lists one target per line (scripts/release.sh writes it so).
line=
for t in $targets; do
  line=$(grep "^ *\"$t\": *{" "$tmp/manifest.json" | head -1 || true)
  if [ -n "$line" ]; then target=$t; break; fi
done
if [ -z "$line" ]; then
  say "install.sh: release $rel_version has no prebuilt Leep for this machine (tried: $targets)."
  from_source
fi
url=$(printf '%s\n' "$line" | sed -n 's/.*"url": *"\([^"]*\)".*/\1/p')
want=$(printf '%s\n' "$line" | sed -n 's/.*"sha256": *"\([0-9a-fA-F]\{64\}\)".*/\1/p')
[ -n "$url" ] && [ -n "$want" ] || die "the manifest entry for $target is damaged"
case "$url" in
  http://*|https://*) ;;
  *) url="${manifest_url%/*}/$url" ;;
esac

say "Downloading Leep $rel_version for $target"
fetch "$url" "$tmp/leep.tar.gz" || die "cannot download $url"
got=$(sha256_of "$tmp/leep.tar.gz")
want=$(printf '%s' "$want" | tr 'A-F' 'a-f')
if [ "$got" != "$want" ]; then
  die "checksum mismatch for $url: the manifest says $want, the download is $got; nothing was installed"
fi

mkdir "$tmp/x"
tar -xzf "$tmp/leep.tar.gz" -C "$tmp/x"
# Run it before installing anything: a build for a newer C library than this
# machine's (Linux) fails here instead of replacing a working install.
for b in leep leep-mcp; do
  src=$(find "$tmp/x" -type f -name "$b" | head -1)
  [ -n "$src" ] || die "the archive has no $b"
  chmod 755 "$src"
  if ! "$src" --version >"$tmp/run.log" 2>&1; then
    say "install.sh: the prebuilt $b does not run on this machine; nothing was installed:"
    sed 's/^/  /' "$tmp/run.log" >&2
    from_source
  fi
done
mkdir -p "$dir" || die "cannot create $dir; choose another with --dir or LEEP_INSTALL_DIR"
for b in leep leep-mcp; do
  src=$(find "$tmp/x" -type f -name "$b" | head -1)
  # Copy beside the target, then rename: atomic, and safe over a running binary.
  cp "$src" "$dir/.$b.new" || die "cannot write to $dir; choose another with --dir or LEEP_INSTALL_DIR"
  chmod 755 "$dir/.$b.new"
  mv -f "$dir/.$b.new" "$dir/$b"
done

say "Installed leep and leep-mcp $rel_version into $dir"
"$dir/leep" --version >&2
case ":${PATH:-}:" in
  *":$dir:"*) ;;
  *)
    say ""
    say "$dir is not on your PATH. Add it, for example:"
    case "${SHELL:-}" in
      */zsh) say "  echo 'export PATH=\"$dir:\$PATH\"' >> ~/.zshrc && exec zsh" ;;
      */fish) say "  fish_add_path $dir" ;;
      *) say "  echo 'export PATH=\"$dir:\$PATH\"' >> ~/.bashrc && . ~/.bashrc" ;;
    esac ;;
esac
say "Upgrade later with \`leep upgrade\`."
